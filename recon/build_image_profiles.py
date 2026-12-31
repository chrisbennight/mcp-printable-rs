"""Resolve the slicer's Bambu presets into self-contained project settings at build time."""

import json
import sys
from pathlib import Path

# The process name is shared across some printers. Filament compatibility
# depends on the specific machine and nozzle, even for a shared process.
PROCESS_NAMES = {
    "A1": "A1", "A1 mini": "A1M", "P1P": "P1P", "P1S": "X1C",
    "P2S": "P2S", "X1 Carbon": "X1C", "X1E": "X1C", "H2S": "H2S", "H2D": "H2D",
}

# Preset bookkeeping, and settings that only OrcaSlicer has.
DROP = {
    "type", "name", "from", "instantiation", "inherits", "include", "setting_id", "use_3mf", "description",
    "compatible_printers", "compatible_printers_condition", "compatible_prints", "compatible_prints_condition",
    "filament_id", "printer_settings_id", "print_settings_id", "filament_settings_id", "url", "renamed_from",
    "initial_layer_infill_line_width", "layer_time_smoothing", "layer_time_smoothing_threshold",
    "wall_infill_order", "extruder_height_gap", "farthest_point_timelapse",
    "filament_ingredients_safe", "filament_emission_safe", "filament_contact_safe",
}
RENAME = {
    "filament_long_retractions_when_ec": "long_retractions_when_ec",
    "filament_retraction_distances_when_ec": "retraction_distances_when_ec",
}


# OrcaSlicer stores these per filament and nozzle type; Bambu Studio stores one per filament.
ONE_PER_FILAMENT = {"fan_min_speed", "fan_max_speed", "additional_cooling_fan_speed"}


def set_filament_lengths(templates: list[dict]) -> None:
    """Give every filament setting its Bambu Studio length for one filament.

    Settings that depend on the nozzle type (standard, high flow) get one
    value per nozzle type, repeating a value published only once; the rest
    keep their published length, so N filaments are the list repeated N times.
    """
    def count(t: dict) -> int:
        return len(t["filament"]["filament_extruder_variant"])

    per_type = {
        key for t in templates if count(t) > 1 for key, value in t["filament"].items()
        if isinstance(value, list) and len(value) == count(t)
        and key not in ONE_PER_FILAMENT and "_drying_" not in key
    }
    for t in templates:
        for key, value in t["filament"].items():
            if key in ONE_PER_FILAMENT:
                if len(set(value)) != 1:
                    raise ValueError(f"{t['presets']['filament']}: {key} differs by nozzle type")
                t["filament"][key] = value[:1]
            elif key in per_type and len(value) != count(t):
                if len(value) != 1:
                    raise ValueError(f"{t['presets']['filament']}: {key} has {len(value)} values")
                t["filament"][key] = value * count(t)


def load_index(root: Path) -> dict[tuple[str, str], dict]:
    index = {}
    for path in sorted(root.rglob("*.json")):
        data = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "name" in data and "type" in data:
            index[(data["type"], data["name"])] = data
    return index


def resolve(index: dict, kind: str, name: str) -> dict:
    """One preset with its parents applied first, then its includes, then itself."""
    data = index[(kind, name)]
    out = resolve(index, kind, data["inherits"]) if data.get("inherits") else {}
    for inc in data.get("include", []):
        out.update({k: v for k, v in index[(kind, inc)].items() if k not in DROP})
    out.update(data)
    return out


def to_studio(settings: dict) -> dict:
    out = {}
    for key, value in settings.items():
        if key == "only_one_wall_top":
            key, value = "top_one_wall_type", "all top" if value == "1" else "not apply"
        elif key == "reduce_infill_retraction":
            if value != "1":
                raise ValueError("reduce_infill_retraction is off: no known Bambu Studio equivalent")
            key, value = "reduce_infill_retraction_mode", "Auto"
        elif key == "best_object_pos":
            value = value.replace("x", ",")
        elif key == "extruder_offset":
            value = [v.lower() for v in value]  # one P2S profile has "0X0"
        elif key == "enable_long_retraction_when_cut" and isinstance(value, list):
            value = value[0]
        if key not in DROP:
            out[RENAME.get(key, key)] = value
    return dict(sorted(out.items()))


def build(profiles: Path, output: Path) -> None:
    index = load_index(profiles / "BBL")
    version = json.loads((profiles / "BBL.json").read_text(encoding="utf-8"))["version"]
    templates = {}
    for printer, short in PROCESS_NAMES.items():
        quality = "Extra Fine" if printer == "H2D" else "High Quality"
        for nozzle in (0.4, 0.2):
            machine = f"Bambu Lab {printer} {nozzle} nozzle"
            process = f"0.08mm {quality} @BBL {short}" + (" 0.2 nozzle" if nozzle == 0.2 else "")
            process_settings = resolve(index, "process", process)
            if machine not in process_settings["compatible_printers"]:
                raise ValueError(f"{process} is not published for {machine}")
            for material, preset in (("PLA", "Bambu PLA Basic"), ("PETG", "Bambu PETG HF")):
                matches = [resolve(index, kind, name) for kind, name in index
                           if kind == "filament" and name.startswith(preset + " @BBL ")]
                compatible = [f for f in matches if machine in f["compatible_printers"]]
                if len(compatible) != 1 or compatible[0]["filament_type"] != [material]:
                    raise ValueError(f"Expected one {preset} profile for {machine}")
                filament = compatible[0]
                templates[f"{printer}-{nozzle}-{material}"] = {
                    "source": {"profile_version": version},
                    "presets": {"machine": machine, "process": process, "filament": filament["name"]},
                    "machine": to_studio(resolve(index, "machine", machine)),
                    "process": to_studio(process_settings),
                    "filament": to_studio(filament),
                }
    set_filament_lengths(list(templates.values()))
    output.mkdir(parents=True, exist_ok=True)
    (output / "profiles.json").write_text(json.dumps(templates), encoding="utf-8")
    name = "flush_data_dual_standard.txt"
    (output / name).write_bytes((profiles / name).read_bytes())


if __name__ == "__main__":
    build(Path(sys.argv[1]), Path(sys.argv[2]))
