"""Plan a layered relief from an image and a list of available spools."""

import itertools
import json
import math
from dataclasses import replace
from pathlib import Path

import cv2
import numpy as np
from PIL import Image, ImageOps
from skimage.color import deltaE_ciede2000, rgb2lab

from .detail import LENGTH, LINE, printable
from .export import PrintPlan, _print_settings, misfit, write_3mf
from .filaments import candidates, outside_measured_conditions, resolve, select
from .grid import to_grid
from .mesh import square_steps
from .picker import MOST_FILAMENTS, Plan, PlanSettings, Scorer, StackModel, join_layers, pick_plans, picture_palette
from .verification import verify

Image.MAX_IMAGE_PIXELS = None  # the worker's memory is the only limit


def _artwork(image, length, nozzle, printer, material, layer_mm, temperature_key):
    with Image.open(image, formats=("JPEG", "PNG", "WEBP")) as source:
        picture = ImageOps.exif_transpose(source).convert("RGBA")
    size = tuple(length * n / max(picture.size) for n in picture.size)
    profile, _ = _print_settings(printer, nozzle, material, ["#808080"], layer_mm, size)
    if any(min(map(float, profile.get(key, [0]))) <= 0
           for key in (temperature_key, temperature_key + "_initial_layer")):
        raise ValueError(f"No {material} temperature for this build plate on {printer}. Select a compatible surface.")
    line = float(profile["outer_wall_line_width"])
    if min(size) < line - 1e-9:
        raise ValueError("Image is narrower than one line of filament")
    background = Image.new("RGB", picture.size, "white")
    background.paste(picture, mask=picture.getchannel("A"))
    # Round down, because a cell narrower than half a line may not print.
    cells, line_width = to_grid(np.asarray(background), tuple(int(n / line * LINE + 1e-9) for n in size))
    return Image.fromarray(cells), line_width, size, profile


# How many palette colours to plan with, and how widely to search.
SEARCH = {
    "fast": (48, {"width": 32, "variants": 2, "starts": 5}),
    "standard": (96, {"width": 128, "variants": 4, "starts": 20}),
    "high": (96, {"width": 256, "variants": 8, "starts": 40}),
}


class _Picture:
    """A picture at print scale, with each distinct colour once, however many cells have it."""

    def __init__(self, image, drawn):
        self.drawn = drawn
        self.lab = rgb2lab(np.asarray(image))
        rgb = np.asarray(image).astype(np.uint32)
        _, first, inverse = np.unique((rgb[..., 0] << 16) | (rgb[..., 1] << 8) | rgb[..., 2],
                                      return_index=True, return_inverse=True)
        self.inverse = inverse.reshape(self.lab.shape[:2])
        self.colours = self.lab.reshape(-1, 3)[first]

    def fit(self, candidate, library, settings, highest_mm, required):
        """Give every cell a height, and the plan the layers that are needed for them."""
        spools = candidate.layer_spools()
        table = StackModel(library).tables(spools[None], settings.thickness())[0]
        lab = rgb2lab(table)
        errors = np.empty((len(self.colours), len(lab)), dtype=np.float32)
        for i in range(0, len(errors), 2048):
            errors[i:i+2048] = deltaE_ciede2000(*np.broadcast_arrays(self.colours[i:i+2048, None, :], lab[None, :, :]))
        kept, heights, levels = join_layers(errors, spools, settings.thickness(), highest_mm, required)
        height, adjusted = printable(levels[self.inverse], self.drawn)
        kept, heights = kept[:height.max() + 1], heights[:height.max() + 1]
        actual = Plan(tuple((int(s), len(list(run))) for s, run in itertools.groupby(spools[kept])))
        error = float(deltaE_ciede2000(self.lab, lab[kept][height]).mean())
        return actual, heights, height, adjusted, table[kept][height], error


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


def plan(image: Path, output: Path, params: dict) -> dict:
    """The server validates the request and supplies a private output directory."""
    cv2.setNumThreads(1)
    printer = params["printer"]
    nozzle = params["nozzle_diameter"]
    plate = params.get("build_plate", "Textured PEI Plate")
    material = params.get("material", "PLA")
    given = params.get("filaments") or candidates(params.get("filament_set") or "table", material)
    library, colour_report = resolve(given, material, params.get("color_model", "auto"))
    rows = colour_report.pop("filaments")
    excluded = {i for hits in select(params.get("exclude", []), rows, material, lines=True) for i in hits}
    usable = [i for i in range(len(rows)) if i not in excluded]
    if not usable:
        raise ValueError("exclude leaves no filament to plan with")
    if excluded:  # the colours depend on what is left
        given = [given[i] for i in usable]
        library, colour_report = resolve(given, material, params.get("color_model", "auto"))
        rows = colour_report.pop("filaments")
    required = select(params.get("require", []), rows, material)
    for name, hits in zip(params.get("require", []), required):
        if len(hits) > 1:
            raise ValueError(f"{name!r} can be any of these, so require one: " + "; ".join(rows[i]["name"] for i in hits))
    required = {hits[0] for hits in required}
    image, line_width, size, profile = _artwork(image, params["size_mm"], nozzle, printer, material,
                                                params["layer_height"],
                                                params.get("temperature_key", "textured_plate_temp"))
    first_layer, reach = float(profile["initial_layer_print_height"]), float(profile["printable_height"])
    if not first_layer <= params["max_height_mm"] <= reach:
        raise ValueError(f"max_height_mm must be from {first_layer:g} mm, the first layer, to {reach:g} mm, "
                         f"what the {printer} can print")
    most_layers = PlanSettings(params["max_height_mm"], params["layer_height"], first_layer, 1, 0).max_layers
    limits = {"filaments": min(params.get("max_colors") or MOST_FILAMENTS, MOST_FILAMENTS, len(library)),
              "changes": most_layers - 1 if params.get("max_swaps") is None else min(params["max_swaps"], most_layers - 1)}
    highest_mm = min(map(float, profile["max_layer_height"]))
    picture = _Picture(image, line_width > 0)
    colours, effort = SEARCH[params["quality"]]
    palette = picture_palette(picture.lab, colours, picture.drawn)

    def search(filaments, changes, spools=library, needed=required, count=1):
        settings = PlanSettings(params["max_height_mm"], params["layer_height"], first_layer, filaments, changes)
        scorer = Scorer(palette, spools, settings, needed)
        return scorer, pick_plans(scorer, count, **effort)

    def deliver(scorer, candidate, spools, spool_rows, requested, needed, folder, others):
        actual, heights, height, adjusted, preview, error = picture.fit(
            candidate.plan, spools, scorer.settings, highest_mm, needed)
        if not needed <= set(actual.spools()):
            return  # no part of the print would show a required filament
        printed = replace(candidate, plan=actual)
        if not any(scorer.different([printed], others)):
            return  # without the layers that no colour needs, it is too much like another plan
        others.append(printed)
        tops = np.cumsum(heights).round(6)
        vertices, triangles = square_steps(height, tops, size)
        swaps, layer = [], 0
        for spool, layers in actual.runs:
            if layer:
                swaps.append((float(tops[layer]), spools[spool].name))
            layer += layers
        mesh = PrintPlan(vertices, triangles, tuple(heights.tolist()), spools[actual.runs[0][0]].name, tuple(swaps))
        report = write_3mf(mesh, {f["name"]: f | {"color": spool.hex_color} for f, spool in zip(requested, spools)},
                           folder / "model.3mf", printer, nozzle, material, plate)
        used = [spool_rows[s] for s in dict.fromkeys(actual.spools())]
        report.update(
            resolution_px=list(image.size),
            thin_features=_thin_features(adjusted, line_width, size, profile, printer),
            layers=layer, predicted_mean_delta_e_2000=round(error, 3),
            rough_minutes=_rough_minutes(height, heights, len(swaps), size[0] / image.width, profile),
            **colour_report, filaments=used if not params.get("filaments") else spool_rows,
            estimated_colors=[row["name"] for row in used if not row["measured"]],
            outside_measured_conditions=outside_measured_conditions(actual.runs, spools, heights, nozzle),
            temperature_key=params.get("temperature_key", "textured_plate_temp"))
        Image.fromarray(np.rint(preview * 255).astype(np.uint8)).save(folder / "preview.png")
        reports.append(report | {"directory": folder.relative_to(output).as_posix().strip(".")})
        plans.append(candidate.plan)

    reports, plans, printed, wanted = [], [], [], params.get("plans", 1)
    for count in (wanted, wanted + 4):  # look further only if a plan could not be delivered
        scorer, found = search(**limits, count=count)
        for candidate in found:
            folder = output / f"plan-{len(reports) + 1}" if reports else output
            folder.mkdir(exist_ok=True)
            deliver(scorer, candidate, library, rows, given, required, folder, printed)
            if len(reports) == wanted:
                break
        if len(reports) in (wanted, len(found)):
            break
    if not reports:
        raise ValueError("No plan was found within these limits that shows every required filament")
    best = reports[0]
    best["candidates"] = len(library)
    best["gains"] = {}
    used = {"filaments": len(set(plans[0].spools())), "changes": len(plans[0].runs) - 1}
    for limit, more, highest in (("filaments", 1, min(MOST_FILAMENTS, len(library))), ("changes", 4, most_layers - 1)):
        if used[limit] < limits[limit]:
            gain = 0.0  # the plan does not use all it may
        elif limits[limit] < highest:
            wider, more_plans = search(**limits | {limit: min(limits[limit] + more, highest)})
            prints = [picture.fit(w.plan, library, wider.settings, highest_mm, required) for w in more_plans]
            errors = [p[-1] for p in prints if required <= set(p[0].spools())]
            gain = max(0.0, best["predicted_mean_delta_e_2000"] - min(errors, default=math.inf))
        else:
            continue
        best["gains"][f"{more}_more_{limit}"] = round(gain, 2)
    if not params.get("filaments") and best["estimated_colors"] and best["color_model"] == "blended_layers":
        known = [i for i, row in enumerate(rows) if row["measured"]]
        if known and required <= set(known):
            spools, spool_rows, requested = ([values[i] for i in known] for values in (library, rows, given))
            needed = {known.index(i) for i in required}
            scorer, found = search(**limits, spools=spools, needed=needed)
            for candidate in found:
                (output / "measured").mkdir()
                deliver(scorer, candidate, spools, spool_rows, requested, needed, output / "measured", [])
    for report in reports:
        (output / report["directory"] / "report.json").write_text(
            json.dumps(report, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    return best | {"alternatives": reports[1:]}
