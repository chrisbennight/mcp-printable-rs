"""Software-only native slicing fixtures. These profiles must never be printed."""

import json
import math
from pathlib import Path
import re
import shutil


PRINTER = "Printable software fixture (no physical printer)"
LINEAR_PRINTER = "Printable linear Type 1 fixture (no physical printer)"
PROCESS = "Printable software fixture process"
PLA = "Printable software fixture PLA"
PETG = "Printable software fixture PETG"


def extruded_fixture(destination, kind):
    """Write original, closed software-test geometry in millimetres.

    The bridge has an accessible 12 mm underside; the relief has two 1 mm
    ridges separated by 4 mm. The flat fitting face remains 20 by 10 mm.
    """
    polygons = {
        "bridge": [(0, 0), (4, 0), (4, 4), (16, 4), (16, 0), (20, 0), (20, 6), (0, 6)],
        "relief": [(0, 0), (20, 0), (20, 1), (14, 1), (14, 1.6), (13, 1.6),
                   (13, 1), (9, 1), (9, 1.6), (8, 1.6), (8, 1), (0, 1)],
        "flat": [(0, 0), (20, 0), (20, 2), (0, 2)],
    }
    polygon = polygons[kind]
    indices = list(range(len(polygon)))
    caps = []

    def side(a, b, c):
        return ((b[0] - a[0]) * (c[1] - a[1])
                - (b[1] - a[1]) * (c[0] - a[0]))

    while len(indices) > 3:
        for offset, b in enumerate(indices):
            a, c = indices[offset - 1], indices[(offset + 1) % len(indices)]
            if side(polygon[a], polygon[b], polygon[c]) <= 0:
                continue
            if any(all(side(polygon[x], polygon[y], polygon[p]) >= 0
                       for x, y in ((a, b), (b, c), (c, a)))
                   for p in indices if p not in (a, b, c)):
                continue
            caps.append((a, b, c))
            indices.pop(offset)
            break
        else:
            raise AssertionError("fixture polygon cannot be triangulated")
    caps.append(tuple(indices))
    count = len(polygon)
    vertices = [(x, y, z) for y in (0, 10) for x, z in polygon]
    triangles = list(caps) + [tuple(index + count for index in reversed(face)) for face in caps]
    for a in range(count):
        b = (a + 1) % count
        triangles.extend(((a, a + count, b + count), (a, b + count, b)))
    lines = ["solid printable_software_fixture"]
    for face in triangles:
        lines.extend(("facet normal 0 0 0", "outer loop"))
        lines.extend("vertex " + " ".join(map(str, vertices[index])) for index in face)
        lines.extend(("endloop", "endfacet"))
    lines.append("endsolid printable_software_fixture")
    Path(destination).write_text("\n".join(lines) + "\n")
    return {"kind": kind, "bounds_mm": {"min": [0, 0, 0], "max": [20, 10, max(z for _, z in polygon)]},
            "triangles": len(triangles), "physical_result": "not_observed"}


def create_software_profiles(packaged_root, destination):
    """Retain the BBL tower algorithm while replacing unmodeled firmware scripts.

    The temporary child profiles make coordinate/path assertions possible without
    treating proprietary firmware macros as simulated motion. Native production
    profiles and public G-code override restrictions are unchanged.
    """
    packaged_root = Path(packaged_root)
    destination = Path(destination)
    shutil.copytree(packaged_root, destination)
    library = packaged_root.parent / "OrcaFilamentLibrary"
    if library.is_dir():
        shutil.copytree(library, destination.parent / "OrcaFilamentLibrary")

    def write(category, name, parent, settings):
        data = {"type": {"machine": "machine", "process": "process", "filament": "filament"}[category],
                "name": name, "inherits": parent, "from": "user", "instantiation": "true",
                "description": "Software regression fixture; never send its output to a printer.",
                **settings}
        (destination / category / f"{name}.json").write_text(json.dumps(data))

    machine = {
        "machine_start_gcode": "; software fixture, never print\nG90\nM83\nT[initial_extruder]\nG92 E0\nG1 X0 Y0 Z0 F1200\n",
        "machine_end_gcode": "; software fixture end\nM400\n",
        "change_filament_gcode": "T[next_extruder]\nG92 E0\nG1 X[x_after_toolchange] Y[y_after_toolchange] Z[z_after_toolchange] F1200\n",
        "before_layer_change_gcode": "", "layer_change_gcode": "G92 E0\n", "time_lapse_gcode": "",
        "change_extrusion_role_gcode": "", "printing_by_object_gcode": "",
        "wrapping_detection_gcode": "", "file_start_gcode": "",
        "use_relative_e_distances": "1",
        "z_hop_types": ["Normal Lift"],
    }
    write("machine", PRINTER, "Bambu Lab X1 Carbon 0.4 nozzle", machine)
    write("machine", LINEAR_PRINTER, "Bambu Lab X1 Carbon 0.4 nozzle", {
        **machine, "printer_model": "Printable synthetic Type 1",
    })
    write("process", PROCESS, "0.20mm Standard @BBL X1C", {
        "compatible_printers": [PRINTER, LINEAR_PRINTER], "process_change_extrusion_role_gcode": "",
        "wipe_tower_type": "type1", "enable_arc_fitting": "0", "scan_first_layer": "0",
    })
    for name, parent in [(PLA, "Bambu PLA Basic @BBL X1C"),
                         (PETG, "Bambu PETG HF @BBL X1C")]:
        write("filament", name, parent, {
            "compatible_printers": [PRINTER, LINEAR_PRINTER], "filament_start_gcode": ["; software fixture material"],
            "filament_end_gcode": [""], "filament_change_extrusion_role_gcode": [""],
            "filament_z_hop_types": ["Normal Lift"],
        })
    return {"printer": PRINTER, "linear_printer": LINEAR_PRINTER, "process": PROCESS, "pla": PLA, "petg": PETG}


def linear_deposition_paths(gcode, *, descents=None):
    """Measure nominal linear paths in the minimal-script native fixture only.

    This independent test oracle does not simulate firmware or serve public
    requests. Width/height envelopes and physical clearance are separate checks.
    """
    position = [None, None, None]
    relative = False
    relative_e = True
    extrusion = 0.0
    feature = None
    material = None
    changes = []
    paths = []
    retracted = {}
    for number, line in enumerate(gcode.splitlines(), start=1):
        if line.startswith(("; FEATURE:", ";TYPE:")):
            feature = line.split(":", 1)[1].strip()
        words = line.split(";", 1)[0].split()
        if not words:
            continue
        command = words[0]
        if re.fullmatch(r"T\d+", command):
            material = int(command[1:])
            if material in (0, 1):
                changes.append((number, material))
            continue
        if command in ("G90", "G91"):
            relative = command == "G91"
            continue
        if command in ("M82", "M83"):
            relative_e = command == "M83"
            continue
        if command not in ("G0", "G1", "G00", "G01", "G92"):
            continue
        values = {word[0]: float(word[1:]) for word in words[1:]
                  if word[0] in "XYZE"}
        if command == "G92":
            assert not any(axis in values for axis in "XYZ"), "fixture unexpectedly resets its coordinate frame"
            extrusion = values.get("E", extrusion)
            continue
        before = list(position)
        for index, axis in enumerate("XYZ"):
            if axis in values:
                position[index] = ((position[index] + values[axis] if position[index] is not None else None)
                                   if relative else values[axis])
        amount = 0.0
        if "E" in values:
            amount = values["E"] if relative_e else values["E"] - extrusion
            extrusion = extrusion + values["E"] if relative_e else values["E"]
        debt = retracted.get(material, 0.0)
        if amount < 0:
            retracted[material] = debt - amount
        else:
            restored = min(amount, debt)
            retracted[material] = debt - restored
            amount -= restored
        if any(value is None for value in before + position) or before == position:
            continue
        if amount > 0 or (descents is not None and before[2] > position[2]):
            path = {"line": number, "material": material, "feature": feature,
                    "from_mm": before, "to_mm": list(position)}
            if amount > 0:
                paths.append(path)
            else:
                descents.append(path)
    return paths, changes


def object_material_assignments(gcode, objects):
    """Bind deposition to disjoint, known fixture boxes and expected material slots."""
    paths, _ = linear_deposition_paths(gcode)
    assignments = {}
    for obj in objects:
        bounds = obj["bounds_mm"]
        selected = [path for path in paths
                    if path["feature"] not in ("Prime tower", "Wipe tower")
                    and all(bounds["min"][axis] - 0.03 <= point[axis] <= bounds["max"][axis] + 0.03
                            for point in (path["from_mm"], path["to_mm"]) for axis in range(3))]
        assert len(selected) >= 4, ("fixture object has no measured model deposition", obj)
        materials = {path["material"] for path in selected}
        assert materials == {obj["material"]}, ("native object material assignment changed", obj, materials)
        assignments[str(obj["object"])] = sorted(materials)
    return assignments


# A round post painted like a head: which filament each named part is given.
PAINTED_PARTS = {"skin": 1, "hair": 2, "lips": 3, "eyes": 4, "iris": 5, "base": 6}
POST_RADIUS_MM, POST_TOP_MM, POST_PLINTH_MM = 20.0, 50.0, 5.0


def painted_part(turn_mm, height_mm, margin_mm=0.0):
    """The part at a place on the post, by distance around it from the front and
    height on it, or None within `margin_mm` of a border between parts."""
    def ring(centre, radius):
        gap = math.hypot(abs(turn_mm) - centre[0], height_mm - centre[1]) - radius
        return None if abs(gap) < margin_mm else gap < 0

    if height_mm < 0:
        return "base" if height_mm < -margin_mm else None
    if abs(height_mm - 36) < margin_mm or height_mm < margin_mm:
        return None
    if height_mm > 36:
        return "hair"
    for part, centre, radius in (("iris", (9, 26), 2.5), ("eyes", (9, 26), 5.5), ("lips", (0, 12), 5)):
        inside = ring(centre, radius)
        if inside is None:
            return None
        if inside:
            return part
    return "skin"


def painted_post_request():
    """What the geometry worker needs to build the post, open below, on a plinth."""
    around, rows = 126, 60
    vertices, labels = [], []
    for row in range(rows):
        height = row * 38 / 43 if row < 44 else 38 + 12 * math.sin((row - 43) / 17 * math.pi / 2)
        radius = POST_RADIUS_MM * math.sqrt(max(0, 1 - (max(0, height - 38) / 12) ** 2))
        for step in range(around):
            turn = 2 * math.pi * step / around - math.pi
            vertices.append([radius * math.sin(turn), height, radius * math.cos(turn)])
            labels.append(PAINTED_PARTS[painted_part(POST_RADIUS_MM * turn, height)])
    vertices.append([0.0, POST_TOP_MM, 0.0])
    labels.append(PAINTED_PARTS["hair"])
    triangles = []
    for row in range(rows):
        for step in range(around):
            a, b = (row * around + at % around for at in (step, step + 1))
            if row == rows - 1:
                triangles.append([a, b, len(vertices) - 1])
            else:
                triangles.extend(([a, b, b + around], [a, b + around, a + around]))
    return {"vertices": vertices, "triangles": triangles, "height_mm": POST_TOP_MM + POST_PLINTH_MM,
            "edge_length_mm": 0.5, "max_triangles": 200000,
            "plinth": {"height_mm": POST_PLINTH_MM, "diameter_mm": 50.0},
            "parts": {"vertices": labels, "base": PAINTED_PARTS["base"]}}


def verify_painted_post(gcode, scale):
    """Every outer wall more than 1 mm from a border must be in its part's
    filament, and the whole print must use exactly the requested filaments."""
    paths, _ = linear_deposition_paths(gcode)
    used = {path["material"] + 1 for path in paths}
    walls = [path for path in paths if path["feature"] == "Outer wall"]
    foot = [path["to_mm"] for path in walls if path["to_mm"][2] < POST_PLINTH_MM / 2]
    assert foot, "the painted post has no walls"
    middle = [(min(point[axis] for point in foot) + max(point[axis] for point in foot)) / 2 for axis in (0, 1)]
    counts = {part: {} for part in PAINTED_PARTS}
    for path in walls:
        steps = max(1, math.ceil(math.dist(path["from_mm"], path["to_mm"]) / 0.5))
        for step in range(steps):
            x, y, z = (a + (b - a) * (step + 0.5) / steps for a, b in zip(path["from_mm"], path["to_mm"]))
            # The post's front faces -y on the plate.
            turn = math.atan2(x - middle[0], middle[1] - y)
            part = painted_part(POST_RADIUS_MM * turn, (z - POST_PLINTH_MM) / scale + POST_TOP_MM * (1 - 1 / scale), 1.0)
            if part is not None:
                filament = path["material"] + 1
                counts[part][filament] = counts[part].get(filament, 0) + 1
    print("NATIVE_PAINTED_PARTS", json.dumps({"filaments": sorted(used), "outer_wall_samples": counts}), flush=True)
    assert used == set(PAINTED_PARTS.values()), ("the print does not use exactly the requested filaments", used)
    for part, filament in PAINTED_PARTS.items():
        assert set(counts[part]) == {filament}, (f"the {part} is not printed in filament {filament}", counts[part])


def tower_paths(gcode):
    """Require real repeated changes and measure native prime-tower centerlines."""
    deposition, changes = linear_deposition_paths(gcode)
    paths = [path for path in deposition if path["feature"] in ("Prime tower", "Wipe tower")]
    assert len(changes) >= 8 and {material for _, material in changes} == {0, 1}, (
        "fixture did not generate repeated actual material changes", changes)
    assert len(paths) >= 8 and {path["material"] for path in paths} == {0, 1}, (
        "fixture did not generate prime-tower paths for both materials", len(paths),
        sorted({str(path["material"]) for path in paths}), changes)
    points = [point for path in paths for point in (path["from_mm"], path["to_mm"])]
    models = {}
    for material in (0, 1):
        walls = [point for path in deposition if path["feature"] == "Outer wall" and path["material"] == material
                 for point in (path["from_mm"], path["to_mm"])]
        assert walls, ("fixture material has no actual model outer-wall paths", material)
        models[str(material)] = {"minimum_mm": [min(point[axis] for point in walls) for axis in range(3)],
                                 "maximum_mm": [max(point[axis] for point in walls) for axis in range(3)]}
    return {"paths": paths, "toolchanges": changes,
            "minimum_mm": [min(point[axis] for point in points) for axis in range(3)],
            "maximum_mm": [max(point[axis] for point in points) for axis in range(3)],
            "model_outer_wall_centerline_bounds_mm": models}
