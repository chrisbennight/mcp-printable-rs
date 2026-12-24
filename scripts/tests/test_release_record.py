"""Release metadata requires matching roles and immutable references."""
import copy
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from release_record import ROLES, publish, validate
from release_identity import ReleaseIdentity

class ReleaseRecordTests(unittest.TestCase):
    def setUp(self):
        self.identity = ReleaseIdentity()
        self.record = {"revision": "a" * 40, "source": self.identity.source,
                       "images": {role: self.identity.repository(role) + ":sha-" + "a" * 40
                                  + "@sha256:" + str(index) * 64 for index, role in enumerate(ROLES)}}

    def test_the_record_is_pushed_without_the_full_commit_tag(self):
        digest = "sha256:" + "b" * 64
        repository = self.identity.repository("pair")
        labels = {"org.opencontainers.image.revision": "a" * 40}
        for role, reference in self.record["images"].items():
            image, image_digest = reference.split("@")
            labels |= {f"org.printable.{role}.image": image, f"org.printable.{role}.digest": image_digest}

        def output(arguments, **kwargs):
            return json.dumps([{"Config": {"Labels": labels}}]) if arguments[0] == "docker" else digest

        with TemporaryDirectory() as directory, patch("release_record.subprocess.run") as run, \
                patch.dict("os.environ", GITHUB_RUN_ID="123", GITHUB_RUN_ATTEMPT="2"), \
                patch("release_record.subprocess.check_output", side_effect=output):
            self.assertTrue(publish(self.record, self.identity, Path(directory)).endswith("@" + digest))
        self.assertIn(repository + ":candidate-123-2", run.call_args_list[0].args[0])
        self.assertNotIn(repository + ":sha-" + "a" * 40, run.call_args_list[0].args[0])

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
