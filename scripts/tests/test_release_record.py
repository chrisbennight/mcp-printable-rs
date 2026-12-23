"""Release metadata requires matching roles and immutable references."""
import copy
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from release_record import ROLES, publication_record, publish, validate
from release_identity import ReleaseIdentity

class ReleaseRecordTests(unittest.TestCase):
    def setUp(self):
        self.identity = ReleaseIdentity()
        self.record = {"revision": "a" * 40, "source": self.identity.source,
                       "images": {role: self.identity.repository(role) + ":sha-" + "a" * 12
                                  + "@sha256:" + str(index) * 64 for index, role in enumerate(ROLES)}}

    def test_publication_record_binds_the_digest_source_platform_and_attempt(self):
        commit, digest = "a" * 40, "sha256:" + "b" * 64
        repository = self.identity.repository("pair")
        environment = {"GITHUB_REPOSITORY": "chrisbennight/mcp-printable-rs", "GITHUB_SHA": commit,
                       "GITHUB_REF": "refs/heads/main", "GITHUB_RUN_ID": "123", "GITHUB_RUN_ATTEMPT": "2"}
        image = {"Os": "linux", "Architecture": "amd64",
                 "Config": {"Labels": {"org.opencontainers.image.revision": commit}}}
        reference = repository + ":sha-" + "a" * 12 + "@" + digest
        self.assertEqual(publication_record(environment, self.identity, reference, image), {
            "schema_version": 1, "source_repository": "chrisbennight/mcp-printable-rs", "source_commit": commit,
            "source_ref": "refs/heads/main", "workflow": ".github/workflows/ci.yml", "run_id": 123, "run_attempt": 2,
            "images": [{"repository": repository, "tag": "sha-" + commit, "digest": digest,
                        "platforms": ["linux/amd64"]}]})
        for wrong_reference, wrong_image in (
                (reference.replace("sha-aaa", "sha-bbb"), image),
                (reference, image | {"Architecture": "arm64"}),
                (reference, image | {"Config": {"Labels": {"org.opencontainers.image.revision": "c" * 40}}})):
            with self.subTest(reference=wrong_reference, image=wrong_image), self.assertRaises(ValueError):
                publication_record(environment, self.identity, wrong_reference, wrong_image)

    def test_short_and_full_tags_must_name_the_same_image(self):
        digest = "sha256:" + "b" * 64
        full_tag = self.identity.repository("pair") + ":sha-" + "a" * 40
        labels = {"org.opencontainers.image.revision": "a" * 40}
        for role, reference in self.record["images"].items():
            image, image_digest = reference.split("@")
            labels |= {f"org.printable.{role}.image": image, f"org.printable.{role}.digest": image_digest}
        for full_digest in (digest, "sha256:" + "c" * 64):
            def output(arguments, **kwargs):
                if arguments[0] == "docker":
                    return json.dumps([{"Config": {"Labels": labels}}])
                return full_digest if arguments[1] == full_tag else digest
            with self.subTest(full_digest=full_digest), TemporaryDirectory() as directory, \
                    patch("release_record.subprocess.run") as run, \
                    patch("release_record.subprocess.check_output", side_effect=output):
                if full_digest == digest:
                    self.assertTrue(publish(self.record, self.identity, Path(directory)).endswith("@" + digest))
                    self.assertIn(full_tag, run.call_args_list[0].args[0])
                else:
                    with self.assertRaises(ValueError):
                        publish(self.record, self.identity, Path(directory))

    def test_matching_images(self):
        self.assertEqual(validate(self.record, self.identity), self.record)

    def test_reject_wrong_roles_revisions_namespaces_and_mutable_images_before_push(self):
        for replacement in ("ubuntu:latest", self.record["images"]["cad"],
                            self.record["images"]["blender"].replace("sha-aaa", "sha-bbb"),
                            self.record["images"]["blender"].replace("chrisbennight", "other")):
            with self.subTest(replacement=replacement), TemporaryDirectory() as directory, \
                    patch("release_record.subprocess.run") as run:
                record = copy.deepcopy(self.record)
                record["images"]["blender"] = replacement
                with self.assertRaises(ValueError):
                    publish(record, self.identity, Path(directory) / "missing-evidence")
                run.assert_not_called()
