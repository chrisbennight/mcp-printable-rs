# Install on Linux

For the first tutorial, client connection, and file retrieval, see
[Make your first model](getting-started.md). The [documentation index](index.md)
lists workflows and their optional integrations.

Printable runs an authenticated HTTP MCP server, a live Blender process with a
private display, a separate Blender render worker, and native CAD and slicer
workers. This installation is for
one trusted person or team. Everyone holding the bearer can modify the shared
scene, read workspace files, and execute Python inside Blender. It is not a
multi-tenant service or a Python sandbox.

You need a Linux/amd64 machine with at least two processors, Python 3.11 or
newer for the supplied client, and Docker Engine with the Compose plugin. An
NVIDIA GPU is optional: it makes rendering and photograph work faster, and
[two photograph features need one](#what-works-without-a-gpu). ARM machines are not
supported; connect to a Linux/amd64 server from them instead.

> [!WARNING]
> **Updating an installation that already uses a GPU?** Add
> `COMPOSE_FILE=compose.yaml:compose.gpu.yaml` to its environment file, or
> `-f compose.gpu.yaml` if your commands name the files with `-f`. The GPU used
> to be part of `compose.yaml`. If you forget, everything still starts, but it
> runs on the processor: `status` shows `"blender": "processor"` under `gpu`,
> renders and photograph work take longer, and `photo.object` is refused
> because it needs an NVIDIA GPU.

The supplied container limits allow 30 GiB of RAM across the five application
services. Leave additional memory for the host and image builds. This is a
configured budget, not a measured minimum. The slicer may use 16 GiB of it and
every processor, which only large, detailed [Image to 3D](workflows/images-to-models.md#image-to-3d)
pictures need. Set `PRINTABLE_SLICER_MEMORY` and `PRINTABLE_SLICER_CPUS` to change
that. Workspace storage grows with saved
models and render frames; Docker named volumes have no capacity limit here.
Provision a dedicated filesystem or host quota and monitor its free space.

## Install the published images

Each release has one record naming a tested set of images and the source
revision they were built from. These commands read the current record, check
out its revision, create the access credential, and start the services. The
standard set downloads about 2 GB:

```sh
git clone https://github.com/chrisbennight/mcp-printable-rs.git && cd mcp-printable-rs
record=ghcr.io/chrisbennight/mcp-printable-release:main
docker pull --platform linux/amd64 "$record"
git checkout "$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$record")"
python3 scripts/create-local-secret
docker image inspect --format '{{range split "server blender cad slicer" " "}}PRINTABLE_{{upper .}}_IMAGE={{index $.Config.Labels (printf "org.printable.%s.image" .)}}@{{index $.Config.Labels (printf "org.printable.%s.digest" .)}}{{println}}{{end}}' "$record" > .dev/compose.env
docker compose --env-file .dev/compose.env up -d --wait --wait-timeout 600
python3 scripts/printable_client.py status
```

`.dev/compose.env` now pins every image by digest. To update later, run
`git fetch`, then repeat the commands from `record=` onwards, except
`create-local-secret`. Writing the file again removes every line you added, so
add them back before `docker compose up`: the GPU line below, and settings such
as `COMPOSE_PROFILES` or `PRINTABLE_WORKSPACE_BUDGET_MIB`. For the photograph
worker, run its command below again instead of copying the old image line. Save
the live scene with a checkpoint first, because updating restarts Blender. See
[releases](releases.md) to verify a set before running it.

## Use an NVIDIA GPU

Install the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html),
check that `nvidia-smi` works on the host, and add one line before `docker
compose up`:

```sh
echo COMPOSE_FILE=compose.yaml:compose.gpu.yaml >> .dev/compose.env
```

[`compose.gpu.yaml`](../compose.gpu.yaml) gives the GPU to every service that
can use it. Without that line the same installation runs on the processor, even
on a machine that has a GPU; `status` shows which one is in use. With it, Blender
refuses to start if the GPU is unusable instead of quietly rendering slowly.

`PRINTABLE_GPU_DEVICE` selects a device index or UUID exposed by the NVIDIA
runtime (default `0`). The services share that allocation; they do not reserve
the whole physical GPU or stop other GPU users. See Docker's
[device reservation guidance](https://docs.docker.com/compose/how-tos/gpu-support/).

`compose.photo.yaml` and `compose.obico-gpu.yaml` are gone: turn those services on with
`COMPOSE_PROFILES=photo`, `COMPOSE_PROFILES=obico`, or `COMPOSE_PROFILES=photo,obico`.

## What works without a GPU

These need an NVIDIA GPU and are refused without one:

- `photo.object`: generating an object's shape from a photograph, with Pixal3D
  or TRELLIS.2.
- MoGe-3 models in `photo.analyze` and `photo.relief`. The default models work
  without a GPU.

Everything else in the table below works on the processor, some of it slowly.

`status` lists the affected features of the running installation under
`gpu.limits`, each `slow` or `unavailable` with the reason. A photograph worker
or Blender that has not answered, or that chooses its own device, is reported
as `unknown`. A request for an unavailable feature is refused at once.
For up to about half a minute after switching between GPU and processor, `status`
can still name the photograph worker's previous device, but the worker itself
refuses an object request it cannot run and gives the reason.

| Feature | Without a GPU | Evidence |
| --- | --- | --- |
| OpenSCAD, CAD and STEP, mesh checks, print preparation, texture relief | Works; never uses a GPU | CI runs OpenSCAD, CAD and STEP without a GPU |
| Slicing, plate thumbnails, toolpath previews | Works; always drawn in software | CI, without a GPU |
| Lithophanes; relief from a finished analysis | Works; never uses a GPU | 0.2-0.3 s, [measured](../evidence/photo-geometry-gpu-cpu.md) |
| Head geometry and bust preparation | Works; never uses a GPU | Read from the code |
| Blender modeling, scenes, STL import and export | Works | CI, without a GPU |
| EEVEE renders, native viewport and editor captures | Works, but slow: graphics are drawn in software | A default 512 px still took 21 s against 7 s with an RTX 4090, on eight threads of a Core i9-13900K |
| Cycles renders | Works; large renders are slow | On the same machine, a 2048 px still with 1,024 samples took 23 s against 15 s; a default 512 px still took 1-2 s on either |
| Photograph analysis (`photo.analyze`), and relief from it | Works | 48-54 s against 20-24 s with an RTX 4090, [measured](../evidence/photo-geometry-gpu-cpu.md) on a 24-core processor. MoGe-3 models need a GPU; the defaults without one do not use them |
| Heads from photographs (`head.reconstruct`, `photo_to_bust`) | Works | About 30-40 s on a [busy four-core processor](flame-models.md) |
| `photo.depth`, and `normals` in `photo.analyze` and `photo.relief` | Slow; keep the image side at 1024 px | A benchmark took 303 s at 1024 px and 935 s at 2048 px for depth and normals, [measured](../evidence/depth-benchmark.md) on a 32-thread processor. It used 32-bit numbers, as `normals` does here. `photo.depth` uses 16-bit ones, whose time was not measured; its default limit is 900 s |
| `photo.object` (Pixal3D and TRELLIS.2) | Needs a GPU; refused | TRELLIS.2's code requires CUDA. Pixal3D has produced a shape on a processor, but no time was recorded, so it is not offered |
| Obico print failure detection | Upstream supports it | Not tested here |

Photograph features also need the optional
[photograph worker](#add-the-photograph-worker) and their model files. Times are
for one machine; a slower processor takes longer. If EEVEE previews take too
long, set `PRINTABLE_BLENDER_EEVEE_SAMPLES=8` in `.dev/compose.env`: each scene's own
sample count (64 by default) is then replaced by a lower one, with noisier
shadows and edges.

## Add the photograph worker

The worker's image adds about 3.6 GB. The models for photograph analysis and
TRELLIS.2 download on first use; head reconstruction, `photo.depth` and Pixal3D
need model files you supply. Add the image from the same release record and turn its profile on:

```sh
docker image inspect --format 'PRINTABLE_RECON_IMAGE={{index .Config.Labels "org.printable.recon.image"}}@{{index .Config.Labels "org.printable.recon.digest"}}' "$record" >> .dev/compose.env
echo COMPOSE_PROFILES=photo >> .dev/compose.env
docker compose --env-file .dev/compose.env up -d --wait --wait-timeout 600
```

On a machine with fewer than eight processors, also set `PRINTABLE_RECON_CPUS`
to the number it has, because Docker refuses a higher limit. The worker may use up to 24 GB of memory; set
`PRINTABLE_RECON_MEMORY` to change that.
See [photograph analysis](photo-geometry.md), [objects](photo-object.md) and
[heads](flame-models.md) for models and licenses.

## Build the images instead

To build locally, start from a clean checkout and build all images from that
one revision:

```sh
git diff --exit-code && git diff --cached --exit-code
revision=$(git rev-parse HEAD)
docker build --build-arg SOURCE_REVISION="$revision" -t printable-server:local .
docker build --build-arg SOURCE_REVISION="$revision" -f blender/Dockerfile -t printable-blender:local .
docker build --build-arg SOURCE_REVISION="$revision" --target cad-runtime -t printable-cad:local .
docker build --build-arg SOURCE_REVISION="$revision" --target slicer-runtime -t printable-slicer:local .
python3 scripts/create-local-secret
for role in server blender cad slicer; do
  docker image inspect --format "PRINTABLE_$(echo $role | tr a-z A-Z)_IMAGE={{.Id}}" printable-$role:local
done > .dev/compose.env
```

Then start the services and check `status` as above.

## Configuration notes

The digests or image IDs in `.dev/compose.env` prevent a later tag change from
silently replacing a component.
Do not combine images from different revisions.

The secret helper creates `.dev` with mode `0700` and a cryptographically random
bearer. It preserves an existing credential. Compose bind-mounts the secret
file only into the server; its file mode permits container UID 10001 to read it,
while the private parent directory restricts other host users. Keep `.dev`
private. Do not paste the bearer into commands, issue reports, or client logs.

The server listens at `http://127.0.0.1:8000/mcp`. Its `/healthz` endpoint checks
process liveness and `/readyz` reports dependency readiness. The status command
also reports live Blender and render-worker state. Correct missing or unhealthy
dependencies before modeling; a healthy HTTP process alone is not a ready
modeling service.

The one-shot initialization service changes ownership of the dedicated
workspace volume root. Application services run as UID 10001 with read-only
root filesystems, dropped capabilities, bounded temporary storage, and no host
display or Docker socket. Blender has no published ports and uses an internal
control network. The server additionally has a frontend network for its
loopback port; this configuration does not prohibit server outbound traffic.
The server contacts public sites only when the [model library](model-library.md)
is enabled.

## Make and retrieve a bracket

Run the deterministic tutorial on the new installation:

```sh
python3 scripts/quickstart.py .dev/first-bracket
```

It saves the previous live scene, replaces it with a bracket, compiles and
validates its STL, produces a dimensioned PNG, saves a Blender checkpoint, and
submits a small turntable job to the background worker. It downloads the STL,
PNG, BLEND, and MP4 into the new directory and records inspection, validation,
and job metadata there. The previous checkpoint path and submitted job ID are
printed. Choose a new output directory for another run; do not retry a failed
mutation blindly. Inspect the saved metadata and service status first.

The bracket is a demonstration, not a certified load-bearing part. Review the
validation report and dimensions before slicing and printing.

## Connect a client

Configure an HTTP MCP client with the endpoint above and an Authorization
header using the bearer from `.dev/mcp-bearer` through that client's protected
credential settings. The protocol is streamable HTTP; stdio is not supported.
The included direct client reads the credential file itself:

```sh
python3 scripts/printable_client.py call inspect examples/quickstart/inspect.json
python3 scripts/printable_client.py download model.stl ./model.stl
```

The download command publishes an immutable snapshot, requests a one-use HTTP
grant, streams the bytes, and verifies size and SHA-256 before creating the
destination. It refuses redirects and overwriting existing files. Downloads
stream at the artifact's declared size without a client capacity ceiling.
Ordinary MCP clients may support tools but lack the custom
`files/authorizeDownload` extension; use this command to retrieve their files.
No gateway is required, and file bytes are not returned as chat text.

## Reverse proxy and browser requests

For remote access, terminate HTTPS at a trusted proxy and keep the upstream
port on loopback or an equivalently restricted network. Set the external Host
forms in `PRINTABLE_ALLOWED_HOSTS`. Set `PRINTABLE_DOWNLOAD_BASE_URL` explicitly,
for example `https://printable.example.com/parts/`. A proxy using that prefix
must route `/parts/mcp` to `/mcp` and `/parts/file-transfers/` to
`/file-transfers/`, preserving authorization and session headers. Disable
response buffering for MCP event streams. Neither forwarded Host nor forwarded
scheme headers control upload or download links. Both transfer directions use
the configured base URL; the setting retains its existing download-oriented name.

Browser Origin headers are rejected by default. If a trusted browser client is
needed, set `PRINTABLE_ALLOWED_ORIGINS` to its exact scheme, host, and optional
port. This setting does not enable CORS or replace bearer authentication.
Non-browser clients normally send no Origin header.

## Stop, restart, and credentials

```sh
docker compose --env-file .dev/compose.env stop
docker compose --env-file .dev/compose.env up -d --wait --wait-timeout 600
```

Models and job metadata persist in the named workspace volume. A live scene is
not a saved checkpoint: save it with `scene` action `checkpoint` before stopping.
Restore that checkpoint explicitly after restarting. Isolated render jobs use
their persisted source snapshots and resume recorded progress; see
[render recovery and rollback boundaries](render-worker.md#runtime-identity-and-recovery).

For bearer rotation, stop the server, replace the credential through a protected
local process with the same format and permissions, recreate the server so its
secret mount uses the new file, and update client credential stores. The server
reads credentials at startup. Never remove the workspace volume to rotate a
credential. Avoid `docker compose down --volumes`: it deletes saved work.

See the [automated recovery evidence](../evidence/installation-recovery.md) for
the tested backup, damaged-metadata, and disk-exhaustion boundaries.
