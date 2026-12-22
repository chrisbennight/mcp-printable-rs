# An object from a photograph

For choosing a photo workflow and seeing actual output, start with
[Images, reliefs, molds, and busts](workflows/images-to-models.md).

The `photo` tool's `object` action generates the 3D shape of the one object,
figure or character in a workspace photograph and writes it as an STL.
By default the shape comes from [Pixal3D](https://github.com/TencentARC/Pixal3D), which
aligns the generated geometry with the picture's pixels. Only the shape is
generated: Pixal3D's colour stages are never run, because a single-colour
print does not need them and skipping them saves time and memory.

The action runs in the optional photograph worker, the same service that
estimates depth and reconstructs FLAME heads, on its GPU. The `object` action
runs while the worker reports a usable Pixal3D model or a configured
[TRELLIS.2 runtime](#trellis2). A request for a model the worker has not
reported ready, including the default `pixal3d` on a worker with only
TRELLIS.2, returns `unavailable` without reaching the worker. Status reports
`object.ready` and lists the ready models in `object.models`.

## What it writes

A request names a workspace photograph and the STL to write:

```json
{"action": "object", "params": {
  "image": "photos/figure.jpg",
  "mesh_path": "objects/figure.stl",
  "resolution": 1024,
  "size_mm": 120
}}
```

The STL is binary, in millimetres, with Z up and the subject facing -Y, as the
camera saw it. It is centred on the origin and stands on Z = 0. Its longest
side is `size_mm` long, 5 to 2000 mm (default 100). Existing files are kept
unless `overwrite` is true. By default the generated surface is rebuilt as one
checked, printable solid before it is written; see
[from the mesh to a print](#from-the-mesh-to-a-print).

The other choices are:

- `model`: `pixal3d` (the default) or `trellis2`, when configured. Their image
  conditioning differs, so they can produce different plausible interpretations
  of the same photograph. Existing requests continue to use Pixal3D.
- `resolution`: 512, 1024 (default) or 1536 voxels across the surface. Higher
  resolutions keep finer detail and take longer, use more GPU memory and give
  larger meshes. At 1536 the shape is coarsened in steps of 128 towards 1024
  while it has 49,152 or more voxels in its last generation stage, as Pixal3D
  does.
- `steps`: sampling steps for each generation stage, 1 to 50. The default is
  the published pipeline's, 12. Fewer steps are faster and rougher.
- `seed`: the generator's noise (default 42). Another seed gives another
  plausible shape, which helps when the first one is wrong.
- `fov_degrees`: the horizontal field of view, 5 to 90 degrees, of the square
  that frames the subject. See [Camera](#camera).
- `target_triangles`: the triangles the mesh is simplified towards, 10,000
  to 4,000,000 (default 1,000,000, as Pixal3D's own export uses). See
  [Mesh size](#mesh-size).
- `simplify`: TRELLIS.2 only, true by default. False writes every generated
  triangle. Omit `target_triangles` when false. Full-detail files can exceed 1 GB.
- `raw_surface`: true writes the generator's surface without the solid
  rebuild. The default, false, is recommended for printing; with
  `simplify: false` the default is true, since that output exists to keep
  every generated triangle.
- `background`: true runs Pixal3D as a retained job. By default Pixal3D returns
  its result in the same request. TRELLIS.2 always uses a retained job;
  `background: false` is rejected for that model.

The result reports the triangle count written and the count generated, the
mesh's size in millimetres, the
resolution reached, the steps used, the voxel counts of the structure and last
shape stages, the seed, the field of view and where it came from, whether the
background was removed, the device, the time taken, each stage's time and,
on a GPU, its peak memory, the photograph's SHA-256 and the written
artifact. A rebuilt object adds `solid_rebuild` and `validation`, described in
[from the mesh to a print](#from-the-mesh-to-a-print); a raw one reports
`raw_surface: true`. A Pixal3D request without `fov_degrees` adds
`photo_analysis`, which names the cached analysis whose focal length set the
view or says that none was found.

## Retained generation jobs

TRELLIS.2 returns a `job_id` promptly, including when the model files still need
downloading. The worker saves the photograph, request and resource settings
before admitting the job. Editing the original photograph or disconnecting the
client does not change or cancel it. Pixal3D supports the same workflow with
`background: true`.

Use the read-only `photo_read` tool to inspect the job:

```json
{"action": "status", "params": {"job_id": "<returned job_id>"}}
```

Status reports the state and current phase, such as preparing models, waiting
for the GPU, generating or delivering. A successful job includes the result and
artifact. Add `detail: true` to inspect its retained request and source hash.
`photo_read` `list` accepts `offset` and `limit` to discover recent jobs. The
`photo` tool's `cancel` action accepts a
`job_id`; cancellation is available until publication starts. The job becomes
`cancelled` after its subprocess has been killed and reaped. Check the returned
`cancellable` and `cancellation_requested` fields rather than assuming that a
cancellation request deleted an output.

Retained jobs stay inspectable when no photograph models are ready. The
`status` tool's `photo_jobs` section says whether they can be reached:
`available` is `true` when the worker holds retained jobs, `false` when it
reports none, and `null` when that cannot be determined. A `null` comes with a
`reason`: `worker_unreachable` when the worker did not answer its last
readiness check, `history_unreadable` when it cannot open its job history or
reach its workspace, or
`not_configured` when no photograph worker is configured. The section reflects
the server's last readiness check. The server checks again 30 seconds after
each check finishes, and a check waits up to 60 seconds for an answer, so the
section can be more than a minute old: a job admitted since then may not be
counted yet, and a worker that stopped answering may still appear available.
`photo_read` `list` answers from the worker directly. An
unknown history does not mean earlier jobs were deleted; check again once the
worker answers.
While no photograph model is ready and `available` is not `true`, `photo_read`
`status` and `list` and `photo` `cancel` return `unavailable` with the same
explanation; the refusal names the tool and action, for example "`photo_read`
`status` is unavailable", and points to the `status` tool's `photo_jobs`
section. When a model is ready, these actions go to the worker. The worker
opens its job history when it starts, during each readiness check, and before
a submit or cancel. `photo_read` `status` and `list` do not open the history
themselves: until it is open they return `jobs_unavailable` with the cause.
A job ID the history does not hold returns `job_not_found`; the job may
have been removed, so check `photo_read` `list` for the jobs still kept.

The worker runs one GPU operation at a time. Model downloads happen before
acquiring that GPU slot. `PRINTABLE_RECON_PHOTO_QUEUE_DEPTH` (default 8) bounds
the admitted queued and running object jobs; a full queue reports `busy`.
Retained photographs and job metadata count towards workspace storage usage.
An admission whose persistence cannot be confirmed returns `outcome_unknown`
with its job identifier and does not start generation. Inspect the retained
storage before submitting again.

Jobs survive client disconnects, but execution is never replayed automatically
after a worker restart. Unfinished work becomes `interrupted`; a restart during
publication reports `outcome_unknown`. Inspect `mesh_path` before submitting
again. Job history remains discoverable when generation models are absent.
These identifiers belong to `photo` and `photo_read`; rendering jobs use the
separate `job` and `job_read` tools.

## Mesh size

The generator's surface follows its voxels, so its triangle count grows with
the subject's detail and is expected to grow about fourfold with each
doubling of `resolution`. A detailed figure generated on the processor at
512 had 4.6 million triangles, a 230 MB STL, so at 1024 such a subject is
expected to have tens of millions. The worker therefore simplifies the surface before writing it:

- A surface above 4 million triangles is first coarsened by merging the
  vertices in each cell of a grid a few voxels across, which needs little
  memory and runs where the surface was made.
- Quadric edge collapse then brings it to `target_triangles`, keeping the
  shape's form where it removes triangles. It needs about 350 bytes of
  processor memory per triangle, so at most about 1.5 GB.
- Simplification stops early on parts it cannot simplify without folding the
  surface, so a low target may leave more triangles than asked. The result
  reports the count written.

On that figure, simplifying 4.6 million triangles to 1 million took about
2 seconds on the processor and kept its detail visibly intact. Raise
`target_triangles` for a large print with fine detail; lower it for a quick
look or a small print.

## TRELLIS.2

Select the optional shape generator explicitly:

```json
{"action": "object", "params": {
  "model": "trellis2",
  "image": "photos/figure.png",
  "mesh_path": "objects/figure-trellis.stl",
  "resolution": 1024,
  "size_mm": 120,
  "simplify": true
}}
```

This path uses the pinned [TRELLIS.2](https://github.com/microsoft/TRELLIS.2)
shape networks, DINOv3 image conditioning and Printable's existing BiRefNet
background removal. Texture generation does not run. A photograph with real
transparency supplies its own foreground mask. `fov_degrees` applies only to
Pixal3D and is rejected for TRELLIS.2.

Inactive transformer weights stay on disk. Each active block is read directly
into GPU memory and released after execution, without retaining a CPU weight
copy. Tiled decoding and chunked mesh extraction bound temporary tensors.
Background removal, generation and mesh delivery run in separate processes so
each releases its memory before the next begins. Simplified delivery coarsens
a preparation copy in memory when the host and container limits leave enough
room (about 4.4 GB for 25 million triangles), otherwise with slower disk-based
sorting and bounded buffers; both give the same result. The bounded final
simplifier follows. Full-detail delivery streams every original triangle
without coarsening. Neither path
repairs the generated surface or proves it is printable.
Tiled decoding can produce small numerical and topology differences from
untiled upstream inference. Inspect fine features before printing.

The default PyTorch allocation budget is 4096 MiB. This is an allocator budget,
not a limit on total driver memory, and Docker's GPU reservation does not impose
a VRAM limit. The runtime requires Linux/amd64 and an Ampere or newer NVIDIA GPU
with a driver compatible with the image's CUDA 13 build. Resolution, subject
complexity, driver overhead and other GPU users affect whether a job fits.
An out-of-memory failure is reported; the worker does not silently reduce
requested detail. The upstream cascade may still report a lower achieved
resolution when its token budget requires it.

Results report the peak process resident memory (`peak_ram_bytes`), peak PyTorch
GPU allocation (`peak_gpu_memory_bytes`), process times and inference stage
times. Process resident memory includes model loading and mapped checkpoint
pages. It does not measure the container's aggregate file cache or total driver
allocation; use host/container measurements when qualifying a resource profile.
CPU-only CI checks the software contracts and does not establish GPU performance.

[Integrated GPU measurements](../evidence/trellis2-low-vram.md) record the
qualified inputs, peak process RAM, sampled driver memory, disk I/O and runtime,
including the difference between an allocator-constrained card and a physical
low-memory GPU. Generated artifacts still need topology inspection and repair.

### Persistent models and scratch storage

Enable the runtime by setting `PRINTABLE_RECON_TRELLIS_CACHE` in the photograph
worker. Map that directory and `PRINTABLE_RECON_TRELLIS_SCRATCH` (default
`/scratch/trellis2`) to disk volumes writable by uid 10001. Checkpoints are absent
from the image. On first use the worker downloads the files in
[the pinned model manifest](../recon/models/trellis2.json), verifies every size
and SHA-256, then publishes one complete snapshot. Failed downloads retain
partial files for retry; a complete verified snapshot can run offline.
The server's `status` tool reports preparation as `not_prepared`, `preparing`,
`prepared`, `failed` or `interrupted`, with the time of the last completed
verification when available. This status query does not hash the checkpoints
or contact the network. Every generation verifies them again before use, so
`prepared` describes the last verification rather than a guarantee that files
have not subsequently changed.

The manifest needs approximately 11 GB for shape and image model data. Allow
at least 20 GB of scratch capacity for high-detail generation and delivery,
plus space for the final workspace artifact and its atomic publication copy.
These are initial provisioning allowances, not a measured upper bound. Model
revisions have separate snapshots; keep room for both during upgrades. Fast
local SSD storage is recommended because disk streaming repeatedly rereads
transformer blocks. Slow disks can substantially increase job time. Large
arrays and output files must not use a RAM-backed `/tmp`.
The scratch volume also retains Triton and CUDA kernel caches between jobs.
Job files use leased managed scratch directories. Startup reclaims inactive
job files and protects files still owned by native processes. Kernel caches
remain available. Failed cleanup remains pending and is logged.
The image supplies the compiler and headers Triton needs for its first-use
kernel launchers; the CUDA extension build toolkit stays in the build stage.

Only model preparation receives `HF_ENDPOINT`, an operator-configured
Hugging Face base URL or compatible proxy. Its default is
`https://huggingface.co`; URLs containing credentials, a query or a fragment
are rejected. Configure network access and sufficient download timeouts for
first use. Inference processes receive no Hub credentials and run offline.

The official [DINOv3 model](https://huggingface.co/facebook/dinov3-vitl16-pretrain-lvd1689m)
has separate license and access requirements. If needed, inject an authorized
`HF_TOKEN` through the deployment's secret mechanism, only into the worker's
process environment. A configured proxy may handle authorization itself. The
worker also reuses byte-identical DINOv3 and BiRefNet files from an existing
`PRINTABLE_RECON_OBJECT_MODEL` mount, copying and verifying them into its cache.
It never downloads Python code at run time.

[compose.photo.yaml](../compose.photo.yaml) is an optional overlay for the
standard installation. Set `PRINTABLE_RECON_IMAGE` to the matching immutable
reconstruction image from the same release record as the other services, then
use `docker compose -f compose.yaml -f compose.photo.yaml up -d`. The overlay
provides disk-backed named volumes (including the photograph analysis model
cache, which enables `photo.analyze` and `photo.relief`), download egress,
8 CPUs and a 24 GiB memory
limit with no additional swap; set `PRINTABLE_RECON_MEMORY` (for example `32g`)
to change it. The default GPU photograph analysis was measured at about
10.5 GiB of memory, so the limit leaves room for one analysis or generation at a
time. Kernels the photograph analysis compiles at run time are cached on the
`compile-cache` volume through `TRITON_CACHE_DIR`, because `/tmp` does not
allow executable files; TRELLIS.2 keeps its own caches on `trellis-scratch`.
These are configurable starting allocations; qualify them against actual
workloads and reserve disk capacity separately.
It adds no public worker port.

Worker settings include `PRINTABLE_RECON_TRELLIS_VRAM_MIB` (default 4096),
`PRINTABLE_RECON_TRELLIS_TIMEOUT_SECONDS` (default 21600 for inference and
delivery together), and `PRINTABLE_RECON_TRELLIS_PREPARATION_TIMEOUT_SECONDS`
(default 86400 for model preparation). The server reads process environment;
it does not load `.env.example` automatically.

## Running out of GPU memory

`PRINTABLE_RECON_TRELLIS_VRAM_MIB` caps only the TRELLIS.2 process's own
allocations, and Pixal3D has no cap. Neither can reserve memory: other
software on the same GPU, such as a Blender instance rendering with CUDA or
OptiX, can leave less free memory than a stage needs, even when the budget
would allow more.

When a stage runs out of GPU memory, the job fails with `resource_limit` and
a message that names the stage and, when the device can still be queried,
reports the GPU's free and total memory, how much the job held, and about how
much other processes held. For example:

```text
the GPU ran out of memory during background removal: 1.1 GiB of 16.0 GiB was
free, this job held 0.6 GiB of its 4.0 GiB budget and other processes held
about 14.3 GiB. To continue, retry when other GPU work has finished.
```

The worker cannot tell how much the failed request asked for, so the message
lists every remedy the figures leave open rather than naming one cause:

- **Retry when other GPU work has finished**, always offered. "Other
  processes" is total minus free minus what the job held, so it also includes
  the job's own CUDA context, typically well under 1 GiB.
- **Lower the resolution**, offered only for stages whose memory depends on
  it and only above the lowest resolution, 512. Background removal and
  TRELLIS.2 model loading use the same memory at every resolution. Later
  stages either work at the requested resolution or keep finer image
  features in memory for a later stage.
- **Raise the budget** (`PRINTABLE_RECON_TRELLIS_VRAM_MIB`), offered only for
  TRELLIS.2, only when more memory was free than the budget still allowed,
  and only when the budget is below the GPU's total memory.

## Photographs that work

- One subject, whole in the frame, against a background that contrasts with
  it. The background is removed with BiRefNet unless the photograph already
  has transparency, in which case its alpha channel marks the subject.
- Even light, no strong shadows, and a view that shows the subject's
  character. The sides the camera did not see are the model's invention.
- Toys, figures, sculptures, animals, furniture and everyday objects suit it.
  Very thin parts, transparent or mirror-like surfaces and scenes of several
  objects do not.

If the background removal finds no subject, the request fails with
`no_shape`. Try a photograph with a plainer background, or one that already
has transparency.

## Camera

Pixal3D places the subject in a cube seen through a pinhole camera, and the
field of view decides how much perspective the shape inherits from the
photograph. The worker chooses it in this order:

1. `fov_degrees` in the request.
2. A focal length the user gave to [`analyze`](photo-geometry.md#analyse-a-photograph)
   as `focal_length_px`, recorded in a cached analysis of the same
   photograph, matched by its SHA-256. `fov_source` is `analysis`.
3. The photograph's 35 mm equivalent focal length, from its Exif metadata.
   This is the camera's own value. Phone and camera photographs usually carry
   it; screenshots and edited images often do not. `fov_source` is
   `photograph`.
4. A focal length a cached analysis estimated. Depth Pro 2's estimates were
   8.3% from the Exif values on average in the
   [depth benchmark](../evidence/depth-benchmark.md#focal-length), so they are
   used only when the photograph has no Exif focal length. `fov_source` is
   `analysis`.
5. Otherwise 20 degrees, the camera of the example rig Pixal3D ships. This is
   an assumption, and the result says so in `fov_source`.

Each focal length is scaled to the part of the picture that frames the
subject. No new analysis is started: run `analyze` first to use one.
`photo_analysis` in the result names the cached analysis, its focal length and
whether it was given only when that focal length set the view; otherwise it
says that the photograph's own focal length or the default was used.

A shape that looks stretched towards or away from the camera usually means
the field of view is wrong. Try again with a narrower view, such as 15 degrees,
or a wider one.

## Memory use

Pixal3D has three 1.3-billion-parameter flow transformers, two decoders, and
the image models DINOv3, NAF and BiRefNet. The worker never holds them
together:

- Each stage loads only its own network, runs it and releases it before the
  next one loads. The stages are background removal, image features, the
  structure, the shape at 512 and, above 512, the subdivision and the finer
  shape, and finally the surface.
- Each weight is read from disk on its own and converted straight to the
  precision it runs in on the GPU: bfloat16 for the transformers' blocks and
  float16 for the decoders, as Pixal3D runs them. The published checkpoints
  store 32-bit weights, so a transformer takes about 2.7 GB on the GPU
  instead of 5.5 GB. The process never holds a whole checkpoint in its own
  memory.
- DINOv3 runs once for each picture size and is released before the first
  transformer loads. The image features each voxel needs are sampled only at
  the voxels present, not over the whole grid.
- NAF's upsampling attends from each output pixel to the low-resolution
  features around it directly, without enlarging those features to the
  output size first.
- The sparse convolutions run on the voxels present, in plain PyTorch. They
  and the feed-forward layers work through the voxels or tokens in chunks,
  so their temporary tensors stay small. Pixal3D needs no compiled CUDA
  extensions beyond PyTorch's own.
- The worker runs one photograph job at a time, shared with depth
  estimation and head reconstruction. Each job runs in its own process,
  which returns all of its memory when it exits.

Peak GPU memory is therefore one network, its activations and the small
results passed between stages. On an NVIDIA GeForce RTX 4060 Ti with 16 GB, a
job at the default resolution of 1024 took 96 seconds. Its largest stage,
background removal, peaked at 3.3 GB of GPU memory, and each transformer stage
peaked between 2.9 and 3.3 GB. Other GPUs, photographs and settings differ, so
read each stage's `peak_gpu_memory_bytes` in your own results. A job that runs
out of GPU memory fails with `resource_limit` and leaves the worker ready for
the next one; see [Running out of GPU memory](#running-out-of-gpu-memory).

The price is disk reading: each job reads its stages' weights from disk,
about 20 GB at resolutions above 512 and 14 GB at 512. The operating system's file
cache keeps them between jobs when the host has memory to spare.

## Supply the model

The Pixal3D model files are not included. Put them in one directory laid out like
this:

```text
pixal3d/
  pipeline.json
  ckpts/ss_flow_img_dit_1_3B_64_bf16.json, .safetensors
  ckpts/ss_dec_conv3d_16l8_fp16.json, .safetensors
  ckpts/slat_flow_img2shape_dit_1_3B_512_bf16.json, .safetensors
  ckpts/slat_flow_img2shape_dit_1_3B_1024_bf16.json, .safetensors
  ckpts/shape_dec_next_dc_f16c32_fp16.json, .safetensors
  dinov3/config.json
  dinov3/model.safetensors
  naf/naf_release.pth
  birefnet/model.safetensors
```

These commands fetch them with the Hugging Face command-line client and curl:

```sh
hf download TencentARC/Pixal3D pipeline.json \
  ckpts/ss_flow_img_dit_1_3B_64_bf16.json ckpts/ss_flow_img_dit_1_3B_64_bf16.safetensors \
  ckpts/ss_dec_conv3d_16l8_fp16.json ckpts/ss_dec_conv3d_16l8_fp16.safetensors \
  ckpts/slat_flow_img2shape_dit_1_3B_512_bf16.json ckpts/slat_flow_img2shape_dit_1_3B_512_bf16.safetensors \
  ckpts/slat_flow_img2shape_dit_1_3B_1024_bf16.json ckpts/slat_flow_img2shape_dit_1_3B_1024_bf16.safetensors \
  ckpts/shape_dec_next_dc_f16c32_fp16.json ckpts/shape_dec_next_dc_f16c32_fp16.safetensors \
  --local-dir pixal3d
hf download facebook/dinov3-vitl16-pretrain-lvd1689m config.json model.safetensors \
  --local-dir pixal3d/dinov3
hf download ZhengPeng7/BiRefNet model.safetensors \
  --revision e2bf8e4460fc8fa32bba5ea4d94b3233d367b0e4 --local-dir pixal3d/birefnet
mkdir -p pixal3d/naf
curl --fail --location --output pixal3d/naf/naf_release.pth \
  https://github.com/valeoai/NAF/releases/download/model/naf_release.pth
```

The download is about 19 GB. Check each model's licence before you use it:

- Pixal3D's checkpoints are published under the MIT License.
- DINOv3 is published under Meta's DINOv3 License, which Hugging Face asks
  you to accept before the download.
- NAF's weights are published under the Apache License 2.0.
- BiRefNet's weights from `ZhengPeng7/BiRefNet` are published under the MIT
  License. `briaai/RMBG-2.0` has the same network and may be used in its
  place; its licence does not allow commercial use.

`naf_release.pth` is a PyTorch pickle. The worker opens it with PyTorch's
weights-only loader, which builds tensors only and never runs code from the
file. The other files are safetensors and JSON. The worker runs no code from
the model directory: BiRefNet's network definition is pinned in the image at
a checked revision.

## Run the worker

Mount the Pixal3D directory into the photograph worker, read-only, at
`/models/pixal3d`, or name another path with `PRINTABLE_RECON_OBJECT_MODEL`.
Add this to the `recon-worker` service from
[Run the worker](flame-models.md#run-the-worker):

```yaml
services:
  recon-worker:
    volumes:
      - ./pixal3d:/models/pixal3d:ro
```

Object generation needs a CUDA GPU: give the worker container one, as the
GPU reservation in [Run the worker](flame-models.md#run-the-worker) does;
the published image carries PyTorch built for CUDA 13.0. When the worker's device is `auto` and no GPU is visible, a request fails
with `unavailable` rather than running for hours on the processor; setting
`PRINTABLE_RECON_DEVICE` to `cpu` forces the processor.

The worker writes the STL to its temporary directory before committing it to
the workspace, so give `/tmp` room for the largest mesh you expect. Each
request must finish within `PRINTABLE_RECON_OBJECT_TIMEOUT_SECONDS`, 1800 by
default and at most 3600. The `status` tool reports `object.configured` and
`object.ready`, and the worker's `/readyz` answer lists any missing model files
under `missing.object`.

## From the mesh to a print

The generator's surface, like Pixal3D's own, may have holes, small separate
pieces, edges shared by more than two triangles, triangles facing
inconsistently and self-intersections. Unless `raw_surface` is true, the worker
therefore rebuilds it before writing it, with the same preparation as the
`scene` tool's [`prepare_print`](mesh-assessment.md#prepare-a-mesh-for-printing):

- Openings are closed, inconsistent facing is fixed, every closed piece is
  turned to face outwards, and the surface is rebuilt as one exact solid
  with facets 0.4% of the generated surface's longest side, at least 0.1 mm;
  after rescaling to `size_mm` that is about 0.4% of `size_mm` for a
  photograph of a single subject. `solid_rebuild.edge_length_mm` gives the
  facet size on the written mesh. With `target_triangles`, the facet length
  is chosen instead to give about that many triangles over the generated
  surface's area, at least
  0.1 mm. Finer
  detail is smoothed away; thin parts such as spokes and stems narrower than
  about two facets can break off and are then removed with the other pieces.
  When a major part that was joined to the rest is missing, the rebuild is
  tried once more at half the facet size unless `target_triangles` was given,
  and
  `solid_rebuild.finer_rebuild` reports its time and outcome. If a major part
  is still missing, `solid_rebuild.lost` says how much: do not print that
  object as complete, because the rest was enlarged to `size_mm`. Generate it
  again with `raw_surface: true` and the same seed, then run `scene`
  `prepare_print` with a smaller `edge_length_mm`.
- Only the largest part of the rebuilt solid, the one enclosing the most
  volume, is kept, since a photograph shows one subject and separate pieces
  are generator debris; `solid_rebuild.smaller_parts` counts those removed.
  The facet size follows the whole generated scene, so in a cluttered
  photograph a small subject gets fewer facets for its size: in the chess
  photograph measured in the [rebuild evidence](../evidence/photo-object-rebuild.md),
  the kept piece ended with facets 1.2 mm long after rescaling. Crop the
  photograph to the subject, or set a smaller `edge_length_mm` with
  `raw_surface: true` and `scene` `prepare_print`, for more detail.
  The result is then scaled again so that its longest side is
  `size_mm`, centred on the origin and standing on Z = 0, since the generator
  sized the surface with the removed pieces included. `solid_rebuild.size_mm`
  gives the final size.
- Overhangs steeper than 45 degrees and walls thinner than 0.4 mm, a common
  FDM nozzle, are reported in `solid_rebuild.overhang` and `solid_rebuild.thin`,
  with the shells, volume and what was changed.
- The result must pass the strict check, a valid solid known to be free of
  self-intersections and of shells touching or crossing. `validation` is the
  `validate_mesh` report of the written mesh; walls are measured only in
  `solid_rebuild.thin`. A result that fails is not
  written: the request or job fails with `print_check_failed`.
- When the rebuild is refused or the geometry worker fails, for example by
  running out of memory, the generated surface is not lost. It is written
  beside the requested path under a new name, `NAME.raw-ID.stl` with a random
  `ID`, or `raw-ID.stl` when that name would exceed 255 bytes, so it never
  replaces an existing file, and the error message names it.
  If that publication fails, its own error is returned instead. Run `scene` `prepare_print` on it
  with other settings, such as a larger `edge_length_mm`. It is published in
  the job's publishing phase, so a job cancelled before then keeps nothing.
  A retained job records the path as `recovery_path` in its status before
  publishing, so an interrupted publication still names it.

The rebuild runs in the isolated geometry worker inside the photograph worker,
on the processor, under `PRINTABLE_GEOMETRY_WORKER_MEMORY_MIB` (default 1024). The
geometry worker starts with an empty environment, so no setting or credential
of the photograph worker, such as a model-download token, reaches it.
A one-million-triangle surface took about 3 seconds and 490 MiB, including the check, at the default
facet size in the [measurements](../evidence/print-prep-rebuild.md). The
strict check runs there too. The rebuild has whatever remains of the
generation deadline (`PRINTABLE_RECON_OBJECT_TIMEOUT_SECONDS`, or
`PRINTABLE_RECON_TRELLIS_TIMEOUT_SECONDS` for TRELLIS.2). Retained jobs report
the rebuild as their `delivering` phase. The result's `triangles` and
`size_mm` describe the rebuilt mesh that was written; `generated_triangles`
is the generator's own count.

Then check the object with `validate_mesh` and the printer's own settings, look
at the overhang report before choosing supports, and slice it with `slice`. For
another facet size, a plinth or hollowing, generate with `raw_surface: true`
and run `scene` `prepare_print` on the result.

## Limits

- The shape is a learned estimate. Hidden sides are invented, thin parts may
  be thickened or lost, and text and fine patterns are not reproduced.
- Scale is unknown. `size_mm` sets the longest side; measure the subject to
  choose it.
- One photograph gives one shape. Try another seed or another photograph when
  the first result is wrong.
- Colour is not generated.
