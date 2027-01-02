"""The file that holds a finished plan, to print it again or change it later.

A plan file is a ZIP archive with:

- plan.json: the request with every filament it could choose from, the size,
  and the filament and layer heights of each section, bottom to top
- picture.png: the picture with one pixel for each cell of the print
- lines.png: the width of drawn lines at each cell, in hundredths of a cell
- heights.png: the top layer of each cell, where 0 is the first layer
- instructions.txt: the filament changes, for people

The server checks plan.json before it reaches this module. Colours are not
saved, because they are always predicted again.
"""

from __future__ import annotations

import io
import itertools
import json
import zipfile
import zlib
from pathlib import Path

import numpy as np
from PIL import Image

NAME = "printable-image-plan"
VERSION = 1
MOST_LAYERS = 2 ** 16  # heights.png has 16 bits for each cell
# What planning again needs from a request; `filaments` already leaves out what the request excluded.
SETTINGS = ("printer", "size_mm", "nozzle_diameter", "layer_height", "material", "require", "max_colors",
            "max_height_mm", "max_swaps", "quality", "color_model", "build_plate")


def sections(printed, library, slots: dict) -> list[dict]:
    """Each stretch of layers with one filament, bottom to top."""
    slot_of = {spool["name"]: int(slot) for slot, spool in slots.items()}
    tops = np.r_[0, np.cumsum(printed.heights)].round(6)
    found, below = [], 0
    for number, (spool, layers) in enumerate(printed.plan.runs, 1):
        found.append({"section": number, "filament": library[spool].name, "color": library[spool].hex_color,
                      "slot": slot_of[library[spool].name], "layers": [below + 1, below + layers],
                      "from_mm": float(tops[below]), "to_mm": float(tops[below + layers])})
        below += layers
    return found


def instructions(report: dict) -> str:
    """How to print the plan, with the filament to change to at each layer."""
    width, depth = report["size_mm"]
    found, heights = report["sections"], report["layer_heights_mm"]
    lines = ["Image to 3D print", "",
             f"Printer: {report['printer']} with a {report['nozzle_mm']} mm nozzle, {report['build_plate']}",
             f"Filament profile: {report['filament_profile']}",
             f"Size: {width:g} x {depth:g} mm, {found[-1]['to_mm']:g} mm high, {report['layers']} layers", "",
             "Filaments, from the bottom up:"]
    for section in found:
        first, last = section["layers"]
        what = f"{section['filament']} ({section['color']}), slot {section['slot']}"
        start = "Start with" if first == 1 else f"At {section['from_mm']:g} mm, before layer {first}, change to"
        lines.append(f"{section['section']}. {start} {what}. It prints layers {first} to {last}, "
                     f"up to {section['to_mm']:g} mm.")
    lines += ["", "Layer heights, from the bottom up:"]
    layer = 1
    for height, same in itertools.groupby(heights):
        count = len(list(same))
        lines.append(f"Layers {layer} to {layer + count - 1}: {height:g} mm")
        layer += count
    return "\n".join(lines) + "\n"


def _png(pixels: np.ndarray) -> bytes:
    data = io.BytesIO()
    Image.fromarray(pixels).save(data, "PNG")
    return data.getvalue()


def save(path: Path, job, printed, report: dict) -> None:
    heights = iter(printed.heights.tolist())
    plan = {
        "format": NAME, "version": VERSION,
        "settings": {k: job.params[k] for k in SETTINGS if k in job.params} | {"filaments": job.given},
        "print_size_mm": list(job.size),
        "sections": [{"filament": job.library[spool].name, "layer_heights_mm": list(itertools.islice(heights, layers))}
                     for spool, layers in printed.plan.runs],
    }
    width = np.ceil(job.picture.line_width * 100 - 1e-3).clip(0, 255).astype(np.uint8)
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, data in (("plan.json", json.dumps(plan, indent=2, allow_nan=False).encode()),
                           ("instructions.txt", instructions(report).encode()),
                           ("picture.png", _png(job.picture.cells)), ("lines.png", _png(width)),
                           ("heights.png", _png(printed.height.astype(np.uint16)))):
            archive.writestr(zipfile.ZipInfo(name), data, zipfile.ZIP_DEFLATED)


def load_images(path: Path) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """The picture, the width of its drawn lines and the top layer of every cell."""
    images = []
    try:
        with zipfile.ZipFile(path) as archive:
            for name, mode in (("picture.png", "RGB"), ("lines.png", "L"), ("heights.png", "I;16")):
                with archive.open(name) as member, Image.open(member, formats=("PNG",)) as image:
                    if image.mode != mode:
                        raise ValueError(f"{name} in the plan file has the wrong kind of pixels")
                    images.append(np.array(image))
    except (KeyError, OSError, SyntaxError, zlib.error, zipfile.BadZipFile) as error:
        raise ValueError(f"the plan file is incomplete or damaged: {error}") from error
    picture, width, height = images
    if not picture.shape[:2] == width.shape == height.shape:
        raise ValueError("the pictures in the plan file have different sizes")
    return picture, width.astype(np.float32) / 100, height.astype(np.int64)
