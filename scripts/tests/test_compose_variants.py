"""The GPU file adds a GPU to the shared configuration and changes nothing else."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import unittest


ROOT = Path(__file__).resolve().parents[2]
IMAGES = {f"PRINTABLE_{role}_IMAGE": f"example/{role.lower()}:test"
          for role in ("SERVER", "BLENDER", "CAD", "SLICER", "RECON")}
BLENDER = {"PRINTABLE_BLENDER_RENDER_DEVICE": ("CPU", "OPTIX"),
           "NVIDIA_DRIVER_CAPABILITIES": (None, "compute,utility,graphics,display")}
GPU_ENVIRONMENT = {
    "blender": BLENDER | {"PRINTABLE_BLENDER_UI_BACKEND": ("software", "egl")},
    "render-worker": BLENDER,
    "recon-worker": {"PRINTABLE_RECON_DEVICE": ("cpu", "cuda"),
                     "NVIDIA_DRIVER_CAPABILITIES": (None, "compute,utility")},
    "obico-ml": {"NVIDIA_VISIBLE_DEVICES": ("void", "GPU-test"),
                 "NVIDIA_DRIVER_CAPABILITIES": (None, "compute,utility")},
}


def compose_available():
    return shutil.which("docker") is not None and subprocess.run(
        ["docker", "compose", "version"], capture_output=True, check=False).returncode == 0


@unittest.skipUnless(compose_available(), "Docker Compose is not installed")
class ComposeVariantTests(unittest.TestCase):
    def resolve(self, *files, profiles=("photo", "obico"), images=IMAGES):
        command = ["docker", "compose", "--env-file", os.devnull]
        for file in files:
            command += ["-f", str(ROOT / file)]
        for profile in profiles:
            command += ["--profile", profile]
        environment = {key: value for key, value in os.environ.items()
                       if not key.startswith(("PRINTABLE_", "COMPOSE_"))}
        result = subprocess.run(command + ["config", "--format", "json"], capture_output=True, text=True,
                                check=True, env=environment | images | {"PRINTABLE_GPU_DEVICE": "GPU-test"})
        return json.loads(result.stdout)

    def test_the_gpu_file_changes_only_gpu_settings(self):
        shared, gpu = self.resolve("compose.yaml"), self.resolve("compose.yaml", "compose.gpu.yaml")
        for name, settings in GPU_ENVIRONMENT.items():
            before, after = shared["services"][name], gpu["services"][name]
            self.assertNotIn("deploy", before)
            self.assertEqual(after.pop("deploy")["resources"], {"reservations": {"devices": [
                {"driver": "nvidia", "device_ids": ["GPU-test"], "capabilities": ["gpu"]}]}})
            for setting, (without, with_gpu) in settings.items():
                self.assertEqual(before["environment"].pop(setting, None), without, (name, setting))
                self.assertEqual(after["environment"].pop(setting), with_gpu, (name, setting))
        for project in (shared, gpu):
            for extension in [key for key in project if key.startswith("x-")]:
                del project[extension]
        self.assertEqual(shared, gpu)

    def test_the_photograph_worker_is_optional(self):
        images = {name: image for name, image in IMAGES.items() if "RECON" not in name}
        standard = self.resolve("compose.yaml", profiles=(), images=images)["services"]
        self.assertNotIn("recon-worker", standard)
        self.assertFalse(standard["server"]["environment"]["PRINTABLE_RECON_ENDPOINT"])
        # Compose refuses a rendered configuration that depends on a missing service.
        self.assertLessEqual(set(standard["server"]["depends_on"]), set(standard))
        photo = self.resolve("compose.yaml", profiles=("photo",))["services"]
        self.assertEqual(photo["server"]["environment"]["PRINTABLE_RECON_ENDPOINT"], "http://recon-worker:8004")


if __name__ == "__main__":
    unittest.main()
