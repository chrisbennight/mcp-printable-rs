"""Plan a layered relief from an image and a list of available spools."""

import itertools
import json
import math
from pathlib import Path

import cv2
import numpy as np
from PIL import Image, ImageOps
from skimage.color import deltaE_ciede2000, rgb2lab

from .detail import LENGTH, LINE, printable
from .export import PrintPlan, _print_settings, misfit, write_3mf
from .filaments import outside_measured_conditions, resolve
from .grid import to_grid
from .mesh import square_steps
from .picker import Plan, PlanSettings, StackModel, join_layers, lab_palette, pick_plans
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


def _choose(image, drawn, library, settings, highest_mm, quality):
    # Use a small sample to identify promising sequences. Compare the best
    # candidates again after assigning heights to every pixel at print scale.
    colors, refine, count = {"fast": (12, 4, 2), "standard": (24, 12, 4), "high": (36, 24, 8)}[quality]
    sample = image.copy()
    sample.thumbnail((192, 192), Image.Resampling.BOX)
    palette = lab_palette(rgb2lab(np.asarray(sample)), colors)
    candidates = pick_plans(palette, library, settings, top_n=count, refine_top=refine,
                            repeat_rounds=settings.max_swaps)
    model = StackModel(library)
    target = rgb2lab(np.asarray(image))
    # Match each distinct colour once, however many pixels have it.
    rgb = np.asarray(image).astype(np.uint32)
    labels, first, inverse = np.unique((rgb[..., 0] << 16) | (rgb[..., 1] << 8) | rgb[..., 2],
                                       return_index=True, return_inverse=True)
    inverse = inverse.reshape(target.shape[:2])
    colours = target.reshape(-1, 3)[first]
    best = None
    for candidate in candidates:
        spools = candidate.layer_spools()
        table = model.tables(spools[None], settings.thickness())[0]
        lab = rgb2lab(table)
        errors = np.empty((len(labels), len(lab)), dtype=np.float32)
        for i in range(0, len(labels), 2048):
            a, b = np.broadcast_arrays(colours[i:i+2048, None, :], lab[None, :, :])
            errors[i:i+2048] = deltaE_ciede2000(a, b)
        kept, heights, levels = join_layers(errors, spools, settings.thickness(), highest_mm)
        height, adjusted = printable(levels[inverse], drawn)
        kept, heights = kept[:height.max() + 1], heights[:height.max() + 1]
        actual = Plan(tuple((int(s), len(list(run))) for s, run in itertools.groupby(spools[kept])))
        error = float(deltaE_ciede2000(target, lab[kept][height]).mean())
        score = error + settings.swap_penalty * (len(actual.runs) - 1)
        if best is None or score < best[0]:
            best = score, actual, heights, height, adjusted, table[kept][height], error
    return (*best[1:], len(candidates))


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
    library, colour_report = resolve(params["filaments"], material, params.get("color_model", "auto"))
    colors = params["max_colors"]
    image, line_width, size, profile = _artwork(image, params["size_mm"], nozzle, printer, material,
                                                params["layer_height"],
                                                params.get("temperature_key", "textured_plate_temp"))
    first_layer, reach = float(profile["initial_layer_print_height"]), float(profile["printable_height"])
    if not first_layer <= params["max_height_mm"] <= reach:
        raise ValueError(f"max_height_mm must be from {first_layer:g} mm, the first layer, to {reach:g} mm, "
                         f"what the {printer} can print")
    settings = PlanSettings(params["max_height_mm"], params["layer_height"], first_layer, colors,
                            params.get("max_swaps", max(3, colors - 1)))
    winner, heights, height, adjusted, preview, error, count = _choose(
        image, line_width > 0, library, settings, min(map(float, profile["max_layer_height"])), params["quality"])
    tops = np.cumsum(heights).round(6)
    vertices, triangles = square_steps(height, tops, size)
    start = library[winner.runs[0][0]].name
    swaps = []
    layer = 0
    for spool, layers in winner.runs:
        if layer:
            swaps.append((float(tops[layer]), library[spool].name))
        layer += layers
    mesh = PrintPlan(vertices, triangles, tuple(heights.tolist()), start, tuple(swaps))
    spools = {f["name"]: f | {"color": spool.hex_color} for f, spool in zip(params["filaments"], library)}
    report = write_3mf(mesh, spools, output / "model.3mf", printer, nozzle, material, plate)
    report.update(resolution_px=list(image.size),
                  thin_features=_thin_features(adjusted, line_width, size, profile, printer),
                  layers=layer, candidates=count, predicted_mean_delta_e_2000=round(error, 3))
    report.update(colour_report, outside_measured_conditions=outside_measured_conditions(
        winner.runs, library, heights, nozzle))
    report["temperature_key"] = params.get("temperature_key", "textured_plate_temp")
    Image.fromarray(np.rint(preview * 255).astype(np.uint8)).save(output / "preview.png")
    (output / "report.json").write_text(json.dumps(report, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    return report
