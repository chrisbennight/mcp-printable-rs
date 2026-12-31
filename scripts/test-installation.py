#!/usr/bin/env python3
"""Exercise the installation without a GPU, from the same compose.yaml users run."""

import argparse
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import tempfile
import time
import uuid

from printable_client import Client
from quickstart import run
from cad_client_smoke import run as run_cad
from scad_client_smoke import run as run_scad
from slicer_client_smoke import run as run_slicer, verify_restored as verify_slicer
from export_client_smoke import run as run_export
from selective_client_smoke import run as run_discovery


def check_without_gpu(client, output):
    """Check that status names the GPU limits, and time one default still per engine.

    The times are for this machine only; there is no limit on them here."""
    gpu = client.call("status", {})["gpu"]
    limited = {entry["feature"]: entry["state"] for entry in gpu["limits"]}
    if gpu["blender"] != "processor" or limited.get("CYCLES renders") != "slow":
        raise ValueError("status does not report rendering without a GPU")
    source = "without-gpu.blend"
    client.call("scene", {"action": "checkpoint", "params": {"path": source}})
    seconds = {}
    for engine in ("EEVEE", "CYCLES"):
        started = time.monotonic()
        job = client.call("job", {"action": "submit", "params": {
            "source_blend": source, "kind": "still", "engine": engine, "frame_timeout_seconds": 900}})
        while (state := client.call("job_read", {"action": "get", "params": {
                "job_id": job["job_id"]}})["state"]) not in ("succeeded", "failed", "cancelled"):
            time.sleep(1)
        if state != "succeeded":
            raise ValueError(engine + " still did not finish without a GPU")
        seconds[engine] = round(time.monotonic() - started, 1)
    report = {"still": "tutorial bracket at the default size and samples", "processors": os.cpu_count(),
              "seconds": seconds}
    output.write_text(json.dumps(report, indent=2))
    print("RENDER_WITHOUT_GPU " + json.dumps(report), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server_image")
    parser.add_argument("blender_image")
    parser.add_argument("--cad-image", required=True)
    parser.add_argument("--slicer-image", required=True)
    parser.add_argument("--evidence-dir", type=Path, help="new directory for verified artifacts and discovery evidence")
    parser.add_argument("--recovery", action="store_true", help="also test backup restore, damaged metadata, and bounded storage exhaustion")
    parser.add_argument("--shader-cache", type=Path, help="existing directory, writable by uid 10001, that keeps compiled software shaders between Blender containers")
    args = parser.parse_args()
    if args.shader_cache is not None and not args.shader_cache.is_dir():
        parser.error("--shader-cache must name an existing directory")
    if args.evidence_dir is not None:
        args.evidence_dir.mkdir(mode=0o700)
    root = Path(__file__).resolve().parent.parent
    runtime = {}
    for role, image in (("server", args.server_image), ("blender", args.blender_image),
                        ("cad", args.cad_image), ("slicer", args.slicer_image)):
        identity = subprocess.run([
            "docker", "image", "inspect", "--format",
            '{"image_id":{{json .Id}},"source_revision":{{json (index .Config.Labels "org.opencontainers.image.revision")}}}', image,
        ], check=True, capture_output=True, text=True).stdout.strip()
        runtime[role] = json.loads(identity)
    environment = dict(os.environ, PRINTABLE_SERVER_IMAGE=args.server_image,
                       PRINTABLE_BLENDER_IMAGE=args.blender_image,
                       PRINTABLE_CAD_IMAGE=args.cad_image,
                       PRINTABLE_SLICER_IMAGE=args.slicer_image,
                       # Live renders here check workflow contracts, not image quality.
                       PRINTABLE_BLENDER_EEVEE_SAMPLES="1")
    rendered = subprocess.run(
        ["docker", "compose", "-f", str(root / "compose.yaml"), "config", "--format", "json"],
        env=environment, check=True, capture_output=True, text=True,
    )
    config = json.loads(rendered.stdout)
    project = "printable-install-test-" + uuid.uuid4().hex
    config["name"] = project
    for name, network in config["networks"].items():
        network["name"] = project + "_" + name
    for name, volume in config["volumes"].items():
        volume["name"] = project + "_" + name
    # Background jobs keep the sample count users get, so their times are real.
    del config["services"]["render-worker"]["environment"]["PRINTABLE_BLENDER_EEVEE_SAMPLES"]
    if args.shader_cache is not None:
        for name in ("blender", "render-worker"):
            service = config["services"][name]
            service["environment"]["MESA_SHADER_CACHE_DIR"] = "/var/cache/mesa"
            service["volumes"].append({"type": "bind", "source": str(args.shader_cache.resolve()),
                                       "target": "/var/cache/mesa"})
    config["services"]["server"]["ports"][0]["published"] = "0"
    with tempfile.TemporaryDirectory(prefix=project) as directory:
        directory = Path(directory)
        credential = directory / "bearer"
        credential.write_text(secrets.token_hex(32) + "\n")
        credential.chmod(0o444)
        config["secrets"]["mcp_bearer"]["file"] = str(credential)
        compose_file = directory / "compose.json"
        compose_file.write_text(json.dumps(config))
        compose = ["docker", "compose", "-p", project, "-f", str(compose_file)]

        def endpoint():
            published = subprocess.run(compose + ["port", "server", "8000"],
                                       check=True, capture_output=True, text=True).stdout.strip()
            return "http://" + published + "/mcp"

        try:
            subprocess.run(compose + ["up", "-d", "--wait", "--wait-timeout", "600"], check=True)
            with Client(endpoint(), credential) as client:
                evidence_root = args.evidence_dir if args.evidence_dir is not None else directory
                run_discovery(client, evidence_root / "discovery", runtime)
                run_scad(client)
                run(client, directory / "bracket")
                check_without_gpu(client, evidence_root / "discovery/render-without-gpu.json")
                run_cad(client, directory / "cad")
                run_slicer(client, directory / "slicer", with_photo="recon-worker" in config["services"])
                run_export(client, directory / "exports")
            if args.evidence_dir is not None:
                for artifact in (directory / "bracket").iterdir():
                    shutil.copyfile(artifact, args.evidence_dir / artifact.name)
                shutil.copyfile(directory / "cad/inspection-evidence.json", args.evidence_dir / "cad-inspection-client.json")
            subprocess.run(compose + ["restart", "server", "slicer-worker"], check=True)
            subprocess.run(compose + ["up", "-d", "--wait", "--wait-timeout", "600"], check=True)
            job = json.loads((directory / "bracket" / "job.json").read_text())
            with Client(endpoint(), credential) as client:
                recovered = client.call("job_read", {"action": "get", "params": {"job_id": job["job_id"]}})
                if recovered["state"] != "succeeded":
                    raise ValueError("Completed render was not recovered after restart")
                verify_slicer(client, directory / "slicer")
            print("INSTALLATION_OK: direct modeling, four verified downloads, completed-job restart")
            if args.recovery:
                from installation_recovery import exercise
                exercise(config, compose_file, directory, args.server_image, args.blender_image, credential)
        except subprocess.CalledProcessError:
            subprocess.run(compose + ["logs", "--no-color", "--tail", "80", "blender", "render-worker"], check=True)
            raise
        finally:
            subprocess.run(compose + ["down", "--volumes", "--timeout", "30"], check=True)
            remaining = subprocess.run([
                "docker", "volume", "ls", "--filter", "label=com.docker.compose.project=" + project,
                "--format", "{{.Name}}",
            ], check=True, capture_output=True, text=True).stdout.splitlines()
            for volume in remaining:
                if volume not in {project + suffix for suffix in ("_workspace", "_restored", "_pressure")}:
                    raise ValueError("Unexpected volume in isolated fixture cleanup")
                subprocess.run(["docker", "volume", "rm", volume], check=True)


if __name__ == "__main__":
    main()
