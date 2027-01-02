"""Printer settings for a Bambu Studio 3MF (Metadata/project_settings.config).

Machine, process and filament settings come from the published Bambu profiles
stored in profiles/ (source and licence: SOURCE.md there). On top of them
`load_project_settings` sets what the colour model was fitted for: thin
layers, 100% infill and the settings most common in the dataset.

Bambu Studio starts from its own copy of the named preset and takes from the
file only the settings listed in `different_settings_to_system`, so every
change made here is also listed there.
"""

from __future__ import annotations

import functools
import json
import math
from pathlib import Path

DATA = Path(__file__).parent / "profiles"
# Bambu Studio IDs from Orca's resources/printers/bambu_filament_ids.json.
FILAMENT_IDS = {"PLA": "GFA00", "PETG": "GFG02"}

# Set for every printer and nozzle.
PROCESS = {
    "enable_arc_fitting": "0",
    "sparse_infill_density": "100%",
    "skin_infill_density": "100%",
    "skeleton_infill_density": "100%",
    "sparse_infill_pattern": "zig-zag",
    "internal_solid_infill_pattern": "zig-zag",
    "top_surface_pattern": "monotonicline",
    "bottom_surface_pattern": "monotonic",
    "wall_generator": "classic",
    "wall_sequence": "inner wall/outer wall",
    "ironing_type": "no ironing",
    "enable_support": "0",
    "raft_layers": "0",
    "brim_type": "no_brim",
    "skirt_loops": "0",
    "enable_prime_tower": "0",
    "spiral_mode": "0",
    "print_sequence": "by layer",
    "print_flow_ratio": "1",
}
# Set for the 0.4 mm nozzle only: no dataset print used another nozzle.
PROCESS_04 = {
    "wall_loops": "2",
    "outer_wall_speed": "200",
    "inner_wall_speed": "120",
    "sparse_infill_speed": "150",
    "internal_solid_infill_speed": "150",
    "initial_layer_speed": "50",
    "initial_layer_infill_speed": "105",
}
# Bambu Studio's own value when a preset does not name the setting.
STUDIO_DEFAULTS = {
    "internal_solid_infill_pattern": "zig-zag",
    "wall_sequence": "inner wall/outer wall",
    "brim_type": "auto_brim",
    "print_flow_ratio": "1",
}


@functools.cache
def _template(printer: str, nozzle_mm: float, material: str) -> dict:
    profiles = json.loads((DATA / "profiles.json").read_text(encoding="utf-8"))
    key = f"{printer}-{nozzle_mm}-{material}"
    if key not in profiles:
        raise ValueError(f"No {material} preset for {printer} with a {nozzle_mm} mm nozzle")
    return profiles[key]


def bed_size_mm(machine: dict) -> tuple[float, float]:
    """Width and depth of the plate; its front left corner is (0, 0).

    The H2D's right nozzle, the one used here, cannot reach the leftmost
    25 mm, so a centred print must be at most 300 mm wide there.
    """
    corners = [tuple(float(v) for v in p.split("x")) for p in machine["printable_area"]]
    return max(x for x, _ in corners), max(y for _, y in corners)


def _rgb(colour: str) -> tuple[int, int, int]:
    return int(colour[1:3], 16), int(colour[3:5], 16), int(colour[5:7], 16)


@functools.cache
def _measured_purges() -> tuple[list[str], dict[tuple[str, str], float]]:
    lines = (DATA / "flush_data_dual_standard.txt").read_text(encoding="utf-8").splitlines()
    rows = [line.split() for line in lines[3:] if line.strip()]
    return lines[1].split(), {(a, b): float(v) for a, b, v in rows}


@functools.cache
def _near_colour(colour: str) -> str | None:
    """The first measured colour within a CIEDE2000 difference of 5."""
    import numpy as np
    from skimage.color import deltaE_ciede2000, rgb2lab

    known, _ = _measured_purges()
    labs = rgb2lab(np.array([_rgb(c) for c in [colour, *known]], dtype=float)[None] / 255.0)[0]
    close = np.flatnonzero(deltaE_ciede2000(labs[1:], labs[:1]) <= 5.0)
    return known[int(close[0])] if len(close) else None


def _purge_formula(src: str, dst: str) -> int:
    """Bambu's purge volume from two colours, before the nozzle's own volume is added."""
    def polar(rgb: tuple[float, float, float]) -> tuple[float, float, float]:
        r, g, b = rgb
        top, delta = max(rgb), max(rgb) - min(rgb)
        if delta < 0.001:
            hue = 0.0
        elif top == r:
            hue = 60 * math.fmod((g - b) / delta, 6)
        elif top == g:
            hue = 60 * ((b - r) / delta + 2)
        else:
            hue = 60 * ((r - g) / delta + 4)
        return math.cos(math.radians(hue)) * delta, math.sin(math.radians(hue)) * delta, top

    a, b = (tuple(v / 255 for v in _rgb(c)) for c in (src, dst))
    (ax, ay, a_top), (bx, by, b_top) = polar(a), polar(b)
    colour = min(1.2, math.hypot(ax - bx, ay - by))
    light_a, light_b = (0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2] for c in (a, b))
    if light_b >= light_a:
        light = (light_b - light_a) ** 0.7 * 560
    else:
        light = (light_a - light_b) * 80
        colour = min(0.67 * b_top + 0.33 * a_top, colour)
    colour *= 230
    # Third side of a triangle whose other two sides meet at 120 degrees. The
    # small term keeps 80.0 from truncating to 79; the slicer uses 32-bit floats.
    return int(max(60.0, math.sqrt(colour**2 + light**2 + colour * light)) + 1e-3)


def purge_volume(src: str, dst: str, dataset: int, nozzle_volume: int) -> int:
    """Purge volume (mm3) for a change from colour `src` to `dst`.

    The method is Bambu Studio's, read from OrcaSlicer 2.5.1
    (libslic3r/FlushVolCalc.cpp and FlushVolPredictor.cpp): a formula on the
    two colours plus the filament left in the nozzle. Printers of the H2
    generation (`nozzle_flush_dataset` 1) use a measured value instead when both
    colours are close to measured ones, and purge 1.3 times the formula into black.
    OrcaSlicer also has measured values for the other printers (dataset 0).
    They are not used: they do not reproduce the volumes Bambu Studio saved in
    the dataset files, and the formula does.
    """
    if dataset not in (0, 1):
        raise ValueError(f"unsupported purge data set {dataset}; supported: 0, 1")
    volume = _purge_formula(src, dst)
    if dataset == 1:
        measured = _measured_purges()[1].get((_near_colour(src), _near_colour(dst)))
        if measured is not None:
            return int(measured)
        # FlushVolCalc's dataset fallback passes byte channels directly
        # to both luminance comparisons, unlike its normalized RGB formula.
        def luminance(colour: str) -> float:
            r, g, b = _rgb(colour)
            return 0.3 * r + 0.59 * g + 0.11 * b

        if luminance(src) > 180 / 255 and luminance(dst) < 75 / 255:
            volume *= 1.3
    return int(volume + nozzle_volume)


def _purge_matrix(colours: list[str], machine: dict, filament: dict) -> list[str]:
    """n x n volumes, row = from, column = to; one such block per nozzle, in nozzle order."""
    volumes = []
    for nozzle in range(len(machine["nozzle_diameter"])):
        at = machine["printer_extruder_id"].index(str(nozzle + 1))  # this nozzle's standard-flow entry
        cut_mm = 0
        if filament["filament_long_retractions_when_cut"][0] == "1":
            pulled = filament["filament_retraction_distances_when_cut"][0]
            cut_mm = int(float(machine["retraction_distances_when_cut"][at] if pulled == "nil" else pulled))
        left = int(int(float(machine["nozzle_volume"][at])) - math.pi * 1.75**2 / 4 * cut_mm)
        dataset = int(machine["nozzle_flush_dataset"][at])
        volumes += [0 if i == j else purge_volume(a, b, dataset, left)
                    for i, a in enumerate(colours) for j, b in enumerate(colours)]
    return [str(v) for v in volumes]


def mm(value: float) -> str:
    return f"{value:.6f}".rstrip("0").rstrip(".")


def load_project_settings(printer: str, nozzle_mm: float, material: str, colours: list[str],
                          layer_mm: float) -> dict:
    """Studio settings for a single material family in 3MF filament order.

    `layer_mm` must be the thinnest planned layer: the slicer looks up the next
    layer's height up to half of it above the last layer, so a larger value can
    skip a thin layer.
    """
    template = _template(printer, nozzle_mm, material)
    machine, process, filament, presets = (template[k] for k in ("machine", "process", "filament", "presets"))
    highest = min(float(v) for v in machine["max_layer_height"])
    if not 0 < layer_mm <= highest:
        raise ValueError(f"layer height {layer_mm} mm; supported: above 0, up to {highest} mm with a {nozzle_mm} mm nozzle")

    changes = {**PROCESS, **(PROCESS_04 if nozzle_mm == 0.4 else {}),
               "layer_height": mm(layer_mm)}
    preset = {**STUDIO_DEFAULTS, **process}
    changes = {k: [v] * len(preset[k]) if isinstance(preset.get(k), list) else v for k, v in changes.items()}
    changed = sorted(k for k, v in changes.items() if preset.get(k) != v)

    # The project's own minimum must allow its layers.
    lowest = [mm(min(float(v), layer_mm)) for v in machine["min_layer_height"]]
    machine_changed = "min_layer_height" if lowest != machine["min_layer_height"] else ""

    n, nozzles = len(colours), len(machine["nozzle_diameter"])
    settings = {
        **machine, "min_layer_height": lowest, **process, **changes,
        **{k: v * n if isinstance(v, list) else v for k, v in filament.items()},
        "name": "project_settings",
        "from": "project",
        "version": template["source"]["profile_version"],
        "printer_settings_id": presets["machine"],
        "print_settings_id": presets["process"],
        "filament_settings_id": [presets["filament"]] * n,
        "print_compatible_printers": [presets["machine"]],
        "different_settings_to_system": [";".join(changed)] + [""] * n + [machine_changed],
        "filament_ids": [FILAMENT_IDS[material]] * n,
        "filament_colour": colours,
        "default_filament_colour": [""] * n,
        "filament_self_index": [str(i + 1) for i in range(n) for _ in filament["filament_extruder_variant"]],
        "nozzle_volume_type": ["Standard"] * nozzles,
        # Every filament goes to one nozzle: the main one, which is the right one on the H2D.
        "filament_map_mode": "Manual" if nozzles > 1 else "Auto For Flush",
        "filament_map": [machine["master_extruder_id"]] * n,
        "flush_volumes_matrix": _purge_matrix(colours, machine, filament),
        "flush_volumes_vector": ["140"] * (2 * n),
        "flush_multiplier": ["1"] * nozzles,
        "flush_into_infill": "0",
        "flush_into_objects": "0",
        "curr_bed_type": "Textured PEI Plate",
        "use_relative_e_distances": "1",
    }
    return dict(sorted(settings.items()))
