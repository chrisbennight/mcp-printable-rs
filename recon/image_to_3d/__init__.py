"""Plan a layered relief from an image and a list of available spools, or change a finished plan."""

import copy
import json
import math
from dataclasses import dataclass, replace
from pathlib import Path

import cv2
import numpy as np
from PIL import Image, ImageOps
from skimage.color import deltaE_ciede2000, rgb2lab

from . import plan_file
from .detail import LENGTH, LINE, printable
from .edit import apply
from .export import PrintPlan, _print_settings, misfit, write_3mf
from .filaments import candidates, outside_measured_conditions, resolve, select
from .grid import to_grid
from .mesh import square_steps
from .picker import MOST_FILAMENTS, Plan, PlanSettings, Scorer, StackModel, group, join_layers, pick_plans, picture_palette
from .verification import verify

Image.MAX_IMAGE_PIXELS = None  # the worker's memory is the only limit


def _profile(params, size):
    """The printer's settings for a print of this size."""
    printer, material = params["printer"], params.get("material", "PLA")
    temperature_key = params.get("temperature_key", "textured_plate_temp")
    profile, _ = _print_settings(printer, params["nozzle_diameter"], material, ["#808080"], params["layer_height"], size)
    if any(min(map(float, profile.get(key, [0]))) <= 0
           for key in (temperature_key, temperature_key + "_initial_layer")):
        raise ValueError(f"No {material} temperature for this build plate on {printer}. Select a compatible surface.")
    if min(size) < float(profile["outer_wall_line_width"]) - 1e-9:
        raise ValueError("Image is narrower than one line of filament")
    first_layer, reach = float(profile["initial_layer_print_height"]), float(profile["printable_height"])
    if reach / params["layer_height"] > plan_file.MOST_LAYERS:
        raise ValueError(f"layer_height is too small: up to {reach:g} mm, what the {printer} can print, "
                         f"a plan file has room for {plan_file.MOST_LAYERS} layers")
    if not first_layer <= params["max_height_mm"] <= reach:
        raise ValueError(f"max_height_mm must be from {first_layer:g} mm, the first layer, to {reach:g} mm, "
                         f"what the {printer} can print")
    return profile


def _artwork(image, params):
    """The picture at print scale, the width of its drawn lines, and its size in millimetres."""
    with Image.open(image, formats=("JPEG", "PNG", "WEBP")) as source:
        picture = ImageOps.exif_transpose(source).convert("RGBA")
    size = tuple(params["size_mm"] * n / max(picture.size) for n in picture.size)
    line = float(_profile(params, size)["outer_wall_line_width"])
    background = Image.new("RGB", picture.size, "white")
    background.paste(picture, mask=picture.getchannel("A"))
    # Round down, because a cell narrower than half a line may not print.
    cells, line_width = to_grid(np.asarray(background), tuple(int(n / line * LINE + 1e-9) for n in size))
    return cells, line_width, size


# How many palette colours to plan with, and how widely to search.
SEARCH = {
    "fast": (48, {"width": 32, "variants": 2, "starts": 5}),
    "standard": (96, {"width": 128, "variants": 4, "starts": 20}),
    "high": (96, {"width": 256, "variants": 8, "starts": 40}),
}


@dataclass
class Print:
    """The layers of a print, bottom to top, and the top layer of every cell."""

    spools: np.ndarray
    heights: np.ndarray  # mm
    height: np.ndarray
    adjusted: dict | None = None  # how cells differ from their best layer, if every cell was matched to the picture

    @property
    def plan(self) -> Plan:
        return group(self.spools)


class _Picture:
    """A picture at print scale, with each distinct colour once, however many cells have it."""

    def __init__(self, cells, line_width):
        self.cells, self.line_width, self.drawn = cells, line_width, line_width > 0
        self.lab = rgb2lab(cells)
        rgb = cells.astype(np.uint32)
        _, first, inverse = np.unique((rgb[..., 0] << 16) | (rgb[..., 1] << 8) | rgb[..., 2],
                                      return_index=True, return_inverse=True)
        self.inverse = inverse.reshape(self.lab.shape[:2])
        self.colours = self.lab.reshape(-1, 3)[first]
        self.palettes = {}

    def palette(self, colours):
        if colours not in self.palettes:
            self.palettes[colours] = picture_palette(self.lab, colours, self.drawn)
        return self.palettes[colours]

    def fit(self, spools, thickness, library, highest_mm, required=(), keep=None):
        """Give every cell the height that suits it, and the print the layers that are needed for them.

        `keep` has the layer a cell must keep, or -1. A cell still changes where the part around it would not print.
        """
        lab = rgb2lab(StackModel(library).tables(spools[None], thickness)[0])
        colours, rows, kept_layers = self.colours, self.inverse, []
        if keep is not None:
            wanted, rows = np.unique(np.where(keep < 0, rows, len(colours) + keep), return_inverse=True)
            rows = rows.reshape(keep.shape)
            kept_layers = wanted[wanted >= len(colours)] - len(colours)
            colours = colours[wanted[wanted < len(colours)]]
        errors = np.full((len(colours) + len(kept_layers), len(lab)), np.inf, dtype=np.float32)
        for i in range(0, len(colours), 2048):
            part = colours[i:i+2048, None, :]
            errors[i:i+len(part)] = deltaE_ciede2000(*np.broadcast_arrays(part, lab[None, :, :]))
        errors[len(colours) + np.arange(len(kept_layers)), kept_layers] = 0  # nothing but its own layer suits it
        kept, heights, levels = join_layers(errors, spools, thickness, highest_mm, required)
        height, adjusted = printable(levels[rows], self.drawn)
        used = slice(height.max() + 1)
        return Print(spools[kept][used], heights[used], height, adjusted if keep is None else None)

    def predict(self, printed, library):
        """What the print looks like, and its mean error."""
        table = StackModel(library).tables(printed.spools[None], printed.heights)[0]
        return table[printed.height], float(deltaE_ciede2000(self.lab, rgb2lab(table)[printed.height]).mean())


def _rough_minutes(height, heights, changes, cell_mm, profile):
    """Printing time without slicing, to compare plans with. Slicing gives the real one.

    Filling takes the profile's speed and flow. The outlines of this kind of
    picture are mostly short, so they print at about 17 mm/s, and they never
    take more than the whole layer. That speed and the 600 s to prepare are
    fitted to six sliced 60 mm pictures, which all came within a fifth.
    """
    def number(key):
        value = profile[key]
        return float(value[0] if isinstance(value, list) else value)

    flow, width = number("filament_max_volumetric_speed"), number("line_width")
    area = np.bincount(height.ravel(), minlength=len(heights))[::-1].cumsum()[::-1] * cell_mm ** 2
    speed = np.minimum(number("internal_solid_infill_speed"), flow / (width * heights))
    speed[0] = min(speed[0], number("initial_layer_infill_speed"))
    around = np.pad(height.astype(np.int32), 1, constant_values=-1) + 1
    # An edge between two heights is an outline of every layer between them.
    edges = sum(np.bincount(np.maximum(a, b).ravel(), minlength=len(heights) + 1)
                - np.bincount(np.minimum(a, b).ravel(), minlength=len(heights) + 1)
                for a, b in ((around[1:], around[:-1]), (around[:, 1:], around[:, :-1])))[1:]
    walls = np.minimum(edges[::-1].cumsum()[::-1] * cell_mm * number("wall_loops"), area / width)
    change = number("machine_load_filament_time") + number("machine_unload_filament_time") + 300 / flow
    return round(float(600 + ((area / width - walls) / speed + walls / 17).sum() + changes * change) / 60)


def _thin_features(adjusted, line_width, size, profile, printer):
    """How the print differs from the picture, and the size that would print its thin lines as drawn."""
    changed = adjusted["changed"]
    report = {"changed_percent": round(100 * float(changed.mean()), 2), "bridged": adjusted["bridged"],
              "lengthened": adjusted["lengthened"]}
    beside = cv2.dilate(changed.astype(np.uint8), np.ones((3, 3), np.uint8)) > 0
    thin = (line_width > 0) & (line_width < LINE) & beside
    _, label, box, _ = cv2.connectedComponentsWithStats(thin.astype(np.uint8), connectivity=8)
    line = box[:, [cv2.CC_STAT_WIDTH, cv2.CC_STAT_HEIGHT]].max(1) >= 2 * LENGTH  # not the end of a wide line
    line[0] = False
    thin = line[label]
    if thin.any():
        needed = math.ceil(max(size) * LINE / float(np.percentile(line_width[thin], 25)) / 10) * 10
        if not misfit(profile, printer, tuple(needed * s / max(size) for s in size)):
            report["as_drawn_from_mm"] = needed
    return report


class _Job:
    """A picture, the printer, and the filaments and limits to plan with."""

    def __init__(self, params, cells, line_width, size, given):
        self.params, self.size = params, size
        self.material = params.get("material", "PLA")
        self.profile = _profile(params, size)
        self.first_layer = float(self.profile["initial_layer_print_height"])
        self.highest_mm = min(map(float, self.profile["max_layer_height"]))
        self.picture = _Picture(cells, line_width)
        self.use(given)

    def check_reach(self, high):
        reach = float(self.profile["printable_height"])
        if high > reach + 1e-6:
            raise ValueError(f"the print would be {high:g} mm high, and the printer reaches {reach:g} mm")

    def use(self, given):
        """Plan with these filaments. Their colours can depend on each other."""
        self.given = given
        self.library, self.colour_report = resolve(given, self.material, self.params.get("color_model", "auto"))
        self.rows = self.colour_report.pop("filaments")

    def exclude(self, names):
        excluded = {i for hits in select(names, self.rows, self.material, lines=True) for i in hits}
        if len(excluded) == len(self.given):
            raise ValueError("exclude leaves no filament to plan with")
        if excluded:
            self.use([f for i, f in enumerate(self.given) if i not in excluded])

    def require(self, names):
        """The names of the filaments that must be in a plan."""
        found = select(names, self.rows, self.material)
        for name, hits in zip(names, found):
            if len(hits) > 1:
                raise ValueError(f"{name!r} can be any of these, so require one: "
                                 + "; ".join(self.rows[i]["name"] for i in hits))
        return {self.rows[hits[0]]["name"] for hits in found}

    def index(self, names):
        at = {row["name"]: i for i, row in enumerate(self.rows)}
        try:
            return np.array([at[name] for name in names], dtype=int)
        except KeyError as error:
            raise ValueError(f"{error} is not one of the filaments of this plan") from error

    def thickness(self, layers):
        """The height of each layer when all but the first are as thin as they may be."""
        return np.r_[self.first_layer, np.full(layers - 1, self.params["layer_height"])]

    def limits(self):
        params = self.params
        most = PlanSettings(params["max_height_mm"], params["layer_height"], self.first_layer, 1, 0).max_layers
        changes = most - 1 if params.get("max_swaps") is None else min(params["max_swaps"], most - 1)
        return {"filaments": min(params.get("max_colors") or MOST_FILAMENTS, MOST_FILAMENTS, len(self.library)),
                "changes": changes}, most

    def search(self, filaments, changes, required, count=1, locked=None, known=()):
        colours, effort = SEARCH[self.params["quality"]]
        settings = PlanSettings(self.params["max_height_mm"], self.params["layer_height"], self.first_layer,
                                filaments, changes)
        scorer = Scorer(self.picture.palette(colours), self.library, settings, self.index(required).tolist(), locked)
        return scorer, pick_plans(scorer, count, **effort, known=known)

    def fit(self, spools, required=(), keep=None):
        return self.picture.fit(spools, self.thickness(len(spools)), self.library, self.highest_mm,
                                self.index(required), keep)

    def deliver(self, printed, folder):
        """Write the files of a print and describe it."""
        params, library = self.params, self.library
        preview, error = self.picture.predict(printed, library)
        heights, tops = printed.heights, np.cumsum(printed.heights).round(6)
        vertices, triangles = square_steps(printed.height, tops, self.size)
        swaps, layer = [], 0
        for spool, layers in printed.plan.runs:
            if layer:
                swaps.append((float(tops[layer]), library[spool].name))
            layer += layers
        mesh = PrintPlan(vertices, triangles, tuple(heights.tolist()), library[printed.spools[0]].name, tuple(swaps))
        report = write_3mf(mesh, {f["name"]: f | {"color": spool.hex_color} for f, spool in zip(self.given, library)},
                           folder / "model.3mf", params["printer"], params["nozzle_diameter"], self.material,
                           params.get("build_plate", "Textured PEI Plate"))
        used = [self.rows[s] for s in dict.fromkeys(printed.spools.tolist())]
        rows, cols = printed.height.shape
        report.update(resolution_px=[cols, rows])
        if printed.adjusted:
            report["thin_features"] = _thin_features(printed.adjusted, self.picture.line_width, self.size,
                                                     self.profile, params["printer"])
        report.update(
            layers=layer, sections=plan_file.sections(printed, library, report["slots"]),
            predicted_mean_delta_e_2000=round(error, 3),
            rough_minutes=_rough_minutes(printed.height, heights, len(swaps), self.size[0] / cols, self.profile),
            **self.colour_report,
            filaments=used if "sections" in params or not params.get("filaments") else self.rows,
            estimated_colors=[row["name"] for row in used if not row["measured"]],
            outside_measured_conditions=outside_measured_conditions(printed.plan.runs, library, heights,
                                                                    params["nozzle_diameter"]),
            temperature_key=params.get("temperature_key", "textured_plate_temp"))
        _save_png(preview, folder / "preview.png")
        plan_file.save(folder / "plan.zip", self, printed, report)
        return report


def _save_png(srgb, path):
    Image.fromarray(np.rint(srgb * 255).astype(np.uint8)).save(path)


def _save_report(report, folder):
    (folder / "report.json").write_text(json.dumps(report, indent=2, allow_nan=False) + "\n", encoding="utf-8")


def plan(image: Path, output: Path, params: dict) -> dict:
    """The server validates the request and supplies a private output directory."""
    cv2.setNumThreads(1)
    given = params.get("filaments") or candidates(params.get("filament_set") or "table", params.get("material", "PLA"))
    job = _Job(params, *_artwork(image, params), given)
    job.exclude(params.get("exclude", []))
    required = job.require(params.get("require", []))
    limits, most_layers = job.limits()

    def deliver(job, scorer, candidate, folder, others):
        printed = job.fit(candidate.plan.layer_spools(), required)
        if not set(job.index(required)) <= set(printed.spools):
            return  # no part of the print would show a required filament
        actual = replace(candidate, plan=printed.plan)
        if not any(scorer.different([actual], others)):
            return  # without the layers that no colour needs, it is too much like another plan
        others.append(actual)
        reports.append(job.deliver(printed, folder) | {"directory": folder.relative_to(output).as_posix().strip(".")})
        plans.append(candidate.plan)

    reports, plans, printed, wanted = [], [], [], params.get("plans", 1)
    for count in (wanted, wanted + 4):  # look further only if a plan could not be delivered
        scorer, found = job.search(**limits, required=required, count=count)
        for candidate in found:
            folder = output / f"plan-{len(reports) + 1}" if reports else output
            folder.mkdir(exist_ok=True)
            deliver(job, scorer, candidate, folder, printed)
            if len(reports) == wanted:
                break
        if len(reports) in (wanted, len(found)):
            break
    if not reports:
        raise ValueError("No plan was found within these limits that shows every required filament")
    best = reports[0]
    best["candidates"] = len(job.library)
    best["gains"] = {}
    used = {"filaments": len(set(plans[0].spools())), "changes": len(plans[0].runs) - 1}
    for limit, more, highest in (("filaments", 1, min(MOST_FILAMENTS, len(job.library))), ("changes", 4, most_layers - 1)):
        if used[limit] < limits[limit]:
            gain = 0.0  # the plan does not use all it may
        elif limits[limit] < highest:
            _, more_plans = job.search(**limits | {limit: min(limits[limit] + more, highest)}, required=required)
            prints = [job.fit(w.plan.layer_spools(), required) for w in more_plans]
            errors = [job.picture.predict(p, job.library)[1] for p in prints
                      if set(job.index(required)) <= set(p.spools)]
            gain = max(0.0, best["predicted_mean_delta_e_2000"] - min(errors, default=math.inf))
        else:
            continue
        best["gains"][f"{more}_more_{limit}"] = round(gain, 2)
    if not params.get("filaments") and best["estimated_colors"] and best["color_model"] == "blended_layers":
        known = [f for f, row in zip(job.given, job.rows) if row["measured"]]
        if known and required <= {f["name"] for f in known}:
            measured = copy.copy(job)
            measured.use(known)
            scorer, found = measured.search(**measured.limits()[0], required=required)
            for candidate in found:
                (output / "measured").mkdir()
                deliver(measured, scorer, candidate, output / "measured", [])
    for report in reports:
        _save_report(report, output / report["directory"])
    return best | {"alternatives": reports[1:]}


def _restore(job, sections, height):
    """The print in a plan file, if this printer can make its layers."""
    heights = np.array([h for section in sections for h in section["layer_heights_mm"]])
    lowest = job.params["layer_height"]
    if (abs(heights[0] - job.first_layer) > 1e-6 or heights.max() > job.highest_mm + 1e-6
            or (heights[1:] < lowest - 1e-6).any()):
        raise ValueError(f"The first layer of the plan must be {job.first_layer:g} mm high and the others from "
                         f"{lowest:g} to {job.highest_mm:g} mm with this layer_height, printer and nozzle")
    if height.max() >= len(heights):
        raise ValueError("heights.png in the plan file has more layers than the sections")
    spools = job.index(section["filament"] for section in sections for _ in section["layer_heights_mm"])
    used = slice(height.max() + 1)
    job.check_reach(float(heights[used].sum()))
    a, b, c, d = height[:-1, :-1], height[:-1, 1:], height[1:, :-1], height[1:, 1:]
    if ((np.minimum(a, d) > np.maximum(b, c)) | (np.minimum(b, c) > np.maximum(a, d))).any():
        raise ValueError("heights.png in the plan file has raised parts that touch only at a corner")
    return Print(spools[used], heights[used], height)


def edit_plan(file: Path, output: Path, params: dict) -> dict:
    """Change a saved plan, or write its print again. The server checks `plan.json` and supplies its contents."""
    cv2.setNumThreads(1)
    size = tuple(params["print_size_mm"])
    cells, line_width, height = plan_file.load_images(file)
    job = _Job(params, cells, line_width, size, params["filaments"])
    line = float(job.profile["outer_wall_line_width"])
    if any(n > mm / line * LINE + 1e-6 for n, mm in zip(height.shape[::-1], size)):
        raise ValueError(f"the cells in the plan file are narrower than half a line of filament, {line / LINE:g} mm")
    original = _restore(job, params["sections"], height)
    printed, before = original, job.picture.predict(original, job.library)
    for number, change in enumerate(params["edits"], 1):
        try:
            printed = apply(job, printed, change)
        except ValueError as error:
            raise ValueError(f"edit {number}, {change['edit']}: {error}") from error
    report = job.deliver(printed, output) | {"directory": ""}
    if params["edits"]:
        after, _ = job.picture.predict(printed, job.library)
        gap = np.ones((len(after), max(2, after.shape[1] // 20), 3))
        _save_png(np.hstack([before[0], gap, after]), output / "comparison.png")
        report["original"] = {"predicted_mean_delta_e_2000": round(before[1], 3),
                              "filament_changes": len(original.plan.runs) - 1, "layers": len(original.heights)}
    _save_report(report, output)
    return report | {"alternatives": []}
