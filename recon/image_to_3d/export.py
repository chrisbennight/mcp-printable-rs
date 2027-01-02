from __future__ import annotations

import itertools
import json
import os
import tempfile
import xml.etree.ElementTree as ET
import zipfile
from dataclasses import dataclass
from pathlib import Path

import numpy as np

from . import bambu_profiles as profiles

CORE_NS = "http://schemas.microsoft.com/3dmanufacturing/core/2015/02"
PROD_NS = "http://schemas.microsoft.com/3dmanufacturing/production/2015/06"

BAMBU_NS = "http://schemas.bambulab.com/package/2021"
TYPES_NS = "http://schemas.openxmlformats.org/package/2006/content-types"
RELS_NS = "http://schemas.openxmlformats.org/package/2006/relationships"
MODEL_REL = "http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel"
OBJECT_PATH = "/3D/Objects/object_1.model"
IDENTITY = "1 0 0 0 1 0 0 0 1"
SIZE_TOLERANCE_MM = 1e-3
# The identifiers Bambu Studio gives the first object of a project.
OBJECT_UUID = "00000001-61cb-4c03-9d28-80fed5dfa1dc"
MESH_UUID = "00010000-81cb-4c03-9d28-80fed5dfa1dc"
COMPONENT_UUID = "00010000-b206-40ff-9872-83e8017abed1"
BUILD_UUID = "2c7c17d8-22b5-4d84-8835-1976022ea369"
ITEM_UUID = "00000002-b1ec-4553-aec9-835e5b724bb4"

# Written as in Bambu Studio's files: core names without a prefix, production names with "p".
ET.register_namespace("", CORE_NS)
ET.register_namespace("p", PROD_NS)


@dataclass(frozen=True)
class PrintPlan:
    """A finished plan: a closed mesh with upright steps and the filament of every layer."""

    vertices: np.ndarray  # (V, 3) in mm, bottom at z = 0
    triangles: np.ndarray  # (F, 3) indices into vertices
    layer_heights_mm: tuple[float, ...]  # bottom to top
    start: str  # filament of layer 1
    swaps: tuple[tuple[float, str], ...]  # (top of the new filament's first layer, filament), bottom to top

    @property
    def thinnest_mm(self) -> float:
        """The thinnest layer after the first, which has its own setting."""
        return min(self.layer_heights_mm[1:] or self.layer_heights_mm)

    @property
    def filaments(self) -> list[str]:
        """Distinct filaments in the order the print first uses them."""
        return list(dict.fromkeys([self.start, *(name for _, name in self.swaps)]))

    @property
    def size_mm(self) -> tuple[float, float]:
        w, h, _ = np.ptp(self.vertices, axis=0)
        return float(w), float(h)


def _area(corners: list[str] | None) -> tuple[np.ndarray, np.ndarray] | None:
    """Lowest and highest corner of an area given as ["0x0", "18x0", ...]; None if it is empty."""
    points = np.array([p.split("x") for p in corners or [] if "x" in p], dtype=float)
    if len(points) == 0 or (np.ptp(points, axis=0) == 0).any():
        return None
    return points.min(axis=0), points.max(axis=0)


def misfit(settings: dict, printer: str, size_mm: tuple[float, float]) -> str | None:
    """Why a centred print of this size does not fit what the printer can reach; None if it fits."""
    bed = profiles.bed_size_mm(settings)
    if size_mm[0] > bed[0] + SIZE_TOLERANCE_MM or size_mm[1] > bed[1] + SIZE_TOLERANCE_MM:
        return (f"the print is {size_mm[0]:.1f} x {size_mm[1]:.1f} mm, larger than the {printer} bed "
                f"({bed[0]:g} x {bed[1]:g} mm)")
    low = np.array([(b - s) / 2 for b, s in zip(bed, size_mm)])
    high = low + size_mm
    kept_clear = _area(settings.get("bed_exclude_area"))
    if kept_clear and (low < kept_clear[1]).all() and (high > kept_clear[0]).all():
        x, y = kept_clear[1]
        return (f"the print is {size_mm[0]:.1f} x {size_mm[1]:.1f} mm; centred on the {printer} bed it would "
                f"cover the corner the printer keeps clear ({x:g} x {y:g} mm). Make the print smaller")
    # On a printer with two nozzles, each reaches only part of the bed.
    areas = settings.get("extruder_printable_area") or []
    for nozzle in sorted({int(n) for n in settings.get("filament_map") or []}):
        reach = _area(areas[nozzle - 1].split(",")) if nozzle <= len(areas) else None
        if reach and ((low < reach[0] - SIZE_TOLERANCE_MM).any() or (high > reach[1] + SIZE_TOLERANCE_MM).any()):
            x0, y0, x1, y1 = (*reach[0], *reach[1])
            return (f"the print is {size_mm[0]:.1f} x {size_mm[1]:.1f} mm; centred on the {printer} bed it "
                    f"leaves the part its nozzle reaches (x {x0:g} to {x1:g} mm, y {y0:g} to {y1:g} mm). "
                    "Make the print smaller")
    return None


def _print_settings(printer: str, nozzle_mm: float, material: str, colours: list[str],
                    layer_mm: float,
                    size_mm: tuple[float, float]) -> tuple[dict, tuple[float, float]]:
    """Project settings and bed size, after checking that they suit the plan and the centred print fits."""
    settings = profiles.load_project_settings(printer, nozzle_mm, material, colours, layer_mm)
    if problem := misfit(settings, printer, size_mm):
        raise ValueError(problem)
    if len(settings["filament_colour"]) != len(colours):
        raise ValueError(f"the {printer} settings list {len(settings['filament_colour'])} filaments, not {len(colours)}")
    return settings, profiles.bed_size_mm(settings)


def _xml(root: ET.Element) -> bytes:
    ET.indent(root, " ")
    return ET.tostring(root, encoding="UTF-8", xml_declaration=True)


def _model_root() -> ET.Element:
    return ET.Element(f"{{{CORE_NS}}}model", {"unit": "millimeter", "xml:lang": "en-US", "requiredextensions": "p",
                                              "xmlns:BambuStudio": BAMBU_NS})


def _metadata(parent: ET.Element, name: str, text: str) -> None:
    ET.SubElement(parent, f"{{{CORE_NS}}}metadata", {"name": name}).text = text


def _write_mesh(zf: zipfile.ZipFile, vertices: np.ndarray, triangles: np.ndarray):
    """Stream numeric mesh data instead of keeping millions of XML nodes."""
    import io

    # The size is unknown until the end, so allow for more than 2 GiB from the start.
    with zf.open(OBJECT_PATH.lstrip("/"), "w", force_zip64=True) as raw, io.BufferedWriter(raw) as stream:
        stream.write((
            f'<model xmlns="{CORE_NS}" xmlns:p="{PROD_NS}" xmlns:BambuStudio="{BAMBU_NS}" '
            f'unit="millimeter" xml:lang="en-US" requiredextensions="p">'
            '<metadata name="BambuStudio:3mfVersion">1</metadata>'
            f'<resources><object id="1" p:UUID="{MESH_UUID}" type="model"><mesh><vertices>'
        ).encode())
        # Align with the slicer's 0.0001 mm placement comparison grid before
        # it converts coordinates to single precision.
        for start in range(0, len(vertices), 4096):
            for x, y, z in vertices[start:start+4096].tolist():
                stream.write(f'<vertex x="{x:.4f}" y="{y:.4f}" z="{z:.4f}"/>'.encode())
        stream.write(b'</vertices><triangles>')
        for start in range(0, len(triangles), 4096):
            for a, b, c in triangles[start:start+4096].tolist():
                stream.write(f'<triangle v1="{a}" v2="{b}" v3="{c}"/>'.encode())
        stream.write(b'</triangles></mesh></object></resources><build/></model>')


def _main_model_xml(version: str, x_mm: float, y_mm: float, z_mm: float) -> bytes:
    root = _model_root()
    # Bambu Studio opens a file as its own project, with settings, only if Application starts with its name.
    _metadata(root, "Application", f"BambuStudio-{version}")
    _metadata(root, "BambuStudio:3mfVersion", "1")
    _metadata(root, "Title", "Image to 3D")
    resources = ET.SubElement(root, f"{{{CORE_NS}}}resources")
    obj = ET.SubElement(resources, f"{{{CORE_NS}}}object",
                        {"id": "2", f"{{{PROD_NS}}}UUID": OBJECT_UUID, "type": "model"})
    ET.SubElement(ET.SubElement(obj, f"{{{CORE_NS}}}components"), f"{{{CORE_NS}}}component",
                  {f"{{{PROD_NS}}}path": OBJECT_PATH, "objectid": "1", f"{{{PROD_NS}}}UUID": COMPONENT_UUID,
                   "transform": f"{IDENTITY} 0 0 0"})
    build = ET.SubElement(root, f"{{{CORE_NS}}}build", {f"{{{PROD_NS}}}UUID": BUILD_UUID})
    ET.SubElement(build, f"{{{CORE_NS}}}item",
                  {"objectid": "2", f"{{{PROD_NS}}}UUID": ITEM_UUID,
                   "transform": f"{IDENTITY} {x_mm!r} {y_mm!r} {z_mm:.4f}", "printable": "1"})
    return _xml(root)


def _model_settings_xml(start_slot: int, faces: int, map_mode: str, nozzle_of_filament: list[str]) -> bytes:
    def meta(parent: ET.Element, key: str, value: object) -> None:
        ET.SubElement(parent, "metadata", {"key": key, "value": str(value)})

    root = ET.Element("config")
    obj = ET.SubElement(root, "object", {"id": "2"})
    meta(obj, "name", "Image to 3D")
    meta(obj, "extruder", start_slot)
    ET.SubElement(obj, "metadata", {"face_count": str(faces)})
    part = ET.SubElement(obj, "part", {"id": "1", "subtype": "normal_part"})
    meta(part, "name", "Image to 3D")
    meta(part, "matrix", "1 0 0 0 0 1 0 0 0 0 1 0 0 0 0 1")
    ET.SubElement(part, "mesh_stat", {"face_count": str(faces), "edges_fixed": "0", "degenerate_facets": "0",
                                      "facets_removed": "0", "facets_reversed": "0", "backwards_edges": "0"})
    plate = ET.SubElement(root, "plate")
    meta(plate, "plater_id", 1)
    meta(plate, "plater_name", "")
    meta(plate, "locked", "false")
    meta(plate, "filament_map_mode", map_mode)
    meta(plate, "filament_maps", " ".join(nozzle_of_filament))
    instance = ET.SubElement(plate, "model_instance")
    meta(instance, "object_id", 2)
    meta(instance, "instance_id", 0)
    meta(instance, "identify_id", 1)
    ET.SubElement(ET.SubElement(root, "assemble"), "assemble_item",
                  {"object_id": "2", "instance_id": "0", "transform": f"{IDENTITY} 0 0 0", "offset": "0 0 0"})
    return _xml(root)


def _custom_gcode_xml(swaps: list[tuple[float, int, str]]) -> bytes:
    root = ET.Element("custom_gcodes_per_layer")
    plate = ET.SubElement(root, "plate")
    ET.SubElement(plate, "plate_info", {"id": "1"})
    for top, slot, colour in swaps:
        ET.SubElement(plate, "layer", {"top_z": repr(top), "type": "2", "extruder": str(slot), "color": colour,
                                       "extra": "", "gcode": "tool_change"})
    ET.SubElement(plate, "mode", {"value": "MultiAsSingle"})
    return _xml(root)


def _layer_ranges_xml(heights: tuple[float, ...]) -> bytes:
    """The height of every layer after the first. The slicer numbers objects from 1 here."""
    root = ET.Element("objects")
    obj = ET.SubElement(root, "object", {"id": "1"})
    top = heights[0]
    for height, same in itertools.groupby(heights[1:]):
        bottom, top = top, top + height * len(list(same))
        layers = ET.SubElement(obj, "range", {"min_z": profiles.mm(bottom), "max_z": profiles.mm(top)})
        ET.SubElement(layers, "option", {"opt_key": "layer_height"}).text = profiles.mm(height)
    return _xml(root)


def _types_xml() -> bytes:
    root = ET.Element("Types", {"xmlns": TYPES_NS})
    for ext, kind in (("rels", "application/vnd.openxmlformats-package.relationships+xml"),
                      ("model", "application/vnd.ms-package.3dmanufacturing-3dmodel+xml")):
        ET.SubElement(root, "Default", {"Extension": ext, "ContentType": kind})
    return _xml(root)


def _rels_xml(target: str) -> bytes:
    root = ET.Element("Relationships", {"xmlns": RELS_NS})
    ET.SubElement(root, "Relationship", {"Target": target, "Id": "rel-1", "Type": MODEL_REL})
    return _xml(root)


def _write_archive(out: Path, members: list[tuple[str, bytes]], vertices, triangles) -> None:
    """Write the zip next to `out` under a temporary name, then rename it, so `out` is never half written."""
    out.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=f".{out.name}.", suffix=".tmp", dir=out.parent)
    try:
        with os.fdopen(fd, "wb") as fh, zipfile.ZipFile(fh, "w", zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
            _write_mesh(zf, vertices, triangles)
            for name, data in members:
                info = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
                info.compress_type = zipfile.ZIP_DEFLATED
                info.create_system = 3
                info.external_attr = 0o644 << 16
                zf.writestr(info, data, compresslevel=6)
        os.chmod(temporary, 0o644)  # mkstemp makes the file private to its owner
        os.replace(temporary, out)
    except BaseException:
        Path(temporary).unlink(missing_ok=True)
        raise


def write_3mf(plan: PrintPlan, spools: dict[str, dict], out: Path, printer: str, nozzle_mm: float,
              material: str, build_plate: str) -> dict:
    """Keep fixed 3MF positions and fill gaps in order of first use, independently of physical trays."""
    chosen = {n: spools[n]["slot"] for n in plan.filaments if spools[n].get("slot")}
    free = iter(i for i in range(1, len(plan.filaments) + 1) if i not in chosen.values())
    for name in plan.filaments:
        if name not in chosen:
            chosen[name] = next(free)
    colours = ["#808080"] * max(chosen.values())
    slots = {}
    for name, slot in sorted(chosen.items(), key=lambda item: item[1]):
        spool = spools[name]
        colours[slot - 1] = spool["color"].upper()
        slots[str(slot)] = {"name": name, "color": colours[slot - 1]}
        if spool.get("mapping_id") is not None:
            slots[str(slot)]["mapping_id"] = spool["mapping_id"]
    settings, bed = _print_settings(printer, nozzle_mm, material, colours,
                                    plan.thinnest_mm, plan.size_mm)
    settings["curr_bed_type"] = build_plate
    width, depth = plan.size_mm
    # Orca centres the mesh on all three axes. Put the offset in the build
    # transform so re-export preserves both local coordinates and bed placement.
    z_mm = float(plan.vertices[:, 2].max()) / 2
    vertices = plan.vertices - [width / 2, depth / 2, z_mm]
    x_mm, y_mm = (b / 2 for b in bed)
    swaps = [(top, chosen[name], colours[chosen[name] - 1]) for top, name in plan.swaps]
    members = [
        ("[Content_Types].xml", _types_xml()),
        ("_rels/.rels", _rels_xml("/3D/3dmodel.model")),
        ("3D/3dmodel.model", _main_model_xml(str(settings["version"]), x_mm, y_mm, z_mm)),
        ("3D/_rels/3dmodel.model.rels", _rels_xml(OBJECT_PATH)),
        ("Metadata/project_settings.config",
         (json.dumps(settings, indent=4, sort_keys=True, ensure_ascii=False, allow_nan=False) + "\n").encode()),
        ("Metadata/model_settings.config",
         _model_settings_xml(chosen[plan.start], len(plan.triangles), settings.get("filament_map_mode", "Auto For Flush"),
                             settings.get("filament_map") or ["1"] * len(colours))),
        ("Metadata/custom_gcode_per_layer.xml", _custom_gcode_xml(swaps)),
    ]
    if len(plan.layer_heights_mm) > 1:
        members.append(("Metadata/layer_config_ranges.xml", _layer_ranges_xml(plan.layer_heights_mm)))
    _write_archive(Path(out), members, vertices, plan.triangles)
    overrides = {}
    for key in settings["different_settings_to_system"][0].split(";"):
        value = settings[key]
        if isinstance(value, list):
            value = value[0]
        overrides[key] = "rectilinear" if value == "zig-zag" else value
    # Orca names this setting while Studio uses a boolean.
    overrides["enable_arc_fitting"] = "disabled"
    changed = settings["different_settings_to_system"][-1]
    return {"printer": printer, "nozzle_mm": nozzle_mm, "build_plate": build_plate,
            "printer_profile": settings["printer_settings_id"],
            "process_profile": settings["print_settings_id"], "process_overrides": overrides,
            "printer_overrides": {changed: settings[changed]} if changed else {},
            "filament_profile": settings["filament_settings_id"][0], "colors": settings["filament_colour"],
            "size_mm": [round(s, 3) for s in plan.size_mm], "layer_heights_mm": list(plan.layer_heights_mm),
            "material": material, "slots": slots,
            "start_slot": chosen[plan.start],
            "swaps": [{"top_z_mm": top, "slot": slot} for top, slot, _ in swaps]}
