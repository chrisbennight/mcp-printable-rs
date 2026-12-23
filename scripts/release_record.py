#!/usr/bin/env python3
"""Publish the image-set record consumed by installations."""

import json
import re
import subprocess
from pathlib import Path
import shutil
from tempfile import TemporaryDirectory

ROLES = ("server", "blender", "cad", "slicer", "recon")


def validate(candidate, identity):
    if not isinstance(candidate, dict) or set(candidate) != {"revision", "source", "images"}:
        raise ValueError("invalid candidate fields")
    revision = candidate["revision"]
    if not isinstance(revision, str) or not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("candidate requires a full source revision")
    if candidate["source"] != identity.source:
        raise ValueError("candidate source does not match configured source")
    images = candidate["images"]
    if not isinstance(images, dict) or set(images) != set(ROLES):
        raise ValueError("candidate must contain exactly one image for each runtime role")
    for role, reference in images.items():
        expected = identity.repository(role) + ":sha-" + revision[:12] + "@sha256:"
        if not isinstance(reference, str) or not re.fullmatch(re.escape(expected) + r"[0-9a-f]{64}", reference):
            raise ValueError("candidate image does not match its role, revision, and digest")
    return candidate


def publication_record(environment, identity, reference, document):
    """Describe the published release for deployment updaters, bound to this run attempt."""
    revision = environment["GITHUB_SHA"]
    repository = identity.repository("pair")
    tag, _, digest = reference.partition("@")
    if (not re.fullmatch(r"[0-9a-f]{40}", revision) or tag != repository + ":sha-" + revision[:12]
            or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest)
            or identity.source != "https://github.com/" + environment["GITHUB_REPOSITORY"]
            or (document["Os"], document["Architecture"]) != ("linux", "amd64")
            or document["Config"]["Labels"].get("org.opencontainers.image.revision") != revision):
        raise ValueError("published record does not match its source, repository or platform")
    return {
        "schema_version": 1, "source_repository": environment["GITHUB_REPOSITORY"],
        "source_commit": revision, "source_ref": environment["GITHUB_REF"],
        "workflow": ".github/workflows/ci.yml",
        "run_id": int(environment["GITHUB_RUN_ID"]), "run_attempt": int(environment["GITHUB_RUN_ATTEMPT"]),
        "images": [{"repository": repository, "tag": "sha-" + revision, "digest": digest,
                    "platforms": ["linux/amd64"]}],
    }


def publish(candidate, identity, evidence_directory=None):
    validate(candidate, identity)
    if evidence_directory is None:
        raise ValueError("a release record requires its SBOM and scan evidence")
    revision = candidate["revision"]
    tag = identity.repository("pair") + ":sha-" + revision[:12]
    full_tag = identity.repository("pair") + ":sha-" + revision
    command = ["docker", "buildx", "build", "--platform", "linux/amd64",
               "--provenance=false", "--push", "--file", "release/Dockerfile",
               "--build-arg", "SOURCE_REVISION=" + revision]
    for role in ROLES:
        image, image_digest = candidate["images"][role].split("@")
        command += ["--build-arg", role.upper() + "_IMAGE=" + image,
                    "--build-arg", role.upper() + "_DIGEST=" + image_digest]
    # Only the prepared evidence enters this scratch-image context.
    with TemporaryDirectory(prefix="printable-release-record-") as directory:
        context = Path(directory)
        shutil.copyfile("release/Dockerfile", context / "Dockerfile")
        shutil.copytree(evidence_directory, context / "evidence")
        command[command.index("--file") + 1] = str(context / "Dockerfile")
        subprocess.run(command + ["--tag", tag, "--tag", full_tag, str(context)], check=True)
    result, full_result = (subprocess.check_output(["scripts/registry-manifest-digest", name], text=True).strip()
                           for name in (tag, full_tag))
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", result):
        raise ValueError("registry returned an invalid release-record digest")
    if full_result != result:
        raise ValueError("release-record tags do not name the same image")
    reference = tag + "@" + result
    subprocess.run(["docker", "pull", "--platform", "linux/amd64", reference], check=True)
    document = json.loads(subprocess.check_output(["docker", "image", "inspect", reference], text=True))[0]
    labels = document["Config"]["Labels"]
    if labels.get("org.opencontainers.image.revision") != revision:
        raise ValueError("published record has an unexpected revision")
    for role in ROLES:
        image, image_digest = candidate["images"][role].split("@")
        if (labels.get("org.printable." + role + ".image") != image
                or labels.get("org.printable." + role + ".digest") != image_digest):
            raise ValueError("published record has an unexpected component")
    print("RELEASE_IMAGE=" + reference)
    return reference
