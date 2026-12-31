"""Exercise the isolated worker with generated artwork and no hardware."""

import json
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from zipfile import ZipFile

from PIL import Image

from run_image_to_3d import check_package


class ImageTo3D(unittest.TestCase):
    def test_package_must_contain_the_checked_toolpath(self):
        with tempfile.TemporaryDirectory() as tmp:
            package = Path(tmp) / "model.gcode.3mf"
            gcode = Path(tmp) / "plate_1.gcode"
            gcode.write_bytes(b"M620 S0A\n")
            with ZipFile(package, "w") as archive:
                archive.writestr("Metadata/plate_1.gcode", b"M620 S1A\n")
            with self.assertRaisesRegex(ValueError, "checked G-code"):
                check_package(package, gcode, {})
            plan = {"material": "PLA", "colors": ["#FFFFFF", "#111111"], "filament_profile": "Basic",
                    "printer_profile": "P1S", "process_profile": "Fine"}
            with ZipFile(package, "w") as archive:
                archive.writestr("Metadata/plate_1.gcode", gcode.read_bytes())
                archive.writestr("Metadata/project_settings.config", json.dumps({
                    "filament_colour": plan["colors"][::-1], "filament_type": ["PLA", "PLA"],
                    "filament_settings_id": ["Basic", "Basic"], "printer_settings_id": "P1S",
                    "print_settings_id": "Fine"}))
            with self.assertRaisesRegex(ValueError, "filament slots"):
                check_package(package, gcode, plan)

    def test_two_colours_preserve_slots_and_match_project(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            image = Image.new("RGB", (64, 32), "black")
            image.paste("white", (32, 0, 64, 32))
            image.save(directory / "input.png")
            request = {
                "image": str(directory / "input.png"), "printer": "P1S", "size_mm": 20,
                "nozzle_diameter": 0.4, "layer_height": 0.08, "max_colors": 2,
                "max_swaps": 1, "max_layers": 10, "quality": "fast",
                "filaments": [
                    {"name": "black", "color": "#161616", "td": 0.6, "slot": 1},
                    {"name": "white", "color": "#FFFFFF", "td": 5.6, "slot": 3},
                ],
            }
            (directory / "request.json").write_text(json.dumps(request))
            worker = Path(__file__).resolve().parents[1] / "run_image_to_3d.py"
            output = subprocess.check_output(
                [sys.executable, "-I", str(worker), "request.json"], cwd=directory
            )
            result = json.loads(output)["result"]
            self.assertEqual(result["prepare"]["process"]["overrides"]["initial_layer_print_height"], "0.16")
            self.assertEqual(result["colors"], ["#161616", "#808080", "#FFFFFF"])
            report = json.loads((directory / "report.json").read_text())
            self.assertEqual(len(report["swaps"]), 1)
            with Image.open(directory / "preview.png") as preview:
                self.assertLess(preview.getpixel((0, 0))[0], preview.getpixel((preview.width - 1, 0))[0])
            with ZipFile(directory / "model.3mf") as archive:
                settings = json.loads(archive.read("Metadata/project_settings.config"))
                self.assertEqual(settings["filament_colour"], result["colors"])
                self.assertEqual(settings["filament_type"], ["PLA"] * 3)
                root = ET.fromstring(archive.read("Metadata/custom_gcode_per_layer.xml"))
                change, = root.findall("plate/layer")
                self.assertEqual(float(change.attrib["top_z"]), report["swaps"][0]["top_z_mm"])
                self.assertEqual(int(change.attrib["extruder"]), report["swaps"][0]["slot"])
