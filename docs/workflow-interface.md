# Workflow interface

For task guides and integration setup, start with the [documentation index](index.md).
This page describes the public workflow tools. Earlier prefixed
operation names remain internal handler identifiers and are not accepted as
public tool calls. The release smoke exercises the combined workflows over MCP.
After an update, refresh client or gateway discovery against the served catalog.
[Native observation](native-observation.md)
is available when the backend runs normal Blender with a private display.
Blender operations accept optional [scene preconditions](scene-state.md) and
return compact scene-state metadata through the shared handlers.
Presented renders support optional [exposure and illumination controls](presentation-controls.md).

## Requests

For on-demand contract discovery, read `printable://contracts` for the compact
tool/action index, then `printable://contracts/{tool}/{action}` for one action
or `printable://contracts/{tool}` for a direct-parameter tool. For example,
`printable://contracts/view/section` describes cutaway requests without loading
native viewport, dimensions, or overhang parameters. Input schemas are derived
from the advertised tool schemas and include only their reachable definitions.

`tools/list` carries an output schema only for tools that take their
parameters directly: `status`, `blender_execute`, `compare_renders`,
`validate_mesh`, `analyze_assembly` and `bake_texture`. A combined tool's output schema is in
its action contract. The response identifies its output schema scope:
`action` when the contract describes that action's results alone, which is
the case for every `printer`, `print` and `catalog` action, CAD `inspect` and
`export`, `slice` `inspect_layout` and `compare`, `slice_read`
`inspect_paint`, `project` `update`, `cover` and `reindex`, and `scene`
`prepare_print`; `tool` when it
describes every result the tool's own actions can return. A read-only twin and
its writing tool each list only their own results, so `artifact_read` does not
describe upload receipts and `head` does not describe the model list. Contract resources
for printer workflows also describe the rejected-call envelope, including typed
filament deficits and validation fields. Rejections retain the MCP `isError`
flag; other failures may use the general error envelope.
Each tool holds only read-only actions or only writing actions, so the
annotations in `tools/list` are true for every action of that tool. An action
contract carries that action's own MCP annotations when the operation behind it
declares them; `annotations_scope` is `action` in that case and `tool` when the
contract repeats the tool-wide annotations because the operation declares none
of its own. A tool that passes the whole request to one operation reports
`tool` scope for every action, unless that operation is declared read-only, as
the `skill` reader is.
Optional fields of a request's parameter objects are advertised without
`null` as a value: leave one out to use its default. A field that used to list
`null` still accepts it, and the server reads it as leaving the field out.
Nested data that results also return, such as a part family, keeps accepting
`null` so it can be sent back unchanged.
Contract resources do not invoke operations or grant authorization, and
annotations are hints rather than an authorization boundary. Direct MCP and
gateway Code Mode continue to invoke the advertised tool names.

The [direct-client example](selective-contracts.md) loads selected contracts,
retains full discovery, and records the actual schemas/results exposed during
an isolated modeling task. Host-specific model usage remains a separate
measurement.

Task searches can use organic/procedural modeling, materials or animation for
`blender_execute`, section/cutaway for `view`, and same-view comparison for
`compare_renders`. Use `edit` for its supported convenience operations before
choosing native Python. For comparison, render inputs using the same camera and
presentation settings first: `compare_renders` combines existing images, but
does not align cameras or verify that the views match. Search ranking is owned
by the client or gateway; verify these queries against the deployed catalog
after an update rather than treating local vocabulary checks as ranking proof.

Combined tools take an `action` and an operation-specific `params` object.
Each action's parameters are derived from the same Rust type used by its handler;
unknown actions, unrelated fields, and wrong parameter types fail before dispatch.
Existing handler-level range, state, and file checks still run before mutation.

| Tool | Actions or direct parameters |
| --- | --- |
| `status` | Optional direct `detail` (default false) |
| `skill` | `list`, `get` (bundled instructions for the client to run) |
| `inspect` | `scene`, `object`, `node_tree`, `editing_state`, `dependencies` |
| `edit` | `primitive`, `boolean`, `rename`, `rigid_rotation` |
| `blender_execute` | Direct `code`, `timeout_seconds`, optional `context` and `expected_scene` |
| `scene` | `open_project`, `attach_cad`, `clear`, `checkpoint`, `restore`, `import`, `export`, and `prepare_print` (rebuild a workspace STL as a checked printable solid without Blender; see [prepare a mesh for printing](mesh-assessment.md#prepare-a-mesh-for-printing)) |
| `scad_build` | `mesh`, `image`, `section` |
| `cad_build` | `model`, `import_step`, `inspect`, `export`, `cancel` |
| `cad_build_read` | `status` (read-only progress and results of a retained CAD build) |
| `slice` | `prepare`, `cancel`, `review`, `capture`, `inspect_layout`, `compare` |
| `slice_read` | `profiles`, `settings`, `status`, `inspect_paint` (read-only profile discovery, slice progress and 3MF paint inspection) |
| `view` | `native`, `dimensions`, `section`, `overhangs` |
| `render` | `scene`, `product`, `gallery`, `turntable` |
| `compare_renders` | Existing direct image-comparison parameters |
| `validate_mesh` | Existing direct mesh-validation parameters |
| `analyze_assembly` | Existing direct assembly-analysis parameters |
| `bake_texture` | Source STL, grayscale PNG, planar region, signed depth and new output STL |
| `job` | `submit`, `cancel` |
| `job_read` | `get`, `list`, `artifacts` (read-only render job progress and outputs) |
| `project` | `create`, `update`, `cover`, `reindex`, `revise`, `export_files`, `export_blender`, `family_put` |
| `collection` | `create`, `update`, `add_projects`, `remove_projects`, `delete` (group projects into [collections](project-collections.md), like folders; a project is in at most one) |
| `catalog` | `search`, `card`, `status`, `get`, `list`, `resolve`, `files`, `revision`, `family`, `families`, `family_select`, `collection_get`, `collection_list` (read-only access to the user's own [project library](project-library.md), projects and collections; designs on model sites are found with `library_read`) |
| `head` | `create`, `update`, `export`, `prepare_print`, `reconstruct` and `photo_to_bust`, which return `unavailable` until the reconstruction worker is ready; advertised only when FLAME models are mounted |
| `head_read` | `models` (read-only list of loaded FLAME models); advertised only when FLAME models are mounted |
| `photo` | [`image_to_3d`](workflows/images-to-models.md#image-to-3d) (a layered PLA or PETG picture and optional checked print file), [`lithophane`](lithophanes.md) (a backlit lithophane or attenuation test strip STL, preview and report, on the CPU), `depth` (relative depth and surface normals from a photograph), `object` (an object's shape from a photograph, as an STL), `analyze` (cached depth, normals, subject mask, focal length and confidence for one photograph), `relief` (a checked relief STL, 16-bit heightmap and report from an analysis; one that starts from a photograph needs the geometry models, and one from a finished analysis's cache key runs without them), [`compare`](validation.md) (measures of maps and meshes against each other, an analysis and its photograph, or a synthetic scene, offered with `analyze`), and `cancel` for a retained job; always advertised with every action; an action the photograph worker cannot serve yet returns `unavailable`. The model-based actions need a usable [depth model](photo-depth.md), an available [object generator](photo-object.md), including TRELLIS.2 configured for first-use downloads, configured [geometry models](photo-geometry.md#analyse-a-photograph), or retained job history for job management |
| `photo_read` | `status`, `list` (read-only retained photograph jobs); always advertised. When the job history is not open yet, both return `jobs_unavailable` with the cause |
| `library` | `download` (save a design's files from a public model site into a project), `sign_in` (finish a MakerWorld sign-in with a code from the user); advertised only when [model sites](model-library.md) are enabled |
| `library_read` | `search`, `get` (read-only search of public model sites); advertised only when [model sites](model-library.md) are enabled |
| `printer` | `list`, `status`, `refresh_status`, `materials`, `history`, `record_list`, `archive_list`, `file_review` (read-only printers, record and archive lists, and printer-ready file checks) |
| `print` | `import`, `stage`, `start`, `update`, `control`, `cancel`, `pause`, `resume`, `stop`, `clear_plate`, `snapshot`, `record_status` (reads one print record and retains its queue observation as delivery evidence) |
| `artifact` | `write`, `publish`, `ingest`, `prepare_upload`, `ingest_s3`, `publish_s3`, `prepare_download`, `upload_begin`, `upload_chunk`, `upload_commit`, `cleanup` |
| `artifact_read` | `stat`, `list`, `read`, `transfer_status`, `usage`, `cleanup_preview` (read-only file metadata, contents, transfers and storage use) |

### Moved actions

Each tool holds only read-only or only writing actions. Callers written for the
earlier catalog use these names instead; parameters and results are unchanged.

| Earlier action | Current action |
|---|---|
| `printer.snapshot` | `print.snapshot` |
| `print.list` | `printer.record_list` |
| `print.history` | `printer.archive_list` |
| `print.review` | `printer.file_review` |
| `print.status` | `print.record_status` |
| `project.get`, `list`, `resolve`, `files`, `family`, `families`, `family_select`, `revision` | `catalog` with the same action names |
| `collection.get`, `collection.list` | `catalog.collection_get`, `catalog.collection_list` |
| `library.search`, `library.get` | `library_read.search`, `library_read.get` |
| `slice.profiles`, `settings`, `status`, `inspect_paint` | `slice_read` with the same action names |
| `cad_build.status` | `cad_build_read.status` |
| `job.get`, `list`, `artifacts` | `job_read` with the same action names |
| `photo.status`, `photo.list` | `photo_read.status`, `photo_read.list` |
| `head.models` | `head_read.models` |
| `artifact.stat`, `list`, `read`, `usage`, `cleanup_preview`, `transfer_status` | `artifact_read` with the same action names |

Mesh reports from `validate_mesh` and `scad_build` include a scoped
`assessment`. See [mesh assessment](mesh-assessment.md) for checked criteria,
unmeasured requirements, and migration from the legacy `printable` boolean.

For example, a concise object search is:

```json
{
  "action": "scene",
  "params": {"name_contains": "Bracket", "include_transforms": false, "limit": 10}
}
```

Pass that request to `inspect`. Follow its existing `next_offset` behavior,
including after an empty page. Saving a recoverable scene uses `scene` with
`action: "checkpoint"` and `params: {"path": "design.blend"}`. Import and export
currently support STL; consolidating their names does not imply new formats.

[Editing context](editor-context.md) describes paginated editor and selection
inspection, explicit Python UI targets, and their lifetime semantics.

The `inspect` tool, artifact and project listings, retained job history, frame
artifacts, slicing profiles and settings, and printer and print pages accept
positive caller counts and preserve their existing defaults. Inspection,
artifact and project pages report `requested_limit` and `returned`. Scene pages
also report their effective count within the existing scene-scan budget; follow
`next_offset` even after an empty filtered page. Job artifact pages report the
effective count within the native frame-index range. These counts do not change
caller-selected work budgets or configured storage policies. Workspace and
project artifact listings have no fixed directory-scan ceiling; filesystem
errors propagate rather than returning an arbitrary traversal prefix.

Printer, print and slicing discovery pages report `requested_limit` and
`returned`. Archive and material-usage history also report `effective_limit`
when the signed database integer range bounds the upstream query. Archive
queries use a continuation lookahead; material-usage queries include the
prefix needed for the requested offset. Finite local collections do not have
a separate presentation ceiling. The native query behavior is verified against
[Bambuddy v0.2.4.9 archive reads](https://github.com/maziggy/bambuddy/blob/v0.2.4.9/backend/app/services/archive.py)
and [material-usage reads](https://github.com/maziggy/bambuddy/blob/v0.2.4.9/backend/app/api/routes/inventory.py).

The `job` tool manages render execution; the `photo` tool manages its own retained
object-generation and analysis jobs. The `upload` tool manages staged file transfer. Each
identifier belongs to the tool that created it, and its reads use the matching
read-only tool: `job_read` for render jobs and `photo_read` for photograph
jobs. A tool never mixes read-only and writing actions. Reads that sit beside
writing actions have a read-only twin named `<tool>_read`, such as `slice_read`
or `artifact_read`; `printer` and `catalog` are read-only themselves. The
action argument is not an authorization boundary: a client that needs to limit
writing should allow or deny whole tools. Every `catalog` action only reads, so
it is annotated read-only and idempotent; it is open-world because a search may
ask a configured embeddings or re-ranking service. `library_read` is open-world
because it searches public model sites.

[Render-worker isolation](render-worker.md) describes checkpoint execution and
the migration from temporary live-session rendering to a separate worker.

### Bake a printable surface texture

`bake_texture` raises or recesses real geometry inside an upward-facing,
rectangular patch of a watertight STL. Coordinates and depth use millimetres.
Open the source in the intended print orientation and use its coordinates for
the rectangle and surface height. The entire region needs a flat surface with
enough material underneath. After rounding to STL precision, leave 0.001 mm
of material beyond a recess or 0.001 mm of clearance beyond a raised texture.
Select an unused output path.

```json
{
  "source_path": "parts/plain.stl",
  "height_map_path": "parts/detail.png",
  "output_path": "parts/textured.stl",
  "region": {"x_mm": [2, 8], "y_mm": [2, 8], "surface_z_mm": 3},
  "depth_mm": -0.8
}
```

Use an 8-bit or 16-bit grayscale PNG with at least two pixels on each side.
The map fills the rectangle, and its top row maps to
the larger Y coordinate. Black leaves the surface at its original height and
white applies the full signed depth. Use a black border for a texture that
meets the surrounding surface at its original height. The result includes
the snapshot hashes of both inputs and the hash of the new STL.
`rounded_peak_mm` is the requested peak represented in STL coordinate
precision. Slice the output and inspect toolpaths to see which details resolve at the chosen line
width and layer height. Resample large maps at the resolution the printed
surface can use if they exceed the geometry worker's memory budget.

Cancellation can stop input staging, baking, and the verified output copy.
The workspace finishes atomic publication after the copy is verified.
After a storage error during publication, inspect the output path before retrying.

## Results and delivery

[Optional printer integration](printer-integration.md) provides typed device and
print workflows. Read `printable://printing/workflow-v1` before physical printing.
The [camera inspection skill](printer-camera-inspection.md) is discoverable with
`skill.list` and loadable with `skill.get` or its MCP resource. It delegates
visual assessment to a client sub-agent when available; the parent owns control.
The [image to mold skill](image-to-mold.md) uses the same discovery and loading
interface for calibrated relief maps, masters, casting trays, and cavities.
The client runs the instructions through the existing public modeling and slicing
tools; loading a skill does not execute the workflow.
The [FDM preparation skill](fdm-preparation.md) guides the common uploaded-model
workflow: establish purpose and setup, inspect geometry and orientation, choose
compatible profiles and relevant overrides, slice, review actual toolpaths and
deliver the selected package with its evidence. It is available before any
modeling or printer backend is configured.

[Project CAD builds](cad-build.md) retain source inputs, assembly structure and
numerical reports without replacing the live Blender scene.
[Project library records](project-library.md) keep each project's dates,
editable description, tags and cover picture under an expected record version;
library cards summarise them, and `catalog search` finds projects by words,
meaning, pictures and filters.
[Design revisions](project-revisions.md) retain typed requirements, parameter
ranges, source snapshots, and parent identities; native CAD checks the declared
requirements against its measurements.
[Native slicing](slicing.md) converts project meshes or 3MF inputs into retained
printer-ready packages and previews the actual generated toolpaths.

Use `artifact_read` with `action: "stat"` to inspect one artifact without reading its
contents, copying a snapshot, or enumerating a directory. Pass `params.path`
as a workspace-relative path, or add `params.project_id` to resolve it within
that existing project. The response retains the normalized workspace `path`,
size, media type, and modification time; project-scoped requests also return
`project_id` and `project_path`. This works for supported large files and videos
without the base64 read limit. It does not contact a modeling backend.

The `identity: "mutable_path"` marker is deliberate: metadata describes the file
at the time of inspection, not immutable bytes or a promise about later reads.
Use publication when a preserved byte snapshot is required. Missing files,
unsupported types, symlinks, non-regular files, and invalid project paths fail
instead of being reported as empty artifacts. A directory listing remains the
operation for discovering unknown filenames.

Targeted post-edit feedback uses the existing composition boundary: return
measurements from `blender_execute`, then optionally call `view` against that
response's `scene_state` using `expected_scene`. Code Mode can perform the loop
and filter its output. A stale observation fails before capture and never
causes the edit to be retried. No additional tool or duplicate job/transfer
lifecycle is needed for this workflow.

Tool results carry JSON objects in `structuredContent` alongside the existing
text representation. Workspace listings wrap their array under `entries` in
both representations. Other
results retain their existing object shape. Clients and Code Mode can consume the typed
JSON value without parsing JSON inside text. Workflow discovery includes output
schemas for artifact metadata, scene identity, progress, and each tool's result
shape. Additional operation-specific evidence remains available in those objects.
Text uses compact JSON; a host may still count both representations. Actual
context usage must be measured in the consuming agent.

Routine `job_read` queries use `action: "get"` with `params: {"job_id": "..."}`.
They return progress, failure, cancellation, execution, and recovery information
without repeating the saved specification or full mechanical report. Add
`detail: true` inside `params` to retrieve the complete retained record, including
source identity and certification evidence. `status` likewise defaults to
readiness and capability information; direct `detail: true` includes backend
command/device inventory and runtime configuration metadata. Compact responses
do not remove the detailed retrieval path.

Execution failures carry `isError: true` and matching structured/text error
objects with the invoked tool name and existing machine-readable error code.
Unknown tool names remain protocol errors. An execution timeout with an unknown
mutation outcome must not be retried automatically.

Artifact publication retains the existing governed handoff: use `artifact`
with `action: "publish"` and a confined path. The result contains immutable file
metadata; raw bytes flow through `files/authorizeDownload` and its short-lived,
one-use download authority. Renaming the invocation does not bypass that
capability check, copy video into base64, or change snapshot identity.

Rendering retains bounded inline PNG content alongside artifact paths. The
`render` scene action uses the same image preparation as the legacy preview
tool. Product/diagnostic preservation and mechanical-certification requirements
remain those of the underlying delivered operations.

## Incoming files

Upload the original model once through your client's file-transfer workflow,
then pass the returned file URI to `artifact` with `action: "ingest"`. Keep the
original gateway URI until ingestion succeeds and its size and SHA-256 match
the source. File bytes do not belong in tool arguments. A large model does not
need splitting into `.part` files, wrapping in ZIP fragments, or reassembly.

`params.file` is the uploaded file URI, `params.path` is the confined workspace
destination with a supported artifact suffix, and `params.overwrite` defaults
to false. The file field advertises upload forwarding. A gateway transfers
bytes through `files/authorizeUpload` and its authorized HTTP PUT before
dispatching the artifact request. A successful upload into gateway storage
alone does not establish that Printable has ingested the file.

Read `status.workspace.file_upload` for the configured native incoming-file
limit, staging capacity, current occupancy, and supported suffixes.
Occupancy detail counts are null during registry or state contention or while
cleanup owns staged resources; status does not wait for an in-progress publication. The available slot count is authoritative
for admission. State counts include admitted receive, publication, and cleanup
still using resources even after their grant deadline has passed.

Each file is bounded by `PRINTABLE_FILE_UPLOAD_MAX_MIB` (default 1024 MiB). Staging
capacity is configured with `PRINTABLE_FILE_UPLOAD_MAX_STAGED` (default 20).
The shared [workspace storage budget](storage.md) also applies. Gateway file
storage and active-transfer limits are separate and may be smaller.
With Waygate, `gateway-files.delivery_status` with `{}` reports
`upload_max_bytes`, `active_transfer_capacity`, and
`per_owner_transfer_capacity` without starting a delivery.

`workspace.max_transfer_bytes` describes the inline artifact I/O helper's
limit; its `max_transfer_bytes_scope` is `inline_artifact_io`. It is not the
incoming-file limit. Public reads use that limit, while the lower
`workspace.max_inline_write_bytes` limits a decoded single-shot write or chunk.
Chunks keep that per-request transport limit while their cumulative artifact
size is governed by the configured workspace budget. Use a gateway file URI
with `ingest` for a local file already uploaded through the gateway.

Upload and download authorization share `PRINTABLE_DOWNLOAD_BASE_URL`, including
its HTTPS scheme and reverse-proxy path prefix. The existing setting name is
retained. Declare the matching transport (`https` or `http`) in the client file
capabilities for each direction. The grant uses the same scheme as its URL.
Without a configured base, both use the request's allowed HTTP Host, and
forwarded headers do not choose the transfer destination.

Printable checks the declared size and SHA-256 digest before atomic workspace
publication. STEP/STP and Python source are accepted as stored artifacts;
storing them alone does not execute or convert them.
Compare the successful ingest result's `size_bytes` and `sha256` with the
source metadata. `sha256` is base64url without padding. Matching bytes establish
file delivery, not model validity, slicer fidelity, or print quality.

### Recover or cancel a gateway delivery

Keep the original gateway file URI on ingestion failure. Uploading the same
local bytes again does not resolve capacity, type, or size refusals.

| Failure | Next action |
| --- | --- |
| Incoming upload capacity is full | Retain the URI, inspect its delivery, and retry after capacity is released or the reported delay. Cancel your own abandoned deliveries when applicable. |
| Unsupported file or destination type | Use the original supported format and a matching destination suffix. Do not rename or package fragments to bypass the check. |
| File exceeds a configured limit | Compare the source byte count with the gateway and Printable limits. Report the boundary that needs an operator change; do not silently alter the model. |
| Publication outcome is unknown | Inspect the destination and reconcile the delivery before retrying; the artifact may already exist. |

Capacity can still be full after a staging retry delay.

Ingest tool failures carry `error.stage: "ingest"`. An explicit
`error.publication_attempted: false` confirms rejection before publication;
`true` means publication was attempted. An absent field leaves the outcome
unknown. Gateways may abandon staging automatically after an explicit false;
`isError` alone does not establish that publication was never attempted.

With Waygate, use `gateway-files.delivery_status` with `uri` set to the original
gateway file URI to inspect its deliveries into Printable. To abandon an
uncommitted delivery, call `gateway-files.cancel_delivery` with a `delivery_id`
returned by that status or selected from a delivery error's `delivery_ids`.
When status returns `next_cursor`, repeat with the same `uri` and that cursor
to inspect older deliveries.
The gateway enforces ownership
and forwards cancellation without exposing the private Printable URI or upload
credential. `gateway-files.upload_status` checks the earlier upload into gateway
storage; it does not report delivery into Printable. See the
[gateway file-transfer guide](https://github.com/chrisbennight/waygate/blob/main/docs/guides/files.md)
for local upload and download commands.

If cancellation is still in progress, retain the handle and inspect its status
with a bounded retry policy. Cleanup retires the native entry, so later status
may be unavailable rather than report a terminal cancellation. Only an explicit
`cancelled: true` confirms cancellation; missing status does not confirm it.
Cancellation never deletes a published workspace artifact. If an ingest response
is lost, inspect the known destination using `artifact_read.stat`, then publish and
download the current artifact to compare its SHA-256 with the source. Matching
size and hash establish the current bytes. A missing artifact or upload entry
does not establish historical failure: publication might still be running or a
later request might have changed or removed the destination. Avoid automatically
repeating an uncertain mutation.

### Transfer an original through S3

The optional S3 actions on `artifact` work with ordinary MCP clients. Native
transfers and small writes remain available. To enable S3, supply the
[server settings](../.env.example) to the server process only, using a
Compose override if needed. Set `PRINTABLE_S3_ENDPOINT` to an HTTPS origin
(loopback HTTP for tests), plus the region, bucket, prefix and access key
settings. If clients use a different origin for the same store, set
`PRINTABLE_S3_SIGNING_ENDPOINT`. The provider must support path-style
requests and single-object PUT for the artifact size.

Use a dedicated private prefix per authenticated workspace. All clients of
one server share its bearer and workspace. Grant the server read and write
access there, keep other writers out and configure object expiration.
The server issues client PUTs only under `inputs/` and GETs only under
`outputs/` within that prefix. The links are reusable for five minutes.
Expiration of a link leaves the object in storage. Treat the links as
credentials and keep them out of logs and saved records.

1. Call `artifact` with `action: "prepare_upload"`. In `params`, supply the
   original `name`, byte count `size`, lowercase hexadecimal `sha256` and
   optionally `mimeType`. The result separates `file` from `upload`.
   Send the raw bytes to `upload.url` with its `method` and `headers`,
   including the exact content length and binary content type.
   A PUT can replace this input until its grant expires.
2. Call `ingest_s3` with the returned `file` object and a workspace `path`
   in `params`. Set `overwrite: true` only to replace an existing file.
   Printable checks the streamed bytes against the size and hash before
   committing. The native upload size, concurrent staging and workspace
   budget limits apply. If the response is lost, inspect the path with
   `artifact_read.stat` and compare the size and hash from `publish_s3`
   with the original before considering another write.
3. Call `publish_s3` with `params` containing the workspace `path`. Keep the
   returned `file` object. It identifies a new snapshot that survives later
   changes to that path.
4. Call `prepare_download` with that `file` in `params`. Use the returned
   `download` grant (`method`, `url`, `headers`, `expires_in_seconds`).
   Compare the downloaded size and SHA-256 with the saved reference.
   Repeat this step to renew access while the snapshot exists. Signing a
   URL does not check whether the storage provider still has the object.

### Relay transfers through an authenticated gateway

To add a stateless `/agw/mcp` endpoint, set `PRINTABLE_AGW_BEARER` to a
64-character lowercase hexadecimal secret alongside the S3 settings.
Only the trusted gateway should hold that bearer. It must replace
`x-forwarded-user` with the verified subject on every request and remove
`x-mcp-identity`. Keep a separate storage prefix per installation. If you set
this bearer to the same value as `PRINTABLE_MCP_BEARER`, any holder of that
key can name any user on `/agw/mcp`.

To also accept a signed RS256 token instead of that bearer, set
`PRINTABLE_AUTHENTIK_ISSUER`, `PRINTABLE_AUTHENTIK_JWKS_URL`,
`PRINTABLE_AUTHENTIK_AUDIENCE` and `PRINTABLE_AUTHENTIK_ACTOR`. The token's
`sub` replaces `x-forwarded-user`, and the log names `sub` and the calling
program (`act.act.sub`).

For MCP 2026-07-28 clients that declare `io.modelcontextprotocol/files`,
only declared directions use private metadata. For uploads, follow the
advertised file schema, PUT the bytes and repeat the call with unchanged
arguments and the returned `requestState`. The service checks size and
SHA-256 before returning a file reference. Other clients use ordinary
results.

Use the same four S3 actions above. On this route the two preparation
actions return `file` and `upload` or `download` in text and structured
content. Use the method, URL and headers within `expires_in_seconds`.
The grant is also in `result._meta.transfer` for older clients. URLs can
appear in model history. A signed URL works for anyone
who obtains it until expiry. Native file grants and chunked uploads
remain on `/mcp`.

Staged objects and download renewal are scoped to the subject under
`agw/<subject hash>/`. The workspace itself stays shared. After ingestion,
another authorized user can read the workspace path or publish a new copy.

### Native transfer lifecycle

An unused upload grant expires after one hour. Once receiving begins, an idle
body times out after one minute; the grant deadline does not terminate an
admitted receive. Ready staged bytes expire one hour after receiving completes.
Publication and cleanup remain tracked, with their staging slot held, until
actual I/O and resource cleanup finish, even after those deadlines.

Gateways can use the optional lifecycle methods named in the authorization's
`lifecycle` object: `files/transferStatus` and `files/cancelUpload`, each with
`{"uri": "<Printable-private URI>"}`. These are Printable extensions, not standard
MCP methods. `artifact_read.transfer_status` continues to accept `params.uri` for the
same private URI. Consumer clients should use their gateway's delivery handles
rather than construct or retain Printable-private references.

Transfer status describes unfinished work: `prepared`, `receiving`, `ready`,
`publishing`, or `cancelling`. `publishing` includes the destination path and
cannot be cancelled safely. `unknown` means its registry or state is currently
busy; status does not wait for slow filesystem operations. None of these states
establishes completed publication. A cancellation can report `cancelling` while
an admitted write or staging cleanup finishes. Only an explicit `cancelled`
response with `cancelled: true` confirms cancellation.

Printable keeps no completed-upload receipts or history and does not replay a
successful ingest. After publication, failure, or cancellation has actually
finished, its entry is retired. Reusing the upload grant cannot write again.
Later status, cancellation, or ingest using that handle returns unavailable
without claiming that publication was never attempted. Recover a lost response
by inspecting the known artifact path and comparing its current size and hash,
not by resubmitting the consumed upload handle.

`status.workspace.file_upload` reports `max_bytes`, `max_staged`,
`available_staging_slots`, `active_transfers`, `active_receivers`, `staged_files`,
and `active_publications`. Detail counts can be null during contention or
cleanup; the available slot count remains authoritative. `grant_lifetime_seconds` and
`receive_idle_timeout_seconds` describe the deadlines above;
`completed_uploads_retained` is false. Completed imports cannot cause an
independent receipt-capacity refusal.

## OpenSCAD variants

The `scad_build` actions `mesh`, `image`, and `section` accept a `variant`
string exposed to source as `pbl_variant`. The server supplies a fixed binding
when a variant is selected, so indirect expressions such as
`part = is_undef(pbl_variant) ? "assembly" : pbl_variant;` use that selection
without requiring a declaration in the caller's source. The selected value
remains a typed `-D` argument. Omitting `variant` preserves source defaults.

Existing source declarations still receive the selected override; OpenSCAD can
report a duplicate-assignment warning, which remains in compiler diagnostics.
`variant_applied` records selection, while the generated geometry and validation
report establish what was built. Parameterized sections project the fully
compiled model so the selected geometry is consistent with mesh output.

## Shared projects

Use the `project` tool with `action: "create"` and `params` containing
`project_id`, `name`, and optional `description`. Choose a stable identifier such
as `sensor-enclosure`. Repeating the same creation returns the existing project;
conflicting metadata returns an error instead of replacing it. The `catalog`
tool's `get` and `list` actions discover projects after a server restart.

If a directory already exists without project metadata, creation requires
`adopt_existing: true` to deliberately associate its files with the project.
A failed metadata write can leave the newly reserved directory behind; inspect
it before retrying with adoption.

Each result contains a workspace-relative `root`, such as
`projects/sensor-enclosure`. The `catalog` `resolve` action takes `project_id` and a
relative artifact `path`, for example `source/enclosure.scad`, and returns the
workspace path accepted by artifact, OpenSCAD, and Blender tools. The `catalog`
`files` action lists a project's artifacts. Listings are bounded and report when the
result limit is reached; get/resolve remain available by identifier.

Use the `collection` tool to group related projects, and `catalog` `list` with
`collection_id` or `ungrouped` to list them. Collections never move project
files; see [project collections](project-collections.md).

Project metadata is server-owned under `.printable/projects`. Existing files
outside projects remain available. Projects organize shared storage; they do not
isolate scripts that can access the shared volume. Creating or resolving a
project does not select or replace Blender's live scene. Scene binding and
CadQuery modeling use their separate workflow actions.

### Selected file bundles

Before collecting a Blender project, `inspect.dependencies` accepts `project_id`,
the latest `expected_scene`, and optional `offset`/`limit`. It inspects the bound
scene without changing it. Follow `next_offset` with the same scene observation.
The result includes Blender version, scene unit settings and registered external
file references. References within the project have a `project_path` and
`state: "requires_snapshot"`; other references are marked `external` without
returning their absolute paths. Existence, safe containment through symlinks,
and packed contents are not inferred from this metadata.

The inventory uses [Blender's native file-reference list](https://docs.blender.org/api/current/bpy.utils.html#bpy.utils.blend_paths),
including linked libraries and excluding packed data. It does not inspect
arbitrary script, driver, add-on or network dependencies. Sequences and caches
can require further native preparation. These limitations remain in the result;
an empty list is not a general portability certificate.

`project.export_files` takes `project_id`, an explicit `files` array of
project-relative paths, and a new `.zip` `output_path` in the same project.
It preserves the selected hierarchy under `files/` and writes `manifest.json`
with paths, sizes, media types, and SHA-256 hashes. Sources are copied into
confined snapshots and checked for changes before the archive is assembled.
An existing output is never overwritten. Selected bytes are streamed rather
than buffered in chat. File counts and sizes have no product capacity ceiling;
configured workspace budgets and filesystem errors remain applicable.

This action exports exactly the selected files, not a verified portable native
project. Its manifest reports `scope: "selected_files"` and
`dependencies_inspected: false`. It does not discover or pack Blender external
libraries, textures, caches, OpenSCAD imports, or CAD dependencies. Include the
necessary sources, inputs and settings deliberately; native dependency packing
requires a separate verified preparation step.

Hidden paths, common credential filenames, traversal, symlinks, duplicate
selections and the output itself are rejected. Nothing is collected from other
projects, server metadata, or environment configuration. File contents are not
a secret-detection boundary: do not select files containing credentials, private
service configuration, or transient transfer grants for delivery.

Use the returned artifact path with `artifact.publish` for existing governed
download or service-to-service delivery. Export does not render again, sign S3
URLs, embed credentials, or initiate printing.

### Native Blender bundles

`project.export_blender` takes `project_id`, explicitly selected project-relative
`files`, a selected `.blend` `entrypoint`, a new `.zip` `output_path`, and
`timeout_seconds` as a positive caller-selected work budget. Save the intended scene first: this operation
reads project files, not unsaved live changes, and never switches the live scene.
The work budget is checked during source copying, hashing and publication;
an individual filesystem operation can delay cancellation. Export does not arm
the live Blender process watchdog, so its deadline does not restart the live scene.

The bundle retains the exact source hierarchy under `sources/` and a prepared,
editable entrypoint under `prepared/`. Its `manifest.json` records each retained
file's size and SHA-256, Blender version, unit settings, library count, and
dependency limitations. Follow the manifest's `entrypoint` when reopening.
Original source files remain unchanged. File counts, staged bytes, ZIP bytes,
and preparation metadata have no fixed product capacity ceiling. The caller's
work budget, configured workspace budget, and actual backend failures govern
completion.

Preparation runs in a disposable Blender child with script autoexecution
disabled, fixed argv arguments, cancellation, and the caller-selected
deadline. Runtime resource controls belong to the deployment. It packs supported assets and linked libraries in dependency order,
resolving selected absolute and relative references to their staged copies.
Cycles, missing or unselected dependencies, image sequences, tiled images and
remaining unsupported external data fail without publishing a partial bundle.
Arbitrary script, driver, add-on, and network dependencies are not inspected;
zero registered external references is not a claim that these can run elsewhere.
The child uses the existing Blender container boundary, not a new Python or
filesystem sandbox. Keep credentials and unrelated mounts out of that container.

Source identity checks complete before publication. A create-only atomic commit
rejects both an existing destination and one created during preparation. If a
transport timeout leaves the outcome unknown, inspect the requested output
before retrying. Reuse the returned artifact through `artifact.publish` and the
existing delivery service; export does not upload, sign URLs, or print.

### Publication failures

New artifacts are published without replacing existing destinations. A batch
is not a filesystem transaction: if a later destination conflicts or a write
fails, earlier outputs can remain. Errors report this partial or uncertain
outcome. Inspect the requested paths before retrying, and use new paths where
needed. Published paths are not deleted during batch rollback because another
writer can replace them between an identity check and deletion.
