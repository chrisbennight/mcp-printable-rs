"""Exercise the isolated worker with generated artwork and no hardware."""

import json
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from zipfile import ZipFile

import numpy as np
from PIL import Image

from image_to_3d.filaments import outside_measured_conditions, resolve
from image_to_3d.picker import Spool, StackModel
from run_image_to_3d import check_package


PATCHES = (
    ([0, 0, 0, 0, 0], [95.4, -1.7, -0.5]),
    ([3, 0, 0, 0, 0], [85.6, -6.0, -10.0]),
    ([0, 3, 0, 2, 0], [61.7, 24.7, -19.3]),
    ([1, 1, 1, 1, 1], [88.0, -19.5, 76.6]),
    ([0, 0, 0, 2, 2], [57.2, 59.7, -12.4]),
    ([0, 0, 0, 1, 3], [72.9, -39.7, 37.2]),
)


class Filaments(unittest.TestCase):
    def one(self, material="PLA", model="auto", **spool):
        (spool,), report = resolve([spool], material, model)
        return spool, report["filaments"][0], report

    def test_names_and_codes_find_one_filament(self):
        for material, name, code in (
                ("PLA", "PLA Basic Red", "10200"), ("PLA", "Red", "10200"), ("PLA", "White", "10100"),
                ("PLA", "Bambu Green", "10501"), ("PLA", "Green", "10501"), ("PLA", "Mint", "13507"), ("PLA", "10600", "10601"), ("PLA", "Palette Cyan", "18600"),
                ("PETG", "Black", "33102"), ("PETG", "30400", "30400")):
            with self.subTest(name=name):
                spool, row, _ = self.one(material, name=name)
                self.assertIn(f"({code})", row["filament"])
                self.assertRegex(spool.hex_color, "^#[0-9A-F]{6}$")
        with self.assertRaisesRegex(ValueError, "11200.*11202"):
            self.one(name="Matte Red")
        with self.assertRaisesRegex(ValueError, "matches no PLA filament.*closest"):
            self.one(name="Polymaker Teal")

    def test_entered_values_come_before_the_table(self):
        spool, row, report = self.one(name="Cyan", color="#0086d6", td=8)
        self.assertEqual(report["color_model"], "blended_layers")
        self.assertIn("ChromaPrint3D", row["source"])
        self.assertIn("td had no effect for Cyan", report["color_notes"][0])
        pair = {"solid": [0.1, 0.2, 0.3], "absorption": [1, 2, 3]}
        spool, row, _ = self.one(name="Cyan", measured=pair)
        self.assertEqual((spool.solid, row["source"]), ((0.1, 0.2, 0.3), "entered"))
        # The solid colour is also the display colour of a filament the table lacks.
        self.assertEqual(self.one(name="Mine", measured=pair)[0].hex_color, "#597C95")
        # A different colour is the caller's own value, here for the only measured filament.
        spool, row, report = self.one(name="Cyan", color="#0099EE", td=8)
        self.assertEqual((report["color_model"], row["filament"], spool.solid), ("td", None, None))
        self.assertIn("leave out color", report["color_notes"][0])
        self.assertIn("whole job uses the td formula", report["color_notes"][1])
        self.assertEqual(self.one(name="Cyan", model="td")[0].td_mm, 8)

    def test_unmeasured_filaments_are_estimated_beside_a_measured_one(self):
        white = {"name": "White"}
        spools, report = resolve([white, {"name": "Palette Key"}, {"name": "Mine", "color": "#000000", "td": 0.6}],
                                 "PLA", "auto")
        self.assertIn("estimated from the colour and td 2 mm, table", report["filaments"][1]["source"])
        self.assertIn("td 0.6 mm, entered", report["filaments"][2]["source"])
        self.assertEqual(report["color_notes"], [])
        # Both are advertised as #000000; the one with the larger td lets more light through.
        self.assertLess(spools[1].absorption[0], spools[2].absorption[0])

    def test_measured_values_reproduce_photographed_patches(self):
        names = ["White", "Yellow", "Magenta", "Cyan"]
        model = StackModel(resolve([{"name": n} for n in names], "PLA", "auto")[0])
        # Bottom-to-top layers of 0.08 mm and the photographed Lab colour, from CMYW_008_5L.
        from skimage.color import deltaE_ciede2000, rgb2lab
        for stack, lab in PATCHES:
            table = model.tables(np.array([stack]), np.full(5, 0.08))
            self.assertLess(deltaE_ciede2000(rgb2lab(table[0, -1]), np.array(lab)), 5)

    def test_report_lists_each_difference_from_the_plates_once(self):
        library, _ = resolve([{"name": "White"}, {"name": "Cyan"}], "PLA", "auto")
        thickness = np.array([0.16] + [0.08] * 11)
        first_layer = "Some layers are 0.16 mm; the plates use 0.04 and 0.08 mm."
        self.assertEqual(outside_measured_conditions(((0, 7), (1, 5)), library, thickness, 0.4), [first_layer])
        reasons = outside_measured_conditions(((0, 1), (1, 3)), library, thickness, 0.4)
        self.assertEqual(reasons, ["The white base is 0.16 mm; the plates have at least 0.4 mm.", first_layer])
        reasons = outside_measured_conditions(((1, 7), (0, 5)), library, thickness, 0.2)
        self.assertEqual(len(reasons), 4)
        mine = [Spool("Mine", "#FFFFFF", 5, (0.5,) * 3, (2.0,) * 3)]
        self.assertEqual(outside_measured_conditions(((0, 12),), mine, thickness, 0.4), [])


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
                    {"name": "white", "slot": 3},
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
            self.assertEqual(report["color_model"], "blended_layers")
            self.assertEqual(report["filaments"][1]["filament"], "Bambu Lab PLA Basic Jade White (10100)")
            self.assertTrue(report["outside_measured_conditions"])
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
