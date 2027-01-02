"""Check OrcaSlicer's layer, material and process records against the exported plan."""

import itertools
import json
import math
import re
from pathlib import Path
from zipfile import ZipFile

from .bambu_profiles import bed_size_mm


def verify(project_3mf: Path, gcode: Path, plan: dict) -> dict:
    with ZipFile(project_3mf) as project:
        settings = json.loads(project.read("Metadata/project_settings.config"))
    expected = {
        "printer_settings_id": plan["printer_profile"],
        "print_settings_id": plan["process_profile"],
        "curr_bed_type": plan["build_plate"],
        "filament_colour": ";".join(plan["colors"]),
        "filament_type": ";".join([plan["material"]] * len(plan["colors"])),
        "filament_map": ",".join(settings["filament_map"]),
        "nozzle_diameter": str(plan["nozzle_mm"]),
        "layer_height": settings["layer_height"],
        **plan["process_overrides"],
    }
    for key in ("nozzle_temperature", plan["temperature_key"]):
        for setting in (key, key + "_initial_layer"):
            # Studio can repeat a value per nozzle type. The slicer reports
            # one value per filament, all using the same profile.
            values = settings[setting]
            if len(set(values)) != 1:
                raise ValueError(f"Ambiguous temperatures for {setting}")
            expected[setting] = ",".join([values[0]] * len(plan["colors"]))
    actual = {}
    changes = []
    slot = top = None
    count = conditional_depth = 0
    model = printed = selected = relative = relative_e = False
    pending = bed = nozzle = None
    x = y = z = None
    left = front = math.inf
    right = back = -math.inf
    retracted = {}
    heights = plan["layer_heights_mm"]
    tops = [round(top, 6) for top in itertools.accumulate(heights)]
    with gcode.open(encoding="utf-8") as lines:
        for line in lines:
            line = line.lstrip()
            # Optional firmware branches cannot prove a layer or tool selection.
            command = line.partition(";")[0].split(maxsplit=1)
            if command and command[0] == "M622":
                conditional_depth += 1
            elif command and command[0] == "M623":
                conditional_depth -= 1
                if conditional_depth < 0:
                    raise ValueError("Unexpected end of conditional commands")
            if conditional_depth and command:
                # Camera routines can move the head. Require absolute moves
                # to restore affected axes before counting any deposition.
                op = command[0]
                if op in ("G0", "G1", "G92"):
                    args = command[1] if len(command) > 1 else ""
                    if count and re.search(r"E[+]?[.0-9]", args) and op != "G92":
                        raise ValueError("Conditional extrusion")
                    if "X" in args:
                        x = None
                    if "Y" in args:
                        y = None
                    if "Z" in args:
                        z = None
                elif op in ("M104", "M109"):
                    nozzle = None
                elif op in ("M140", "M190"):
                    bed = None
                elif op == "G91":
                    relative = True
                    x = y = z = None
                elif op == "M82":
                    relative_e = False
                elif op in ("G2", "G3", "M621") or re.match(r"(?:T\d{1,3}\b|M620\s+S)", line):
                    raise ValueError("Conditional change to print settings")
            if conditional_depth:
                continue
            if line.startswith("; Z_HEIGHT:"):
                top = float(line.partition(":")[2])
            elif line.startswith("; LAYER_HEIGHT:"):
                height = float(line.partition(":")[2])
                if (top is None or count == len(heights) or not math.isclose(top, tops[count], abs_tol=0.001)
                        or not math.isclose(height, heights[count], abs_tol=0.001)):
                    raise ValueError("Sliced layer heights differ from the project")
                if count and not printed:
                    raise ValueError("Sliced layer has no model features")
                if not count and slot != plan["start_slot"]:
                    raise ValueError("Missing initial AMS slot selection")
                # A layer can go on with the last layer's feature without naming it.
                printed = False
                count += 1
                top = None
            elif line.startswith(("M620 S", "M621 S")):
                match = re.match(r"M62([01]) S(\d+)A?\b", line)
                if not match:
                    continue
                if int(match[2]) >= 255:  # An unload is normal after the final layer.
                    if pending is not None:
                        raise ValueError("Unload interrupted AMS selection")
                    slot = None
                    continue
                new = int(match[2]) + 1
                if match[1] == "0":
                    if pending is not None or printed:
                        raise ValueError("Unexpected AMS selection")
                    pending, selected = new, False
                else:
                    if pending != new or not selected:
                        raise ValueError("Incomplete AMS selection")
                    pending = None
                    if count and slot != new:
                        changes.append({"top_z_mm": tops[count - 1], "slot": new})
                    slot = new
            elif line.startswith("T"):
                tool = re.match(r"T(\d+)\b", line)
                if tool and int(tool[1]) in (255, 65535, 65279):
                    if pending is not None:
                        raise ValueError("Unload interrupted AMS selection")
                    slot = None
                elif tool and int(tool[1]) < 255:
                    if int(tool[1]) + 1 != pending:
                        raise ValueError("Tool selection disagrees with the AMS slot")
                    selected = True
            elif line.startswith("; FEATURE:"):
                model = count > 0 and line.strip() != "; FEATURE: Custom"
                if re.search(r"support|tower|brim|skirt|raft", line, re.I):
                    raise ValueError("Unexpected support, tower or bed adhesion feature")
            elif line.startswith(("M140 ", "M190 ", "M104 ", "M109 ")):
                target = re.search(r"\sS([0-9.]+)", line.partition(";")[0])
                if target:
                    if line.startswith(("M140 ", "M190 ")):
                        bed = float(target[1])
                    else:
                        nozzle = float(target[1])
            elif line.partition(";")[0].strip() in ("G90", "G91", "M82", "M83"):
                if line.startswith("G"):
                    relative = line.startswith("G91")
                else:
                    relative_e = line.startswith("M83")
            elif line.startswith(("G0 ", "G1 ", "G2 ", "G3 ", "G92 ")):
                if model and command[0] in ("G2", "G3"):
                    raise ValueError("Unexpected arc with arc fitting disabled")
                words = {k: float(v) for k, v in re.findall(r"([XYZE])(-?[0-9.]+)", line.partition(";")[0])}
                if line.startswith("G92 "):
                    if words.keys() & {"X", "Y", "Z"}:
                        raise ValueError("Unexpected spatial coordinate reset")
                    continue
                old = x, y
                x, y, z = (words[a] + (v if relative and v is not None else 0)
                           if a in words else v for a, v in zip("XYZ", (x, y, z)))
                # Restoring previously retracted material adds nothing to the layer.
                delta = words.get("E", 0) - retracted.get(slot, 0)
                retracted[slot] = max(0, -delta)
                if not model or delta <= 1e-8 or old == (x, y):
                    continue
                if slot is None or pending is not None or not relative_e or relative:
                    raise ValueError("Unexpected tool or motion mode during model extrusion")
                if z is None or not math.isclose(z, tops[count - 1], abs_tol=0.001):
                    raise ValueError("Model extrusion is at the wrong height")
                if None in (*old, x, y):
                    raise ValueError("Unknown model extrusion position")
                left, right = min(left, old[0], x), max(right, old[0], x)
                front, back = min(front, old[1], y), max(back, old[1], y)
                suffix = "_initial_layer" if count == 1 else ""
                if bed != float(settings[plan["temperature_key"] + suffix][0]) or nozzle != float(
                        settings["nozzle_temperature" + suffix][0]):
                    raise ValueError("Unexpected model extrusion temperature")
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
    if conditional_depth or not printed or count != len(heights) or top is not None:
        raise ValueError("Sliced layer count differs from the project")
    if pending is not None or changes != plan["swaps"]:
        raise ValueError("Sliced AMS changes differ from the project")
    # Paths follow bead centres. The slicer can also inset the first layer
    # to compensate for spreading and subtracts the nozzle offset.
    inset = float(settings["initial_layer_line_width"]) / 2 + float(settings["elefant_foot_compensation"])
    offsets = map(float, settings["extruder_offset"][0].lower().split("x"))
    axes = zip(((left, right), (front, back)), bed_size_mm(settings), plan["size_mm"], offsets, strict=True)
    for (low, high), bed, size, offset in axes:
        if max(abs(low + offset - (bed - size) / 2), abs(high + offset - (bed + size) / 2)) > inset + 0.02:
            raise ValueError("Sliced footprint differs from the centred picture")
    if "filament_settings_id" not in actual:
        raise ValueError("Missing filament profiles")
    for key, value in expected.items():
        # Some printer settings are repeated once per installed nozzle.
        if actual.get(key) != value and set(actual.get(key, "").split(",")) != {value}:
            raise ValueError(f"Sliced setting differs from the project: {key}")
    return {"ok": True, "layers": count, "filament_changes": len(changes)}
