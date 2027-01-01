# Read mesh manufacturing evidence

`validate_mesh` analyzes an STL snapshot interpreted in millimetres.
`scad_build` with `action: "mesh"` returns the same analysis of its output.
Use `report.assessment` for validation, or `validation.assessment` for an
OpenSCAD build. The assessment has scope `mesh_geometry`; it does not approve
a part for fabrication or use.

Each criterion has a `status`. Checked criteria also have an `evidence` JSON
pointer relative to the containing mesh report, so callers can inspect the
measurements without duplicating them in a summary.

| Criterion | What the result establishes |
| --- | --- |
| `solid_topology` | `passed` for accepted solid geometry, otherwise `failed`; see `topology` and the repair recommendations in `issues`. |
| `finite_dimensions` | Finite bounds were measured. This does not compare them to a design requirement or establish the STL's original units. |
| `support_free_orientation` | `passed` when the selected build direction and angle policy detect no support requirement, otherwise `failed`; inspect `overhang` and its threshold. Bridging and actual support design are not evaluated. |
| `wall_thickness` | `unmeasured` unless a minimum wall is supplied and the mesh is a valid solid. Then `failed` when a measured surface point is thinner than the minimum, `unmeasured` when no point could be measured, and otherwise `passed`; see `wall_thickness` and [measure wall thickness](#measure-wall-thickness). |
| `dimensional_requirements` | `unmeasured` unless dimensional requirements are supplied. Then `failed` when any requirement is outside its tolerance, `unmeasured` when a feature it uses could not be fitted, and otherwise `passed`; see `dimensions` and [check dimensions](#check-dimensions). |
| `build_envelope` | `unmeasured`; no printer envelope was supplied. |
| `material_process` | `unmeasured`; no material/process qualification runs. |
| `physical_performance` | `physical_test_required`; geometric analysis cannot establish actual fit, strength, or service performance. |

The assessment is `failed` if solid topology, finite dimensions, the
support-free orientation criterion, a measured wall thickness, or a dimensional
requirement fails. Support warnings remain in `issues`; a failure of the
support-free criterion calls for reorientation, support planning, or a design
change, and does not assert that the part can never be manufactured. Otherwise
the assessment is `incomplete`, because unmeasured and physical criteria remain.
It never reports full manufacturing qualification.

For example, validate an exported part through the direct client:

```sh
python3 scripts/printable_client.py call validate_mesh examples/quickstart/validate.json
```

Inspect `report.solid_geometry`, then the individual criteria and their
evidence. A thin closed box can pass solid topology while wall thickness
remains unmeasured; supply a minimum wall to measure it. A tilted closed box can pass solid topology while failing
the support-free orientation criterion. Neither result proves suitability for
the intended physical use.

## Prepare a mesh for printing

`validate_mesh` reports problems without changing the mesh. To fix the usual
ones, such as holes, triangles facing the wrong way, overlapping or
self-intersecting parts and floating debris, rebuild the mesh with the `scene`
tool's `prepare_print` action. It runs in the isolated geometry worker and does
not use Blender:

```json
{"action": "prepare_print", "params": {
  "source_path": "models/figure.stl",
  "path": "models/figure-print.stl",
  "printer": {"process": "fdm", "nozzle_diameter_mm": 0.4}
}}
```

The source is read in millimetres with Z up. The preparation:

1. Turns triangles to face the same way as most of their piece, a piece being
   the triangles joined through edges that exactly two of them use, and closes
   each opening whose rim is a simple loop. By default each closed piece is
   then turned to face outwards: a piece welded to no other, every edge of
   which is used by exactly two of its own triangles. Pieces that share faces
   or edges with others keep the facing they were given, so a cavity
   described that way, such as an inward box sharing the top face of an
   outward one to make an open cup, stays a cavity. The rebuild then counts
   everything inside any closed surface as solid, whichever way it faces, so
   no body is lost to its facing. A point is inside when most of six rays
   from it, both ways along each axis, cross the surface: a generated
   surface's openings mislead the odd ray, but not most of them, so an
   opening neither leaves a column of material reaching out from it nor a
   tunnel through the solid. For a closed surface the rays agree except at a
   sample lying exactly on the surface, so a well-formed mesh rebuilds almost
   but not necessarily exactly as it would by a single ray. A closed inward-facing piece on its own,
   meant as a cavity, is filled; `cavities_filled` counts those. Set `keep_cavities` to trust the
   mesh's facing instead: each piece keeps its facing, inward-facing pieces
   stay cavities, counted in `cavities`, and a piece facing inwards that lies
   inside no other part disappears in the rebuild.
2. Rebuilds the union of everything as one exact solid with facets about
   `edge_length_mm` long. Overlapping and touching parts merge and
   self-intersections disappear. Detail finer than about one and a half edges
   is smoothed away. The default, 0.4% of the longest side and at least
   0.1 mm, keeps the result at a few hundred thousand triangles at any size
   and is about a 0.4 mm nozzle's width on a 100 mm part; choose a smaller
   edge for fine detail.
3. Reports parts that float: those whose lowest point is more than 0.2 mm,
   about one layer, or one grid step if that is more, above the build plate.
   By default every part is kept, the plate is where the lowest part sits,
   and the floating parts, which would print in mid-air, are reported. With
   `remove_floating_parts`, the plate is under the largest part and every
   other part not resting on it, above or below, is removed; such parts are
   usually debris. The default report lists those parts as `would_remove`,
   which can differ from `floating_parts`: a small fragment below the largest
   part makes the largest part float, but removal would delete the fragment. Separate parts resting on the plate are kept and counted.
   The detection resolution is max(0.2 mm, one grid step), where a grid step
   is about 1.7 edge lengths: at a coarse edge, a part closer to the plate
   than one grid step counts as resting on it.
   In every mode, `lost` appears when part of the source has no solid near
   it, whether it was removed or too thin to rebuild. It gives the missing
   share of the surface, the longest side of the largest missing region and a
   message; compare such a result with the source before printing. The message
   starts "This solid is incomplete" when one missing region has at least 1%
   of the source's surface, about that of a compact part a tenth as long as
   the whole, or when a fifth of the surface is missing. It starts "A small
   part may be missing" when a missing region is smaller but at least 5% of
   the source's longest side and joined to the solid, or at least 10% and
   separate: this can be a thin handle, leg or spoke, or only debris. A smaller
   `edge_length_mm` can keep thin parts of a light mesh; generated surfaces of
   about a million triangles usually need more than the geometry worker's
   default memory limit for it.
4. Optionally cuts a flat base one grid step above the lowest point and adds a
   cylindrical plinth below it (`plinth_height_mm`, `plinth_diameter_mm`,
   `plinth_chamfer_mm`); a separate part lying wholly within the slice cut
   off is removed with it and counted in `removed_by_base_cut`, and optionally hollows the solid with drain holes
   through the base (`hollow_wall_mm`, `drain_hole_diameter_mm`). Hollowing
   suits resin; FDM infill already saves material. It needs one solid, so join
   separate parts with a plinth first.
5. With a `printer`, reports surface of the written solid, including any
   plinth and cavity, facing down more steeply than its overhang angle, other
   than within 0.2 mm of the plate, where the first
   layer covers it, and walls thinner than its minimum wall, which defaults to
   the nozzle diameter. The thin-wall check does not measure through faces
   resting on the build plate, so a thin flat part lying on the plate, such as
   a plate or tab thinner than the minimum, is not reported as thin;
   `thin.excludes_plate_faces` says so in the report. Walls are measured only
   here: the `validation` report's wall-thickness criterion stays unmeasured,
   since measuring walls twice raises the worker's peak memory by about a
   third.

The result stands on Z = 0. `preparation` reports the source's triangles,
shells, open edges and, when it was closed, its volume; what was turned and
closed and the cavities filled or kept; the result's triangles, shells, volume and size;
the floating parts found and whether they were removed; any plinth and cavity; and the overhang
and thin-wall areas with their largest regions. `validation` is the
`validate_mesh` report of the written file. The rebuild and this check both
run in the geometry worker, so the full mesh is decoded only under its memory
limit.

A prepared mesh is written only when it passes the strict check: a valid solid
known to be free of self-intersections and of separate shells touching or
crossing one another. Otherwise the request fails with
`print_check_failed`, names the problems and writes nothing. `head`
`prepare_print` and photo objects follow the same rule. Rebuilding and
checking a one-million-triangle mesh at the default edge took about
3 seconds and 490 MiB on a processor; finer edges need more memory, so raise
`PRINTABLE_GEOMETRY_WORKER_MEMORY_MIB` for them. See the
[measurements](../evidence/print-prep-rebuild.md).

## Measure wall thickness

Pass `minimum_wall_mm` to `validate_mesh` to measure a valid solid's wall
thickness against the thinnest wall your printer and material can make. An
OpenSCAD build with a product `design_profile` uses the profile's
`minimum_wall_mm` automatically.

```json
{"path": "models/bracket.stl", "minimum_wall_mm": 1.2}
```

Points are spread over the whole surface so that every part of it lies within
the sample spacing of a point; the spacing starts at the minimum wall. From
each point, one ray travels into the material along the inward face normal
and a ring of rays surrounds it. A point's reading is the
shortest distance at which an accepted ray leaves the solid. A ray that
leaves through a surface turned more than 60 degrees from facing back against
the point's inward direction is not counted, because it reached a neighbouring
face across an edge rather than crossing a wall. Nor is a ray that leaves more
than 45 degrees from square on, because it cut across a corner, such as where
one body ends beside another's chamfered edge; the narrowest way across a wall
leaves it square on. Edges sharper than 60 degrees, such as knife edges and
pointed rib tips, do read thin near the edge. The solid is measured after overlapping shells are united, so buried
surfaces do not read as walls. A reading below the minimum by no more than the
coordinates' rounding counts as meeting it: ASCII STL, which OpenSCAD writes,
keeps about six significant digits, so a wall drawn at exactly the minimum
passes.

`report.wall_thickness` contains:

| Field | Meaning |
| --- | --- |
| `thickness_mm` | Area-weighted `minimum`, `p5`, `p50`, `p95`, and `maximum` of the readings. |
| `thin_area_mm2`, `thin_region_count` | Surface area with readings below the minimum, and the number of thin regions. A region is a cluster of thin readings within about two sample spacings of each other, so both faces of a thin wall form one region and patches parted by a wider band of thicker surface stay apart. |
| `thin_regions` | The largest thin regions with area, thinnest reading, its location, and bounds. |
| `sample_spacing_mm`, `samples` | How densely the surface was sampled: every surface point lies within the spacing of a sample. The spacing widens on large parts so that large faces do not multiply the work. Every triangle keeps at least one point, so on a dense mesh the work grows with the triangle count, like the rest of the analysis. |
| `unmeasured_samples`, `measured_area_share` | Points where every ray left through a glancing surface, and the share of surface measured. |

A wall is usually reported from both of its faces. Where a wall meets a face
end-on, such as the rim on top of a thin side wall, that face reads the wall's
height; the side wall's own faces report its thickness. Sampling can miss a
feature narrower than the sample spacing. A `passed` result means no measured
point was thinner than the minimum; it does not prove the part prints or is
strong enough.

## Check dimensions

Pass `dimensions` to `validate_mesh` to measure features of any STL, whether
it came from OpenSCAD, Blender, CadQuery or a download. Name each feature,
give its shape (`plane`, `cylinder` or `sphere`) and a seed point on or near
its surface, then list requirements as a nominal value and a tolerance either
side:

```json
{"path": "models/bracket.stl", "dimensions": {
  "features": [
    {"name": "bore", "shape": "cylinder", "seed_mm": [24, 0, 5], "direction": [0, 0, 1]},
    {"name": "top", "shape": "plane", "seed_mm": [10, 10, 10]},
    {"name": "bottom", "shape": "plane", "seed_mm": [10, 10, 0]}
  ],
  "requirements": [
    {"measure": "diameter", "features": ["bore"], "nominal": 8, "tolerance": 0.1},
    {"measure": "distance", "features": ["top", "bottom"], "nominal": 10, "tolerance": 0.05},
    {"measure": "angle", "features": ["bore", "top"], "nominal": 90, "tolerance": 0.5}
  ]
}}
```

Each feature grows from the face nearest its seed across shared edges. A face
joins while its corners lie on the fitted shape, within three times the fit's
spread or the coordinates' rounding, whichever is larger, and its normal agrees
with the shape's to within 45 degrees. The shape
is refitted to the region's vertices until the region stops changing, so the
fit stops where the surface leaves the shape, such as at an edge or where a
chamfer or fillet begins. A side tapering by less than 1 degree from a
cylinder's axis counts as part of the cylinder. A seed beside an
edge can land on the neighbouring face. Give `direction`, a plane's outward
normal or a cylinder's axis, and the region starts from the nearest face that
agrees with it. `exclude_beyond_sigma` (1, 2 or 3) refits without vertices
farther than that many standard deviations from the first fit, and reports how
many were left out.

`report.dimensions.features` gives each fit, or `unmeasured_reason` when the
surface around the seed does not have the requested shape:

| Field | Meaning |
| --- | --- |
| `seed_distance_mm` | Distance from the seed to the face the region grew from. A large value means the seed missed the intended surface. |
| `faces`, `area_mm2`, `region` | The faces fitted, their area, and their bounds. |
| `points`, `excluded_points`, `sigma_mm` | The vertices fitted, those left out, and their root-mean-square distance from the shape. |
| `deviation_mm`, `form_error_mm` | The region surface's largest distance inside and outside the shape, and their difference. Distances run along a plane's normal, or away from a cylinder's axis or a sphere's centre. |
| `plane`, `cylinder`, `sphere` | The fitted shape. A cylinder reports its axis point midway along the region, axis direction, radius, diameter, length, and `arc_degrees`, how much of the circle its faces cover. A radius fitted to a small arc is less certain. |

A tessellated curve has its vertices on the designed circle and flat faces
between them that cut inside it. The fitted radius therefore reports the
designed size, and `deviation_mm` reports the facets' departure: on a hole the
flats come closer to the axis than the vertices do. A diameter requirement
passes only when the whole range in `range`, from the facets' diameter to the
vertices' diameter, lies within the tolerance. An 8 mm hole built with
OpenSCAD's default resolution has thirteen sides and spans about 7.77 to 8 mm,
so it fails 8 mm plus or minus 0.1 mm; raise `$fn` or lower `$fs` to pass.

`report.dimensions.requirements` gives each check's `status` (`passed`,
`failed` or `unmeasured`), `measured` value, and `range` for diameters.
Distance is measured to a plane when either feature is one, otherwise to a
cylinder's axis, otherwise between sphere centres. Between two planes or two
axes it is the mean of each centre's distance to the other. An angle runs from
0 for parallel to 90 for perpendicular, between two planes, two axes, or an
axis and a plane. `nominal_far_from_measured` marks a failure far outside the
tolerance, which more often means a mistyped nominal, such as a radius given
for a diameter, or a seed on the wrong feature than a manufacturing error.
Requirements outside their tolerance add a `dimensions_out_of_tolerance`
warning, and features that could not be fitted add `features_unmeasured`.
These are measurements of the mesh, not of a printed part.

## Check a design revision's requirements

Pass `requirements` to check a mesh against the requirements declared in a
project design revision, whatever made the mesh: OpenSCAD, Blender, an import
or a CAD export. Name the project, and optionally a revision identity; without
one the project's current revision is used:

```json
{"path": "projects/bracket/build/bracket.stl", "requirements": {"project_id": "bracket"}}
```

The result adds `revision`, the identity checked, and `requirements`, the same
assessment a CAD build of that revision returns: each requirement's `status`
and the `evidence` it was decided from, as a pointer into
`requirement_evidence`. That object gives the mesh's size in `bounds_mm`,
whether it is a valid solid in `valid`, and, when the revision declares
`hole_pattern` requirements, the holes measured around the declared positions
in `vertical_holes`.

Holes are measured on the valid solid, with any overlapping shells united, so
a bore filled by another shell is not a hole. On a mesh that is not a valid
solid, `hole_pattern` stays `unmeasured`. Around each declared hole, the
walls within twice the declared radius of the declared centre are fitted as
cylinders, starting from the faces whose corners all lie nearest the declared
radius, because a tessellated bore's corners lie on its circle while its flat
faces cut inside. A hole's wall is the nearly vertical faces joined to the fit
that point at its axis to within 20 degrees, seen from above. It ends at rims,
chamfers and steps, and where a slot or side passage leads off the hole,
because their sides turn away from the axis. A fit counts when its axis is
within 1 degree of vertical and its wall goes all the way round, so bosses
and partial bores do not count. A bore that a slot or passage cuts partway up
still counts when the rest of its wall closes the circle, and bores joined by
a passage are measured separately. Each section of a stepped opening that
counts is reported as its own hole, so a section of another size or shape,
such as a nut trap, cannot hide the bore. Sections with the same centre and
radius, such as a bore on either side of a wider relief, are one hole, as in
a CAD build. Each hole reports its fitted centre, its radius through the
vertices, and `radius_range_mm`, the smallest and largest radius over its
wall. It also reports
[what passes through it](project-revisions.md#say-whether-a-hole-goes-through). A hole
matches a declaration only when its centre is within the tolerance and its
whole radius range lies within the tolerance of the declared radius, as for a
diameter requirement. A hole that moved or changed size therefore fails rather
than being found where it was declared, and so does a tapered bore, or one
tessellated so coarsely that its flat faces cut well inside the circle. A
polygonal hole such as a hexagon is judged the same way, because the mesh does
not say whether it was meant to be round.

`dimensions` and `build_envelope` compare the mesh's bounds. `clearance` stays
`unmeasured` and `physical_test` stays `physical_test_required`, as for CAD
builds. The tool checks the mesh it is given, not how the mesh was made, so
build the mesh from the revision's source and parameter values for the result
to describe that revision.

## Check mould draft

Pass `draft` to `validate_mesh` to check whether a master or cavity releases
from a mould. Give the pull direction: the direction the material on the other
side of the surface moves away. For a master resting on its base, that is the
direction the mould lifts off it. For a cavity or printed mould, it is the
direction the cast part comes out.

```json
{"path": "models/master.stl", "draft": {"pull_direction": [0, 0, 1], "minimum_draft_degrees": 1}}
```

A face's draft is the angle it leans off the pull. It is positive when the face
slides free, zero for a wall parallel to the pull, and negative when the face
leans back and catches on the mould. `report.draft` sorts faces into four groups:

| Group | Meaning |
| --- | --- |
| `base` | Faces on the part's lowest plane facing against the pull, which rest on the tray floor or the mould's open face. |
| `released` | Faces with at least `minimum_draft_degrees` of draft (default 1). |
| `shallow` | Faces leaning less than the minimum, including straight walls. |
| `undercut` | Faces leaning back against the pull. |

Each group reports its face count and area. `shallow_patches` and
`undercut_patches` list the largest connected patches, with area, most negative
and mean draft, centre, and bounds. Undercuts add a `mould_undercuts` warning
but do not change the assessment: a flexible material can release a small
undercut, so the caller decides. For a two-part mould, `parting_offset_mm`
gives the parting plane's distance along the pull from the part's lowest
point. Faces below it are judged against the opposite direction, and there is
no `base` group. A face crossing the plane is split there, so each part is
judged against its own half, and no patch spans both halves. A face lying on
the plane belongs to the half it faces.

## Compare with a reference

Pass `compare` to `validate_mesh` to measure how far the mesh's surface lies
from a reference mesh, and where. Use it to check how far a repaired, rebuilt
or hollowed mesh moved from its source, to compare two revisions by shape, or
to compare a scan of a printed part with its design:

```json
{"path": "scans/bracket-scan.stl", "compare": {
  "reference_path": "models/bracket.stl", "alignment": "best_fit", "tolerance_mm": 0.2
}}
```

With `alignment: "none"`, the default, both meshes are taken to share a
frame. With `best_fit`, the mesh is rotated and moved onto the reference, but
never scaled, so a size error such as shrinkage shows as deviation. The fit
starts from the meshes as given and from every rotation that maps one mesh's
principal axes onto the other's, refines each by point-to-plane iterative
closest point with outliers left out, and keeps the pose with the smallest
distances over all its points, each capped and measured to surface facing the
point's way, so a pose that turns a surface over loses. A part with a rotational or
mirror symmetry can fit equally well in more than one pose.

Two optional settings guide a best fit:

- `start_pairs` names three to 32 places picked on both meshes, each as
  `{"mesh_mm": [x, y, z], "reference_mm": [x, y, z]}`, spread over the part
  rather than along one line. The fit also starts from the motion that best
  carries each picked mesh point onto its reference point, and keeps that
  pose unless an automatic start fits more than twice as closely, by summed
  squared distance. On a
  symmetric part, the picks choose which of the equally good poses is meant.
  `alignment.start_pairs_rms_mm` reports how far apart the picks remain after
  that motion; a value well above the measuring noise points to a mispicked
  pair.
- `fit_region`, given as `{"minimum_mm": [x, y, z], "maximum_mm": [x, y, z]}`
  in the mesh's frame, fits only the mesh's surface inside those bounds, so a
  fixture, support or scanned base beside the part does not pull the fit off.
  The whole surface is still measured.

Points spread over the mesh's surface are each measured against the nearest
reference surface that faces the same way, so a point on one side of a thin
wall is not measured against the other side. Deviation is measured along that
surface's outward normal: positive outside it, where the mesh has extra
material, and negative inside it, where material is missing. A point with no reference surface facing its way
within `max_distance_mm`, a tenth of the reference's diagonal by default, is
unmeasured. So is a point whose search for that surface would pass more than
1,024 reference faces turned the other way, which keeps the work in proportion
to the mesh when its faces turn away from the reference's, as with reversed
normals.

| Field | Meaning |
| --- | --- |
| `alignment` | The method, the rotation and translation that carry the mesh into the reference's frame, and the rotation angle. A best fit also reports its points, the points matched in its last step, and their RMS distance from the reference, and with `start_pairs`, `start_pairs_rms_mm`. |
| `sample_spacing_mm`, `samples` | How densely the surface was sampled, and the points measured. The spacing widens on large meshes so that large faces do not multiply the work. Every triangle keeps at least one point, so on a dense mesh the work grows with the triangle count, like the rest of the analysis. |
| `unmeasured_samples`, `measured_area_share` | Points with no reference surface facing their way in reach, or whose search for it gave up, and the share of the surface measured. |
| `deviation_mm` | Area-weighted minimum, 5th, 50th and 95th percentiles, maximum, mean and RMS of the measured deviation. |
| `within_tolerance_share` | Share of the measured surface within `tolerance_mm` either side. |
| `region_count`, `regions` | Clusters of points beyond the tolerance, outside and inside the reference separately, largest first. Points within about two sample spacings join one cluster, so both faces of a wall that came out thicker form one region. Each gives its area, largest deviation, where that lies, its centre, and its bounds, in the reference's frame. |

Surface regions add a `deviation_beyond_tolerance` warning. The response also
names the reference in `reference_artifact`. A comparison measures shape; it
does not say which mesh is right.

Set `volume: true` to also compare the material the two meshes enclose.
Both meshes must be closed and face outward, with any cavities facing inward.
A mesh with an open edge, or an edge whose two faces run the same way, is
refused with the mesh named. The space around both is divided into
cubic cells at least `tolerance_mm` across, enlarged when needed to keep the
grid within 8 million cells, but never larger than the space itself where
that is over 1 mm. A cell is inside a mesh when an upward ray from
its centre crosses more outward-facing surface than inward-facing, so parts
that overlap count once. A cell centre inside a part turned inside out has a
negative count, and the request is then refused with the mesh named. A part
too thin to hold a cell centre, or a surface that encloses nothing, such as a
sheet with faces on both sides, counts as empty. Cells inside the mesh
and not the reference are extra material, and the reverse are missing
material. `comparison.volume` reports:

| Field | Meaning |
| --- | --- |
| `cell_mm`, `cells` | The cell size and the cells in the grid. |
| `reference_volume_mm3`, `extra_volume_mm3`, `missing_volume_mm3` | The reference's volume and the extra and missing material, counted in whole cells, so each is accurate to about a layer of cells over the surfaces concerned. |
| `region_count`, `regions` | Lumps of extra or missing material of at least eight cells joined face to face, largest first, each with its material, volume, centre and bounds in the reference's frame. A difference thinner than a cell shows only where it covers cell centres, as scattered cells or a layer one cell thick, so a thin lump's volume is only as accurate as the cell size allows. |

## Time limit and cancellation

The server runs geometry work one operation at a time. That covers mesh
validation, the analysis of an OpenSCAD build, assembly analysis, bust
preparation and mechanical clearance jobs. An operation may hold the
geometry lane for `PRINTABLE_GEOMETRY_TIMEOUT_SECONDS`, 10 minutes by default; time spent waiting for the lane does not count.

A mesh of many overlapping triangles or nested shells can make the analysis
visit every triangle many times. The shell check, wall thickness, comparison
and feature fitting therefore check the limit as they go. The isolated
geometry worker is stopped when the limit passes, and a tool that writes an
artifact checks the limit once more first. Building and uniting the solid
runs without a check. It starts only after the self-intersection search has
finished within its fixed caps, so its work grows with the mesh size and the
crossings found.

An operation that reaches the limit fails with code `geometry_time_limit`,
writes no artifact, and frees the server for the next one. Simplify or remesh
the part, or ask for fewer checks in one call, then try again. Cancelling a
tool call stops its geometry work in the same way, so an abandoned request
does not hold up other callers.

## Compatibility

`printable` remains equal to `solid_geometry` for existing callers. It is
marked deprecated in the output schema; its historical truth value has not
changed. New code should use `solid_geometry` for that geometric question and
`assessment` for the scope and outstanding checks. Full and selected contract
resources expose these fields, and normal results retain every criterion.
Historical saved reports without `assessment` supply no additional
qualification evidence; revalidate their exact source artifact when needed.

The OpenSCAD product kit also returns constructive manufacturing evidence.
Keep its local guards and assembly-clearance results alongside the mesh
assessment. Neither a nominal wall parameter nor a rendered image can turn an
unmeasured global requirement into a pass.
