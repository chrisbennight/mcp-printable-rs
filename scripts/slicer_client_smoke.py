"""Exercise CAD-to-slice preparation and verified downloads through public MCP."""

import base64
import hashlib
import json
import math
import struct
import time
import uuid
import zipfile
import zlib


def verify_camera_replay(actual, expected):
    """Allow native matrix roundoff while preserving the resolved view."""
    if (actual.keys() != expected.keys()
            or any(actual[key] != expected[key] for key in ("preset", "projection"))
            or any(not math.isclose(actual[key], expected[key], rel_tol=1e-12, abs_tol=1e-9)
                   for key in ("margin", "zoom"))
            or any(len(actual[key]) != len(expected[key])
                   or any(not math.isclose(a, b, rel_tol=1e-12, abs_tol=1e-9)
                          for a, b in zip(actual[key], expected[key]))
                   for key in ("orientation", "target"))):
        raise ValueError("Resolved Orca camera does not replay through public MCP")


def check_image_to_3d(call, project):
    # A black and white split exercises the 0.2 mm nozzle and fixed slots.
    split = check_picture(call, project, "picture",
        "iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAAAAABWESUoAAAAIUlEQVR4nGNkQAP/0fhMDATAqAIIGA0HCBgNBwgYHuEAAJNNAT/Se0INAAAAAElFTkSuQmCC",
        [{"name": "Black", "color": "#3D3D3C", "td": 0.6, "slot": 2},
         {"name": "White", "color": "#ECEADE", "td": 5.6, "slot": 1}], nozzle_diameter=0.2, size_mm=15, max_swaps=1)
    # Five saturated bands need all five spools, with the black spool on a second AMS.
    trays = {"#FFFFFF": 2, "#0000FF": 0, "#00FF00": 3, "#FF0000": 1, "#000000": 7}
    bands = (
        "iVBORw0KGgoAAAANSUhEUgAAADIAAAAUCAIAAABAqPnNAAAAQ0lEQVR4nM3OsQ0AIBDDQOP9d4YF0DcU+ForUhajPdb1kPe4lSRJkiRJkiRJkiRJkiRJkiRJkiRJkiRJkiRJ8veBuwMn0gUlUZJhswAAAABJRU5ErkJggg==")
    plan = check_picture(call, project, "bands", bands,
        [{"name": c, "color": c, "td": 3, "mapping_id": i} for c, i in trays.items()],
        size_mm=20, material="PETG", max_swaps=4)
    for name in ("picture", "bands"):  # a 0.2 and a 0.4 mm nozzle
        check_edit(call, project, name)
    # From the whole filament table, each plan asked for is sliced and one shows the measured colours.
    check_picture(call, project, "table", bands, None, size_mm=15, max_swaps=3, plans=2)
    # The checked toolpaths must include a filament change above a change of layer height.
    for planned in (split, plan):
        heights = planned["layer_heights_mm"]
        last = planned["swaps"][-1]["top_z_mm"]
        below = {h for i, h in enumerate(heights) if i and sum(heights[:i + 1]) < last - 1e-6}
        if len(below) < 2:
            raise ValueError(f"The filament changes have even layers below them: {heights}")
    if (not plan["filament_profile"].startswith("Bambu PETG HF ")
            or {s["color"]: s["mapping_id"] for s in plan["slots"].values()} != trays):
        raise ValueError("The PETG loading guide does not match the supplied trays")
    # A strip over a thousand cells long keeps the whole grid: two cells for
    # each line of filament, 0.22 mm and 0.42 mm wide.
    for nozzle, size, cells in ((0.2, 115, [1045, 18]), (0.4, 219, [1042, 18])):
        plan = check_picture(call, project, f"strip-{nozzle}", striped_strip(*cells),
            [{"name": "Black"}, {"name": "White"}], nozzle_diameter=nozzle, size_mm=size, max_swaps=1, max_height_mm=1)
        if plan["resolution_px"] != cells:
            raise ValueError(f"The {nozzle} mm strip was planned at {plan['resolution_px']} cells, not {cells}")


def striped_strip(width, height):
    """A PNG of black and white stripes, each up to 64 pixels wide."""
    row = b"\0" + bytes(255 * (x // 64 % 2) for x in range(width))
    chunks = ((b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0)),
              (b"IDAT", zlib.compress(row * height)), (b"IEND", b""))
    return base64.b64encode(b"\x89PNG\r\n\x1a\n" + b"".join(
        struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
        for kind, data in chunks)).decode("ascii")


def finish_picture(call, job):
    deadline = time.monotonic() + 360
    while job["state"] in ("queued", "running") and time.monotonic() < deadline:
        time.sleep(1)
        job = call("photo_read", "status", {"job_id": job["job_id"]})
    if job["state"] != "succeeded":
        raise ValueError(f"Image to 3D did not complete: {job.get('failure')}")
    return job["result"]


def check_edit(call, project, name):
    """Change a finished plan, then load the changed plan from its file and slice it."""
    def edit(source, output, **params):
        return finish_picture(call, call("photo", "edit_image_plan", {
            "plan": f"{project['root']}/{source}/plan.zip", "project_id": project["project_id"],
            "output_dir": output, **params}))

    changed = edit(name, name + "-edited", edits=[
        {"edit": "swap", "section": 2, "with": {"name": "Orange", "color": "#FF6A13", "td": 3}},
        {"edit": "thickness", "section": 1, "add_layers": 2}])
    loaded = edit(name + "-edited", name + "-loaded", build_plate="Textured PEI Plate")
    if ("comparison" not in changed["artifacts"] or changed["plan"]["sections"][1]["filament"] != "Orange"
            or not loaded["verification"]["ok"]
            or loaded["artifacts"]["project"]["sha256"] != changed["artifacts"]["project"]["sha256"]):
        raise ValueError(f"The changed plan of {name} did not print the same after loading")


def check_picture(call, project, name, png, filaments, **settings):
    path = project["root"] + "/" + name + ".png"
    call("artifact", "write", {"path": path, "data_base64": png})
    job = call("photo", "image_to_3d", {
        "project_id": project["project_id"], "image": path, "output_dir": name,
        "printer": "P1S", "build_plate": "Textured PEI Plate",
        "quality": "fast", **({"filaments": filaments} if filaments else {}), **settings})
    result = finish_picture(call, job)
    plan = result["plan"]
    used = {plan["start_slot"], *(swap["slot"] for swap in plan["swaps"])}
    others = result.get("alternatives", [])
    if (any(not option["verification"]["ok"] or not option["package"]["path"].endswith("/model.gcode.3mf")
            for option in (result, *others) if option["plan"]["directory"] != "measured")
            or [option["plan"]["directory"] for option in others] != ([] if filaments else ["plan-2", "measured"])
            or filaments and len(used) != len(filaments)):
        raise ValueError(f"Image to 3D did not deliver the checked packages for {name}")
    return plan


def run(client, output, *, with_photo=False):
    output.mkdir(mode=0o700)

    def call(tool, action, params):
        return client.call(tool, {"action": action, "params": params})

    def load_retained(reference, name):
        destination = output / name
        client.download(reference["path"], destination)
        data = destination.read_bytes()
        if hashlib.sha256(data).hexdigest() != reference["sha256"]:
            raise ValueError("Retained delivery evidence changed")
        return json.loads(data)

    project_id = "slice-smoke-" + uuid.uuid4().hex
    project = call("project", "create", {"project_id": project_id, "name": "Slice integration"})
    if with_photo:
        check_image_to_3d(call, project)
    source = b"result = cq.Workplane().box(10, 10, 3)\n"
    call("artifact", "write", {"path": project["root"] + "/part.py",
                               "data_base64": base64.b64encode(source).decode("ascii")})
    revision = call("project", "revise", {"project_id": project_id, "expected_parent": None,
        "source": "part.py", "expected_source_sha256": hashlib.sha256(source).hexdigest(),
        "manifest": {"format_version": 1, "units": "mm", "requirements": {
            "envelope": {"kind": "build_envelope", "size_mm": [256, 256, 256]}}}})
    cad = call("cad_build", "model", {"project_id": project_id, "source": "part.py", "output_dir": "cad",
        "revision": revision["identity"], "qualification": {
            "policy": "printable_part", "dimensions_mm": [10, 10, 3], "solid_count": 1}})
    measurement = load_retained(cad["measurement"], "cad-measurement.json")
    if (measurement["revision"] != revision["identity"] or measurement["qualification"]["status"] != "passed"
            or measurement["requirements"]["criteria"]["envelope"]["status"] != "passed"):
        raise ValueError("Native CAD measurement did not retain its revision and scoped requirements")
    printer = "Bambu Lab X1 Carbon 0.4 nozzle"
    profiles = call("slice_read", "profiles", {"category": "process", "printer": printer,
                                           "query": "0.20mm Standard"})
    if profiles["total"] < 1:
        raise ValueError("Native process profiles are unavailable through MCP")
    handle = {"project_id": project_id, "output_dir": "slice"}
    state = call("slice", "prepare", {**handle, "source": "cad/model.stl",
        "design_record": cad["measurement"],
        "build_plate": "Textured PEI Plate", "printer": {"name": printer},
        "process": {"name": "0.20mm Standard @BBL X1C"},
        "filaments": [{"name": "Bambu PLA Basic @BBL X1C"}],
        "auto_arrange": True, "timeout_seconds": 300})
    deadline = time.monotonic() + 360
    while state["status"] == "running" and time.monotonic() < deadline:
        time.sleep(0.5)
        state = call("slice_read", "status", handle)
    if state["status"] != "completed":
        raise ValueError("Public MCP slice did not complete")
    if state["setup"]["build_plate"] != "Textured PEI Plate":
        raise ValueError("Slice did not retain the selected build surface")
    manifest = load_retained(state["provenance"], "slice-provenance.json")
    design = manifest["data"]["design_evidence"]
    if (design["status"] != "matched_cad_artifact" or design["record"] != cad["measurement"]
            or design["revision"] != revision["identity"] or design["qualification"] != cad["qualification"]
            or design["requirements"] != cad["requirements"]):
        raise ValueError("Native slice lost the selected CAD measurement evidence")
    (output / "state.json").write_text(json.dumps(state))
    (output / "handle.json").write_text(json.dumps(handle))
    verify_restored(client, output, "initial")
    toolpath = next(name for name in state["artifacts"] if name.endswith(".gcode"))
    review = call("slice", "review", {"slice": handle, "toolpath": toolpath,
                                       "first_layer": 1, "last_layer": 1})
    if (review["kind"] != "actual_toolpath" or review["segments"] <= 0
            or review["source_sha256"] != state["artifacts"][toolpath]["sha256"]):
        raise ValueError("Review does not identify the completed toolpath")
    image = output / "toolpath.png"
    client.download(review["image"]["path"], image)
    if not image.read_bytes().startswith(b"\x89PNG\r\n\x1a\n"):
        raise ValueError("Toolpath download is not a PNG")
    client.download(review["metadata_path"], output / "review.json")
    retained = json.loads((output / "review.json").read_text())
    if retained != {key: value for key, value in review.items() if key != "metadata_path"}:
        raise ValueError("Retained review differs from the public response")
    reviewed = load_retained(review["provenance"], "review-provenance.json")["data"]
    if (reviewed["slice_provenance"] != state["provenance"]
            or reviewed["source_sha256"] != state["artifacts"][toolpath]["sha256"]):
        raise ValueError("Toolpath review lost the native slice identity")
    retained_image = output / "retained-toolpath.png"
    client.download(reviewed["image"]["artifact"]["path"], retained_image)
    if (hashlib.sha256(retained_image.read_bytes()).hexdigest() != reviewed["image"]["sha256"]
            or retained_image.read_bytes() != image.read_bytes()):
        raise ValueError("Retained toolpath preview does not match the reviewed image")
    angled = call("slice", "review", {"slice": handle, "toolpath": toolpath,
        "first_layer": 1, "last_layer": 1, "export_segments": True,
        "camera": {"azimuth": 45, "elevation": 45}, "timeout_seconds": 120})
    moves = output / "moves.json"
    client.download(angled["segment_file"]["path"], moves)
    data = moves.read_bytes()
    if (angled["native"]["kind"] != "native_orca_toolpaths" or not angled["legend_rgb"]
            or angled["source_sha256"] != review["source_sha256"]
            or hashlib.sha256(data).hexdigest() != angled["segment_sha256"]
            or len(json.loads(data)) != review["segments"]):
        raise ValueError("Native preview and move export disagree with the reviewed toolpath")
    capture_params = {"project_id": project_id,
        "source": {"kind": "prepared", "output_dir": handle["output_dir"]},
        "camera": {"preset": "isometric"}, "width": 1200, "height": 800}
    capture = call("slice", "capture", capture_params)
    if (capture["kind"] != "native_orca_layout" or capture["representation"] != "model_placement"
            or capture["prime_towers"] != "native_estimated"
            or capture["source_sha256"] != state["artifacts"]["model.gcode.3mf"]["sha256"]
            or capture["slice_provenance"] != state["provenance"]):
        raise ValueError("Native layout observation does not identify its prepared source")
    capture_image = output / "orca-layout.png"
    client.download(capture["image"]["path"], capture_image)
    data = capture_image.read_bytes()
    if (not data.startswith(b"\x89PNG\r\n\x1a\n")
            or struct.unpack(">II", data[16:24]) != (1200, 800)
            or hashlib.sha256(data).hexdigest() != capture["image_sha256"]):
        raise ValueError("Native layout image does not match its public response")
    client.download(capture["metadata_path"], output / "orca-layout.json")
    if json.loads((output / "orca-layout.json").read_text()) != {
            key: value for key, value in capture.items() if key != "metadata_path"}:
        raise ValueError("Retained native layout metadata differs from the public response")
    native = load_retained(capture["native_metadata"], "orca-layout-native.json")
    observed = load_retained(capture["provenance"], "orca-layout-provenance.json")["data"]
    if (native["camera"] != capture["camera"] or native["plates"] != capture["plates"]
            or observed["source_sha256"] != capture["source_sha256"]
            or observed["image"]["sha256"] != capture["image_sha256"]):
        raise ValueError("Native layout provenance lost its source, view or image identity")
    client.download(observed["image"]["artifact"]["path"], output / "retained-orca-layout.png")
    if (output / "retained-orca-layout.png").read_bytes() != data:
        raise ValueError("Immutable native layout image differs from the returned image")
    replay = call("slice", "capture", {**capture_params, "camera": capture["camera"]})
    verify_camera_replay(replay["camera"], capture["camera"])
    if replay["image_sha256"] != capture["image_sha256"]:
        raise ValueError("Resolved Orca camera does not replay through public MCP")
    current = call("slice_read", "status", handle)
    if current["artifacts"] != state["artifacts"] or current["provenance"] != state["provenance"]:
        raise ValueError("Layout capture changed completed preparation artifacts")
    print("SLICER_CLIENT_OK: native preparation, hashed downloads, toolpath review, layout capture and replay", flush=True)


def verify_restored(client, output, phase="restored"):
    handle = json.loads((output / "handle.json").read_text())
    original = json.loads((output / "state.json").read_text())
    state = client.call("slice_read", {"action": "status", "params": handle})
    if (state["status"] != "completed" or state["artifacts"] != original["artifacts"]
            or state["provenance"] != original["provenance"]):
        raise ValueError("Completed slice artifacts changed after recovery")
    downloads = output / phase
    downloads.mkdir(mode=0o700)
    for index, (name, item) in enumerate(state["artifacts"].items()):
        destination = downloads / f"artifact-{index}"
        client.download(item["artifact"]["path"], destination)
        with destination.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != item["sha256"]:
                raise ValueError("Downloaded slice artifact differs from its recorded digest")
        if name == "model.gcode.3mf":
            with zipfile.ZipFile(destination) as package:
                if package.testzip() is not None or not any(path.endswith(".gcode") for path in package.namelist()):
                    raise ValueError("Printer-ready package is corrupt or lacks G-code")
    print("SLICER_ARTIFACTS_OK: completed status and retained artifact digests", flush=True)
