"""Native CadQuery work inside the dedicated, credential-free CAD container."""

import json
import math
from pathlib import Path
import runpy
import sys

import cadquery as cq
import numpy as np
from cadquery.occ_impl.assembly import toCAF
from OCP.Message import Message_ProgressRange
from OCP.Bnd import Bnd_Box
from OCP.BRepAdaptor import BRepAdaptor_Surface
from OCP.BRepBndLib import BRepBndLib
from OCP.BRepTopAdaptor import BRepTopAdaptor_FClass2d
from OCP.ElSLib import ElSLib
from OCP.gp import gp_Pnt, gp_Pnt2d
from OCP.TopAbs import TopAbs_OUT
from OCP.RWGltf import RWGltf_CafWriter
from OCP.RWMesh import RWMesh_CoordinateSystem_Zup
from OCP.Standard import Standard_Failure
from OCP.StdFail import StdFail_NotDone
from OCP.TCollection import TCollection_AsciiString
from OCP.TColStd import TColStd_IndexedDataMapOfStringString

sys.path.insert(0, str(Path(__file__).resolve().parent))
from step import import_step
from inspection import inspect
from model import load_model, save_model


def bounds(shape):
    box = shape.BoundingBox()
    return {
        "min": [box.xmin, box.ymin, box.zmin],
        "max": [box.xmax, box.ymax, box.zmax],
        "size": [box.xlen, box.ylen, box.zlen],
    }


def inner_walls(faces):
    """Complete vertical cylindrical inner walls among faces, as centre and radius, and the partial ones."""
    walls, partial = [], []
    for face in faces:
        if face.geomType() != "CYLINDER":
            continue
        cylinder = BRepAdaptor_Surface(face.wrapped).Cylinder()
        axis = cylinder.Axis()
        direction = axis.Direction()
        if abs(abs(direction.Z()) - 1.0) > 1e-7:
            continue
        u0, u1, v0, v1 = face.uvBounds()
        normal, point = face.normalAt((u0 + u1) / 2, (v0 + v1) / 2)
        center = axis.Location()
        radial_dot = normal.x * (point.x - center.X()) + normal.y * (point.y - center.Y())
        if radial_dot >= 0:
            continue
        if abs((u1 - u0) - 2 * math.pi) > 1e-6:
            partial.append(face)
            continue
        walls.append(((center.X(), center.Y()), cylinder.Radius()))
    return walls, partial


class PinPath:
    """How wide a straight vertical pin the part leaves room for."""

    def __init__(self, shape):
        self.items = shape.Edges() + shape.Faces()
        self.planes = {}
        boxes = []
        for index, item in enumerate(self.items):
            if item.ShapeType() == "Face" and item.geomType() == "PLANE":
                plane = BRepAdaptor_Surface(item.wrapped).Plane()
                if abs(abs(plane.Axis().Direction().Z()) - 1) < 1e-9:
                    self.planes[index] = plane, BRepTopAdaptor_FClass2d(item.wrapped, 1e-7)
            box = Bnd_Box()
            BRepBndLib.Add_s(item.wrapped, box)
            boxes.append(box.Get())
        self.low, self.high = np.split(np.array(boxes), 2, axis=1)
        self.bottom, self.top = self.low[:, 2].min() - 1, self.high[:, 2].max() + 1

    def crosses(self, index, x, y):
        """Whether a vertical line passes through a level face."""
        plane, inside = self.planes[index]
        u, v = ElSLib.Parameters_s(plane, gp_Pnt(x, y, plane.Location().Z()))
        return inside.Perform(gp_Pnt2d(u, v)) != TopAbs_OUT

    def radius(self, center, radius):
        """The largest pin on a hole's axis that passes right through, up to the hole's radius."""
        reach = np.array(center)
        near = np.flatnonzero(np.all((self.low[:, :2] <= reach + radius) & (self.high[:, :2] >= reach - radius), axis=1))
        # A level face comes nearest a vertical line where the line crosses it
        # or on its edges, so it needs no distance of its own. This keeps a
        # plate with many holes from being measured against all of them.
        if any(self.crosses(index, *center) for index in near if index in self.planes):
            return 0.0
        others = cq.Compound.makeCompound([self.items[index] for index in near if index not in self.planes])
        line = cq.Edge.makeLine(cq.Vector(*center, self.bottom), cq.Vector(*center, self.top))
        return min(radius, line.distance(others))


def vertical_holes(shape):
    """Measure complete vertical cylindrical inner walls, not fastener fit."""
    faces = shape.Faces()
    if not shape.isValid() or not shape.Solids():
        return {"status": "unmeasured", "holes": []}
    walls, partial = inner_walls(faces)
    if partial:
        # A bore's wall can be split into several faces. Joining touching ones
        # leaves real arcs partial. Joining can damage its input, so copy it.
        walls += inner_walls(cq.Compound.makeCompound(partial).copy().clean().Faces())[0]
    holes = []
    for center, radius in walls:
        if not all(math.isfinite(n) for n in [*center, radius]):
            return {"status": "unmeasured", "holes": []}
        if not any(
            max(abs(a - b) for a, b in zip(center, known_center)) < 1e-7 and abs(radius - known_radius) < 1e-7
            for known_center, known_radius in holes
        ):
            holes.append((center, radius))
    # Only surfaces block a pin: a centre line drawn along a hole does not.
    path = PinPath(cq.Compound.makeCompound(faces)) if holes else None
    return {"status": "measured", "holes": [{
        "center_mm": list(center), "radius_mm": radius, "through_radius_mm": path.radius(center, radius),
    } for center, radius in holes]}


def assembly_result(result):
    if isinstance(result, cq.Assembly):
        return result
    if isinstance(result, (cq.Workplane, cq.Shape)):
        return cq.Assembly(result, name="model")
    raise ValueError("script must assign a CadQuery Workplane, Shape, or Assembly to result")


def export_glb(assembly, path, linear, angular):
    _, document = toCAF(assembly, True, True, linear, angular)
    writer = RWGltf_CafWriter(TCollection_AsciiString(str(path)), True)
    converter = writer.ChangeCoordinateSystemConverter()
    converter.SetInputLengthUnit(0.001)
    converter.SetInputCoordinateSystem(RWMesh_CoordinateSystem_Zup)
    return writer.Perform(document, TColStd_IndexedDataMapOfStringString(), Message_ProgressRange())


def original_names(node, parent=""):
    path = f"{parent}/{node.name}" if parent else node.name
    result = {path: {
        "source_name": node.metadata.get("source_name", node.name),
        "occurrence_name": node.metadata.get("occurrence_name", node.name),
        "product_name": node.metadata.get("product_name"),
    }}
    for child in node.children:
        result.update(original_names(child, path))
    return result


def write_json(path, value):
    temporary = path.with_name(path.name + ".tmp")
    temporary.write_text(json.dumps(value, allow_nan=False))
    temporary.replace(path)


class Progress:
    def __init__(self, directory):
        self.directory = directory
        self.completed = []

    def advance(self, stage, *completed):
        for name in completed:
            if (self.directory / "output" / name).stat().st_size == 0:
                raise ValueError(f"empty CAD artifact: {name}")
            if name not in self.completed:
                self.completed.append(name)
        write_json(self.directory / "progress.json", {
            "stage": stage, "completed_artifacts": self.completed,
        })


def build(request, directory):
    progress = Progress(directory)
    progress.advance("reading_source")
    source = directory / request["source"]
    source_metadata = {"resolved_length_unit": "mm"}
    if request.get("reuse_model"):
        assembly, source_metadata = load_model(source)
    elif request["action"] == "model" or (request["action"] in {"inspect", "export"} and source.suffix.lower() == ".py"):
        sys.path.insert(0, str(directory / "inputs"))
        sys.path.insert(0, str(source.parent))
        namespace = runpy.run_path(
            str(source),
            init_globals={"parameters": request["parameters"], "cq": cq},
        )
        assembly = assembly_result(namespace.get("result"))
    elif request["action"] in {"import_step", "inspect", "export"}:
        assembly, source_metadata = import_step(source)
    else:
        raise ValueError("unsupported CAD action")

    progress.advance("component_inspection")
    if request["action"] in {"inspect", "export"}:
        output = directory / "output"
        output.mkdir()
        if request["inspection"].get("retain_model", True) and not request.get("reuse_model"):
            progress.advance("retaining_model")
            save_model(assembly, source_metadata, output / "model.cadmodel")
            progress.advance("component_inspection", "model.cadmodel")
        inspect(assembly, original_names(assembly), request["inspection"], output, progress, export_glb)
        report = json.loads((output / "report.json").read_text())
        write_json(output / "measurements.json", {"scope":"cad_measurements", "completion":"partial", **report})
        progress.advance("completed", "components.json", "measurements.json")
        return

    shape = assembly.toCompound()
    if shape.isNull() or not shape.Vertices():
        raise ValueError("CAD result contains no measurable geometry")
    measured = bounds(shape)
    if not all(math.isfinite(v) for values in measured.values() for v in values):
        raise ValueError("CAD result has nonfinite dimensions")

    output = directory / "output"
    output.mkdir()
    measurements = {"scope": "cad_measurements", "completion": "partial", "units": "mm",
                    "cadquery_version": cq.__version__, "source": source_metadata, "bounds_mm": measured}
    write_json(output / "measurements.json", measurements)
    progress.advance("component_inspection", "measurements.json")

    components = []
    names = original_names(assembly)
    for component, name, location, color in assembly:
        transform = location.wrapped.Transformation()
        components.append({
            "name": name,
            **names[name],
            "transform": [[transform.Value(i, j) for j in range(1, 5)] for i in range(1, 4)],
            "bounds_mm": bounds(component.moved(location)),
            "color": list(color.toTuple()) if color else None,
            "solids": len(component.Solids()),
        })

    write_json(output / "components.json", {"nodes": names, "components": components})
    measurements["component_count"] = len(components)
    write_json(output / "measurements.json", measurements)
    progress.advance("step_export", "components.json")
    assembly.export(str(output / "model.step"), exportType="STEP", unit="MM")
    progress.advance("stl_export", "model.step")
    if not shape.exportStl(
        str(output / "model.stl"),
        tolerance=request["linear_tolerance_mm"],
        angularTolerance=request["angular_tolerance_rad"],
        relative=False,
    ):
        raise ValueError("STL export failed")
    progress.advance("glb_export", "model.stl")
    if not export_glb(
        assembly,
        str(output / "model.glb"),
        request["linear_tolerance_mm"],
        request["angular_tolerance_rad"],
    ):
        raise ValueError("GLB export failed")
    progress.advance("geometry_checks", "model.glb")
    volumes = [solid.Volume() if solid.isValid() else None for solid in shape.Solids()]
    try:
        holes = vertical_holes(shape)
    except (Standard_Failure, StdFail_NotDone) as error:
        # The exports are complete, so a kernel failure leaves the holes unmeasured.
        print(f"vertical holes were not measured: {error}", file=sys.stderr)
        holes = {"status": "unmeasured", "holes": []}
    report = {
        "cadquery_version": cq.__version__,
        "source": source_metadata,
        "units": "mm",
        "bounds_mm": measured,
        "solid_count": len(shape.Solids()),
        "solid_volumes_mm3": [value if value is not None and math.isfinite(value) else None for value in volumes],
        "component_count": len(components),
        "valid": shape.isValid(),
        "vertical_holes": holes,
        "meshing": {
            "linear_tolerance_mm": request["linear_tolerance_mm"],
            "angular_tolerance_rad": request["angular_tolerance_rad"],
            "stl_relative_tolerance": False,
        },
        "diagnostics": [
            "Original source is retained; STEP contains geometry, not parametric design history.",
            "No explicit healing is requested; native reader and exporter diagnostics are retained in the build log.",
        ],
    }
    for filename in ("model.step", "model.stl", "model.glb", "components.json"):
        path = output / filename
        if path.stat().st_size == 0:
            raise ValueError(f"empty CAD artifact: {filename}")
    write_json(output / "report.json", report)
    progress.advance("completed")


if __name__ == "__main__":
    if sys.argv[1:] == ["--version"]:
        print(cq.__version__)
    else:
        job = Path(sys.argv[1]).resolve()
        build(json.loads((job / "request.json").read_text()), job)
