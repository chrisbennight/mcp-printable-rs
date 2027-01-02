# Turn an image into a model, relief, or mold

Choose a route based on the object you want to make. A shallow relief, a full
object, and a portrait bust need different geometry and checks. Keep the source
image and your scale choices with the project so you can revise the result.

| Goal | Route | Files and checks |
| --- | --- | --- |
| A colour image made of thin PLA or PETG layers | [Image to 3D](#image-to-3d) | Editable 3MF, preview, slot assignments and optional sliced package |
| Raised artwork, a plaque, a mold master, or a casting cavity | [Image-to-mold skill](../image-to-mold.md); [`photo.relief`](../photo-geometry.md#build-a-relief) for photographs | Calibrated 16-bit height map, positive/negative geometry, optional tray, mesh checks and sections |
| A backlit picture that shows the image when light shines through it | [`photo.lithophane`](../lithophanes.md), on the CPU without the photograph worker | Flat or curved STL, backlit preview, tone-mapping report and thickness checks |
| An object, figure, or character from one image | [Pixal3D or TRELLIS.2](../photo-object.md) | Scaled STL, generation settings and input hash; repair and validate before slicing |
| A recognizable head and printable bust from portraits | [FLAME reconstruction and print preparation](../flame-models.md#from-photographs-to-a-bust-in-one-step) | Fitted coefficients/detail maps, optional viewing texture, watertight bust STL and print-related reports |

For reliefs and generated objects, check results in this order: hard checks such as the relief report
and `validate_mesh` first, then [`photo.compare`](../validation.md) against the
photograph or another result, then visual review. Change route when the same
check fails twice.

Apart from lithophanes, these routes use the
[optional photograph worker](../index.md#engines-and-integrations), which needs model
files for learned geometry. Image to 3D uses only the CPU and printer profiles. Generating objects also needs an NVIDIA GPU. `status` and the available tool actions tell you
which routes are ready. Model downloads and licenses are separate from the
server's source license; follow each guide before obtaining or redistributing them.

## Image to 3D

Check `image_to_3d.ready` in `status`. The [photo worker](../installation.md)
runs the planner without a GPU or downloaded model weights.

To print a flat colour picture, call `photo` with a workspace image, an existing
project and a new output directory inside that project. This example makes the
long side 160 mm and preserves the aspect ratio. Supply the installed build
surface to request slicing. Omit `build_plate` for just the editable project,
preview and report.

```json
{
  "action": "image_to_3d",
  "params": {
    "image": "photos/coast.png",
    "project_id": "coast",
    "output_dir": "prints/coast-01",
    "printer": "P1S",
    "nozzle_diameter": 0.4,
    "size_mm": 160,
    "build_plate": "Textured PEI Plate",
    "filaments": [
      {"name": "Black", "mapping_id": 7},
      {"name": "White", "mapping_id": 0},
      {"name": "Red", "mapping_id": 1},
      {"name": "Yellow", "mapping_id": 2},
      {"name": "Blue", "mapping_id": 3}
    ]
  }
}
```

The planner picks the filaments, their order and every thickness. Give the spools
it can choose from as `filaments`, or name a `filament_set` instead:

| `filament_set` | Candidates |
| --- | --- |
| `table` (also without either field) | Every Bambu Lab filament of the material in the table, except special ones such as silk, glow or multicolour, which one flat colour does not describe |
| `measured` | The filaments with measured colours |
| `cmykw` | Cyan, magenta, yellow, black and white |

| Field | Effect |
| --- | --- |
| `require` | Filaments every plan must use, by name or code |
| `exclude` | Filaments no plan may use, by name or code. A product line such as `PLA Matte` excludes all of it |
| `max_colors` | Most filaments in a plan. Without it there is no limit, and a plan can use up to the 64 filaments the slicer accepts |
| `max_swaps` | Most filament changes, 12 if you leave it out. `null` removes the limit |
| `plans` | How many clearly different plans you want, 1 by default. They differ in the colours they use or by at least three changes. You get fewer if no others exist |

The number of filaments a printer holds does not limit a plan if you swap spools
by hand. To print without that, set `max_colors` to the number of slots.

A plan may use fewer filaments and changes than allowed. Each one must
improve the predicted match enough to be worth it. The distinct colours of the
picture count beside its large areas, so small details such as green eyes in a
brown cat keep their colour if a plan within the limits can show it.

Choose one material for all candidate spools, `PLA` (Bambu PLA Basic, the
default) or `PETG` (Bambu PETG HF). A Bambu Lab filament needs only its name or
five-digit code, for example `Cyan`, `PLA Matte Ice Blue` or `10603`.
Missing values come from the [filament table](../../recon/image_to_3d/filaments.json),
which records the source of every value. A name without a product line means PLA
Basic or PETG HF if they have that colour. If a name is unclear, the error lists
the filaments it could mean. A filament with several colours, such as a gradient,
also needs a `color`.

For any other filament, give its `color` and, if you know it, its transmission
distance (`td`) in millimetres. A larger `td` lets more of the lower layers show
through. If you have fitted values for your own filament, give them as `measured`:
the `solid` colour in linear RGB and the `absorption` per millimetre, each with a
red, green and blue value. Values you enter come before the table's.

| `color_model` in the report | When it is used | What it uses |
| --- | --- | --- |
| `blended_layers` | At least one spool has measured values | Measured values, which the table has for eight PLA Basic colours, and estimates from `color` and `td` for the other spools |
| `td` | No spool has measured values, or the request sets `"color_model": "td"` | `color` and `td` of every spool |

Measured values come from photographed calibration plates. On a plate left out of
the fit, `blended_layers` was wrong by 3.6 to 5.3 on average and `td` by 11.1 to
13.5, in dE2000, where about 2 is just noticeable. All four plates come from one
publisher. Estimated spools are much less certain. With only white or only black
measured, `blended_layers` was wrong by 8.7 to 14.5, and was worse than `td` on one
or two of the plates. Run the
[build script](../../recon/build_filament_table.py) to repeat the comparison.

The report also gives the table entry and source used for each spool, `color_notes`
about entered values that were not used, and how the print differs from the plates
in `outside_measured_conditions`. Check a sample print before relying on an exact
match. `estimated_colors` names the filaments in a plan whose colour is only
estimated. If the best plan from `table` uses any, the result also has the best plan
that uses only measured colours, in the subdirectory `measured`.

For spools loaded across automatic material systems (AMS), copy each tray's
reported `mapping_id`, `filament_id` and `color` into the request with a `name` of
your choice. The ID and colour together find the filament in the table, so that
its measured or listed values are used. `printer` reports them, for example:

```json
{"name": "AMS 1, slot 1", "filament_id": "GFA00", "color": "0086D6FF", "mapping_id": 0}
```

A spool of another brand works too, with its reported colour. The loading guide in `plan.slots`
pairs each selected colour with its supplied tray ID. Omit IDs for new spools.
The planner assigns one-based 3MF filament positions in order of first use.
Set `slot` (1–64) only to fix a file position. Gaps add placeholder filaments,
so use `mapping_id` alone for distant trays. [Print staging](model-to-printer.md)
accepts up to 16 entries in 3MF order, including unused positions (`-1`).
Check actual tray IDs and nozzle routing before printing. All selected spools
must feed the right nozzle on an H2D.

Choose A1, A1 mini, P1P, P1S, P2S, X1 Carbon, X1E, H2S or H2D (right nozzle)
with a 0.4 or 0.2 mm nozzle. The `quality` setting controls how much search to do
(`fast`, `standard` or `high`).

The planner compares plans by how close their colours come to the picture, in
large areas and in small ones with a colour of their own. It also avoids hard edges
where the picture changes smoothly, as in a shaded face.

The planner chooses the height of every layer. It starts with layers of
`layer_height` (default 0.04 mm) up to `max_height_mm` (default 2.6 mm), and then
joins layers of one filament into thicker ones, up to the nozzle profile's
maximum, where no colour in the picture becomes more than 1 dE2000 worse. So the
base is usually coarse and the layers that mix colours are thin. The first layer
has the profile's height. The report lists the result in `layer_heights_mm`,
bottom to top.

| Nozzle | First layer | Thickest layer |
| --- | --- | --- |
| 0.2 mm | 0.10 mm | 0.14 mm |
| 0.4 mm | 0.20 mm | 0.28 mm |

Layers of 0.04 mm are common for this kind of print with either nozzle. In
simulated plans of six pictures with five measured PLA Basic colours and a 0.4 mm
nozzle, they lowered the average colour error by about 2 dE2000 compared with
0.08 mm. With mostly estimated colours the gain is uncertain. A larger
`layer_height` can shorten the print. You can also ask for less than 0.04 mm:
in [one owner's tests](https://forum.bambulab.com/t/printing-below-0-06-mm-layer-height/206854?page=2)
of 0.02 and 0.03 mm layers, flat areas came out with too little filament. A
greater `max_height_mm` gained little in the same simulations.

The long side, `size_mm`, can be as small as you like as long as the short side is
at least one line of filament wide, 0.42 mm with a 0.4 mm nozzle and 0.22 mm with
a 0.2 mm nozzle.

Use `photo_read` with `{"action":"status","params":{"job_id":"<returned job_id>"}}`
to retrieve the result. Use `photo_read.list` to find a job after reconnecting
or `photo.cancel` with the job ID to request cancellation.

Inspect `preview.png` and `report.json` alongside `model.3mf`. The preview
predicts colour from the layers visible at each point, and has every thin
feature as it will print. A lower predicted colour error means a closer match
under the model.

The report helps to choose between plans:

| Field | Meaning |
| --- | --- |
| `predicted_mean_delta_e_2000` | Expected average colour error |
| `sections` | Each stretch of layers with one filament, bottom to top: its number, filament, slot, layers and heights |
| `swaps` and `slots` | The filament changes and the filaments |
| `rough_minutes` | Rough printing time without slicing. For six plans of 60 mm pictures it was within a fifth of the slicer's estimate. Large pictures were not compared |
| `gains` | How much one more filament or four more changes would lower the expected error. Zero if the plan does not use all it may. A limit is left out if there is none to raise |
| `candidates` | How many filaments the planner chose from |

The order of the plans counts small distinct colours and the filament changes too, so
a later plan can have a slightly lower average error.

With more than one plan, the best is in `output_dir` and the others are in
`plan-2`, `plan-3` and so on below it. `result.alternatives` has the same fields for
each of them as `result` has for the best. With `build_plate`, every plan you asked
for is sliced, except `measured`. To look at the plans first, leave out
`build_plate`. Then slice the one you like: pass its `plan.zip` and your
`build_plate` to [`edit_image_plan`](#change-save-and-reload-a-plan).

The nozzle and the print size alone set the detail: the picture is divided into
cells half a line of filament wide, 0.21 mm with a 0.4 mm nozzle and 0.11 mm
with a 0.2 mm nozzle. `resolution_px` in the report gives the number of cells.
Lettering and line art keep hard edges in their own colours, except where strokes
and gaps are too close together to print. There, in-between tones keep small
letters readable. A raised line
thinner than one line of filament is widened until it prints. A loose piece too
small to print is joined to a close neighbour or lengthened. Specks narrower than
a line in the texture of a photograph are left out instead. Where thin lines
are too close together for both the lines and the gaps to fit, the ones that
stand out more stay. `thin_features` in the report describes these changes:

| Field | Meaning |
| --- | --- |
| `changed_percent` | Share of the picture with a different height than the best colour match |
| `bridged` | Loose pieces joined to a neighbour |
| `lengthened` | Loose pieces lengthened |
| `as_drawn_from_mm` | Approximate `size_mm` from which the widened lines print as drawn. Left out if none were widened or the size does not fit the printer |

Large, detailed prints take longer. The job runs until it finishes or you cancel
it. If a worker runs out of memory, the job fails and names the setting to raise:
[`PRINTABLE_RECON_MEMORY`, `PRINTABLE_SLICER_MEMORY`](../installation.md) or
`PRINTABLE_GEOMETRY_WORKER_MEMORY_MIB`. The picture is never reduced to fit.

For a sliced result, check the
verification outcome and [slicer warnings](../slicing.md) before retrieving
the `.gcode.3mf` package with `artifact.publish`. The slicer's time and
filament estimates are in `result.estimates`. Review any unresolved clearance
checks. If slicing or verification fails, inspect the editable files in
`output_dir` before retrying with a new directory. Generating files never
starts a printer.

### Change, save and reload a plan

Every plan comes with a `plan.zip`. Keep it to print the plan again or to change
it later, here or on another Printable server. It contains:

| File | Contents |
| --- | --- |
| `instructions.txt` | The filaments in order, with the layer and height of every change, to read or print out |
| `plan.json` | The settings, the filaments to choose from, and the filament and layer heights of each section |
| `picture.png`, `lines.png`, `heights.png` | The picture at print size, its drawn lines, and the top layer of every cell |

Pass the file to `edit_image_plan` with a list of `edits`. They are made in
order, and the result is a new plan in a new directory. The plan you started from
stays as it is. This example prints magenta in place of red and keeps the rest:

```json
{
  "action": "edit_image_plan",
  "params": {
    "plan": "projects/coast/prints/coast-01/plan.zip",
    "project_id": "coast",
    "output_dir": "prints/coast-02",
    "edits": [
      {"edit": "swap", "filament": "Red", "with": {"name": "Magenta", "mapping_id": 1}}
    ]
  }
}
```

`comparison.png` shows the original on the left and the changed plan on the right,
as both are predicted to print. `plan.original` in the result has the original's
`predicted_mean_delta_e_2000`, filament changes and layers, next to the new ones.

| `edit` | Fields | Effect |
| --- | --- | --- |
| `swap` | `filament` or `section`, `with` | Prints another filament in place of one, everywhere or in one section. Every point keeps its height, so what was red becomes magenta. `with` takes the same fields as one of `filaments`, and its `mapping_id` or `slot` replaces the filament that had it |
| `move` | `section`, `to` | Moves a section to another place in the order |
| `thickness` | `section`, and `thickness_mm` or `add_layers` | Makes a section thicker or thinner, in steps of `layer_height`. `0` mm removes it |
| `recolor` | `color`, and optionally `area`, `like`, `tolerance` | Gives part of the picture another colour, within the filaments of the plan. The rest keeps its heights, unless what is left of a raised part is too narrow to print |
| `plan_again` | `keep_sections`, `keep_filaments`, `exclude`, `max_colors`, `max_swaps`, all optional | Chooses everything else again. A kept section prints with the same filament at the same height as before. Its layers can be joined into thicker ones where the picture does not need the steps, and more of the same filament can be added directly below or above it. A kept filament may move. Limits you leave out stay as they were |

Sections are numbered from 1 at the bottom, as in `plan.sections`. After an edit
that adds, removes or moves one, later edits in the same list use the new numbers.

After `move`, `thickness` and `plan_again`, every point gets the height that suits
the picture best, and sections at the top that no point needs are left out. To
match a swapped filament to the picture again, add `plan_again` and keep every
section.

`area` is a box given by two opposite corners, or a polygon, in shares of the
picture from the top left: `[[0, 0], [0.5, 1]]` is the left half. `like` limits the
change to colours close to the given one, and `tolerance` (15 dE2000 by default)
says how close. To turn everything green into blue, leave out `area`:

```json
{"edit": "recolor", "color": "#0A2CA5", "like": "#00AE42"}
```

If no filament of the plan comes close to the new colour, add `plan_again`. An
edited picture stays edited, so later errors are measured against the new colours.

Without `edits`, the file prints as it is: the same version of Printable makes the
same `model.3mf`. Give `build_plate` to slice and check it. Colours are always
predicted again from the filaments and layers, and never read from the file.
`thin_features` is left out of a report when points keep their heights.

## Artwork to a relief or mold

| Positive master | Tray with the master built into its floor |
| --- | --- |
| ![Actual OpenSCAD preview of a flower relief on a circular base](../images/flower-master.png) | ![Actual OpenSCAD preview of the flower master inside a raised casting tray](../images/flower-tray.png) |

The [example source](../../examples/workflows/flower-mold.scad) defines geometric
artwork and explicit heights: a 3 mm base and 2 mm raised flower. The master
is 46 mm across and 5 mm high. In the tray, its top is at Z = 7 mm, leaving
7 mm below the rim for the chosen silicone cover. The tray floor is 2 mm,
the outside diameter is 58 mm, and the inside diameter is 52 mm.

![SVG section at Z = 4 mm showing the raised flower outline](../images/flower-section.svg)

This section cuts through the raised flower. Build or preview the source with
`scad_build`, selecting `variant: "master"` or `variant: "tray"`; use `section`
at `z_mm: 4` on the master to reproduce the SVG. Supply the file's contents as
`source`, not its local filename. The [recorded run](../../evidence/documentation-workflows.md#relief-master-and-casting-tray)
passed solid-topology checks; casting, leak resistance, and physical release
have not been tested. This example assigns heights directly in source. For
arbitrary artwork or photograph relief, use the calibrated-map workflow below.

Load the instructions through `skill`:

```json
{"action":"get","params":{"name":"image-to-mold"}}
```

Provide the artwork, intended width/height in millimetres, raised/recessed
regions, and whether you want a positive master, a negative cavity, or a tray
for pouring silicone around a master. Clarify casting orientation and the
smallest details you want to reproduce.

For a photograph, `photo.relief` builds the relief in one request when the
photograph geometry models are configured:

```json
{"action":"relief","params":{
  "image":"projects/plaque/photos/carving.jpg",
  "path":"projects/plaque/models/carving.stl",
  "preset":"plaque","width_mm":120,"relief_depth_mm":3
}}
```

The first request returns the photograph's analysis job; follow it with
`photo_read.status` and repeat the request once it succeeds. The result is a
binary STL, a 16-bit heightmap whose millimetre scale is in the report, and a
report with the analysis models, settings, dimensions and printability checks.
Presets are `plaque`, `coin`, `mold` (mirrored and inverted, inside a wall) and
`artwork`; their values are starting points, not measured optima. See
[Build a relief](../photo-geometry.md#build-a-relief) for every option.
The depth is an estimate: measure the result against the photograph with
`photo.compare` before judging it by eye, as [Validate photograph
results](../validation.md) describes.

Without `relief`, `photo.depth` can supply relative depth and optional surface
normals. Its values are estimates, not millimetres. Calibrate the selected range
to chosen physical heights, compressing large steps if they would bury fine
detail. Flat artwork may be better served by deliberately assigned heights.

Build the geometry, inspect a section through the relief and cavity, and check
the actual exported solids. Compute tray clearance from the relief's real peak.
Then [slice and inspect toolpaths](model-to-printer.md) to see whether the nozzle
can reproduce the intended features. A height map cannot represent undercuts;
geometry checks do not establish silicone compatibility, leak resistance, or
successful release from a mold.

## Image to a lithophane

`photo.lithophane` turns any workspace image into a lithophane: a thin plate
whose thickness varies so that the image appears when a light shines through
it. It runs on the CPU and is offered even without the photograph worker.

```json
{"action":"lithophane","params":{
  "image":"projects/gift/photos/family.jpg",
  "path":"projects/gift/models/family.stl",
  "width_mm":120,"shape":"curved","arc_degrees":120,"border_mm":3
}}
```

The image's brightness is converted to linear light and mapped to thickness
with the filament's light attenuation, so tones come through as they are in
the image within the plate's contrast range. The result is an STL with its flat
face towards the viewer and its relief towards the light, a preview of the
backlit plate, and a report with the mapping and checks. The filament presets
are starting values; print a `test_strip` to measure your filament and
backlight. See [Lithophanes](../lithophanes.md) for every option.

## Image to an object

Put a clear image of one subject in the workspace, then call `photo`:

```json
{"action":"object","params":{
  "image":"projects/figure/photos/input.png",
  "mesh_path":"projects/figure/models/figure.stl",
  "model":"pixal3d","size_mm":100,"resolution":1024,"background":true
}}
```

This is an example request for an existing project image. The STL's longest
side is set to `size_mm`; a single image cannot establish the original size.
Hidden sides are invented. Thin structures, lettering, or ambiguous views can
produce the wrong shape.

The background request returns a `job_id`; use `photo_read.status` for that exact
job, `photo_read.list` to find retained jobs, or `photo.cancel` to request cancellation.
TRELLIS.2 uses the same retained-job route with `model: "trellis2"` when configured.
Compare alternatives by their geometry, not a promise that one backend is best
for every subject.

Import the STL into Blender, inspect all sides, repair the surface if needed,
then export and validate it. The raw generated surface is not automatically a
checked solid. See [mesh-to-print steps](../photo-object.md#from-the-mesh-to-a-print)
and [generation jobs](../photo-object.md#retained-generation-jobs).

## Portraits to a bust

| Input photograph | Prepared bust geometry |
| --- | --- |
| ![Albert Einstein during a lecture in Vienna in 1921, photographed by Ferdinand Schmutzer](../images/einstein-input.jpg) | ![OpenSCAD view of the actual reconstructed 100 mm bust, with a flat circular plinth](../images/einstein-bust.png) |

This [recorded example](../../evidence/documentation-workflows.md#portrait-reconstruction)
used the photograph by Ferdinand Schmutzer (1921),
[identified as public domain on Wikimedia Commons](https://commons.wikimedia.org/wiki/File:Einstein_1921_by_F_Schmutzer.jpg).
The model estimates the face; hair and the moustache were not reconstructed.
The bust passed solid-topology checks, while overhangs and thin-detail warnings
still called for print preparation. It has not been physically printed.

![Actual fit diagnostic with the estimated head outline over the photograph beside the fitted head](../images/einstein-fit.png)

The fit diagnostic helps compare the estimated facial placement with the input.
Its overlap scores do not measure portrait likeness or recover unseen surfaces.

Use photographs you have permission to process and publish. Choose sharp,
unobstructed views of the same person; identify which view should set expression
and detail. With the required models ready, `head.photo_to_bust` combines
reconstruction and preparation:

```json
{"action":"photo_to_bust","params":{
  "reconstruct":{
    "images":["projects/portrait/photos/front.jpg"],
    "displacement_path":"projects/portrait/detail.png"
  },
  "print":{"path":"projects/portrait/bust.stl","printer":{"process":"fdm"}},
  "detail":{"relief_mm":0.3}
}}
```

The paths name your existing image and new outputs. Read the
[bust guide](../flame-models.md#prepare-a-bust-for-printing) to choose size,
base, expression, eyes, mouth, hair, and detail suitable for the intended process.
Inspect the fit picture when requested and compare more than the front view.
An estimated face or hair cap is not a physical scan or a guarantee of likeness.

Use `head.create` for a Blender head with supported appearance options, and
`head.export` for OBJ. A viewing color map does not add color to the printed STL.
Keep reconstruction results so you can adjust preparation without repeating
the fit. Review the generated bust and its overhang/thin-detail evidence before
[slicing](model-to-printer.md).

## An image is not a dimensioned CAD model

| Source CAD view | Image-generated shape |
| --- | --- |
| ![Known bracket geometry used as an image-generation input](../images/bracket-40.png) | ![Actual Pixal3D interpretation of the bracket image](../images/estimated-bracket.png) |

Pixal3D generated the second shape from the first image at resolution 512 with
a chosen longest side of 40 mm. It reported bounds of approximately
40 × 32.7 × 36.7 mm; the original CAD bracket is 40 × 30 × 24 mm.
The input is a render, not a photograph. This example shows why an inferred
shape needs inspection and why [source-based CAD](functional-parts.md) is the
appropriate route when a mounting pattern or exact dimension must be preserved.
The raw generated mesh has not been repaired or qualified for printing.
