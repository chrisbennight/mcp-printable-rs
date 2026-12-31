"""Check OrcaSlicer's layer, material and process records against the exported plan."""

import json
import math
import re
from pathlib import Path
from zipfile import ZipFile


def verify(project_3mf: Path, gcode: Path, plan: dict) -> dict:
    with ZipFile(project_3mf) as project:
        settings = json.loads(project.read("Metadata/project_settings.config"))
    expected = {
        "printer_settings_id": plan["printer_profile"],
        "print_settings_id": plan["process_profile"],
        "curr_bed_type": plan["build_plate"],
        "filament_colour": ";".join(plan["colors"]),
        "filament_map": ",".join(settings["filament_map"]),
        "nozzle_diameter": str(plan["nozzle_mm"]),
        "layer_height": str(plan["layer_mm"]),
        **plan["process_overrides"],
    }
    for key in ("nozzle_temperature", plan["temperature_key"]):
        for setting in (key, key + "_initial_layer"):
            # Studio can repeat a value per nozzle type. The slicer reports
            # one value per filament, all using the same PLA profile.
            values = settings[setting]
            if len(set(values)) != 1:
                raise ValueError(f"Ambiguous PLA temperatures for {setting}")
            expected[setting] = ",".join([values[0]] * len(plan["colors"]))
    actual = {}
    changes = []
    slot = top = None
    count = 0
    model = printed = awaiting_tool = False
    first, step = plan["first_layer_mm"], plan["layer_mm"]
    with gcode.open(encoding="utf-8") as lines:
        for line in lines:
            line = line.lstrip()
            if line.startswith("; Z_HEIGHT:"):
                top = float(line.partition(":")[2])
            elif line.startswith("; LAYER_HEIGHT:"):
                height = float(line.partition(":")[2])
                if (top is None or not math.isclose(top, first + count * step, abs_tol=0.001)
                        or not math.isclose(height, step if count else first, abs_tol=0.001)):
                    raise ValueError("Sliced layer heights differ from the project")
                if count and not printed:
                    raise ValueError("Sliced layer has no model features")
                if not count and slot != plan["start_slot"]:
                    raise ValueError("Missing initial AMS slot selection")
                model = printed = False
                count += 1
                top = None
            elif line.startswith("M620 S"):
                match = re.match(r"M620 S(\d+)A?\b", line)
                if match and int(match[1]) < 255:  # Larger values are unload commands.
                    new = int(match[1]) + 1
                    if slot != new:
                        if printed:
                            raise ValueError("AMS changed after the layer started printing")
                        if count:
                            awaiting_tool = True
                            changes.append({"top_z_mm": round(first + (count - 1) * step, 6), "slot": new})
                        elif new != plan["start_slot"]:
                            raise ValueError("Unexpected starting AMS slot")
                        slot = new
            elif line.startswith("T"):
                tool = re.match(r"T(\d+)\b", line)
                if tool and int(tool[1]) < 255:
                    if int(tool[1]) + 1 != slot:
                        raise ValueError("Tool selection disagrees with the AMS slot")
                    awaiting_tool = False
            elif line.startswith("; FEATURE:"):
                model = count > 0 and line.strip() != "; FEATURE: Custom"
                if re.search(r"support|tower|brim|skirt|raft", line, re.I):
                    raise ValueError("Unexpected support, tower or bed adhesion feature")
            elif model and not printed and line.startswith(("G1 ", "G2 ", "G3 ")):
                # Orca uses relative extrusion. Ignore stationary priming and travel.
                fields = line.partition(";")[0].split()[1:]
                if any(f.startswith(("X", "Y")) for f in fields) and any(
                        f.startswith("E") and float(f[1:]) > 0 for f in fields):
                    if awaiting_tool:
                        raise ValueError("Missing tool selection after an AMS change")
                    printed = True
            elif line.startswith("; "):
                key, _, value = line[2:].partition(" = ")
                if key in expected:
                    actual[key] = value.strip()
                elif key == "filament_settings_id":
                    profiles = [v.strip('"') for v in value.strip().split(";")]
                    if profiles != [plan["filament_profile"]] * len(plan["colors"]):
                        raise ValueError("Sliced filament profiles differ from the project")
                    actual[key] = profiles
    if not printed or count != plan["layers"] or top is not None:
        raise ValueError("Sliced layer count differs from the project")
    if slot is None or changes != plan["swaps"]:
        raise ValueError("Sliced AMS changes differ from the project")
    if "filament_settings_id" not in actual:
        raise ValueError("Missing filament profiles")
    for key, value in expected.items():
        # Some printer settings are repeated once per installed nozzle.
        if actual.get(key) != value and set(actual.get(key, "").split(",")) != {value}:
            raise ValueError(f"Sliced setting differs from the project: {key}")
    return {"ok": True, "layers": count, "filament_changes": len(changes)}
