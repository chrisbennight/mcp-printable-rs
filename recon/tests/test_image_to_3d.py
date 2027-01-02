"""Exercise the isolated worker with generated artwork and no hardware."""

import itertools
import json
import subprocess
import sys
import tempfile
import tracemalloc
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from unittest import mock
from zipfile import ZipFile

import cv2
import numpy as np
from PIL import Image

from image_to_3d import _profile, _restore, _thin_features, edit_plan, plan
from image_to_3d.detail import printable
from image_to_3d.export import _print_settings
from image_to_3d.filaments import candidates, outside_measured_conditions, resolve, select
from image_to_3d.grid import to_grid
from image_to_3d.mesh import square_steps
from image_to_3d.picker import Palette, Plan, PlanSettings, Scorer, Spool, StackModel, pick_plans, picture_palette
from image_to_3d.verification import verify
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

    def test_a_loaded_spool_is_found_by_its_reported_identifier_and_colour(self):
        loaded = {"name": "AMS 1, slot 2", "filament_id": "GFA00", "color": "0086D6FF"}
        spool, row, _ = self.one(**loaded)
        self.assertEqual((row["filament"], spool.hex_color), ("Bambu Lab PLA Basic Cyan (10603)", "#0086D6"))
        self.assertTrue(row["measured"])
        _, row, _ = self.one(**loaded | {"filament_id": "P1234567"})  # another maker's spool
        self.assertEqual((row["filament"], row["measured"]), (None, False))

    def test_candidate_sets(self):
        self.assertEqual(len(candidates("cmykw", "PLA")), 5)
        table, report = resolve(candidates("table", "PLA"), "PLA", "auto")
        self.assertGreater(len(table), 90)
        self.assertFalse([s.name for s in table if "Silk" in s.name or "Glow" in s.name])
        measured = {row["filament"] for row in report["filaments"] if row["measured"]}
        self.assertEqual(measured, {f["name"] for f in candidates("measured", "PLA")})
        self.assertTrue(resolve(candidates("table", "PETG"), "PETG", "auto")[0])
        # A name can stand for one filament or a whole product line.
        cyan, matte = select(["10603", "PLA Matte"], report["filaments"], "PLA")
        self.assertEqual(len(cyan), 1)
        self.assertGreater(len(matte), 10)
        # PETG Translucent is a line, and PETG Basic has a colour called Translucent.
        _, report = resolve(candidates("table", "PETG"), "PETG", "auto")
        line, = select(["PETG Translucent"], report["filaments"], "PETG", lines=True)
        self.assertEqual(line, [i for i, row in enumerate(report["filaments"]) if "PETG Translucent" in row["name"]])
        self.assertGreater(len(line), 1)
        with self.assertRaisesRegex(ValueError, "not one of the candidate"):
            select(["Polymaker Teal"], report["filaments"], "PLA")


class Search(unittest.TestCase):
    library, _ = resolve(candidates("cmykw", "PLA"), "PLA", "auto")
    # Lab colours, each with the same share of the picture.
    colours = np.array([[90, 0, 0], [20, 0, 0], [60, 40, 20], [50, -40, 20], [70, 0, 60]], np.float32)

    def scorer(self, filaments, changes, height=2.6, layer=0.04, required=()):
        share = np.full(len(self.colours), 1 / len(self.colours))
        return Scorer(Palette(self.colours, share, share), self.library,
                      PlanSettings(height, layer, 0.2, filaments, changes), required)

    def test_a_small_area_with_its_own_colour_counts(self):
        picture = np.full((100, 100, 3), (45, 15, 25), np.float32)
        picture += np.random.default_rng(0).normal(0, 2, picture.shape)
        picture[40:46, 40:46] = 60, -30, 40  # green eyes in a brown cat
        palette = picture_palette(picture, 24)
        green = palette.lab[:, 1] < -20
        self.assertLess(palette.area[green].sum(), 0.005)
        self.assertGreater(palette.weight[green].sum(), 0.2)

        large = np.full((1000, 1000, 3), (45, 15, 25), np.float32)
        large[40:46, 40:46] = 60, -30, 40  # the size of the part counts, not its share
        self.assertTrue((picture_palette(large, 24).lab[:, 1] < -20).any())

    def test_a_smooth_shadow_prints_without_a_hard_edge(self):
        shade = np.linspace(0, 1, 120)[None, :, None]
        face = np.repeat((1 - shade) * (72, 22, 24) + shade * (30, 16, 20), 40, axis=0).astype(np.float32)
        palette = picture_palette(face, 24)
        library, _ = resolve(candidates("table", "PLA"), "PLA", "auto")
        settings = PlanSettings(2.6, 0.04, 0.2, 8, 4)
        edges = []
        for borders in (None, palette.borders):
            scorer = Scorer(Palette(palette.lab, palette.area, palette.weight, borders), library, settings)
            found = pick_plans(scorer, width=48, variants=2, starts=5)[0].plan
            place = scorer.place(scorer.model.tables(found.layer_spools()[None], settings.thickness()))[0]
            printed = scorer.cube[place[scorer.lookup[place].argmin(axis=0)]]
            edges.append(float(palette.borders.false_edges(printed)))
        self.assertLess(edges[1], 0.7 * edges[0])
        plain = picture_palette(np.full((20, 20, 3), 50, np.float32), 24)
        self.assertEqual((len(plain.lab), plain.borders), (1, None))

    def test_a_long_list_of_filaments_needs_little_memory(self):
        share = np.full(len(self.colours), 1 / len(self.colours))
        scorer = Scorer(Palette(self.colours, share, share), list(self.library) * 400,
                        PlanSettings(1, 0.2, 0.2, 2, 1))
        tracemalloc.start()
        pick_plans(scorer, width=8, variants=1, starts=1)
        peak = tracemalloc.get_traced_memory()[1]
        tracemalloc.stop()
        self.assertLess(peak, 2e8)

    def test_the_search_is_nearly_as_good_as_trying_everything(self):
        for changes in (1, 2, 3):
            scorer = self.scorer(5, changes, height=1.2, layer=0.2)
            layers = scorer.settings.max_layers
            every = [Plan(tuple((s, b - a) for s, a, b in zip(order, (0, *cuts), (*cuts, layers))))
                     for n in range(1, changes + 2)
                     for cuts in itertools.combinations(range(1, layers), n - 1)
                     for order in itertools.product(range(5), repeat=n)
                     if all(a != b for a, b in itertools.pairwise(order))]
            best = min(c.score for c in scorer.rate(every))
            self.assertLess(pick_plans(scorer)[0].score, best + 0.2)

    def test_limits_and_required_filaments_hold(self):
        for filaments, changes, required in ((2, 6, ()), (5, 2, ()), (3, 3, (2,)), (64, 64, ())):
            with self.subTest(filaments=filaments, changes=changes):
                for found in pick_plans(self.scorer(filaments, changes, required=required)):
                    used = set(found.plan.spools())
                    self.assertLessEqual(len(used), filaments)
                    self.assertLessEqual(len(found.plan.runs) - 1, changes)
                    self.assertLessEqual(set(required), used)
        self.assertLess(pick_plans(self.scorer(64, 64))[0].score, pick_plans(self.scorer(5, 2))[0].score)
        with self.assertRaisesRegex(ValueError, "3 required filaments do not fit"):
            pick_plans(self.scorer(2, 6, required=(0, 1, 2)))

    def test_other_plans_are_clearly_different(self):
        chosen = pick_plans(self.scorer(64, 6), 3)
        self.assertEqual(len(chosen), 3)
        self.assertEqual(chosen[0], pick_plans(self.scorer(64, 6))[0])
        for a, b in itertools.combinations(chosen, 2):
            self.assertTrue(set(a.plan.spools()) != set(b.plan.spools())
                            or abs(len(a.plan.runs) - len(b.plan.runs)) > 2)


def sliced(plan, settings, bed):
    """G-code for a plan, with a feature name only where the slicer starts a new feature."""
    def select(slot):
        return [f"M620 S{slot - 1}A", f"T{slot - 1}", f"M621 S{slot - 1}A"]

    config = {"printer_settings_id": plan["printer_profile"], "print_settings_id": plan["process_profile"],
              "curr_bed_type": plan["build_plate"], "filament_colour": ";".join(plan["colors"]),
              "filament_type": ";".join([plan["material"]] * len(plan["colors"])),
              "filament_settings_id": ";".join([plan["filament_profile"]] * len(plan["colors"])),
              "filament_map": ",".join(settings["filament_map"]), "nozzle_diameter": plan["nozzle_mm"],
              "layer_height": settings["layer_height"], **plan["process_overrides"]}
    for key in ("nozzle_temperature", plan["temperature_key"]):
        for key in (key, key + "_initial_layer"):
            config[key] = ",".join([settings[key][0]] * len(plan["colors"]))
    text = ["M83", *select(plan["start_slot"])]
    offset = map(float, settings["extruder_offset"][0].split("x"))
    ends = [[(b - s) / 2 + 0.2 - o, (b + s) / 2 - 0.2 - o] for b, s, o in zip(bed, plan["size_mm"], offset)]
    swaps = {swap["top_z_mm"]: swap["slot"] for swap in plan["swaps"]}
    for layer, height in enumerate(plan["layer_heights_mm"]):
        top = round(sum(plan["layer_heights_mm"][:layer + 1]), 6)
        suffix = "" if layer else "_initial_layer"
        text += [f"; Z_HEIGHT: {top}", f"; LAYER_HEIGHT: {height}",
                 f"M140 S{settings[plan['temperature_key'] + suffix][0]}",
                 f"M104 S{settings['nozzle_temperature' + suffix][0]}"]
        text += select(swaps[top]) if top in swaps else []
        text += [f"G1 X{ends[0][0]} Y{ends[1][0]} Z{top}"] + ["; FEATURE: Outer wall"] * (not layer)
        text += [f"G1 X{ends[0][1]} Y{ends[1][1]} E1"]
    return "\n".join(text + [f"; {key} = {value}" for key, value in config.items()]) + "\n"


def lines(size, gap, angle, width=1):
    picture = np.zeros((size, size), np.uint8)
    along = np.array([np.cos(np.radians(angle)), np.sin(np.radians(angle))])
    for offset in range(-size, size, gap):
        middle = size / 2 + offset * np.array([-along[1], along[0]])
        ends = [np.round(middle + reach * along).astype(int).tolist() for reach in (-0.4 * size, 0.4 * size)]
        cv2.line(picture, *ends, 1, width)
    return picture


class Detail(unittest.TestCase):
    def check_printable(self, height, drawn=True):
        """Every raised part is made of 2 x 2 squares and meets others along an edge. A drawn one is two lines long."""
        for level in range(1, height.max() + 1):
            part = (height >= level).astype(np.uint8)
            square = np.ones((2, 2), np.uint8)
            kept = cv2.dilate(cv2.erode(part, square, borderValue=0), square, anchor=(0, 0))
            np.testing.assert_array_equal(kept, part)
            _, label, box, _ = cv2.connectedComponentsWithStats(part, connectivity=4)
            if drawn:
                self.assertTrue(((box[:, 2:4].min(1) > 2) | (box[:, 2:4].max(1) >= 4)).all())
            a, b, c, d = part[:-1, :-1], part[:-1, 1:], part[1:, :-1], part[1:, 1:]
            self.assertFalse(((a & d & ~(b | c)) | (b & c & ~(a | d))).any())

    def test_any_height_map_becomes_printable(self):
        random = np.random.default_rng(0)
        for levels in (2, 3, 9):
            noise = random.integers(0, levels, (60, 80))
            for drawn in (True, False):
                self.check_printable(printable(noise, np.full(noise.shape, drawn))[0], drawn)

    def test_thin_lines_stay_connected_at_any_angle(self):
        for angle in range(0, 180, 5):
            for gap in (100, 8, 4):
                with self.subTest(angle=angle, gap=gap):
                    drawn = lines(100, gap, angle)
                    pieces = cv2.connectedComponents(drawn)[0]
                    raised = printable(3 * drawn.astype(int), np.ones(drawn.shape, bool))[0]
                    self.assertLess(((drawn > 0) & (raised < 3)).sum(), 0.01 * drawn.sum() + 1)
                    self.assertLessEqual(cv2.connectedComponents((raised == 3).astype(np.uint8), connectivity=4)[0], pieces)
                    recessed = printable(3 - 3 * drawn.astype(int), np.ones(drawn.shape, bool))[0]
                    self.assertLess((recessed[drawn > 0] > 0).sum(), 0.01 * drawn.sum())

    def test_a_line_widens_between_broad_parts_when_the_gaps_still_print(self):
        for gap in (2, 3, 6):
            height = np.ones((40, 2 * gap + 25), np.uint8)
            height[:, 12:12 + gap] = height[:, 13 + gap:13 + 2 * gap] = 0
            result = printable(height, np.ones(height.shape, bool))[0]
            self.check_printable(result)
            np.testing.assert_array_equal(result[:, 12 + gap], 1)
            self.assertEqual(int(result[20, 12:13 + 2 * gap].sum()), 2)

    def test_loose_pieces_are_bridged_or_lengthened(self):
        height = np.zeros((40, 40), int)
        height[10:12, 10:12] = height[10:12, 13:30] = 2  # a dot beside a bar
        height[30, 30] = 2  # a dot alone
        result, adjusted = printable(height, np.ones(height.shape, bool))
        self.check_printable(result)
        np.testing.assert_array_equal(result[height == 2], 2)
        self.assertEqual((adjusted["bridged"], adjusted["lengthened"]), (1, 1))
        height = np.zeros((20, 20), np.uint8)
        height[5:7, 7:10] = height[5:7, 11:15] = 1  # one cell apart
        result, adjusted = printable(height, np.ones(height.shape, bool))
        self.assertEqual(result[5:7, 7:15].min(), 1)
        self.assertEqual((adjusted["bridged"], adjusted["lengthened"]), (1, 0))

    def test_photograph_noise_is_not_widened(self):
        noise = np.rint(np.random.default_rng(0).normal(3, 0.3, (300, 300))).astype(int)
        self.assertGreater((noise > 3).sum(), 4000)
        self.assertLess((printable(noise, np.zeros(noise.shape, bool))[0] > 3).sum(), 10)

    def test_hard_edges_and_lone_lines_keep_their_two_colours(self):
        picture = np.full((700, 700, 3), (250, 240, 20), np.uint8)
        ink = (20, 30, 90)
        cv2.rectangle(picture, (100, 100), (400, 300), ink, -1)
        cv2.line(picture, (40, 400), (660, 600), ink, 2)
        for size in (97, 300):
            cells, width = to_grid(picture, (size, size))
            self.assertEqual({tuple(c) for c in cells.reshape(-1, 3).tolist()}, {(250, 240, 20), ink})
            self.assertTrue((width > 0).any())
            self.assertEqual(cv2.connectedComponents((cells[..., 0] < 128).astype(np.uint8))[0], 3)

    def test_an_outline_between_two_colours_keeps_its_own(self):
        picture = np.full((80, 160, 3), (255, 220, 0), np.uint8)
        picture[:, 80:] = (0, 60, 200)
        picture[:, 80:84] = 0  # one cell wide
        for scale in (1, 4):
            cells, width = to_grid(picture[::4 // scale, ::4 // scale], (40, 20))
            np.testing.assert_array_equal(cells[:, 20], 0)
            np.testing.assert_array_equal(cells[:, [19, 21]], [[(255, 220, 0), (0, 60, 200)]] * 20)

    def test_strokes_too_dense_for_the_nozzle_keep_in_between_tones(self):
        picture = np.full((400, 400, 3), 255, np.uint8)
        picture[100:300, 100:300:12] = picture[100:300, 101:300:12] = 0  # a stroke every 1.2 cells
        picture[100:300, 102:300:12] = 0
        cells, _ = to_grid(picture, (40, 40))
        self.assertTrue(((cells[12:28, 12:28] > 60) & (cells[12:28, 12:28] < 250)).mean() > 0.6)

    def test_photographs_are_averaged(self):
        x = np.linspace(0, 255, 600)
        picture = np.stack(np.broadcast_arrays(x[None], x[:, None], 128), -1).astype(np.uint8)
        cells, width = to_grid(picture, (150, 150))
        self.assertFalse(width.any())
        self.assertLess(np.abs(cells[75, :, 0] - (np.arange(150) + 0.5) * 255 / 150).max(), 2)

    def test_mesh_is_closed_and_fills_the_steps(self):
        random = np.random.default_rng(0)
        for rows, cols in ((3, 50), (40, 30)):
            levels = printable(random.integers(0, 6, (rows, cols)), np.zeros((rows, cols), bool))[0]
            tops = 0.16 + 0.08 * np.arange(levels.max() + 1)
            vertices, triangles = square_steps(levels, tops, (cols * 0.21, rows * 0.21))
            edges = np.concatenate([triangles[:, [0, 1]], triangles[:, [1, 2]], triangles[:, [2, 0]]])
            _, count = np.unique(edges, axis=0, return_counts=True)
            self.assertTrue((count == 1).all())
            _, count = np.unique(np.sort(edges), axis=0, return_counts=True)
            self.assertTrue((count == 2).all())
            a, b, c = (vertices[triangles[:, i]] for i in range(3))
            self.assertGreater(np.linalg.norm(np.cross(b - a, c - a), axis=1).min(), 1e-6)
            self.assertAlmostEqual(float((a * np.cross(b, c)).sum() / 6), float(tops[levels].sum() * 0.21**2), 6)


class EditPlans(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.tmp.cleanup)
        cls.root = Path(cls.tmp.name)
        image = Image.new("RGB", (40, 40), "#FFFFFF")
        image.paste("#C12E1F", (0, 0, 20, 20))
        image.paste("#161616", (20, 20, 40, 40))
        image.save(cls.root / "input.png")
        cls.original = plan(cls.root / "input.png", cls.root, {
            "printer": "P1S", "size_mm": 12, "nozzle_diameter": 0.4, "layer_height": 0.08, "max_height_mm": 1.5,
            "quality": "fast", "max_swaps": 2, "require": ["Ink"], "exclude": ["Blue"],
            "filaments": [{"name": "Ink", "color": "#161616", "td": 0.6, "mapping_id": 1}, {"name": "White"},
                          {"name": "Red", "mapping_id": 2}, {"name": "Blue"}]})
        cls.names = [s["filament"] for s in cls.original["sections"]]

    def edit(self, *edits, file=None):
        """The report, and the preview as pixels. `plan.json` is read as the server does."""
        output = Path(tempfile.mkdtemp(dir=self.root))
        file = file or self.root / "plan.zip"
        with ZipFile(file) as archive:
            saved = json.loads(archive.read("plan.json"))
        report = edit_plan(file, output, saved["settings"] | {
            "print_size_mm": saved["print_size_mm"], "sections": saved["sections"], "edits": list(edits)})
        return report, np.asarray(Image.open(output / "preview.png")).astype(int), output

    def test_a_loaded_plan_prints_the_same(self):
        report, _, output = self.edit()
        for name in ("model.3mf", "preview.png", "plan.zip"):
            self.assertEqual((output / name).read_bytes(), (self.root / name).read_bytes(), name)
        self.assertEqual(report["predicted_mean_delta_e_2000"], self.original["predicted_mean_delta_e_2000"])
        self.assertFalse((output / "comparison.png").exists())
        with ZipFile(output / "plan.zip") as archive:
            text = archive.read("instructions.txt").decode()
        for section in self.original["sections"][1:]:
            self.assertIn(f"{section['section']}. At {section['from_mm']:g} mm, before layer {section['layers'][0]}, "
                          f"change to {section['filament']}", text)

    def test_a_swap_changes_only_the_filament_and_takes_its_tray(self):
        before = (self.root / "plan.zip").read_bytes()
        report, preview, output = self.edit(
            {"edit": "swap", "filament": "Red", "with": {"name": "Cyan", "mapping_id": 2}})
        self.assertEqual([s["filament"] for s in report["sections"]], [n.replace("Red", "Cyan") for n in self.names])
        self.assertEqual(report["layer_heights_mm"], self.original["layer_heights_mm"])
        self.assertGreater(preview[5, 5, 2], preview[5, 5, 0] + 50)
        self.assertEqual(report["original"]["predicted_mean_delta_e_2000"],
                         self.original["predicted_mean_delta_e_2000"])
        self.assertGreater(report["predicted_mean_delta_e_2000"], self.original["predicted_mean_delta_e_2000"])
        self.assertTrue((output / "comparison.png").is_file())
        self.assertEqual((self.root / "plan.zip").read_bytes(), before)
        self.assertEqual(len(self.edit(file=output / "plan.zip")[0]["sections"]), len(self.names))
        _, _, output = self.edit({"edit": "swap", "filament": "Ink", "with": {"name": "Ink ", "color": "#202020"}})
        with ZipFile(output / "plan.zip") as archive:
            names = [f["name"].strip() for f in json.loads(archive.read("plan.json"))["settings"]["filaments"]]
        self.assertEqual(names.count("Ink"), 1)
        # A change to one section leaves another with the same filament alone.
        with self.assertRaisesRegex(ValueError, "another section still uses White"):
            self.edit({"edit": "swap", "section": 3, "with": {"name": "White"}},
                      {"edit": "swap", "section": 1, "with": {"name": "White", "color": "#FFEECC"}})
        with self.assertRaisesRegex(ValueError, "edit 1, swap: mapping_id 1 holds Ink"):
            self.edit({"edit": "swap", "filament": "Red", "with": {"name": "Cyan", "mapping_id": 1}})

    def test_sections_move_and_change_thickness(self):
        report, _, _ = self.edit({"edit": "move", "section": 1, "to": 3})
        self.assertEqual([s["filament"] for s in report["sections"]][:2], self.names[1:])
        first, second = self.original["sections"][:2]
        report, _, _ = self.edit({"edit": "thickness", "section": 2, "add_layers": 3})
        self.assertAlmostEqual(report["sections"][1]["to_mm"], second["to_mm"] + 0.24)
        self.assertEqual(report["sections"][0]["to_mm"], first["to_mm"])
        report, _, _ = self.edit({"edit": "thickness", "section": 2, "thickness_mm": 0})
        self.assertNotIn(second["filament"], [s["filament"] for s in report["sections"]])
        with self.assertRaisesRegex(ValueError, "the printer reaches"):
            self.edit({"edit": "thickness", "section": 2, "add_layers": 2_000_000_000})
        with self.assertRaisesRegex(ValueError, "no section 9"):
            self.edit({"edit": "move", "section": 9, "to": 1})

    def test_recolouring_changes_only_the_area(self):
        _, before, _ = self.edit()
        cells = len(before)
        _, after, _ = self.edit({"edit": "recolor", "color": "#FFFFFF", "area": [[0, 0], [0.5, 1]],
                                 "like": "#C12E1F", "tolerance": 15})
        self.assertGreater(after[5, 5].min(), 180)
        rest = np.ones((cells, cells), bool)
        rest[:cells // 2 + 2, :cells // 2 + 2] = False
        np.testing.assert_array_equal(after[rest], before[rest])
        _, _, output = self.edit({"edit": "recolor", "color": "#808080", "area": [[0, 0], [12 / cells, 1]]})
        with ZipFile(output / "plan.zip") as new, ZipFile(self.root / "plan.zip") as old:
            new, old = (np.asarray(Image.open(z.open("picture.png"))) for z in (new, old))
        changed = np.flatnonzero((new != old).any((0, 2)))
        self.assertEqual((changed.min(), changed.max()), (0, 11))
        with self.assertRaisesRegex(ValueError, "nothing in this part"):
            self.edit({"edit": "recolor", "color": "#FFFFFF", "like": "#00FF00", "tolerance": 15})

    def test_locked_sections_stay_while_the_rest_is_planned_again(self):
        for number in range(1, len(self.names) + 1):
            report, _, _ = self.edit({"edit": "plan_again", "keep_sections": [number], "max_swaps": 4})
            kept = self.original["sections"][number - 1]
            self.assertTrue(any(s["filament"] == kept["filament"] and s["from_mm"] <= kept["from_mm"] + 1e-6
                                and s["to_mm"] >= kept["to_mm"] - 1e-6 for s in report["sections"]), number)
        # A kept section stays as thick as it was, even if the picture no longer needs its upper layers.
        last = len(self.names)
        for color in ("#808080", "#FFFFFF"):  # no part of the picture is closest to the white one
            report, _, _ = self.edit(
                {"edit": "swap", "section": last, "with": {"name": "Other", "color": color, "td": 0.1}},
                {"edit": "plan_again", "keep_sections": list(range(1, last + 1))})
            self.assertEqual([s["to_mm"] for s in report["sections"]], [s["to_mm"] for s in self.original["sections"]])
        report, _, _ = self.edit({"edit": "plan_again", "keep_filaments": ["White"], "exclude": ["Red"]})
        used = {s["filament"] for s in report["sections"]}
        self.assertEqual(used, {"Ink", "White"})

    def test_a_damaged_plan_file_is_refused(self):
        with self.assertRaisesRegex(ValueError, "layer_height is too small"):
            _profile({"printer": "P1S", "nozzle_diameter": 0.4, "layer_height": 1e-6}, (12, 12))
        broken = self.root / "broken.zip"
        with ZipFile(self.root / "plan.zip") as source, ZipFile(broken, "w") as archive:
            for name in source.namelist():
                data = source.read(name)
                archive.writestr(name, data[:60] if name == "heights.png" else data)
        with self.assertRaisesRegex(ValueError, "incomplete or damaged"):
            self.edit(file=broken)
        with ZipFile(self.root / "plan.zip") as archive:
            saved = json.loads(archive.read("plan.json"))
        with self.assertRaisesRegex(ValueError, "narrower than half a line"):
            edit_plan(self.root / "plan.zip", self.root, saved["settings"] | {
                "print_size_mm": [6, 6], "sections": saved["sections"], "edits": []})
        heights = np.zeros((4, 4), np.uint16)
        heights[:2, :2] = heights[2:, 2:] = 1
        job = mock.Mock(first_layer=0.2, highest_mm=0.28, params={"layer_height": 0.08})
        with self.assertRaisesRegex(ValueError, "the others from 0.08 to 0.28 mm"):
            _restore(job, [{"filament": "White", "layer_heights_mm": [0.2, 1e-10]}], heights)
        with self.assertRaisesRegex(ValueError, "only at a corner"):
            _restore(job, [{"filament": "White", "layer_heights_mm": [0.2, 0.08]}], heights)


class ImageTo3D(unittest.TestCase):
    def test_suggested_size_fits_what_the_nozzle_reaches(self):
        line_width = np.zeros((40, 40))
        line_width[20, 5:35] = 1  # half a printed line, so twice the size is needed
        adjusted = {"changed": line_width > 0, "bridged": 0, "lengthened": 0}
        # The H2D's right nozzle reaches 300 mm of centred width and 320 mm of depth.
        for size, suggested in (((150, 90), 300), ((160, 90), None), ((90, 160), 320), ((90, 170), None)):
            profile, _ = _print_settings("H2D", 0.4, "PLA", ["#808080"], 0.08, size)
            report = _thin_features(adjusted, line_width, size, profile, "H2D")
            self.assertEqual(report.get("as_drawn_from_mm"), suggested, size)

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

    def test_the_whole_table_gives_several_plans_and_one_from_measured_colours(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            image = Image.new("RGB", (40, 40), "#F4A3C1")
            image.paste("#00512C", (0, 0, 20, 20))
            image.paste("#161616", (20, 20, 40, 40))
            image.save(directory / "input.png")
            request = {"printer": "P1S", "size_mm": 12, "nozzle_diameter": 0.4, "layer_height": 0.08,
                       "max_height_mm": 1.5, "quality": "fast", "max_swaps": 2, "plans": 2,
                       "require": ["Black"], "exclude": ["PLA Matte"]}
            result = plan(directory / "input.png", directory, request)
            options = [result, *result["alternatives"]]
            self.assertEqual([o["directory"] for o in options], ["", "plan-2", "measured"])
            for option in options:
                files = directory / option["directory"]
                self.assertTrue((files / "model.3mf").is_file() and (files / "preview.png").is_file())
                report = json.loads((files / "report.json").read_text())
                self.assertEqual(report["swaps"], option["swaps"])
                names = [f["name"] for f in report["filaments"]]
                self.assertIn("Bambu Lab PLA Basic Black (10101)", names)
                self.assertFalse([n for n in names if "Matte" in n])
                self.assertEqual(set(names), {s["name"] for s in report["slots"].values()})
                self.assertLessEqual(len(report["swaps"]), 2)
                self.assertGreater(report["rough_minutes"], 5)
            self.assertTrue(result["estimated_colors"])
            self.assertEqual(options[2]["estimated_colors"], [])
            self.assertLess(result["predicted_mean_delta_e_2000"], options[2]["predicted_mean_delta_e_2000"])
            self.assertIn("4_more_changes", result["gains"])

    def test_plans_differ_in_print_and_do_not_depend_on_excluded_filaments(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            Image.new("RGB", (20, 20), "#FFFFFF").save(directory / "input.png")
            result = plan(directory / "input.png", directory, {
                "printer": "P1S", "size_mm": 8, "nozzle_diameter": 0.4, "layer_height": 0.08, "max_height_mm": 1,
                "quality": "fast", "max_swaps": 1, "plans": 3, "exclude": ["10603"],
                "filaments": [{"name": "Paper", "color": "#FFFFFF", "td": 2}, {"name": "Ink", "color": "#101010", "td": 1},
                              {"name": "10603"}]})
            prints = [(o["slots"][str(o["start_slot"])]["name"], str(o["swaps"]), str(o["layer_heights_mm"]))
                      for o in (result, *result["alternatives"])]
            self.assertEqual(len(prints), len(set(prints)))
            self.assertGreater(len(prints), 1)
            self.assertEqual(result["color_model"], "td")

    def test_a_thin_coloured_line_is_printed(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            image = Image.new("RGB", (400, 400), "#FFFFFF")
            image.paste("#007A33", (196, 60, 204, 340))
            image.save(directory / "input.png")
            result = plan(directory / "input.png", directory, {
                "printer": "P1S", "size_mm": 20, "nozzle_diameter": 0.4, "layer_height": 0.08, "max_height_mm": 1,
                "quality": "fast", "max_swaps": 1,
                "filaments": [{"name": "Paper", "color": "#FFFFFF", "td": 2}, {"name": "Green", "color": "#007A33", "td": 1}]})
            self.assertEqual(len(result["slots"]), 2)

    def test_two_colours_preserve_slots_and_match_project(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            # White beside a few dark greys, which need thin black layers.
            image = Image.new("RGB", (64, 32), "white")
            for x, grey in enumerate((0, 60, 90, 120)):
                image.paste((grey,) * 3, (8 * x, 0, 8 * x + 8, 32))
            image.save(directory / "input.png")
            request = {
                "image": str(directory / "input.png"), "printer": "P1S", "size_mm": 20,
                "nozzle_diameter": 0.4, "layer_height": 0.04, "max_colors": 2,
                "max_swaps": 1, "max_height_mm": 1, "quality": "fast",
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
            self.assertEqual(result["prepare"]["process"]["overrides"]["layer_height"], "0.04")
            self.assertEqual(result["prepare"]["printer"]["overrides"], {"min_layer_height": ["0.04"]})
            heights = result["layer_heights_mm"]
            self.assertEqual((heights[0], min(heights[1:])), (0.2, 0.04))
            self.assertGreater(max(heights), 0.2)
            self.assertEqual(result["colors"], ["#161616", "#808080", "#FFFFFF"])
            report = json.loads((directory / "report.json").read_text())
            self.assertEqual(len(report["swaps"]), 1)
            self.assertEqual(report["color_model"], "blended_layers")
            self.assertEqual(report["filaments"][1]["filament"], "Bambu Lab PLA Basic Jade White (10100)")
            self.assertTrue(report["outside_measured_conditions"])
            with Image.open(directory / "preview.png") as preview:
                self.assertLess(preview.getpixel((0, 0))[0], preview.getpixel((preview.width - 1, 0))[0])
            with ZipFile(directory / "model.3mf") as archive:
                # Written as ZIP64, which a model of more than 2 GiB needs.
                self.assertEqual(archive.getinfo("3D/Objects/object_1.model").extract_version, 45)
                settings = json.loads(archive.read("Metadata/project_settings.config"))
                self.assertEqual(settings["filament_colour"], result["colors"])
                self.assertEqual(settings["filament_type"], ["PLA"] * 3)
                root = ET.fromstring(archive.read("Metadata/layer_config_ranges.xml"))
                ranges = [(float(r.attrib["min_z"]), float(r.attrib["max_z"]), float(r.findtext("option")))
                          for r in root.findall("object/range")]
                self.assertEqual([h for low, high, h in ranges for _ in range(round((high - low) / h))], heights[1:])
                self.assertEqual([r[0] for r in ranges], [0.2] + [r[1] for r in ranges[:-1]])
                root = ET.fromstring(archive.read("Metadata/custom_gcode_per_layer.xml"))
                change, = root.findall("plate/layer")
                self.assertEqual(float(change.attrib["top_z"]), report["swaps"][0]["top_z_mm"])
                self.assertEqual(int(change.attrib["extruder"]), report["swaps"][0]["slot"])
            self.assertEqual(report["resolution_px"], [95, 47])
            self.assertEqual(report["thin_features"], {"changed_percent": 0.0, "bridged": 0, "lengthened": 0})
            # The slicer does not repeat a feature's name on the next layer.
            gcode = directory / "plate_1.gcode"
            gcode.write_text(sliced(report, settings, (256, 256)))
            self.assertEqual(verify(directory / "model.3mf", gcode, report),
                             {"ok": True, "layers": report["layers"], "filament_changes": 1})
            swapped = report | {"layer_heights_mm": [heights[0], *heights[:0:-1]]}
            with self.assertRaisesRegex(ValueError, "layer heights differ"):
                verify(directory / "model.3mf", gcode, swapped)
