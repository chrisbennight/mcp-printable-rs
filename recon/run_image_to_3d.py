"""Plan an image, change a saved plan, or check its sliced package in a private photo job directory."""

import json
import sys
from pathlib import Path
from zipfile import BadZipFile, ZipFile

from PIL import UnidentifiedImageError


def check_package(package: Path, gcode: Path, plan: dict) -> None:
    """The slicer returns two copies. Only verify a toolpath the printer will get."""
    entry = "Metadata/plate_1.gcode"
    with ZipFile(package) as archive, gcode.open("rb") as source:
        if [name for name in archive.namelist() if name.lower().endswith(".gcode")] != [entry]:
            raise ValueError("expected one toolpath in the sliced package")
        with archive.open(entry) as embedded:
            while chunk := source.read(1024 * 1024):
                if embedded.read(len(chunk)) != chunk:
                    raise ValueError("the package does not contain the checked G-code")
            if embedded.read(1):
                raise ValueError("the package contains extra G-code")
        name = "Metadata/project_settings.config"
        if archive.namelist().count(name) != 1 or archive.getinfo(name).file_size > 16 * 1024**2:
            raise ValueError("expected one bounded project settings file")
        settings = json.loads(archive.read(name))
        colors = [color.upper() for color in plan["colors"]]
        if ([str(color).upper() for color in settings.get("filament_colour", [])] != colors
                or settings.get("filament_type") != [plan["material"]] * len(colors)
                or settings.get("filament_settings_id") != [plan["filament_profile"]] * len(colors)
                or settings.get("printer_settings_id") != plan["printer_profile"]
                or settings.get("print_settings_id") != plan["process_profile"]):
            raise ValueError("sliced package profiles or filament slots differ from the plan")


def run(request: dict) -> dict:
    from image_to_3d import edit_plan, plan, verify

    if "project_3mf" in request:
        gcode = Path(request["gcode"])
        check_package(Path(request["package_3mf"]), gcode, request["plan"])
        return verify(Path(request["project_3mf"]), gcode, request["plan"])

    try:
        work = edit_plan if "sections" in request else plan
        result = work(Path(request["image"]), Path.cwd(), request)
    except UnidentifiedImageError as error:
        raise ValueError(f"the input is not a supported image: {error}") from error
    # Override the slicer's defaults explicitly. A profile alone can change
    # the layer heights and shift every filament change in the project.
    for option in (result, *result["alternatives"]):
        option["prepare"] = {
            "printer": {"name": option["printer_profile"], "overrides": option["printer_overrides"]},
            "process": {"name": option["process_profile"], "overrides": option["process_overrides"]},
            "filaments": [
                {"name": option["filament_profile"], "colour": colour,
                 "nozzle": "right" if request["printer"] == "H2D" else None}
                for colour in option["colors"]
            ],
        }
    return result


def main() -> int:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    if sys.argv[1] == "--check":
        directory = Path(sys.argv[2])
        import image_to_3d  # Load the same native dependencies as a real job.
        required = ("profiles/profiles.json", "profiles/flush_data_dual_standard.txt")
        print(json.dumps({"missing": [name for name in required if not (directory / name).is_file()]}))
        return 0
    try:
        result = run(json.loads(Path(sys.argv[1]).read_text(encoding="utf-8")))
    except (ValueError, BadZipFile) as error:
        print(json.dumps({"error": {"code": "validation", "message": str(error)}}))
        return 2
    except MemoryError as error:
        print(json.dumps({"error": {"code": "resource_limit", "message": "the photograph worker ran out of memory. "
                          f"Raise PRINTABLE_RECON_MEMORY, or use a smaller size_mm or picture: {error!r}"}}))
        return 2
    print(json.dumps({"result": result}, allow_nan=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
