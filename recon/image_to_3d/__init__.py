"""Plan a layered relief from an image and a list of available spools."""

import json
from pathlib import Path

import cv2
import numpy as np
from PIL import Image, ImageOps
from scipy.ndimage import grey_opening
from skimage.color import deltaE_ciede2000, rgb2lab

from .export import PrintPlan, _print_settings, write_3mf
from .mesh import square_steps
from .picker import PlanSettings, Spool, StackModel, lab_palette, pick_plans, trimmed
from .verification import verify

def _artwork(image, length, nozzle, printer, material, settings, temperature_key):
    with Image.open(image, formats=("JPEG", "PNG", "WEBP")) as source:
        if source.width * source.height > Image.MAX_IMAGE_PIXELS:
            raise ValueError("Image exceeds the decoder pixel limit")
        rgb = ImageOps.exif_transpose(source).convert("RGBA")
    size = tuple(length * n / max(rgb.size) for n in rgb.size)
    if min(size) < nozzle:
        raise ValueError("Image is narrower than the nozzle")
    profile, _ = _print_settings(printer, nozzle, material, ["#808080"],
                                 settings.layer_mm, settings.first_layer_mm, size)
    if any(min(map(float, profile.get(key, [0]))) <= 0
           for key in (temperature_key, temperature_key + "_initial_layer")):
        raise ValueError(f"No {material} temperature for this build plate on {printer}. Select a compatible surface.")
    # Limit the number of pixels before expanding each one to four mesh corners.
    pitch = max(nozzle / 2, length / 1024)
    dimensions = tuple(round(n / pitch) for n in size)
    rgb = rgb.resize(dimensions, Image.Resampling.LANCZOS)
    background = Image.new("RGB", dimensions, "white")
    background.paste(rgb, mask=rgb.getchannel("A"))
    return background, size, pitch


def _choose(image, library, settings, quality, pitch, nozzle):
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
    # Group similar colours to bound the number of colour-to-layer comparisons.
    bins = np.asarray(image).astype(np.uint16) >> 3
    labels, inverse = np.unique((bins[..., 0] << 10) | (bins[..., 1] << 5) | bins[..., 2], return_inverse=True)
    inverse = inverse.reshape(target.shape[:2])
    pixels = inverse.ravel()
    mean_lab = np.stack([np.bincount(pixels, channel.ravel()) for channel in target.transpose(2, 0, 1)], 1)
    mean_lab /= np.bincount(pixels)[:, None]
    best = None
    for candidate in candidates:
        table = model.tables(candidate.layer_spools()[None], settings.thickness())[0]
        lab = rgb2lab(table)
        levels = np.empty(len(labels), dtype=np.uint8)
        for i in range(0, len(labels), 2048):
            a, b = np.broadcast_arrays(mean_lab[i:i+2048, None, :], lab[None, :, :])
            levels[i:i+2048] = deltaE_ciede2000(a, b).argmin(axis=1)
        height = levels[inverse]
        # Remove raised islands thinner than a line of filament, so an
        # isolated speck cannot introduce a whole extra layer or swap.
        if pitch < nozzle:
            height = grey_opening(height, size=2, mode="nearest")
        actual = trimmed(candidate, int(height.max()) + 1)
        error = float(deltaE_ciede2000(target, lab[height]).mean())
        score = error + settings.swap_penalty * (len(actual.runs) - 1)
        if best is None or score < best[0]:
            best = score, actual, height, table[height], error
    return (*best[1:], len(candidates))


def plan(image: Path, output: Path, params: dict) -> dict:
    """The server validates the request and supplies a private output directory."""
    cv2.setNumThreads(1)
    printer = params["printer"]
    nozzle = params["nozzle_diameter"]
    plate = params.get("build_plate", "Textured PEI Plate")
    library = [Spool(f["name"], f["color"], f["td"]) for f in params["filaments"]]
    material = params.get("material", "PLA")
    colors = params["max_colors"]
    settings = PlanSettings(params["max_layers"], params["layer_height"], colors,
                            params.get("max_swaps", max(3, colors - 1)))
    image, size, pitch = _artwork(image, params["size_mm"], nozzle, printer, material, settings,
                                  params.get("temperature_key", "textured_plate_temp"))
    original = image
    while True:
        winner, height, preview, error, count = _choose(image, library, settings, params["quality"], pitch, nozzle)
        vertices, triangles = square_steps(settings.first_layer_mm + settings.layer_mm * height, size)
        # Layout inspection reads 64 MiB of model XML. Bound each serialized
        # vertex and triangle and leave room for the model and relationships.
        mesh_bytes = len(vertices) * 64 + len(triangles) * 56
        budget = 63 * 1024**2
        if mesh_bytes <= budget:
            break
        del vertices, triangles
        scale = min(0.9, (budget / mesh_bytes) ** 0.5)
        image = original.resize(tuple(max(1, int(n * scale)) for n in image.size), Image.Resampling.BOX)
        pitch = max(size) / max(image.size)
    start = library[winner.runs[0][0]].name
    swaps = []
    layer = 0
    for spool, layers in winner.runs:
        if layer:
            swaps.append((settings.layer_top_mm(layer), library[spool].name))
        layer += layers
    mesh = PrintPlan(vertices, triangles, settings.first_layer_mm, settings.layer_mm, start, tuple(swaps))
    spools = {f["name"]: f for f in params["filaments"]}
    report = write_3mf(mesh, spools, output / "model.3mf", printer, nozzle, material, plate)
    report.update(resolution_px=list(image.size), reduced_for_layout=image.size != original.size,
                  layers=layer, candidates=count, predicted_mean_delta_e_2000=round(error, 3))
    report["temperature_key"] = params.get("temperature_key", "textured_plate_temp")
    Image.fromarray(np.rint(preview * 255).astype(np.uint8)).save(output / "preview.png")
    (output / "report.json").write_text(json.dumps(report, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    return report
