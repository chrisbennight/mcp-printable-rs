"""Only the tested images may be published; failures never publish a release record."""
import unittest
import json
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from publish_images import (publish_images, publish_update_tag, require_unpublished, tag_release, tested_images,
                            verify_attestation)
from release_identity import ReleaseIdentity
from release_record import ROLES
from release_security import ScanEvaluation


class PublishImagesTests(unittest.TestCase):
    def setUp(self):
        self.images = {role: "sha256:" + str(index) * 64 for index, role in enumerate(ROLES)}

    def evidence(self, directory):
        (directory / "tested-images.json").write_text(json.dumps(
            {"schema": 1, "revision": "a" * 40, "images": self.images}))
        for role in ROLES:
            (directory / role).mkdir()
            (directory / role / "sbom.spdx.json").write_text(json.dumps({"spdxVersion": "SPDX-2.3"}))

    def test_attestation_verification_constrains_release_identity(self):
        identity = ReleaseIdentity()
        with patch("publish_images.subprocess.run") as run:
            verify_attestation("record@sha256:" + "f" * 64, "a" * 40, identity)
            arguments = run.call_args.args[0]
            self.assertIn("--bundle-from-oci", arguments)
            self.assertIn("--deny-self-hosted-runners", arguments)
            for flag, value in (("--repo", "chrisbennight/mcp-printable-rs"),
                                ("--signer-workflow", "chrisbennight/mcp-printable-rs/.github/workflows/ci.yml"),
                                ("--source-ref", "refs/heads/main"), ("--source-digest", "a" * 40),
                                ("--predicate-type", "https://slsa.dev/provenance/v1")):
                self.assertEqual(arguments[arguments.index(flag) + 1], value)
            run.assert_called_once()

    def test_invalid_attestation_revision_has_no_external_effect(self):
        with patch("publish_images.subprocess.run") as run:
            with self.assertRaises(ValueError):
                verify_attestation("record", "main", ReleaseIdentity())
            run.assert_not_called()

    def test_invalid_revision_has_no_external_effect(self):
        with patch("publish_images.inspect_image") as inspect:
            with self.assertRaises(ValueError):
                tested_images("main; echo unexpected")
            inspect.assert_not_called()

    def test_changed_transfer_fails_before_scanning_or_pushing(self):
        with patch("publish_images.tested_images", return_value=self.images), \
                patch("publish_images.subprocess.run") as run, \
                patch("publish_images.load_policy") as policy:
            with self.assertRaises(ValueError):
                publish_images("a" * 40, {})
            run.assert_not_called()
            policy.assert_not_called()

    def test_success_scans_all_images_then_pushes_exact_ids(self):
        events = []
        def run(argv, **kwargs):
            events.append(argv)
        def inspect(reference):
            role = next(role for role in ROLES if ("mcp-printable-" + role) in reference) if "mcp-printable-rs" not in reference else "server"
            return {"Id": self.images[role]}, []
        with TemporaryDirectory() as directory, \
                patch("publish_images.tested_images", return_value=self.images), \
                patch("publish_images.load_policy", return_value={"scanner_version": "0.110.0", "fail_on_kev": False}), \
                patch("publish_images.verify_grype_version"), \
                patch("publish_images.scan", side_effect=lambda image: events.append(["scan", image]) or {}), \
                patch("publish_images.evaluate_report", return_value=ScanEvaluation((), ())), \
                patch("publish_images.emit_evaluation", return_value=True), \
                patch("publish_images.subprocess.run", side_effect=run), \
                patch("publish_images.subprocess.check_output", return_value="sha256:" + "f" * 64), \
                patch("publish_images.inspect_image", side_effect=inspect), \
                patch("publish_images.verify", return_value=[]), \
                patch("publish_images.publish", return_value="release") as record, \
                patch("publish_images.publish_update_tag") as update:
            self.evidence(Path(directory))
            candidate = publish_images("a" * 40, self.images, Path(directory))
            self.assertEqual(set(candidate["images"]), set(ROLES))
            self.assertEqual(candidate["revision"], "a" * 40)
            for role, image in self.images.items():
                evidence = json.loads((Path(directory) / "scans" / (role + ".json")).read_text())
                self.assertEqual(evidence["image_id"], image)
                self.assertEqual(evidence["revision"], "a" * 40)
                self.assertEqual(evidence["role"], role)
            self.assertTrue(all(event[0] == "scan" for event in events[:4]))
            self.assertEqual([event[2] for event in events if event[:2] == ["docker", "tag"]], list(self.images.values()))
            record.assert_not_called()
            update.assert_not_called()

    def test_scan_command_checks_recorded_image_ids_without_publishing(self):
        from publish_images import main
        for recorded in (self.images, {}):
            with self.subTest(recorded=bool(recorded)), TemporaryDirectory() as directory, \
                    patch("publish_images.tested_images", return_value=self.images), \
                    patch("publish_images.load_policy", return_value={"scanner_version": "0.110.0", "fail_on_kev": False}), \
                    patch("publish_images.verify_grype_version"), \
                    patch("publish_images.scan", return_value={}) as scanner, \
                    patch("publish_images.evaluate_report", return_value=ScanEvaluation((), ())), \
                    patch("publish_images.emit_evaluation", return_value=True), \
                    patch("publish_images.subprocess.run") as mutation:
                root = Path(directory)
                manifest = root / "images.json"
                manifest.write_text(json.dumps(recorded))
                with patch("sys.argv", ["publish_images.py", "scan", "a" * 40, str(manifest),
                                        "--evidence-directory", str(root)]):
                    if recorded:
                        main()
                        self.assertEqual(scanner.call_count, len(self.images))
                        for role, image in self.images.items():
                            evidence = json.loads((root / "scans" / (role + ".json")).read_text())
                            self.assertEqual((evidence["revision"], evidence["image_id"]), ("a" * 40, image))
                    else:
                        with self.assertRaises(ValueError):
                            main()
                        scanner.assert_not_called()
                mutation.assert_not_called()

    def test_update_tag_only_moves_forward(self):
        native_run = subprocess.run
        with TemporaryDirectory() as directory:
            root = Path(directory) / "checkout"
            origin = Path(directory) / "origin.git"
            root.mkdir()
            def git(*arguments):
                return subprocess.check_output(
                    ["git", "-c", "user.name=CI validation", "-c", "user.email=ci@example.invalid",
                     "-c", "commit.gpgsign=false", *arguments],
                    cwd=root, text=True, stderr=subprocess.DEVNULL).strip()
            def commit(message):
                git("commit", "--allow-empty", "-qm", message)
                return git("rev-parse", "HEAD")
            git("init", "-q", "-b", "main")
            older, middle, newer = commit("older"), commit("middle"), commit("newer")
            git("init", "--bare", "-q", str(origin))
            git("remote", "add", "origin", str(origin))
            git("push", "-q", "origin", "main")
            git("checkout", "-q", "-b", "side", older)
            unrelated = commit("side")
            channel = ReleaseIdentity().repository("pair") + ":main"
            pushed = []

            def finish(tag, revision, error=None):
                """Finish one build and return the commit the tag names afterwards."""
                record = f"record-{revision}@sha256:" + "f" * 64
                tagged = None
                def run(arguments, **kwargs):
                    nonlocal tag, tagged
                    if arguments[0] != "docker":
                        return native_run(arguments, **kwargs)
                    if arguments[1] == "buildx":
                        self.assertIn(channel, arguments)
                        if error or tag is None:
                            return subprocess.CompletedProcess(
                                arguments, 1, "", error or f"ERROR: {channel}: not found\n")
                        labels = {"org.opencontainers.image.revision": tag}
                        return subprocess.CompletedProcess(
                            arguments, 0, json.dumps({"config": {"Labels": labels}}), "")
                    if arguments[1] == "tag":
                        self.assertEqual(arguments[2:], [record, channel])
                        tagged = revision
                    else:
                        self.assertEqual(arguments[1:], ["push", channel])
                        self.assertEqual(tagged, revision, "the record must be tagged before the push")
                        pushed.append(revision)
                        tag = tagged
                    return subprocess.CompletedProcess(arguments, 0)
                with patch("publish_images.ROOT", root), patch("publish_images.subprocess.run", side_effect=run):
                    publish_update_tag(revision, record, ReleaseIdentity())
                return tag

            # Main has already moved on to a newer commit when the middle build finishes.
            self.assertEqual(finish(older, middle), middle)
            self.assertEqual(finish(None, middle), middle)
            pushed.clear()
            self.assertEqual(finish(middle, middle), middle)
            self.assertEqual(pushed, [middle], "a rebuilt commit must publish its new record")
            self.assertEqual(finish(newer, middle), newer)
            self.assertEqual(finish(unrelated, middle), unrelated)
            # Builds that finish together publish one after the other, in either order.
            self.assertEqual(finish(finish(older, middle), newer), newer)
            self.assertEqual(finish(finish(older, newer), middle), newer)
            with self.assertRaises(ValueError):
                finish(older, unrelated)
            with self.assertRaises(ValueError):
                finish(older, middle, error="ERROR: failed to authorize: 403 Forbidden")
            with self.assertRaises(ValueError):
                finish("0" * 40, middle)

    def test_full_commit_tags_complete_a_release_and_the_record_tag_never_moves(self):
        revision, identity = "a" * 40, ReleaseIdentity()
        record = identity.repository("pair")
        record_tag = record + ":sha-" + revision
        registry, created = {}, []
        failing = None

        def run(arguments, **kwargs):
            if arguments[3] == "create":
                source, tag = arguments[-1], arguments[arguments.index("--tag") + 1]
                if tag == failing:
                    raise subprocess.CalledProcessError(1, arguments)
                registry[tag] = source.split("@")[1]
                created.append(tag)
                return subprocess.CompletedProcess(arguments, 0)
            if arguments[4] not in registry:
                return subprocess.CompletedProcess(arguments, 1, "", f"ERROR: {arguments[4]}: not found\n")
            image = {"config": {"Labels": {"org.opencontainers.image.revision": revision}}}
            return subprocess.CompletedProcess(arguments, 0, json.dumps(image), "")

        def release(build):
            digests = {role: "sha256:" + format(build * 16 + index, "064x") for index, role in enumerate(ROLES)}
            labels = {"org.printable." + role + ".digest": digest for role, digest in digests.items()}
            digest = "sha256:" + format(build, "064x")
            tags = {identity.repository(role) + ":sha-" + revision: value for role, value in digests.items()}
            return (revision, record + ":sha-" + revision[:12] + "@" + digest, labels, identity), tags | {record_tag: digest}

        first, _ = release(1)
        second, second_tags = release(2)
        short_tag = record + ":sha-" + revision[:12]
        with patch("publish_images.subprocess.run", side_effect=run), \
                patch("publish_images.publish_update_tag") as update, \
                patch("publish_images.subprocess.check_output", side_effect=lambda command, **_: registry[command[1]]):
            # A run that fails before the record's tag leaves the commit unfinished.
            failing = record_tag
            registry[short_tag] = first[1].split("@")[1]
            with self.assertRaises(subprocess.CalledProcessError):
                tag_release(*first)
            self.assertNotIn(record_tag, registry)
            require_unpublished(revision, identity)

            # Once a new run has pushed its own record, the first run can no longer finish the commit.
            failing = None
            created.clear()
            registry[short_tag] = second[1].split("@")[1]
            with self.assertRaisesRegex(ValueError, "replaced"):
                tag_release(*first)
            self.assertEqual(created, [])

            # The new run completes it, with the record's tag last.
            tag_release(*second)
            self.assertEqual(registry, second_tags | {short_tag: second_tags[record_tag]})
            self.assertEqual(created[-1], record_tag)

            # Repeating the finished step changes nothing, and the earlier run cannot replace the set.
            created.clear()
            update.reset_mock()
            tag_release(*second)
            with self.assertRaisesRegex(ValueError, "already published"):
                tag_release(*first)
            with self.assertRaisesRegex(ValueError, "already published"):
                require_unpublished(revision, identity)
            self.assertEqual(created, [])
            update.assert_not_called()

    def test_an_unreadable_registry_is_not_an_unpublished_commit(self):
        denied = subprocess.CompletedProcess([], 1, "", "ERROR: failed to authorize: 403 Forbidden")
        with patch("publish_images.subprocess.run", return_value=denied), self.assertRaises(ValueError):
            require_unpublished("a" * 40, ReleaseIdentity())

    def test_scan_failure_prevents_all_pushes(self):
        with TemporaryDirectory() as directory, \
                patch("publish_images.tested_images", return_value=self.images), \
                patch("publish_images.load_policy", return_value={"scanner_version": "0.110.0", "fail_on_kev": False}), \
                patch("publish_images.verify_grype_version"), \
                patch("publish_images.scan", return_value={}) as scan, \
                patch("publish_images.evaluate_report", return_value=ScanEvaluation((), ())), \
                patch("publish_images.emit_evaluation", return_value=False), \
                patch("publish_images.subprocess.run") as run, \
                patch("publish_images.publish") as record:
            self.evidence(Path(directory))
            with self.assertRaises(ValueError):
                publish_images("a" * 40, self.images, Path(directory))
            run.assert_not_called()
            record.assert_not_called()
            self.assertEqual(scan.call_count, len(self.images))
            for role, image in self.images.items():
                evidence = json.loads((Path(directory) / "scans" / (role + ".json")).read_text())
                self.assertEqual(evidence["image_id"], image)
                self.assertEqual(evidence["report"], {})

    def test_missing_or_invalid_sbom_prevents_scans_and_pushes(self):
        for change in ("missing", "invalid", "transfer"):
            with self.subTest(change=change), TemporaryDirectory() as directory:
                root = Path(directory)
                self.evidence(root)
                path = root / "cad/sbom.spdx.json"
                if change == "missing":
                    path.unlink()
                elif change == "invalid":
                    path.write_text("{}")
                else:
                    transfer = root / "tested-images.json"
                    payload = json.loads(transfer.read_text())
                    payload["revision"] = "b" * 40
                    transfer.write_text(json.dumps(payload))
                with patch("publish_images.tested_images", return_value=self.images), \
                        patch("publish_images.load_policy") as policy, patch("publish_images.subprocess.run") as run:
                    with self.assertRaises((ValueError, FileNotFoundError)):
                        publish_images("a" * 40, self.images, root)
                    policy.assert_not_called()
                    run.assert_not_called()
