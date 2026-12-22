# FLAME head models

For an illustrated portrait example and the combined photo-to-bust route, see
[the image workflow guide](workflows/images-to-models.md#portraits-to-a-bust).
This page contains model preparation and the detailed head/bust options.

[FLAME](https://flame.is.tue.mpg.de/) is a statistical 3D head model from the
Max Planck Institute for Intelligent Systems. It combines a linear identity
shape space with an articulated neck, jaw and eyes, pose-dependent corrective
shapes and expression shapes. This page explains how to prepare the published
model files and generate heads with them in Printable.

## Obtain the model

Model files are not distributed with Printable. Register on the
[FLAME site](https://flame.is.tue.mpg.de/), accept its terms and download the
release you want. The converter accepts these published files:

| Release | File | Expression basis |
| --- | --- | --- |
| FLAME 2023 Open | `flame2023_Open.pkl` | SUPR head, recorded in the file |
| FLAME 2023 | `flame2023.pkl`, `flame2023_no_jaw.pkl` | FLAME |
| FLAME 2020 | `generic_model.pkl`, `female_model.pkl`, `male_model.pkl` | FLAME |

## Convert a model

The published files are Python pickles. Printable reads a converted
[safetensors](https://github.com/huggingface/safetensors) file instead. The
converter uses only the Python standard library:

```sh
python3 scripts/flame_model_convert.py flame2023_Open.pkl \
  /models/flame/flame2023_open.safetensors --variant flame2023_open
```

`--variant` is a lowercase label recorded in the output. The command prints the
output's SHA-256 and metadata as JSON. It writes through a temporary file in the
destination directory, so a failed conversion leaves any existing file in place.
Sources larger than 256 MiB are refused; the published files are about 53 MB.

Older releases do not record how many basis components describe expression.
When the basis has the published 400 components, the converter uses FLAME's
convention of 300 identity and 100 expression components. For any other size,
pass `--expression-components`.

Surface detail from a displacement map needs FLAME's texture layout. It is
published separately as `FLAME_texture.npz` in the "FLAME texture space"
download on the FLAME site. Add it with `--texture`:

```sh
python3 scripts/flame_model_convert.py generic_model.pkl \
  /models/flame/flame2020_generic.safetensors --variant flame2020_generic \
  --texture FLAME_texture.npz
```

The converter reads only the archive's `vt` and `ft` arrays, the texture
coordinates and the coordinates at each triangle's corners. It decodes them
as plain little-endian numbers and never unpickles anything. It refuses
arrays larger than 1 MiB, a layout without one textured triangle per model
triangle, coordinates outside the unit square and corners that reference a
missing coordinate. All FLAME releases share the same triangles, so the one
layout serves every release.

Some head features work on named parts of the head: the scalp, face,
forehead, nose, lips, neck, ears, eyeballs and the regions around the eyes.
FLAME publishes these as `FLAME_masks.pkl`, inside `FLAME_masks.zip` on the
FLAME site's download page. Add it with `--masks`:

```sh
python3 scripts/flame_model_convert.py generic_model.pkl \
  /models/flame/flame2020_generic.safetensors --variant flame2020_generic \
  --texture FLAME_texture.npz --masks FLAME_masks.pkl
```

The masks file is read with the same restricted loader as the model and may
be at most 4 MiB. Each region must be a list of integer vertex indices
within the model, with a short lowercase name. Repeated indices are dropped,
because the published lips region lists some vertices twice. The command's
output lists the regions it stored, and the `head_read` `models` action reports them for
each mounted model. All FLAME releases number their vertices the same way,
so one masks file serves every release.

FLAME has no eyelid shapes, so a head's eyes stay as open as its expression
leaves them. An eyelid basis, a displacement of each vertex that closes each
eye, is distributed with the Max Planck Institute's metrical photometric
tracker as `l_eyelid.npy` and `r_eyelid.npy`; SMIRK uses the same files.
Their licence permits non-commercial research, education and artistic use
only and forbids passing the files on, so Printable does not include them.
Obtain them under that licence and add them with `--eyelids`:

```sh
python3 scripts/flame_model_convert.py generic_model.pkl \
  /models/flame/flame2020_generic.safetensors --variant flame2020_generic \
  --texture FLAME_texture.npz --masks FLAME_masks.pkl \
  --eyelids l_eyelid.npy r_eyelid.npy
```

Each file is read as a plain NumPy array, without unpickling, and may be at
most 1 MiB. It must hold one displacement for each model vertex, each finite
and under 5 cm. The command's output, and the `head_read` `models` action for each
mounted model, report `eyelids` true for a model that has them.

## What the converter checks

Loading a pickle can run arbitrary code. The converter resolves only the
symbols that published FLAME files use: NumPy array and type constructors, the
SciPy sparse matrix, the chumpy array and the built-in `set`. Each maps to an
inert stand-in that only records data, `set` accepts only the empty sets the
published files contain, and every other symbol is refused before it is
resolved. No code from the file runs.

The command also runs within CPU-time and memory limits far above what a
published model needs, so a malformed file fails instead of exhausting the
machine.

It then refuses a model unless:

- every array's data length matches its shape and element type;
- faces reference template vertices and pose correctives cover each non-root joint;
- skinning weights sum to one for every vertex;
- the kinematic tree lists each parent before its child;
- the stored joint locations equal the joint regressor applied to the template,
  which confirms that the arrays and the sparse regressor decoded correctly.

## Generate heads

Mount the directory of converted files into the server and point
`PRINTABLE_FLAME_MODEL_DIR` at it. In the Compose installation, keep
`compose.yaml` unchanged and create your own override file, for example
`compose.flame.yaml`:

```yaml
services:
  server:
    volumes:
      - ./flame-models:/models/flame:ro
    environment:
      PRINTABLE_FLAME_MODEL_DIR: /models/flame
```

Pass it after `compose.yaml`. Compose merges volumes from an override file by
container path, so the server keeps its shared workspace mount:

```sh
docker compose --env-file .dev/compose.env -f compose.yaml -f compose.flame.yaml up -d --wait --wait-timeout 600
```

The converted files must be readable by the container user.

Each valid file loads once at startup, keyed by its `variant`. When no model
loads, the `head` and `head_read` tools are not advertised. `status` lists the loaded models and
any file that was skipped, with the reason.

The read-only `head_read` tool has one action, `models`, which lists the
mounted variants, their basis sizes, whether each has a texture layout and the
regions it was converted with.

The `head` tool has six actions. `reconstruct` and `photo_to_bust` need
the photograph worker and return `unavailable` until it is ready:

- `create` adds a head mesh to the Blender scene.
- `update` re-evaluates an existing head in place, keeping its triangles.
- `export` writes the head to the workspace as an OBJ file without using
  Blender.
- `prepare_print` writes a bust STL to the workspace without using Blender.
- `reconstruct` estimates a head from photographs; see
  [Reconstruct a head from photographs](#reconstruct-a-head-from-photographs).
- `photo_to_bust` reconstructs a head and prepares its bust in one step.

```json
{"action": "create", "params": {
  "variant": "flame2023_open",
  "identity": [1.2, -0.4],
  "expression": [0.5],
  "pose": {"jaw": [0.15, 0.0, 0.0]},
  "name": "Bust"
}}
```

Coefficients are standard deviations of the heads the model was learned from,
each within ±5; omitted trailing coefficients are zero. Pose rotations are
axis-angle vectors in radians with a length of at most pi, in FLAME's frame:
y up and the face looking along +z, so the subject's left is +x. A positive jaw
rotation about +x opens the mouth. `variant` may be omitted when only one model
is mounted. `expression_scale`, 0 to 1 and 1 by default, multiplies the
expression coefficients, the jaw rotation and the eyelids in `create`,
`update`, `export` and `prepare_print`, so an expression can be softened; 0
gives a neutral face.

`eyelids` closes the eyelids in the same actions: a pair of shares for the
left and right eye, each 0 to 1 and 0 by default, where 1 closes an eye with
the model's eyelid basis. Shares above 0 need a model converted with
`--eyelids`. The eyelids close on the head at rest, so they turn with the
head.

The mesh is in millimetres, like other Printable geometry, so an unscaled head
is life size. In Blender the new head stands upright: its object is rotated 90
degrees about x, so the crown points up +z and the face looks along -y, toward
Blender's front view, as the printed bust does. The mesh itself keeps FLAME's
frame, and `update` leaves the object's rotation as it finds it. The response
reports the variant and the posed joint locations in millimetres, in FLAME's
frame. Updates are refused for objects the head tool did not create,
objects created from another variant, and heads whose vertex count has changed.
An update replaces every vertex position, so other edits to the mesh are lost.
Heads in Edit Mode are refused, because Blender would overwrite the update when
the head leaves Edit Mode.

### Colour the head in Blender

When the model was converted with `--texture`, `create` gives the head a UV
layer named `FLAME` holding FLAME's texture coordinates. Pass `texture`, the
workspace path of a PNG colour map in FLAME's texture layout, to show it in
colour:

```json
{"action": "create", "params": {
  "variant": "flame2020_generic",
  "identity": [0.4, -1.1],
  "texture": "photos/colour.png",
  "name": "Subject"
}}
```

The colour map may be up to 12 MiB and 4096 pixels on each side, which is what
the Blender bridge can stage before loading it. A map whose pixels Blender
cannot decode is refused before the scene changes. The image is packed into the
scene, so the head keeps its colour without the workspace file. Its material feeds the image into the base colour of a
Principled BSDF, which the viewport and the render tools show. `update`
accepts `texture` too, to replace the colour map of a head created with
texture coordinates. It changes the material the head actually shows: when
another mesh uses that material, the head gets its own copy, and when a slot
linked to the object hides the colour material, a visible one is added.
Objects that share the head's mesh, such as linked duplicates, are the same
head: `update` moves their vertices and changes their colour together. The
material reads the `FLAME` layer by name, so another active UV layer does not
move the colour. The colour stays in Blender: `export` and `prepare_print`
write geometry only.

### Head appearance in Blender

New heads are shaded smooth. By default a subdivision modifier smooths them
further, and the neck opening, the opening with the longest rim, is closed
with a single face. The face uses the
existing vertices, so `update` still applies. Each face also gets a
`printable_eye` attribute: 1 on the eyeballs, which are the parts of the mesh
separate from the head, and 0 elsewhere. The head's material uses it to give
the skin and the eyes different finishes. Without a colour map the material
is a plain neutral colour; a colour map added later by `update` replaces it in
the same slot and keeps the finish the head was created with.

`create` accepts an optional `appearance` object:

| Field | Default | Range |
| --- | --- | --- |
| `subdivision` | 1 | 0 to 2 levels |
| `close_neck` | true | |
| `skin_roughness` | 0.5 | 0 to 1 |
| `skin_subsurface` | 0.1 | 0 to 1, the weight of light scattering beneath the skin |
| `subsurface_scale_mm` | 1 | 0 to 100 |
| `eye_roughness` | 0.05 | 0 to 1 |
| `bump` | none | a displacement map shown as bump detail; needs `texture` |

`bump` takes the `path` of a greyscale PNG displacement map in FLAME's texture
layout, its `scale_mm`, and an optional `strength` from 0 to 10 (default 1).
Use the map and `scale_mm` from `reconstruct`, so the Blender head shows the
same detail as a bust printed with that map:

```json
{"action": "create", "params": {
  "variant": "flame2020_generic",
  "identity": [0.4, -1.1],
  "texture": "photos/colour.png",
  "appearance": {"bump": {"path": "photos/detail.png", "scale_mm": 6.64}},
  "name": "Subject"
}}
```

The `portrait` profile of the product render tools lights heads with a large,
dim key light and a broad fill. In software renders of a head coloured from a
photograph, it kept pale skin from washing out where `studio_neutral` did not.

### Export a head

`export` takes the same `variant`, `identity`, `expression` and `pose` as
`create` and writes the head to a workspace path ending in `.obj`:

```json
{"action": "export", "params": {
  "variant": "flame2020_generic",
  "identity": [0.4, -1.1],
  "path": "heads/subject.obj"
}}
```

The file is a Wavefront OBJ of FLAME's own mesh, including the eyeballs, in
millimetres and in the same frame as `create`. When the model was converted
with `--texture`, each triangle corner also carries FLAME's texture
coordinates, so images laid out for FLAME, such as the displacement map from
`reconstruct`, line up with it in other software. `overwrite` replaces an
existing file. The response reports the artifact, the vertex and triangle
counts, whether texture coordinates were written, and the posed joint
locations.

For the FLAME 2020 generic model converted with `--texture`, the file holds
5,023 vertices, 5,118 texture coordinates and 9,976 triangles, about 0.6 MB.

## Prepare a bust for printing

A FLAME head is an open surface with separate eyeballs, so it cannot be printed
as it is. Its surface also passes through itself in places, at the lips and the
ears. `prepare_print` takes the same `variant`, `identity`, `expression` and
`pose` as `create` and writes a single closed solid:

1. The mouth and neck openings are closed. Openings are found from the mesh's
   boundary edges, and the lowest one is the neck.
2. The head is turned upright, with the face toward -y, and scaled to
   `height_mm`.
3. The surface is smoothed and refined to `edge_length_mm`. With a
   displacement map, each point of the refined surface is then raised along
   its normal by the map's value at that point, scaled with the head.
4. The union of the head and eyeballs is rebuilt as one valid solid. A point
   is inside when an upward ray from it crosses more outward-facing surface
   than inward-facing surface, counted with exact arithmetic. A new surface
   is extracted at that boundary by marching tetrahedra, which produces a
   closed surface that never touches or crosses itself. Each new vertex is
   placed exactly where its grid edge, followed from the outside end, first
   enters the solid. Surfaces buried inside the union, such as the hidden
   parts of the eyeballs and the folds of the lips, therefore do not pull the
   surface inward where they meet it. Each eyeball sits in a pocket of the
   head's surface and touches it only where the eyelids overlap it, so it is
   also joined to the head by a stem from its centre toward the head's,
   hidden behind it, which holds it on at any size.
5. The neck is cut flat just above its opening, so the bust rests on z = 0,
   and the height is corrected to exactly `height_mm`.
6. Optionally, a body is added below the head: a longer neck or a block of
   chest and shoulders.
7. A cylindrical plinth is added under the base when requested, and by
   default for an FDM `printer`. Its bottom edge can be chamfered.
8. Optionally, the bust is hollowed for resin printing. Everything deeper than
   the wall thickness is removed, and one or two drain holes open from the
   base into the lowest part of the cavity. A pocket that no drain hole
   reaches is left solid, so no liquid resin is sealed inside.

`pose.global` must be zero, because the bust stands on its neck. Turn or tilt
the head with `pose.neck`.

The geometry work runs in the isolated geometry worker under
`PRINTABLE_GEOMETRY_WORKER_MEMORY_MIB`. The server validates the result,
including a check for self-intersections. A bust that fails validation is
reported as a `print_check_failed` error and not written. The plinth, hollowing
and this check are shared with the general
[mesh preparation](mesh-assessment.md#prepare-a-mesh-for-printing).

```json
{"action": "prepare_print", "params": {
  "variant": "flame2023_open",
  "identity": [1.2, -0.4],
  "expression": [0.5],
  "path": "busts/head.stl"
}}
```

| Parameter | Default | Range |
| --- | --- | --- |
| `height_mm` | 100 | 20 to 500 |
| `edge_length_mm` | 0.4, or 0.4% of `height_mm` under 100 mm, and no less than 0.1 | 0.1 to 5 |
| `max_triangles` | 750,000 | 10,000 to 3,000,000 |
| `plinth_height_mm` | none; 8% of `height_mm` for an FDM `printer` | 2 to 100, counted within `height_mm`, or 0 for none |
| `plinth_diameter_mm` | 70% of the bust's widest extent, and at least 1 mm beyond its base | 10 to 500 |
| `plinth_chamfer_mm` | 0; 0.5 for an FDM `printer` | 0 to 5, less than the plinth's height |
| `hollow_wall_mm` | none (solid) | 1 to 20 |
| `drain_hole_diameter_mm` | 3.5 | 1 to 10 |
| `displacement` | none | see [Surface detail](#surface-detail) |
| `printer` | none | see [Printer settings](#printer-settings) |
| `expression_scale` | 1 | 0 to 1 |
| `eyelids` | 0, 0 | each 0 to 1; above 0 needs `--eyelids` |
| `mouth` | `as_posed` | `as_posed`, `closed` or `recessed`; see [Mouth](#mouth) |
| `mouth_recess_mm` | 2 with `recessed` | 0.5 to 10 |
| `eyes` | `plain` | `plain`, `pupil` or `iris_and_pupil`; see [Eyes](#eyes) |
| `pupil_diameter_mm` | 4 mm at life size, scaled | 0.2 to 10 |
| `iris_diameter_mm` | 11.5 mm at life size, scaled | 0.5 to 20 |
| `eye_detail_depth_mm` | 2 mm at life size, scaled | 0.05 to 5 |
| `body` | `neck` | `neck`, `extended_neck` or `shoulders`; see [Body](#body) |
| `neck_extension_mm` | 15% of the head's height | 2 to 200 |
| `shoulder_width_mm` | 1.6 times the head's width, and at least 1.3 times the neck's | 10 to 500 |
| `shoulder_depth_mm` | 0.9 times the head's depth, and at least 1.3 times the neck's | 5 to 300 |
| `shoulder_height_mm` | 35% of the head's height | 2 to 200 |
| `hair` | `none` | `none` or `cap`; see [Hair](#hair) |
| `hair_thickness_mm` | 3% of the height above the plinth with `cap` | 0.2 to 40, and at most 20% of `height_mm` |
| `hair_vertices` | the scalp region with `cap` | model vertex indices the cap covers |
| `brows` | `none` | `none` or `raised`; see [Brows](#brows) |
| `brow_height_mm` | 1% of the height above the plinth with `raised`, and at least two layers with a `printer` | 0.05 to 5, and at most 20% of `height_mm` |
| `brow_map` | none; needed with `raised` | workspace path of a square PNG colour map in the model's texture layout |
| `paint` | none | see [Filament colours](#filament-colours); solid busts only |
| `overwrite` | false | |

A solid bust suits FDM printing, where the slicer's infill already saves
material. Hollowing is for resin printers.

The default triangle limit is about the most the geometry worker can prepare
within its default 1 GiB memory limit. A hollow bust keeps a quarter of the
limit for its cavity. Raise
`PRINTABLE_GEOMETRY_WORKER_MEMORY_MIB` with a higher limit; a request that
exceeds the worker's memory fails with `geometry_resource_limit` and writes
nothing.

The response contains the written artifact, a `bust` report and the mesh
validation report. `bust` gives the triangle count, size, volume and the edge
length used. The edge length grows above the request only when needed to
stay within `max_triangles`. `life_size_fraction` is the bust's size as a
fraction of the life-size head. When requested, `plinth` reports the plinth's
height, diameter and chamfer, and `hollow` reports the wall thickness, the
volume removed and the drain hole positions on the base.

`estimated_deviation_p999_mm` estimates how far the flat facets sit from the
smooth surface they approximate, at the 99.9th percentile. It is an estimate,
not a measurement: each edge of length L whose two faces meet at an angle θ
contributes L·θ/8, the gap between a chord and a circular arc. Edges where
faces meet at 30 degrees or more are creases, such as the base rim, and are
left out. `discarded_fragments` counts separate specks of negligible volume
that were removed.

With the defaults, the FLAME 2020 generic, FLAME 2023 and FLAME 2023 Open
models each produced one watertight, manifold solid with no self-intersections
and 430,000 to 490,000 triangles. The estimated 99.9th-percentile deviation
was 0.041 to 0.043 mm, well below the detail a 0.2 mm nozzle reproduces. With
a 12 mm plinth and 2.5 mm walls, each was still one valid solid with its
cavity open through two drain holes. Each request took 8 to 11 seconds on a
busy four-core machine, including validation. A 300 mm hollow bust on a
plinth at the default triangle limit stayed within the default 1 GiB worker
memory limit.

### Surface detail

`displacement` adds fine detail such as wrinkles from a map over FLAME's
texture layout, such as the one `reconstruct` writes. The model must be
converted with `--texture`.

```json
{"action": "prepare_print", "params": {
  "variant": "flame2020_generic",
  "identity": [0.4, -1.1],
  "path": "busts/detail.stl",
  "displacement": {"path": "photos/detail.png", "offset_mm": -3.28, "scale_mm": 6.64}
}}
```

The map is an 8- or 16-bit greyscale PNG of 2 to 1024 pixels on each side.
A pixel at fraction f of the full range (p / 65535 for 16-bit images, p / 255
for 8-bit images) raises the surface by `offset_mm + scale_mm × f`
millimetres at life size. Negative values press the surface in. Column 0 is
u = 0 and row 0 is v = 1, and values between pixels are interpolated. The
raise is scaled by the same factor as the head, so a 100 mm bust of a head
about 270 mm tall shows the detail at about 37% of its life-size depth.
Values beyond 5% of the head's height are refused as not being detail.

Texture coordinates are carried through smoothing and refinement, so every
point of the refined surface takes its value from its own place in the map.
Where texture coordinates differ along an edge, the points on either side
move together by their average. The surfaces that close the mouth and neck
openings have no texture coordinates, so the detail fades to nothing across
them. The displaced surface is rebuilt in step 4 like any other, so the bust
is still one valid solid even where the detail folds the surface.

### Filter detail for printing

A map estimated from a photograph mixes fine detail, such as wrinkles and
creases, with broader shape. At bust scale the broad part prints as lumps,
while the fine part can be shallower than a layer. These optional
`displacement` fields shape the detail before it is applied, in this order:

| Field | Range | Effect |
| --- | --- | --- |
| `high_pass_mm` | 1 to 100 | Removes features wider than about this many millimetres on the life-size head, keeping finer detail. |
| `clip_percentile` | 50 to 100 | Limits the detail to this percentile of its magnitude, taken over the detail on the head's surface that remains after `high_pass_mm`, so a few extreme values do not dominate. |
| `gain` | 0 to 10, default 1 | Multiplies the detail. |
| `relief_mm` | 0.01 to 10 | Scales the detail so that its 95th percentile on the head's surface is this many millimetres on the finished bust, whatever its height. The detail is sampled at every triangle's corners and centre and weighted by the triangle's area. Not with `gain`. |

Texels whose magnitude is below 0.5% of the largest on the head's surface are not
detail.
Filtering changes only the detail and sets the other texels to exactly zero,
so their rounding noise is never scaled up as detail. Blurs are taken over the
head's surface, the texels inside a triangle of the texture layout, so the
gaps between the layout's pieces do not pull nearby detail toward zero. The
filter width is converted to texels using the model's own surface: the
median, over the texels that carry detail, of how many millimetres one texel
of their triangle covers.
The high-pass blur is three successive box blurs, which approximate a
Gaussian blur and cost the same whatever the width; a width narrower than a
texel removes nothing. `relief_mm` leaves a map unscaled when its detail is
shallower than a thousandth of a millimetre at life size.

```json
{"action": "prepare_print", "params": {
  "variant": "flame2020_generic",
  "identity": [0.4, -1.1],
  "path": "busts/detail.stl",
  "displacement": {"path": "photos/detail.png", "offset_mm": -3.07, "scale_mm": 6.64,
                   "high_pass_mm": 8, "clip_percentile": 99, "relief_mm": 0.25}
}}
```

The `bust` report adds `displacement`:

- `lowest_mm` and `highest_mm`, the deepest depression and the highest raise
  applied, in millimetres at the finished size;
- `percentiles_mm`, the 1st, 5th, 50th, 95th and 99th percentiles of the
  applied distance over the vertices where the map carries detail;
- `depth_p95_mm`, the 95th percentile of the applied distance's magnitude
  over those vertices, raised and recessed alike, which is what `relief_mm`
  aims for;
- `relief_scale`, the factor `relief_mm` multiplied the map by, or 1;
- `filter`, the millimetres per texel used and the filter settings applied.

On a 100 mm bust of the FLAME 2020 generic head with a map reconstructed from
one photograph, the unfiltered detail ran from -0.61 to +0.70 mm between
its 5th and 95th percentiles, and rendered as broad lumps on the cheeks and
chin. With `high_pass_mm` 8 and `clip_percentile` 99, that span was -0.12 to
+0.19 mm and the lumps were gone while forehead and cheek creases remained.
With `relief_mm` 0.15, 0.25 and 0.40 added, the applied 95th percentile was
0.154, 0.256 and 0.410 mm. Each request
took about 8 seconds, including a 1024-pixel map filtered with `high_pass_mm`
100.

A 100 mm bust from a photograph reconstructed with `reconstruct` was one
watertight, manifold solid with no self-intersections and 432,000 triangles.
The applied detail ranged from -1.2 to +1.2 mm, and the request took about
8 seconds on a busy four-core machine. Forehead lines and creases around the
eyes and mouth were clearly visible in renders of the result. On an FDM
print, expect detail shallower than the layer height to be lost.

### Printer settings

`printer` describes how the bust will be printed. It sets defaults suited to
the process and adds reports of what the printer may not reproduce. Without
it, nothing is assumed about the printer and the response is unchanged.

| Field | Default | Range |
| --- | --- | --- |
| `process` | required | `fdm` or `resin` |
| `nozzle_diameter_mm` | 0.4 | 0.1 to 2, FDM only |
| `layer_height_mm` | 0.2 for FDM, 0.05 for resin | 0.01 to 1, no more than the nozzle diameter |
| `maximum_overhang_degrees` | 45 | 0 to 90 |
| `minimum_wall_mm` | the nozzle diameter for FDM; none for resin | 0.05 to 2 |

```json
{"action": "prepare_print", "params": {
  "variant": "flame2020_generic",
  "identity": [0.4, -1.1],
  "path": "busts/fdm.stl",
  "printer": {"process": "fdm", "nozzle_diameter_mm": 0.6, "layer_height_mm": 0.3}
}}
```

With a printer:

- An FDM bust stands on a plinth 8% of `height_mm` tall, with its bottom
  edge chamfered by 0.5 mm, about two layers, so that the first layers,
  which spread as they are pressed onto the build plate, stay within the
  plinth's outline. `plinth_height_mm` 0 leaves the plinth out. A resin bust
  has no plinth unless one is requested.
- When `displacement` sets neither `gain` nor `relief_mm`, the detail's 95th
  percentile is made two layers deep, but no more than 1% of the bust's
  height above the plinth. Deeper detail on a small bust can push the
  eyelids clear of the eyes. If that relief would raise detail beyond 5% of
  the head's height, it is reduced to that limit.
- The validation report's overhang analysis uses `maximum_overhang_degrees`.

The `bust` report adds:

- `overhang`, the area of surface facing down more steeply than
  `maximum_overhang_degrees` from vertical, measured on the bust before the
  plinth is added and leaving out the base resting on the build plate;
- `thin`, when `minimum_wall_mm` applies, the area of surface where the
  finished solid is thinner than that. Each face's thickness is measured
  along a ray straight into the solid. The plinth's faces are not checked,
  and a ray that leaves through the base resting on the build plate does not
  count, because the plate holds what lies above it. A hollow bust's walls
  are measured.

Each lists up to five of its largest connected regions, largest first, with
their area, a point on the region in the bust's coordinates and, when the
model was converted with `--masks`, `region`: the name of the smallest FLAME
region holding the head's vertex nearest that point, or else the region of
the nearest vertex that has one.

The response adds `printer`, the settings used with their defaults, and
`warnings`, plain sentences about parts thinner than `minimum_wall_mm`,
detail whose `depth_p95_mm` is shallower than one layer, and a default
relief that was reduced to the limit.

On a 100 mm FDM bust of the FLAME 2020 generic head with a map reconstructed
from one photograph and `high_pass_mm` 15, the defaults gave an 8 mm plinth
with a 0.5 mm chamfer and a 0.4 mm relief; the applied distance's 95th
percentile was +0.45 mm. 675 mm² of surface overhung by more than 45 degrees, largest
under the chin (reported as `neck`), then under the lips, the nose and both
ears. 3.3 mm² at the nose, ears and lips was thinner than 0.4 mm. The
request took 7.6 seconds, about the same as without the checks. A 60 mm
resin bust of the same head with `minimum_wall_mm` 0.5 reported 6.8 mm²
thinner than that, at the ears and lips.

Busts of that head from 20 to 70 mm, with and without its detail map, were
each one valid solid and took about 8 seconds: a small bust's default facet
edge is 0.4% of its height, so thin parts such as the ears stay several
facets thick.

### Mouth

FLAME's mouth opening lies behind the lips, and step 1 closes it with a flat
surface. When the lips are parted, that surface shows between them and prints
as a thin membrane. `mouth` chooses how the mouth is printed:

- `as_posed`, the default, keeps the pose.
- `closed` sets the jaw rotation to zero, replacing `pose.jaw`. FLAME's lips
  meet when the jaw is closed unless the expression itself parts them;
  `expression_scale` softens such an expression.
- `recessed` keeps the pose and sets the centre of the surface closing the
  mouth back into the head by about `mouth_recess_mm` on the finished bust,
  0.5 to 10 and 2 by default, along that surface's inward normal whatever
  the head's pose, so an open mouth reads as a shadow. The recess is made
  before smoothing, whose height correction changes it slightly; the
  response gives the depth applied. A recess deeper than a fifth of the
  head's height is refused.

With `closed` or `recessed`, surface detail from `displacement` fades out
over FLAME's `lips` region, so the lips are not raised into a ridge where
they meet. This needs a model converted with `--masks`. The response adds
`mouth` with the shape, the recess applied on the finished bust, with a
`note` when the model has no mouth opening to recess, and, when a
displacement map was given, `detail_faded_over`: `lips`, or null when the
model has no such region. Faded detail does not count toward `relief_mm`.
The limit that keeps relief from raising detail beyond 5% of the head's
height counts, at full value, every map value a triangle with an unfaded
corner, or a cap, could read. It never undercounts, but a strong value at
the edge of a faded region can limit the relief more than the detail
applied needs.

On the FLAME 2020 generic model with a head reconstructed from one
photograph, whose jaw was open by 0.09 radians, the largest vertical gap
between the front-most lip vertices on the face's centre line was 5.9 mm at
life size, and renders of a 100 mm bust showed the flat surface between the
lips. With the jaw closed, that gap was 3.7 mm, the same as a neutral face
with a closed jaw, where it is the spacing of the vertices, and renders with
`closed` showed the lips meeting in a line. With `recessed` and 5 mm, the
opening showed as a dark slot. Each bust was one valid solid and took about
7 seconds.

### Eyes

A single-colour print shows smooth eyes as blank spheres. `eyes` carves them
the way sculpted busts do, centred on each eye's gaze:

- `plain`, the default, leaves them smooth.
- `pupil` drills the pupil.
- `iris_and_pupil` also engraves a ring at the edge of the iris.

`pupil_diameter_mm`, `iris_diameter_mm` and `eye_detail_depth_mm` are
millimetres on the finished bust; the ring is half as deep as the pupil, and
with a `printer` no shallower than two layers, and a tenth of the iris wide,
whether the iris is given or the default. Depths are
measured at the edge of each cut, so a shallow pupil still shows its full
width. By default each is its life size scaled with the
bust: a pupil 4 mm across and 2 mm deep in an iris 11.5 mm across. A
default iris is widened where needed to leave at least the ring's width of
iris between the ring and the pupil. With a `printer`, the pupil is at least
two nozzle widths across, or two `minimum_wall_mm` for resin, the ring at
least one wide, one more such width of iris is left between the ring and the
pupil, and the detail is at least two layers deep. Detail wider than the
eyeball allows is refused, with the eyeball's size in the message.

The eyeballs are the parts of the model separate from the head. Each eye's
gaze leaves it through the vertex furthest forward when the head is at rest,
which the eye's rotation carries with it, so the carving follows
`pose.left_eye` and `pose.right_eye`. Detail is measured from the eyeball's
surface along the gaze, and carved eyeballs take no `displacement` detail,
so that surface is the one carved. Only the eyeball is cut, so the eyelids keep their
shape, but where an eyelid covers part of the ring, the ring continues under
the lid's edge and can leave the edge thinner; the `thin` report of a
`printer` shows such places. Where the head's surface covers a cut entirely,
it is filled back in rather than left as a sealed void. A carving that would
cut a piece away from the bust is refused; specks are dropped and counted in
`discarded_fragments`.

The `bust` report adds `eyes` with the style, the sizes used, the smallest
eyeball's diameter and `removed_mm3`, the volume carved away, with a `note`
when nothing was removed.

On a 100 mm FDM bust of the FLAME 2020 generic head reconstructed from one
photograph, the defaults gave a pupil 1.4 mm across and 0.7 mm deep and an
iris 4.0 mm across with a ring 0.4 mm wide and 0.4 mm deep, in eyeballs
8.5 mm across. Renders showed the whole ring and the pupil centred in each
eye. The `thin` report grew from 2.2 to 9.2 mm², most of it near the
eyeballs where the ring passes under the eyelids. A 150 mm bust without a
printer took 13.4 seconds; each bust was one valid solid.

### Body

FLAME ends at the neck, so a bust is a head on a short cut neck. `body` adds
what stands below it, within `height_mm` above any plinth:

- `neck`, the default, ends at the neck's cut.
- `extended_neck` continues the neck down by `neck_extension_mm`.
- `shoulders` adds a block of chest and shoulders.

The head keeps at least half the height above the plinth; its scale is
reduced to make room for the body. The neck is continued by stretching its
lowest band, two edges tall, down to the build plate, so the body begins
with the neck's own section and surface, with no step or seam. An extended
neck follows the neck's lean, measured between its base and 8% of the head's
height above it and limited to 30 degrees from vertical. It leans less when
the full lean would leave a solid bust that falls over when tilted by less
than 10 degrees, and a head whose weight lies too far in front of its neck
may still need a plinth to stand. The shoulders are
centred under the neck's base: a block whose top slopes from inside the neck
out to an elliptical shoulder line, 60% of the block's height above its
base, and whose sides fall straight to the base. Shoulders too small to
hold the neck's section are refused. A plinth goes under the body.

The `bust` report adds `body` with the kind, its height, the shoulders' width
and depth, and how far an extended neck, or the neck above shoulders, leans
in degrees.

On the FLAME 2020 generic head reconstructed from one photograph, 100 mm
busts with an extended neck and with shoulders, with and without an FDM
plinth and carved eyes, were each one valid solid and took 4 to 6 seconds.
The neck leaned forward by the 30-degree limit, and renders showed the
extended neck continuing that lean and the shoulders standing square under
the neck.

### Hair

FLAME has no hair, so every bust is bald. `hair` `cap` raises a layer over
the scalp, `hair_thickness_mm` thick on the finished bust, by default 3% of
the height above the plinth, which is about short hair at life size. The cap
covers FLAME's scalp region, so the model must be converted with `--masks`;
the texture layout is not needed. Its edge slopes to nothing over about two
rings of the model's vertices around the scalp, and the layer's height is
blended across the refined surface over about one and a half of the model's
own triangles, whatever the edge length, so the cap's surface is smooth
rather than following those triangles. The cap is raised on top of any
surface detail and is not scaled by `relief_mm`.

The blend takes more passes the more refined triangles fall in each of the
model's own. A cap that would take more than 1,000 is refused before it
starts; raise `edge_length_mm` or lower `max_triangles`. A model with a few
large triangles, refined finely, reaches this limit. On the FLAME 2020 head
at the default 750,000 triangles, the blend took about 200 passes and 1.5
seconds.

The bust is scaled to `height_mm` after the cap is raised, and the cap lifts
the crown, so the thickness applied is a little less than asked, about 3%
for a default cap. The response adds `hair` with the style, `requested_mm`
and `thickness_mm`, the thickness applied; the `bust` report gives the same
as `raised_mm`.

`hair_vertices` covers the listed model vertices instead of the scalp
region, with the same sloping edge; it needs no `--masks`. An empty list,
which `reconstruct` gives for a head its photographs show bald all over,
raises nothing, and `hair` reports a `thickness_mm` of 0. A cap that covers
the scalp reports `covers` `scalp` in `hair`, and one over given vertices
`hair_vertices`. `reconstruct` returns a hairline that follows the
photographs; see [Use the result](#use-the-result).

In Blender, `scalp` `hair` in `reconstruct` colours the scalp region in the
hair colour.

On the FLAME 2020 generic head reconstructed from one photograph, a 100 mm
FDM bust with the default cap, 2.76 mm asked and 2.68 mm applied, was one
valid solid and took about 9 seconds. Renders showed the crown and back of
the head fuller, with a soft hairline in front and above the ears and no
seams. The `thin` report grew from 2.2 to 5.5 mm², near the ears, where the
cap's edge passes close to their tops. A 150 mm bust with a 6 mm cap, 5.77 mm
applied, was one valid solid and took 23 seconds.

### Brows

A single-colour print loses the eyebrows, which are colour rather than
shape. `brows` `raised` raises them `brow_height_mm` on the finished bust,
where `brow_map` shows them:

```json
{"action": "prepare_print", "params": {
  "path": "busts/head.stl", "height_mm": 100,
  "identity": [0.3, -1.2], "brows": "raised", "brow_map": "photos/colour.png"
}}
```

`brow_map` is a colour map in the model's texture layout, such as the one
`reconstruct` writes to `texture_path`. The brows are looked for in FLAME's
eye region, above the tops of the eyeballs on the head at rest: they are the
parts there much darker than the region's median brightness, fully raised
at 55% of it or darker and not raised at 75% or lighter. A map painted with
dark brows on light skin works the same way. Hair falling within that area,
or heavy makeup, counts as brow too. The model must be converted with
`--texture` and `--masks`. A map that shows nothing dark enough, such as
one of a head with light brows, raises nothing: the response's `brows`
reports a `height_mm` of 0 and says so in a `note`.

The brows follow the map rather than the model's triangles: the refined
surface samples it at its own texture coordinates, so their outline is as
fine as `edge_length_mm` allows. A map larger than 512 pixels on a side is
reduced to 512 first, about half a millimetre per pixel across a life-size
face. The response adds `brows` with the style,
`requested_mm`, `height_mm`, the height applied, and `share`, the share of
the brow area raised at least halfway; the `bust` report lists the same
height in `raised_mm`.

On the FLAME 2020 generic head reconstructed from one photograph, with the
colour map made from it, a 100 mm bust with default brows, 1 mm, was one
valid solid and took about 8 seconds, as without them. The brows took 15% of
the brow area. Renders showed two raised brows over the eyes with the
photographed brows' arches, thinning toward their outer ends, where the
photographed brows are lighter.

### Filament colours

`paint` also writes the bust as a 3MF whose triangles carry a filament for
each named part, for printers that change filament. The STL is the same as
without it.

```json
{"action": "prepare_print", "params": {
  "variant": "flame2020_generic",
  "path": "busts/colour.stl",
  "plinth_height_mm": 8,
  "paint": {"path": "busts/colour.3mf", "skin": 1, "hair": 2, "lips": 3,
            "eyes": 4, "iris": 2, "base": 5}
}}
```

Each part names a filament from 1 to 16; `path` and `skin` are required, and a
part left out takes the skin's. `hair` is the scalp, or `hair_vertices`;
`base` is a plinth, shoulders or extended neck. The regions come from the
model, so it must be converted with `--masks`.

Borders are evened out, and a patch under 1 mm² joins its neighbour. Borders
follow the edges of the mesh, so close up they are slightly stepped. The
response's `paint` gives each filament's area and number of patches.
`not_visible` lists filaments whose parts are too small to show: on synthetic
heads, 100 mm busts kept every part, 60 mm busts lost the whites of the eyes
and 40 mm busts lost the eyes altogether.

The file uses the `paint_color` attribute that OrcaSlicer reads. Set up the
same number of filaments in the slicer, and check its preview before printing.

## Reconstruct a head from photographs

The `reconstruct` action estimates a head from 1 to 8 photographs of one
person. It runs in an optional reconstruction worker:

- **Identity** comes from MICA, which recovers true head size. The ArcFace
  identity embeddings of all the photographs are averaged before MICA maps them
  to 300 identity coefficients.
- **Expression and jaw** come from SMIRK, applied to the primary photograph.
- **Surface detail** comes from DECA, applied to the primary photograph. Its
  detail decoder writes a 16-bit displacement map in FLAME's UV layout,
  conditioned on DECA's own estimate of the expression and jaw.

All three networks were trained with FLAME 2020, so their coefficients belong
to the FLAME 2020 generic model. Convert and mount `generic_model.pkl` from
the FLAME 2020 release alongside any other models, with the converter's
default split of 300 identity and 100 expression components. The server
recognises it by the digest of the published file and that split.

### Network checkpoints

The checkpoints are not included. Download them from the projects and place
these files in one directory:

| File | Source |
| --- | --- |
| `mica.tar` | [MICA](https://github.com/Zielon/MICA), "Pre-trained Models" |
| `SMIRK_em1.pt` | [SMIRK](https://github.com/georgeretsi/smirk), the pretrained model link |
| `deca_model.tar` | [DECA](https://github.com/yfeng95/DECA), the released model |
| `uv_face_eye_mask.png` | DECA's `data` directory |

The worker loads checkpoints with PyTorch's weights-only loader, which builds
tensors and plain data but never runs code from the file. Its image includes
two MediaPipe models: the face landmarker, which places the face crops and the
five ArcFace keypoints, and the multiclass selfie segmenter, which labels hair,
skin and clothing for the colour map.

### Run the worker

The same worker also estimates depth from photographs and generates objects
from photographs; see [Depth from a photograph](photo-depth.md) and
[An object from a photograph](photo-object.md). It offers whichever of its
jobs have their required files present, plus TRELLIS.2 when its persistent
storage is configured for first-use downloads.

Each release publishes the worker as
`ghcr.io/chrisbennight/mcp-printable-recon:sha-<commit>`, and the image-set
record names it in its `org.printable.recon.image` and
`org.printable.recon.digest` labels. The published image is the build CI
tests: it carries PyTorch built for CUDA 13.0 and uses the GPU the container
is given, or the processor without one. To use it, replace `build` in the
service below with that pinned image reference; drop the GPU reservation to
run on the processor.

To build the worker from a source checkout instead, add the service in your
own Compose override, next to the FLAME model mount:

```yaml
services:
  recon-worker:
    build:
      context: .
      target: recon-runtime
    image: printable-recon:local
    platform: linux/amd64
    user: "10001:10001"
    read_only: true
    cap_drop: [ALL]
    security_opt: [no-new-privileges:true]
    pids_limit: 512
    mem_limit: 8g
    restart: unless-stopped
    networks: [control]
    tmpfs:
      - /tmp:rw,size=2g,uid=10001,gid=10001,mode=1770
    volumes:
      - workspace:/workspace
      - ./recon-checkpoints:/models/recon:ro
    environment:
      PRINTABLE_WORKSPACE_ROOT: /workspace
    depends_on:
      workspace-init:
        condition: service_completed_successfully
    deploy:
      resources:
        reservations:
          devices:
            - driver: nvidia
              device_ids: ["${PRINTABLE_GPU_DEVICE:-0}"]
              capabilities: [gpu]
  server:
    volumes:
      - ./flame-models:/models/flame:ro
    environment:
      PRINTABLE_FLAME_MODEL_DIR: /models/flame
      PRINTABLE_RECON_ENDPOINT: http://recon-worker:8004
```

```sh
docker compose --env-file .dev/compose.env -f compose.yaml -f compose.flame.yaml build recon-worker
docker compose --env-file .dev/compose.env -f compose.yaml -f compose.flame.yaml up -d --wait --wait-timeout 600
```

The image installs PyTorch built for CUDA 13.0, which needs NVIDIA driver 580
or newer. Pass
`--build-arg TORCH_INDEX_URL=https://download.pytorch.org/whl/cpu` to build a
smaller CPU-only image instead. The worker uses the GPU when one is visible and the CPU
otherwise; `PRINTABLE_RECON_DEVICE` forces one or the other. It runs one
photograph job at a time, reconstruction, depth estimation or object
generation, and stops a
reconstruction that exceeds `PRINTABLE_RECON_TIMEOUT_SECONDS` (default 300). `status` reports whether the
worker is configured and ready.

The `head` tool always advertises `reconstruct` and `photo_to_bust`. They run
only when a matching head model is mounted and the worker reports every
checkpoint present; until then they return `unavailable`. The server checks
the worker every 30 seconds, and `status` reports whether reconstruction is
ready. See [MCP compatibility](architecture.md#mcp-compatibility).

### Choose photographs

Photographs should show the face clearly, in focus and without heavy
occlusion. The best set is:

- one front view and two three-quarter views, turned about 30 to 45 degrees
  either way, which improve the identity and let the colour map see the sides
  of the face;
- even, soft light, without hard shadows or strong coloured light;
- hair off the ears and forehead where possible, so they are measured and
  coloured as skin;
- a relaxed expression with the mouth closed, which prints best; a smile or
  open mouth is carried onto the head.

All the photographs set the identity. The primary photograph alone sets the
expression and surface detail. It is the first unless `primary_image` names
another by its index in `images`, or is `most_frontal`, which chooses the
photograph whose head SMIRK finds turned least from the camera.

### Use the result

```json
{"action": "reconstruct", "params": {
  "images": ["photos/front.jpg", "photos/left.jpg", "photos/right.jpg"],
  "displacement_path": "photos/detail.png",
  "texture_path": "photos/colour.png"
}}
```

The response gives `variant`, `identity`, `expression` and `pose.jaw` in the
form `create`, `export` and `prepare_print` accept, so they can be passed
straight on.
`identity_agreement` gives each photograph's cosine similarity to the fused
identity; a photograph well below the others probably shows someone else or
an unusable view. `clamped_coefficients` counts values limited to ±5.

For a model converted with `--eyelids`, the response also gives `eyelids`,
how far SMIRK finds each eyelid closed in the primary photograph, left then
right, from 0 to 1, in the form `create` and `prepare_print` accept. Other
models get no `eyelids`, so the response can still be passed on whole. With
such a model, the colour map also projects each photograph onto the head
with the eyelid closure SMIRK finds in it, so a closed lid takes its colour.

For a model converted with `--masks`, when the worker segments the
photographs, the response also gives `hairline`. Its `vertices` are the
vertices of the scalp and forehead regions that have hair: where the
photographs show the head, those whose pixels are more often labelled hair
than skin, and elsewhere the scalp. Only surface facing the camera counts,
at no more of a grazing angle than the colour map takes, and not the inside
of the head seen through the neck. Pass the vertices as `prepare_print`'s
`hair_vertices` with `hair` `cap`, so the cap's edge follows the
photographed hairline. `photographed` is the share of those regions'
vertices the photographs decided; the rest keep the scalp region.

On the FLAME 2020 generic head reconstructed from one frontal photograph of
someone with long hair parted in the middle, the photograph decided 38% of
the 605 scalp and forehead vertices. The hairline took 29 forehead vertices
at the temples, where the hair falls, and left out 21 scalp vertices: 17 at
the top of the forehead, where the parting shows skin, and 4 low on one side
behind the ear. Renders of a 100 mm bust showed the cap's edge lower at the
temples and higher at the parting than with the scalp region, and the back
unchanged. The bust was one valid solid and took about 9 seconds, as with
the scalp region.

`primary_image` reports the photograph that set the expression and detail,
by its index and path. `head_rotation` is the head's rotation in that
photograph. To keep some of it on a bust, `neck_tilt` and `neck_turn`, each
0 to 1 and 0 by default, add a suggested `pose.neck` to the response. The rotation is split into a
turn about the vertical axis, then a pitch and a roll; `neck_turn` scales the
turn, which reflects where the camera stood as much as the subject, and
`neck_tilt` scales the pitch and roll. `pose` can then be passed on whole.

`displacement` describes the map: a pixel value p means
`offset_mm + scale_mm × p / 65535` millimetres along the surface normal at life
size. Column 0 is u = 0 and row 0 is v = 1 in FLAME's texture layout. The map
holds DECA's learned detail within its face mask, conditioned on DECA's own
estimate of the expression and jaw. SMIRK's larger coefficients made DECA's
decoder exaggerate the detail, putting creases across the bridge of the nose.
DECA's renderer also adds a fixed offset, a lattice of ripples up to 1.6 mm
that follows FLAME's triangle layout and corrects shading; it is not surface
shape and is left out.

To raise this detail on a printed bust, pass the map's `artifact.path`,
`offset_mm` and `scale_mm` as `prepare_print`'s `displacement`, with the same
coefficients and variant. See [Surface detail](#surface-detail).

### From photographs to a bust in one step

`photo_to_bust` runs `reconstruct` and `prepare_print` together, and
optionally `create`, passing the reconstruction's variant, coefficients,
jaw, any suggested neck rotation and surface detail on:

```json
{"action": "photo_to_bust", "params": {
  "reconstruct": {
    "images": ["photos/front.jpg", "photos/left.jpg", "photos/right.jpg"],
    "displacement_path": "photos/detail.png",
    "texture_path": "photos/colour.png"
  },
  "print": {"path": "busts/photo.stl", "printer": {"process": "fdm"}},
  "detail": {"relief_mm": 0.3},
  "blender": {"name": "Photographed"}
}}
```

`reconstruct` takes every `reconstruct` option. `print` takes every
`prepare_print` option except those the reconstruction supplies: `variant`,
`identity`, `expression`, `eyelids`, `pose.jaw`, `displacement`,
`hair_vertices` and `brow_map`, and `pose.neck` when `neck_tilt` or
`neck_turn` suggests one. Naming any of them is refused, whatever its value,
rather than silently replaced. With `hair` `cap`, the cap covers the
reconstruction's `hairline` when it gives one, and the scalp region
otherwise. `brows` `raised` finds the brows in the reconstruction's colour
map, so it needs `reconstruct.texture_path`. `detail` takes the
`displacement` options other than the map itself, and `"apply": false`
leaves the detail off. `blender` takes the `create` options, under the same
rule, and the head is coloured with the colour map when the reconstruction
makes one.

Before the reconstruction starts, `reconstruct` gets the checks
`reconstruct` makes on its options, then `print` gets every check
`prepare_print` makes on its options, along with the expression scale, joint rotations and
the share of the height a body leaves the head; `blender` gets its
expression scale, rotations and appearance checked, and a bump needs
`reconstruct.texture_path` and a `.png` path. Such mistakes cost no
reconstruction. A bump may name a map the reconstruction writes, so whether
its file is a readable PNG is checked when Blender creates the head. The
geometry worker applies some rules of its own while it makes the bust, such
as how wide a plinth's chamfer may be for its diameter; those are reported
after the reconstruction, with its result. A request
the reconstructed head cannot satisfy reports the reconstruction's result
with the error, so `prepare_print` or `create` can use it without
reconstructing again. Errors from Blender, such as a stale `expected_scene`
or a command whose outcome is unknown, come back exactly as `create` returns
them, with their code and scene state; the reconstruction's maps and the bust
are written by then. The response holds `reconstruct`,
`print` and, when asked for, `blender`, each as its own action returns it.
With the same options, the bust is the one the separate calls make, byte for
byte.

### Judge the fit

`fit` gives, for each photograph, two measures that compare the returned
head, the one `create` and `prepare_print` build from `identity`, with the
photograph's segmentation. The head takes the expression, jaw and rotation
fitted to that photograph and is seen through its camera. Each measure is a
share from 0 to 1 within the square the segmenter labelled:

- `head_on_person`: how much of the head's projected area the segmenter
  labels as part of the person rather than background. It falls when the head
  spills past the person, too large or misplaced.
- `face_skin_covered`: how much of the photographed face skin the head
  covers. It falls when the head is too small or misplaced.

A close fit gives both near 1. Both are null for a photograph that was not
segmented; otherwise `head_on_person` is null only when the head lands
outside the labelled square, where `face_skin_covered` is then 0, and
`face_skin_covered` only when the photograph shows no face skin. `identity_agreement` compares each photograph's identity with the
average of all of them, so with one photograph it is always 1 and says
nothing about the fit.

`fit_path` names a PNG to write a picture of the fit to. For each
photograph, one above another and each at most 512 pixels high, it shows the
photograph cropped to the head with the returned head's outline drawn in green
and the edges of its parts in yellow, beside the head alone, shaded grey, as
the photograph's camera sees it. With a model converted with `--masks`, the
parts are the lips, eyeballs, nose, ears, scalp, neck and face, so the rims
of the eyes, nose and lips show where the head places them. Without the
masks, only the eyeballs are told apart. The response adds `fit_picture`
with the artifact and its size. `fit_path` must differ from the other
outputs, and `overwrite` applies to it as to them.

On the front-on photograph described under [Colour map](#colour-map),
`head_on_person` was 0.99 and `face_skin_covered` 1.00. The picture showed
the eyes, nose, lips and jaw drawn over their places in the photograph, and
took about a second to make.

### Colour map

With `texture_path`, `reconstruct` also writes a square RGB PNG colour map in
FLAME's texture layout, 1024 texels on each side unless `texture_size` asks
for 512 or 2048. It needs the FLAME 2020 generic model converted
with `--texture`, and `overwrite` applies to it as to the displacement map. The
colour comes from the photographs themselves:

1. SMIRK fits a head and an orthographic camera to each photograph. The server
   poses FLAME to match each fit.
2. The segmenter labels a square around each face, wide enough to take in the
   hair and neck, as background, hair, face skin, body skin, clothes or other.
3. Each point of the head takes the colour under it in each photograph where it
   faces the camera, is not hidden by nearer surface, is not within about 2% of
   the crop of the head's outline, and shows the right thing. The fitted
   outline never matches the real one exactly, and the background lies just
   beyond it. Skin takes colour only from pixels labelled skin, so hair over
   the forehead or ears and clothing over the neck are left out. The eyeballs
   take colour from anything but hair, clothing and background. A point on an
   eyeball counts as hidden when it lies more than 0.5 mm behind the nearest
   surface, against 2 mm elsewhere, so the eyelids just in front of the
   eyeballs do not colour them.
4. Photographs are blended by how squarely they see each point.
5. Surface that no photograph sees, such as the back of the head, is filled
   smoothly across the head's surface from the colour around it. Skin is
   therefore filled from skin alone. The fill follows the head rather than the
   texture layout, so it has no seams where the layout is cut apart.

`scalp` chooses how the scalp is coloured:

| Value | Scalp colour |
| --- | --- |
| `hair` (default) | the hair colour wherever the photographs do not show bare scalp |
| `skin` | as skin: from pixels of skin, and filled from skin |
| `photo` | whatever the photographs show there, hair included |

The hair colour is the median colour of the pixels labelled hair, averaged over
the photographs by how much hair each shows. `hair_colour`, an sRGB triple from
0 to 255, replaces it. `hair` and `skin` need to know where the scalp is, so
the FLAME 2020 generic model must be converted with `--masks`; without its
regions the whole head is coloured as skin, and the response says so.

`eyes` chooses how the eyeballs are coloured:

| Value | Eye colour |
| --- | --- |
| `photo` (default) | from the photographs, where they show the eyeball itself |
| `painted` | a clean iris and pupil around each eye's gaze, and white elsewhere |

Painted eyes are painted on the fitted head at rest, where each eye looks
straight ahead, with a life-size iris 11.5 mm and pupil 4 mm across, so
`pose.left_eye` and `pose.right_eye` turn them with the eyeballs. The iris
darkens toward its edge, the pupil is near black, and the edges are blended.
`iris_colour`, an sRGB triple from 0 to 255, sets the iris colour. Otherwise
it is measured from the photographs. Each eye's iris is found where the
darkness of its photographed eyeball is centred, which allows for a subject
who looked aside. The colour is then the middle half, by luminance, of the
photographed texels between about half and most of the iris's radius from
there, which leaves out the pupil, reflections and lashes. An eye counts
only when that ring is distinctly darker than the white of its eye. Where
too little iris was seen, a mid brown (96, 66, 42) is used. `sclera_colour` sets
the white, by default (240, 236, 230). Painting needs separate eyeballs: the
model's eyeball regions, from `--masks`, or otherwise its parts beside the
head. Without them nothing is painted, and the response says so.

The response adds `texture` with the artifact, its size and `seen`, the share
of the head's surface whose colour some photograph gave directly; painted
eyeballs do not count. With a model converted with `--masks`, `coverage`
gives the same share for the `face`, `scalp`, `ears` and `neck`, counted the
same way over the triangles wholly within each, so a region covering the
whole head would give `seen` itself.
On the front-on photograph below, the face's share was 0.66, the neck's 0.28,
the ears' 0.03 and the scalp's 0.02, against 0.31 for the whole head.
`skin_only`
says whether every photograph was segmented. `scalp` reports the colouring
requested and applied, the hair colour used and the hair colour found, and a
`note` when the colouring applied differs from the one requested. `eyes`
reports the colouring requested and applied, and for painted eyes the iris
colour used and `iris_source`: `given`, `measured` or `default`. The server reads the
photographs before the worker does and compares their SHA-256 digests with the
ones the worker fitted, so a photograph replaced during the reconstruction
stops the colour map instead of misplacing it. The server makes one colour map
at a time, reading one photograph at a time, so a request that asks for one
while another is being made is refused as busy. The map is for viewing and
rendering. Printed files carry no colour.

`lighting` chooses what becomes of the photographs' light and shade:

| Value | Effect |
| --- | --- |
| `remove` (default) | Each photograph's smooth shading is estimated over the skin and divided out, so a renderer's own lights are not added to the light already in the photograph. |
| `keep` | The map keeps the light and shade as photographed. |

The shading is fitted in linear light, separately for each colour channel, as
an ambient term plus one direction applied to the fitted head's surface
normals. Only samples on the head's skin that the photograph's segmentation
labels skin are fitted, so a photograph without segmentation, or with fewer
than 200 such samples, keeps its lighting. Dividing by the shading would
amplify noise in deep shadow, so the shading is never taken as less than a
quarter of its average. Skin luminance above the skin's 97th percentile is
brought down to it, which limits specular highlights; eyes and the scalp may
be brighter than skin and are not limited. Finally, each channel's mean over
the fitted skin, in linear light, keeps its photographed value, which keeps
the subject's skin tone; colours the correction pushes past white are
clipped, which lowers that mean slightly.

`texture.lighting.shading` reports, for each photograph, an estimate of its
light: for each colour channel an ambient term and a direction, in linear
light, on the map's colour scale, so that ambient + direction · normal is
the light that photograph cast on the head's surface. Directions are in the
head's own frame, FLAME's frame with y up and the face toward +z, whatever
the head's rotation in each photograph. A renderer can use it
to relight the head consistently with the photograph. It is an estimate,
not an exact inverse of the finished map, which blends photographs and fills
surface seen at an angle. It is null where the lighting was kept.

From one front-on photograph of a person with long dark hair, the
reconstruction took about 30 seconds on a busy four-core CPU and the map under
a second more. 31% of the surface took its colour from the photograph. Before
skin was told apart from hair and clothing, 44% did, and the extra share was
hair over the ears and neck and clothing at the base of the neck, which
rendered as grey ears and a dark neck. With the segmentation, renders showed
skin-coloured ears and neck, the scalp in the hair colour found, and the
photograph's centre parting as bare scalp. Renders of the textured head
matched the photograph's eyes, brows, nose and mouth, and the filled back of
the head showed no seams.

On the same photograph, maps 512, 1024 and 2048 texels on a side took 0.7,
1.0 and 2.0 seconds and were 0.15, 0.47 and 1.4 MB, well within the 12 MiB
colour map that `create` accepts. With the tighter visibility test for the
eyeballs, most of the eyelid and lash colour along the lower edge of each eye
opening was gone. Painted eyes showed a clean iris, pupil and white in each
eye. The measured iris colour was (138, 116, 80), the amber khaki that the
photograph's hazel iris has in the map.

On the same photograph, removing the lighting reduced the difference in
brightness between the forehead, the cheeks and the jaw from 44 to 18 levels
of 255. The forehead, the brightest of them, came down from 220 to 208, and
the average colour of those patches changed by less than one level in each
channel.

On MICA's own demonstration photographs, identity from MediaPipe's keypoints
was within 0.2 to 0.4 mm on average, and 0.9 mm at most, of identity from the
face detector MICA was trained with. One photograph took about 40 seconds on a
busy four-core CPU. Repeated runs on the CPU gave identical results.

## Output format

Arrays are little-endian. Floating-point data is stored as float32.

| Tensor | Type | Shape |
| --- | --- | --- |
| `v_template` | F32 | vertices × 3 |
| `faces` | U32 | triangles × 3 |
| `shapedirs` | F32 | vertices × 3 × (identity + expression) |
| `posedirs` | F32 | vertices × 3 × 9 per non-root joint |
| `lbs_weights` | F32 | vertices × joints |
| `joint_regressor` | F32 | joints × vertices |
| `kintree_parents` | I32 | joints, with -1 for the root |
| `uv_coords` | F32 | texture coordinates × 2, with `--texture` only |
| `uv_faces` | U32 | triangles × 3, with `--texture` only |
| `region.<name>` | U32 | sorted vertex indices, one tensor per region, with `--masks` only |
| `eyelid.left`, `eyelid.right` | F32 | vertices × 3, with `--eyelids` only |

The metadata records `format`, `variant`, `source_sha256`,
`identity_components`, `expression_components`, `expression_source`,
`skinning`, `pose_feature` and `units`. Identity components precede expression
components in `shapedirs`. Coordinates are in metres.

## Differences between releases

Comparing converted files from the published releases shows:

- FLAME 2023 and FLAME 2023 Open are identical except for the expression basis.
- FLAME 2023 and its no-jaw file differ only in the expression basis.
- All releases share the same triangles, skinning weights, joint regressor and
  kinematic tree.
- FLAME 2020 and FLAME 2023 have different templates and identity bases.

Identity coefficients therefore carry over between FLAME 2023 and FLAME 2023
Open, but expression coefficients do not. Evaluate coefficients with the
release they were fitted against.
