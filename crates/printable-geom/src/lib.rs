//! Pure triangle-mesh geometry and FDM printability analysis.
//!
//! STL decoding is byte-oriented and synchronous. Geometry validation uses
//! Parry for topology and connected components, Manifold for solid validity
//! and mass properties, and analytic triangle calculations for build-plane and
//! overhang reporting. Assembly analysis combines Manifold intersections with
//! Parry proximity queries and continuous rigid-motion analysis. The crate
//! performs no filesystem, network, or async I/O.

use std::collections::HashSet;
use std::io::Cursor;

use manifold_csg::Manifold;
use parry3d_f64::bounding_volume::Aabb;
use parry3d_f64::mass_properties::details::trimesh_signed_volume_and_center_of_mass;
use parry3d_f64::math::Vector;
use parry3d_f64::partitioning::{Bvh, BvhBuildStrategy};
use parry3d_f64::query::PointQuery;
use parry3d_f64::shape::{
    Tetrahedron, TopologyError, TriMesh, TriMeshConnectedComponents, TriMeshFlags,
};
use serde::{Deserialize, Serialize};

mod assembly;
mod assessment;
mod baked_texture;
mod bust;
mod compare;
mod draft;
mod fit;
mod intersect;
mod isosurface;
pub mod limit;
mod paint;
pub mod plate;
mod print_check;
pub mod print_collision;
mod print_prep;
pub mod relief;
mod remesh;
mod thickness;
mod volume;

pub use assessment::{AssessmentCriterion, AssessmentStatus, CriterionStatus, MeshAssessment};
pub use baked_texture::{TextureRegion, TextureReport, bake_texture_stl};
pub use bust::{
    Body, BodyKind, BodyReport, BustReport, BustRequest, DetailPercentiles, Displacement,
    DisplacementReport, EyeAxis, EyeCarving, EyeReport, Hollow, HollowReport, MAX_RAISED_SHARE,
    Plinth, PlinthReport, Raised, RaisedMap, bust_stl, head_height_mm, prepare_bust, write_stl,
};
pub use compare::{
    Alignment, AlignmentReport, ComparisonOptions, ComparisonReport, DeviationDistribution,
    DeviationRegion, FitRegion, PointPair,
};
pub use draft::{DraftOptions, DraftPatch, DraftReport};
pub use fit::{
    DimensionOptions, DimensionReport, DimensionRequirement, FeatureFit, FeatureRequest, Fit,
    Geometry, Measure, RequirementCheck, Shape, VerticalHole, vertical_holes,
};
pub use paint::{HeadParts, PartArea, PartsReport};
pub use print_check::{PrintChecks, SurfaceFinding, SurfaceRegion};
pub use print_prep::{
    Finding, KeptParts, Parts, PrintPrepOptions, PrintPrepReport, Region, SourceSummary,
    prepare_print,
};
pub use thickness::{ThicknessDistribution, ThinRegion, WallThicknessReport};
pub use volume::{Material, VolumeComparison, VolumeRegion};

pub use assembly::{
    AssemblyOptions, AssemblyPartSummary, AssemblyRelation, AssemblyReport, AssemblyStaticReport,
    LinearMotion, LinearMotionReport, MotionBlockReason, RotationalMotion, RotationalMotionReport,
    SurfaceWitnesses, analyze_assembly, analyze_assembly_stl,
};

/// A neutral indexed triangle mesh in millimetres.
#[derive(Debug, Clone, PartialEq)]
pub struct TriangleMesh {
    pub vertices: Vec<[f64; 3]>,
    pub triangles: Vec<[u32; 3]>,
}

/// Caller-selected print analysis parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationOptions {
    pub build_direction: [f64; 3],
    pub overhang_angle_degrees: f64,
    pub density_g_cm3: Option<f64>,
    /// Measure wall thickness against this minimum, in millimetres, when the
    /// mesh is a valid solid.
    pub minimum_wall_mm: Option<f64>,
    /// Fit shapes around seed points and check dimensions between them.
    pub dimensions: Option<DimensionOptions>,
    /// Measure the surface's deviation from a reference mesh.
    pub comparison: Option<ComparisonOptions>,
    /// Measure draft along the direction a mould releases the part.
    pub draft: Option<DraftOptions>,
    /// Declared holes, each a centre in X and Y and a radius, to look for as
    /// complete vertical inner walls of the valid solid.
    pub holes: Vec<([f64; 2], f64)>,
}

impl Default for ValidationOptions {
    fn default() -> Self {
        Self {
            build_direction: [0.0, 0.0, 1.0],
            overhang_angle_degrees: 45.0,
            density_g_cm3: None,
            minimum_wall_mm: None,
            dimensions: None,
            comparison: None,
            draft: None,
            holes: Vec::new(),
        }
    }
}

/// Geometry input or option failure that prevents a trustworthy report.
#[derive(Debug, thiserror::Error)]
pub enum GeometryError {
    #[error("STL could not be decoded: {0}")]
    InvalidStl(String),
    #[error("mesh must contain at least one vertex and one triangle")]
    EmptyMesh,
    #[error("mesh vertex {index} contains a non-finite coordinate")]
    NonFiniteVertex { index: usize },
    #[error("mesh triangle {triangle} references a missing vertex")]
    InvalidIndex { triangle: usize },
    #[error("mesh contains more vertices than the geometry kernel can index")]
    TooManyVertices,
    #[error("{0}")]
    InvalidOptions(String),
    #[error("geometry analysis failed: {0}")]
    Kernel(String),
    #[error("assembly {part} part is not a valid closed solid: {reason}")]
    InvalidAssemblyPart { part: &'static str, reason: String },
    #[error(
        "geometry work stopped at its {seconds} s time limit; simplify or remesh the part, or request fewer checks at once"
    )]
    TimeLimit { seconds: f64 },
    #[error("geometry work was cancelled")]
    Cancelled,
}

impl GeometryError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidStl(_) => "invalid_stl",
            Self::EmptyMesh => "empty_mesh",
            Self::NonFiniteVertex { .. } => "non_finite_geometry",
            Self::InvalidIndex { .. } => "invalid_mesh_index",
            Self::TooManyVertices => "mesh_too_large",
            Self::InvalidOptions(_) => "validation",
            Self::Kernel(_) => "geometry",
            Self::InvalidAssemblyPart { .. } => "invalid_assembly_part",
            Self::TimeLimit { .. } => "geometry_time_limit",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationIssue {
    pub severity: IssueSeverity,
    pub code: &'static str,
    pub message: String,
    pub recommendation: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshBounds {
    pub minimum_mm: [f64; 3],
    pub maximum_mm: [f64; 3],
    pub dimensions_mm: [f64; 3],
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TopologyReport {
    pub watertight: bool,
    pub consistently_oriented: bool,
    pub manifold: bool,
    pub connected_components: usize,
    pub boundary_edges: Option<usize>,
    pub degenerate_triangles: usize,
    pub duplicate_triangles: usize,
    /// Pairs of triangles in the same shell that touch or cross without
    /// sharing a vertex. A lower bound when the search stopped early, and
    /// absent when it stopped before finding any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_intersections: Option<usize>,
    /// Pairs of triangles from different shells that touch or cross.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell_intersections: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SolidProperties {
    pub volume_mm3: f64,
    pub surface_area_mm2: f64,
    pub center_of_mass_mm: [f64; 3],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub density_g_cm3: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mass_g: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FaceCategory {
    pub faces: usize,
    pub area_mm2: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OverhangReport {
    pub build_direction: [f64; 3],
    pub threshold_degrees: f64,
    pub bed_contact: FaceCategory,
    pub supported: FaceCategory,
    pub warning: FaceCategory,
    pub severe: FaceCategory,
    pub requires_support: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ValidationReport {
    pub vertices: usize,
    pub triangles: usize,
    pub bounds: MeshBounds,
    pub topology: TopologyReport,
    pub surface_area_mm2: f64,
    pub signed_volume_mm3: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solid_properties: Option<SolidProperties>,
    pub overhang: OverhangReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wall_thickness: Option<WallThicknessReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<DimensionReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<ComparisonReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<DraftReport>,
    /// The complete vertical inner walls found around the declared holes on
    /// the valid solid, or None when none were declared or the mesh is not a
    /// valid solid. Callers report them with their own evidence.
    #[serde(skip)]
    pub vertical_holes: Option<Vec<VerticalHole>>,
    pub solid_geometry: bool,
    /// Compatibility alias for solid_geometry, not manufacturing qualification.
    pub printable: bool,
    pub assessment: MeshAssessment,
    pub issues: Vec<ValidationIssue>,
}

/// Decode an ASCII or binary STL and analyze it as an indexed mesh.
pub fn analyze_stl(
    bytes: &[u8],
    options: ValidationOptions,
) -> Result<ValidationReport, GeometryError> {
    let mesh = decode_stl(bytes)?;
    // Binary STL is exactly a header, a count and fixed-size facets; anything
    // else that decoded is text.
    let precision = if bytes.len() == 84 + 50 * mesh.triangles.len() {
        thickness::Precision::Single
    } else {
        thickness::Precision::Text
    };
    Ok(prepare_mesh(&mesh, options, precision)?.report)
}

/// Decode a binary or ASCII STL into an indexed mesh, sharing vertices with
/// identical coordinates.
pub fn decode_stl(bytes: &[u8]) -> Result<TriangleMesh, GeometryError> {
    let indexed = stl_io::read_stl(&mut Cursor::new(bytes))
        .map_err(|error| GeometryError::InvalidStl(error.to_string()))?;
    u32::try_from(indexed.vertices.len()).map_err(|_| GeometryError::TooManyVertices)?;
    let vertices: Vec<[f64; 3]> = indexed
        .vertices
        .into_iter()
        .map(|vertex| vertex.0.map(f64::from))
        .collect();
    let mut triangles = Vec::with_capacity(indexed.faces.len());
    for (triangle, face) in indexed.faces.into_iter().enumerate() {
        let indices = face
            .vertices
            .map(|index| u32::try_from(index).map_err(|_| GeometryError::TooManyVertices))
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
        triangles.push([indices[0], indices[1], indices[2]]);
        if triangles[triangle]
            .iter()
            .any(|index| *index as usize >= vertices.len())
        {
            return Err(GeometryError::InvalidIndex { triangle });
        }
    }
    Ok(TriangleMesh {
        vertices,
        triangles,
    })
}

/// Analyze a neutral triangle mesh without mutating or repairing it.
pub fn analyze_mesh(
    mesh: &TriangleMesh,
    options: ValidationOptions,
) -> Result<ValidationReport, GeometryError> {
    Ok(prepare_mesh(mesh, options, thickness::Precision::Single)?.report)
}

struct PreparedMesh {
    report: ValidationReport,
    trimesh: TriMesh,
    manifold: Option<Manifold>,
}

fn prepare_mesh(
    mesh: &TriangleMesh,
    options: ValidationOptions,
    precision: thickness::Precision,
) -> Result<PreparedMesh, GeometryError> {
    if mesh.vertices.is_empty() || mesh.triangles.is_empty() {
        return Err(GeometryError::EmptyMesh);
    }
    let build_direction = normalized_direction(options.build_direction, "build_direction")?;
    if !options.overhang_angle_degrees.is_finite()
        || !(0.0..=90.0).contains(&options.overhang_angle_degrees)
    {
        return Err(GeometryError::InvalidOptions(
            "overhang_angle_degrees must be finite and between 0 and 90".to_string(),
        ));
    }
    if options
        .density_g_cm3
        .is_some_and(|density| !density.is_finite() || density <= 0.0)
    {
        return Err(GeometryError::InvalidOptions(
            "density_g_cm3 must be a finite positive number".to_string(),
        ));
    }
    if options
        .minimum_wall_mm
        .is_some_and(|wall| !wall.is_finite() || wall <= 0.0)
    {
        return Err(GeometryError::InvalidOptions(
            "minimum_wall_mm must be a finite positive number".to_string(),
        ));
    }
    if let Some(dimensions) = &options.dimensions {
        fit::validate(dimensions)?;
    }
    if let Some(comparison) = &options.comparison {
        compare::validate(comparison)?;
    }
    let pull_direction = options
        .draft
        .map(|draft| {
            if !draft.minimum_draft_degrees.is_finite()
                || !(0.0..90.0).contains(&draft.minimum_draft_degrees)
            {
                return Err(GeometryError::InvalidOptions(
                    "draft.minimum_draft_degrees must be finite, at least 0 and below 90"
                        .to_string(),
                ));
            }
            if draft
                .parting_offset_mm
                .is_some_and(|offset| !offset.is_finite())
            {
                return Err(GeometryError::InvalidOptions(
                    "draft.parting_offset_mm must be finite".to_string(),
                ));
            }
            normalized_direction(draft.pull_direction, "draft.pull_direction")
        })
        .transpose()?;
    for (index, vertex) in mesh.vertices.iter().enumerate() {
        if vertex.iter().any(|coordinate| !coordinate.is_finite()) {
            return Err(GeometryError::NonFiniteVertex { index });
        }
    }
    for (triangle, indices) in mesh.triangles.iter().enumerate() {
        if indices
            .iter()
            .any(|index| *index as usize >= mesh.vertices.len())
        {
            return Err(GeometryError::InvalidIndex { triangle });
        }
    }

    let bounds = mesh_bounds(&mesh.vertices);
    let parry_vertices: Vec<_> = mesh
        .vertices
        .iter()
        .map(|vertex| Vector::new(vertex[0], vertex[1], vertex[2]))
        .collect();
    let mut trimesh = TriMesh::with_flags(
        parry_vertices.clone(),
        mesh.triangles.clone(),
        TriMeshFlags::CONNECTED_COMPONENTS,
    )
    .map_err(|_| GeometryError::EmptyMesh)?;
    let component_signed_volumes =
        trimesh
            .connected_components()
            .map_or_else(Vec::new, |components| {
                connected_component_signed_volumes(components, &parry_vertices, &mesh.triangles)
            });
    let components = component_signed_volumes.len();

    let (degenerate_triangles, duplicate_triangles) = mesh_defects(mesh, &parry_vertices);
    let topology_result = trimesh
        .set_flags(TriMeshFlags::CONNECTED_COMPONENTS.union(TriMeshFlags::HALF_EDGE_TOPOLOGY));
    let boundary_edges = topology_result.as_ref().ok().and_then(|_| {
        trimesh.topology().map(|topology| {
            topology
                .half_edges
                .iter()
                .filter(|edge| edge.twin == u32::MAX)
                .count()
        })
    });

    let (signed_volume, center_of_mass) =
        trimesh_signed_volume_and_center_of_mass(&parry_vertices, &mesh.triangles);
    let raw_surface_area = mesh_surface_area(mesh);
    let mut issues = Vec::new();
    if degenerate_triangles > 0 {
        issues.push(error_issue(
            "degenerate_triangles",
            format!("{degenerate_triangles} triangles have zero area or repeated vertices"),
            "Remove or retriangulate degenerate faces before slicing.",
        ));
    }
    if duplicate_triangles > 0 {
        issues.push(error_issue(
            "duplicate_triangles",
            format!("{duplicate_triangles} triangles duplicate an earlier face"),
            "Remove duplicate faces before slicing.",
        ));
    }
    if let Err(error) = topology_result {
        issues.push(topology_issue(error));
    } else if let Some(count) = boundary_edges
        && count > 0
    {
        issues.push(error_issue(
            "open_mesh",
            format!("mesh has {count} boundary edges and does not enclose a solid"),
            "Close the reported holes or re-export a watertight mesh.",
        ));
    }
    let watertight = topology_result.is_ok() && boundary_edges == Some(0);
    // Degenerate or duplicate faces already make the mesh invalid, and many
    // copies of one face would only slow the search, so it is skipped.
    let searchable = degenerate_triangles == 0 && duplicate_triangles == 0;
    let intersections = trimesh
        .connected_components()
        .filter(|_| searchable)
        .map(|components| {
            let mut shell_of = vec![0; mesh.triangles.len()];
            for (shell, range) in components.ranges.windows(2).enumerate() {
                for face in &components.grouped_faces[range[0]..range[1]] {
                    shell_of[*face as usize] = shell;
                }
            }
            intersect::find_intersections(&mesh.vertices, &mesh.triangles, &shell_of)
        });
    let shell_analysis = if watertight && degenerate_triangles == 0 && duplicate_triangles == 0 {
        let connected_components = trimesh.connected_components().ok_or_else(|| {
            GeometryError::Kernel("connected-component data is unavailable".to_string())
        })?;
        let groups = intersections
            .as_ref()
            .map(intersect::Intersections::overlap_groups)
            .unwrap_or_default();
        Some(analyze_shells(
            connected_components,
            &trimesh,
            &component_signed_volumes,
            &groups,
        )?)
    } else {
        None
    };
    if let Some(found) = &intersections {
        // An incomplete search reports what it confirmed as a lower bound.
        let at_least = if found.complete { "" } else { "at least " };
        // A search that stopped after finding crossings within shells has
        // already shown the mesh to be invalid.
        if !found.complete && found.within_shells == 0 {
            issues.push(error_issue(
                "self_intersection_unchecked",
                "the self-intersection check stopped early because the mesh has unusually many overlapping triangles".to_string(),
                "Remesh the part or reduce overlapping geometry so that it can be checked.",
            ));
        }
        if found.within_shells > 0 {
            issues.push(error_issue(
                "self_intersection",
                format!(
                    "{at_least}{} pairs of triangles in the same shell touch or cross",
                    found.within_shells
                ),
                "Repair the self-intersecting surface, for example by remeshing or a boolean union, before slicing.",
            ));
        }
        if found.between_shells > 0 {
            issues.push(warning_issue(
                "intersecting_shells",
                format!(
                    "{at_least}{} pairs of triangles from different shells touch or cross",
                    found.between_shells
                ),
                "Union overlapping parts into one solid unless the slicer is expected to merge them.",
            ));
        }
    }
    if let Some(shells) = &shell_analysis
        && shells.orientation_errors > 0
    {
        issues.push(error_issue(
            "inconsistent_shell_orientation",
            format!(
                "{} connected surface shells have winding inconsistent with their containment depth",
                shells.orientation_errors
            ),
            "Recalculate shell normals so outer boundaries face outward and cavity boundaries face inward.",
        ));
    }
    if let Some(shells) = &shell_analysis
        && shells.solid_regions > 1
    {
        issues.push(warning_issue(
            "multiple_components",
            format!(
                "mesh contains {} disconnected solid regions across {components} surface shells",
                shells.solid_regions
            ),
            "Confirm the STL intentionally contains multiple printable parts.",
        ));
    }

    let consistently_oriented = topology_result.is_ok()
        && shell_analysis
            .as_ref()
            .is_none_or(|shells| shells.orientation_errors == 0);
    let eligible_for_manifold = watertight
        && consistently_oriented
        && degenerate_triangles == 0
        && duplicate_triangles == 0
        && intersections
            .as_ref()
            .is_none_or(|found| found.complete && found.within_shells == 0);
    let overlapping = intersections
        .as_ref()
        .map(intersect::Intersections::overlapping_shells)
        .unwrap_or_default();
    let manifold = if eligible_for_manifold {
        let solid = if overlapping.is_empty() {
            let flat_vertices: Vec<_> = mesh.vertices.iter().flatten().copied().collect();
            let flat_indices: Vec<_> = mesh
                .triangles
                .iter()
                .flatten()
                .map(|index| u64::from(*index))
                .collect();
            Manifold::from_mesh_f64(&flat_vertices, 3, &flat_indices)
        } else {
            united_shells(&trimesh, &overlapping)
        };
        match solid {
            Ok(manifold) => Some(manifold),
            Err(error) => {
                issues.push(error_issue(
                    "non_manifold_solid",
                    format!("Manifold rejected the mesh: {error}"),
                    "Repair self-intersections and non-manifold topology before slicing.",
                ));
                None
            }
        }
    } else {
        None
    };

    let solid_geometry = manifold.is_some();
    // Overlapping shells are measured as the solid they unite into, so the
    // shared region is not counted twice.
    let center_of_mass = match &manifold {
        Some(solid) if !overlapping.is_empty() => {
            let (vertices, properties, triangles) = solid.to_mesh_f64();
            let vertices: Vec<Vector> = vertices
                .chunks_exact(properties)
                .map(|vertex| Vector::new(vertex[0], vertex[1], vertex[2]))
                .collect();
            let triangles: Vec<[u32; 3]> = triangles
                .chunks_exact(3)
                .map(|triangle| [triangle[0] as u32, triangle[1] as u32, triangle[2] as u32])
                .collect();
            trimesh_signed_volume_and_center_of_mass(&vertices, &triangles).1
        }
        _ => center_of_mass,
    };
    let solid_properties = manifold
        .as_ref()
        .map(|manifold| {
            let volume_mm3 = manifold.volume();
            let surface_area_mm2 = manifold.surface_area();
            let center_of_mass_mm = center_of_mass.to_array();
            validate_solid_properties(volume_mm3, surface_area_mm2, center_of_mass_mm)?;
            let mass_g = options
                .density_g_cm3
                .map(|density| volume_mm3 * density / 1000.0);
            if mass_g.is_some_and(|mass| !mass.is_finite()) {
                return Err(GeometryError::InvalidOptions(
                    "density_g_cm3 produces a mass outside the finite numeric range".to_string(),
                ));
            }
            Ok(SolidProperties {
                volume_mm3,
                surface_area_mm2,
                center_of_mass_mm,
                density_g_cm3: options.density_g_cm3,
                mass_g,
            })
        })
        .transpose()?;
    let overhang = analyze_overhang(
        mesh,
        build_direction,
        options.overhang_angle_degrees,
        &bounds,
    );
    if overhang.requires_support {
        issues.push(warning_issue(
            "support_recommended",
            format!(
                "{} warning and {} severe faces may require support",
                overhang.warning.faces, overhang.severe.faces
            ),
            "Review the heatmap, reorient the part, add support, or redesign the overhangs.",
        ));
    }
    let draft = options
        .draft
        .zip(pull_direction)
        .map(|(draft, pull)| draft::analyze(mesh, pull, draft));
    if let Some(draft) = &draft
        && draft.undercut.faces > 0
    {
        issues.push(warning_issue(
            "mould_undercuts",
            format!(
                "{:.1} mm2 of surface in {} patches faces back against the pull direction",
                draft.undercut.area_mm2, draft.undercut_patch_count
            ),
            "Add draft, split the mould at a parting plane, or confirm that a flexible mould material can release these undercuts.",
        ));
    }

    // The checked solid, with any overlapping shells united, so that buried
    // surfaces cannot read as the far side of a wall or as a hole.
    let united = manifold
        .as_ref()
        .filter(|_| options.minimum_wall_mm.is_some() || !options.holes.is_empty())
        .map(|solid| {
            let (vertices, properties, triangles) = solid.to_mesh_f64();
            TriangleMesh {
                vertices: vertices
                    .chunks_exact(properties)
                    .map(|vertex| [vertex[0], vertex[1], vertex[2]])
                    .collect(),
                triangles: triangles
                    .chunks_exact(3)
                    .map(|triangle| [triangle[0] as u32, triangle[1] as u32, triangle[2] as u32])
                    .collect(),
            }
        });
    let vertical_holes = united
        .as_ref()
        .filter(|_| !options.holes.is_empty())
        .map(|solid| fit::vertical_holes(solid, &options.holes))
        .transpose()?;
    let wall_thickness = match (options.minimum_wall_mm, &united) {
        (Some(minimum_wall_mm), Some(solid)) => {
            let report = thickness::measure(
                &solid.vertices,
                &solid.triangles,
                minimum_wall_mm,
                precision,
            )?;
            if report.unmeasured_samples == report.samples {
                issues.push(warning_issue(
                    "wall_thickness_unmeasured",
                    "wall thickness could not be measured because every ray left the solid through a neighbouring face".to_string(),
                    "Judge the walls from a section view or the model's dimensions.",
                ));
            } else if report.thin_area_mm2 > 0.0 {
                issues.push(warning_issue(
                    "thin_walls",
                    format!(
                        "{:.1} mm2 of surface in {} regions is thinner than the {minimum_wall_mm} mm minimum wall",
                        report.thin_area_mm2, report.thin_region_count
                    ),
                    "Thicken the reported regions, or confirm the minimum wall for this printer and material.",
                ));
            }
            Some(report)
        }
        (Some(_), None) => {
            issues.push(warning_issue(
                "wall_thickness_unmeasured",
                "wall thickness was not measured because the mesh is not a valid solid".to_string(),
                "Repair the reported topology issues, then validate again.",
            ));
            None
        }
        (None, _) => None,
    };

    let dimensions = options
        .dimensions
        .as_ref()
        .map(|dimensions| fit::measure(mesh, dimensions))
        .transpose()?;
    if let Some(report) = &dimensions {
        let unfitted: Vec<&str> = report
            .features
            .iter()
            .filter(|feature| feature.fit.is_none())
            .map(|feature| feature.name.as_str())
            .collect();
        if !unfitted.is_empty() {
            issues.push(warning_issue(
                "features_unmeasured",
                format!("no shape could be fitted for {}", unfitted.join(", ")),
                "Move the seed onto the feature's surface, or give the direction of a plane's normal or a cylinder's axis.",
            ));
        }
        let failed = report
            .requirements
            .iter()
            .filter(|requirement| requirement.status == CriterionStatus::Failed)
            .count();
        if failed > 0 {
            issues.push(warning_issue(
                "dimensions_out_of_tolerance",
                format!(
                    "{failed} of {} dimensional requirements are outside their tolerance",
                    report.requirements.len()
                ),
                "Compare each measured value and range with its nominal, then correct the design, the nominal, or the feature's seed.",
            ));
        }
    }
    let dimensional = dimensions.as_ref().and_then(fit::criterion);
    let comparison = options
        .comparison
        .as_ref()
        .map(|comparison| compare::measure(mesh, comparison))
        .transpose()?;
    if let Some(report) = &comparison
        && report.region_count > 0
    {
        let area: f64 = report.regions.iter().map(|region| region.area_mm2).sum();
        issues.push(warning_issue(
            "deviation_beyond_tolerance",
            format!(
                "{} regions deviate from the reference by more than {} mm; the largest {} cover {area:.1} mm2",
                report.region_count,
                report.tolerance_mm,
                report.regions.len()
            ),
            "Inspect report.comparison.regions and decide whether each deviation is acceptable, then correct the mesh or the reference.",
        ));
    }

    let assessment = MeshAssessment::new(
        solid_geometry,
        bounds.dimensions_mm.iter().all(|value| value.is_finite()),
        overhang.requires_support,
        wall_thickness.as_ref().map(|report| {
            if report.thin_area_mm2 > 0.0 {
                CriterionStatus::Failed
            } else if report.unmeasured_samples == report.samples {
                CriterionStatus::Unmeasured
            } else {
                CriterionStatus::Passed
            }
        }),
        dimensional,
    );
    Ok(PreparedMesh {
        report: ValidationReport {
            vertices: mesh.vertices.len(),
            triangles: mesh.triangles.len(),
            bounds,
            topology: TopologyReport {
                watertight,
                consistently_oriented,
                manifold: solid_geometry,
                connected_components: components,
                boundary_edges,
                degenerate_triangles,
                duplicate_triangles,
                self_intersections: intersections
                    .as_ref()
                    .and_then(|found| measured(found, found.within_shells)),
                shell_intersections: intersections
                    .as_ref()
                    .and_then(|found| measured(found, found.between_shells)),
            },
            surface_area_mm2: raw_surface_area,
            signed_volume_mm3: signed_volume,
            solid_properties,
            assessment,
            overhang,
            wall_thickness,
            dimensions,
            comparison,
            draft,
            vertical_holes,
            solid_geometry,
            printable: solid_geometry,
            issues,
        },
        trimesh,
        manifold,
    })
}

/// Volume and validity of an origin-centred cube/sphere intersection.
pub fn cube_sphere_intersection(
    cube_edge: f64,
    sphere_radius: f64,
    sphere_segments: i32,
) -> (f64, bool) {
    let cube = Manifold::cube(cube_edge, cube_edge, cube_edge, true);
    let sphere = Manifold::sphere(sphere_radius, sphere_segments);
    let intersection = &cube ^ &sphere;
    (intersection.volume(), intersection.status().is_ok())
}

fn normalized_direction(
    direction: [f64; 3],
    field: &'static str,
) -> Result<[f64; 3], GeometryError> {
    if direction.iter().any(|component| !component.is_finite()) {
        return Err(GeometryError::InvalidOptions(format!(
            "{field} must contain three finite numbers and be non-zero"
        )));
    }
    let scale = direction
        .iter()
        .map(|component| component.abs())
        .fold(0.0_f64, f64::max);
    if scale == 0.0 {
        return Err(GeometryError::InvalidOptions(format!(
            "{field} must contain three finite numbers and be non-zero"
        )));
    }
    let scaled = direction.map(|component| component / scale);
    let magnitude = scaled
        .iter()
        .fold(0.0_f64, |length, component| length.hypot(*component));
    Ok(scaled.map(|component| component / magnitude))
}

fn mesh_bounds(vertices: &[[f64; 3]]) -> MeshBounds {
    let mut minimum = vertices[0];
    let mut maximum = vertices[0];
    for vertex in &vertices[1..] {
        for axis in 0..3 {
            minimum[axis] = minimum[axis].min(vertex[axis]);
            maximum[axis] = maximum[axis].max(vertex[axis]);
        }
    }
    MeshBounds {
        minimum_mm: minimum,
        maximum_mm: maximum,
        dimensions_mm: std::array::from_fn(|axis| maximum[axis] - minimum[axis]),
    }
}

/// The union of the overlapping shells with the solid formed by all others.
fn united_shells(
    trimesh: &TriMesh,
    overlapping: &std::collections::BTreeSet<usize>,
) -> Result<Manifold, manifold_csg::CsgError> {
    let components = trimesh
        .connected_components()
        .expect("overlapping shells come from connected components");
    let flatten = |shells: &[(Vec<Vector>, Vec<[u32; 3]>)]| {
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        for (shell_vertices, shell_triangles) in shells {
            let offset = (vertices.len() / 3) as u64;
            vertices.extend(shell_vertices.iter().flat_map(|vertex| vertex.to_array()));
            indices.extend(
                shell_triangles
                    .iter()
                    .flatten()
                    .map(|index| offset + u64::from(*index)),
            );
        }
        (vertices, indices)
    };
    let (overlapping_shells, others): (Vec<_>, Vec<_>) = components
        .to_mesh_buffers(trimesh)
        .into_iter()
        .enumerate()
        .partition(|(index, _)| overlapping.contains(index));
    let mut parts = Vec::new();
    let others: Vec<_> = others.into_iter().map(|(_, shell)| shell).collect();
    if !others.is_empty() {
        let (vertices, indices) = flatten(&others);
        parts.push(Manifold::from_mesh_f64(&vertices, 3, &indices)?);
    }
    for (_, shell) in overlapping_shells {
        let (vertices, indices) = flatten(std::slice::from_ref(&shell));
        parts.push(Manifold::from_mesh_f64(&vertices, 3, &indices)?);
    }
    Ok(Manifold::batch_union(&parts))
}

/// A count from the intersection search: exact when the search completed, a
/// lower bound when it found some before stopping, and unknown otherwise.
fn measured(found: &intersect::Intersections, count: usize) -> Option<usize> {
    (found.complete || count > 0).then_some(count)
}

fn mesh_defects(mesh: &TriangleMesh, vertices: &[Vector]) -> (usize, usize) {
    let mut degenerate = 0;
    let mut duplicate = 0;
    let mut seen = HashSet::with_capacity(mesh.triangles.len());
    for triangle in &mesh.triangles {
        let a = vertices[triangle[0] as usize];
        let b = vertices[triangle[1] as usize];
        let c = vertices[triangle[2] as usize];
        if (b - a).cross(c - a).length() == 0.0 {
            degenerate += 1;
        }
        let mut canonical = *triangle;
        canonical.sort_unstable();
        if !seen.insert(canonical) {
            duplicate += 1;
        }
    }
    (degenerate, duplicate)
}

fn mesh_surface_area(mesh: &TriangleMesh) -> f64 {
    mesh.triangles
        .iter()
        .map(|triangle| {
            let a = Vector::from_array(mesh.vertices[triangle[0] as usize]);
            let b = Vector::from_array(mesh.vertices[triangle[1] as usize]);
            let c = Vector::from_array(mesh.vertices[triangle[2] as usize]);
            (b - a).cross(c - a).length() * 0.5
        })
        .sum()
}

fn connected_component_signed_volumes(
    components: &TriMeshConnectedComponents,
    vertices: &[Vector],
    triangles: &[[u32; 3]],
) -> Vec<f64> {
    components
        .ranges
        .windows(2)
        .map(|range| {
            let faces = &components.grouped_faces[range[0]..range[1]];
            let reference_triangle = triangles[faces[0] as usize];
            let reference = vertices[reference_triangle[0] as usize];
            faces
                .iter()
                .map(|face| {
                    let triangle = triangles[*face as usize];
                    Tetrahedron::new(
                        reference,
                        vertices[triangle[0] as usize],
                        vertices[triangle[1] as usize],
                        vertices[triangle[2] as usize],
                    )
                    .signed_volume()
                })
                .sum()
        })
        .collect()
}

fn validate_solid_properties(
    volume_mm3: f64,
    surface_area_mm2: f64,
    center_of_mass_mm: [f64; 3],
) -> Result<(), GeometryError> {
    if !volume_mm3.is_finite()
        || !surface_area_mm2.is_finite()
        || center_of_mass_mm
            .iter()
            .any(|coordinate| !coordinate.is_finite())
    {
        return Err(GeometryError::Kernel(
            "solid properties are not finite".to_string(),
        ));
    }
    Ok(())
}

struct ShellAnalysis {
    orientation_errors: usize,
    solid_regions: usize,
}

/// Shells in `overlap_groups` cross another shell, so containment cannot be
/// judged from one of their vertices; they are treated as solids that unite
/// with the rest of their group into one region.
fn analyze_shells(
    components: &TriMeshConnectedComponents,
    mesh: &TriMesh,
    signed_volumes: &[f64],
    overlap_groups: &std::collections::BTreeMap<usize, usize>,
) -> Result<ShellAnalysis, GeometryError> {
    let buffers = components.to_mesh_buffers(mesh);
    if buffers.len() != signed_volumes.len() {
        return Err(GeometryError::Kernel(
            "connected-component buffers do not match component volumes".to_string(),
        ));
    }
    let shells = buffers
        .into_iter()
        .zip(signed_volumes)
        .map(|((vertices, mut triangles), volume)| {
            if *volume < 0.0 {
                for triangle in &mut triangles {
                    triangle.swap(1, 2);
                }
            }
            let sample = vertices[triangles[0][0] as usize];
            let shell = TriMesh::with_flags(vertices, triangles, TriMeshFlags::ORIENTED)
                .map_err(|error| GeometryError::Kernel(error.to_string()))?;
            Ok((sample, shell))
        })
        .collect::<Result<Vec<_>, GeometryError>>()?;
    let shell_bounds = shells
        .iter()
        .map(|(_, shell)| shell.local_aabb())
        .collect::<Vec<_>>();
    let shell_bvh = Bvh::from_leaves(BvhBuildStrategy::default(), &shell_bounds);

    let mut orientation_errors = 0;
    let mut solid_regions = 0;
    for (index, (sample, _)) in shells.iter().enumerate() {
        limit::check()?;
        let point_bounds = Aabb::new(*sample, *sample);
        let containment_depth = shell_bvh
            .intersect_aabb(&point_bounds)
            .filter(|other_index| {
                *other_index as usize != index
                    && shells[*other_index as usize]
                        .1
                        .contains_local_point(*sample)
            })
            .count();
        let group = overlap_groups.get(&index);
        let expected_positive = group.is_some() || containment_depth % 2 == 0;
        // A group of overlapping shells counts once, at its first shell.
        if expected_positive && group.is_none_or(|first| *first == index) {
            solid_regions += 1;
        }
        let volume = signed_volumes[index];
        if volume == 0.0 || (volume > 0.0) != expected_positive {
            orientation_errors += 1;
        }
    }
    Ok(ShellAnalysis {
        orientation_errors,
        solid_regions,
    })
}

fn analyze_overhang(
    mesh: &TriangleMesh,
    build_direction: [f64; 3],
    threshold: f64,
    bounds: &MeshBounds,
) -> OverhangReport {
    let direction = Vector::from_array(build_direction);
    let minimum_projection = mesh
        .vertices
        .iter()
        .map(|vertex| Vector::from_array(*vertex).dot(direction))
        .fold(f64::INFINITY, f64::min);
    let local_scale = bounds.dimensions_mm.iter().copied().fold(1.0_f64, f64::max);
    let bed_tolerance = local_scale * f64::from(f32::EPSILON) * 8.0;
    let mut report = OverhangReport {
        build_direction,
        threshold_degrees: threshold,
        bed_contact: FaceCategory {
            faces: 0,
            area_mm2: 0.0,
        },
        supported: FaceCategory {
            faces: 0,
            area_mm2: 0.0,
        },
        warning: FaceCategory {
            faces: 0,
            area_mm2: 0.0,
        },
        severe: FaceCategory {
            faces: 0,
            area_mm2: 0.0,
        },
        requires_support: false,
    };
    for triangle in &mesh.triangles {
        let points = triangle.map(|index| Vector::from_array(mesh.vertices[index as usize]));
        let cross = (points[1] - points[0]).cross(points[2] - points[0]);
        let doubled_area = cross.length();
        if doubled_area == 0.0 {
            continue;
        }
        let area = doubled_area * 0.5;
        let normal = cross / doubled_area;
        let on_bed = normal.dot(direction) < 0.0
            && points
                .iter()
                .all(|point| point.dot(direction) - minimum_projection <= bed_tolerance);
        if on_bed {
            report.bed_contact.faces += 1;
            report.bed_contact.area_mm2 += area;
            report.supported.faces += 1;
            report.supported.area_mm2 += area;
            continue;
        }
        let angle = (-normal.dot(direction)).clamp(0.0, 1.0).asin().to_degrees();
        let category = if angle <= threshold {
            &mut report.supported
        } else if angle <= (threshold + 15.0).min(90.0) {
            &mut report.warning
        } else {
            &mut report.severe
        };
        category.faces += 1;
        category.area_mm2 += area;
    }
    report.requires_support = report.warning.faces > 0 || report.severe.faces > 0;
    report
}

fn topology_issue(error: TopologyError) -> ValidationIssue {
    match error {
        TopologyError::BadTriangle(triangle) => error_issue(
            "bad_topology_triangle",
            format!("triangle {triangle} repeats a vertex"),
            "Remove or retriangulate the reported face.",
        ),
        TopologyError::BadAdjacentTrianglesOrientation {
            triangle1,
            triangle2,
            edge,
        } => error_issue(
            "inconsistent_winding",
            format!(
                "triangles {triangle1} and {triangle2} traverse shared edge {:?} in the same direction",
                edge
            ),
            "Recalculate consistent outward normals before slicing.",
        ),
    }
}

fn error_issue(
    code: &'static str,
    message: String,
    recommendation: &'static str,
) -> ValidationIssue {
    ValidationIssue {
        severity: IssueSeverity::Error,
        code,
        message,
        recommendation,
    }
}

fn warning_issue(
    code: &'static str,
    message: String,
    recommendation: &'static str,
) -> ValidationIssue {
    ValidationIssue {
        severity: IssueSeverity::Warning,
        code,
        message,
        recommendation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube(size: f64, offset: [f64; 3]) -> TriangleMesh {
        let [x, y, z] = offset;
        let vertices = vec![
            [x, y, z],
            [x + size, y, z],
            [x + size, y + size, z],
            [x, y + size, z],
            [x, y, z + size],
            [x + size, y, z + size],
            [x + size, y + size, z + size],
            [x, y + size, z + size],
        ];
        let triangles = vec![
            [0, 2, 1],
            [0, 3, 2],
            [4, 5, 6],
            [4, 6, 7],
            [0, 1, 5],
            [0, 5, 4],
            [1, 2, 6],
            [1, 6, 5],
            [2, 3, 7],
            [2, 7, 6],
            [3, 0, 4],
            [3, 4, 7],
        ];
        TriangleMesh {
            vertices,
            triangles,
        }
    }

    fn append_mesh(destination: &mut TriangleMesh, source: TriangleMesh) {
        let offset = destination.vertices.len() as u32;
        destination.vertices.extend(source.vertices);
        destination.triangles.extend(
            source
                .triangles
                .into_iter()
                .map(|triangle| triangle.map(|index| index + offset)),
        );
    }

    fn mesh_from_manifold(manifold: &Manifold) -> TriangleMesh {
        let (vertices, properties_per_vertex, triangles) = manifold.to_mesh_f64();
        TriangleMesh {
            vertices: vertices
                .chunks_exact(properties_per_vertex)
                .map(|vertex| [vertex[0], vertex[1], vertex[2]])
                .collect(),
            triangles: triangles
                .chunks_exact(3)
                .map(|triangle| {
                    [
                        u32::try_from(triangle[0]).expect("test mesh index fits u32"),
                        u32::try_from(triangle[1]).expect("test mesh index fits u32"),
                        u32::try_from(triangle[2]).expect("test mesh index fits u32"),
                    ]
                })
                .collect(),
        }
    }

    #[test]
    fn cube_report_matches_analytic_properties_and_build_plate() {
        let report = analyze_mesh(
            &cube(10.0, [0.0, 0.0, 0.0]),
            ValidationOptions {
                density_g_cm3: Some(1.24),
                ..ValidationOptions::default()
            },
        )
        .expect("cube report");

        assert!(report.solid_geometry);
        assert!(report.printable);
        assert_eq!(report.topology.connected_components, 1);
        assert_eq!(report.topology.boundary_edges, Some(0));
        assert!(report.topology.watertight);
        assert!(report.topology.consistently_oriented);
        assert_eq!(report.topology.degenerate_triangles, 0);
        assert_eq!(report.topology.duplicate_triangles, 0);
        assert_eq!(report.bounds.minimum_mm, [0.0, 0.0, 0.0]);
        assert_eq!(report.bounds.maximum_mm, [10.0, 10.0, 10.0]);
        assert_eq!(report.bounds.dimensions_mm, [10.0, 10.0, 10.0]);
        assert!((report.surface_area_mm2 - 600.0).abs() < 1e-9);
        assert!(report.issues.is_empty());
        let properties = report.solid_properties.expect("solid properties");
        assert!((properties.volume_mm3 - 1000.0).abs() < 1e-9);
        assert!((properties.surface_area_mm2 - 600.0).abs() < 1e-9);
        for coordinate in properties.center_of_mass_mm {
            assert!((coordinate - 5.0).abs() < 1e-12);
        }
        assert!((properties.mass_g.expect("mass") - 1.24).abs() < 1e-12);
        assert_eq!(report.overhang.bed_contact.faces, 2);
        assert!((report.overhang.bed_contact.area_mm2 - 100.0).abs() < 1e-9);
        assert_eq!(report.overhang.supported.faces, 12);
        assert!((report.overhang.supported.area_mm2 - 600.0).abs() < 1e-9);
        assert_eq!(report.overhang.warning.faces, 0);
        assert_eq!(report.overhang.severe.faces, 0);
        assert!(!report.overhang.requires_support);
    }

    #[test]
    fn thin_valid_solid_does_not_imply_qualified_walls_or_physical_performance() {
        let mut mesh = cube(10.0, [0.0; 3]);
        for vertex in &mut mesh.vertices {
            vertex[2] *= 0.01;
        }
        let report = analyze_mesh(&mesh, ValidationOptions::default()).unwrap();
        assert!(report.solid_geometry);
        assert!(report.printable);
        assert_eq!(report.assessment.status, AssessmentStatus::Incomplete);
        assert_eq!(
            report.assessment.criteria["solid_topology"].status,
            CriterionStatus::Passed
        );
        assert_eq!(
            report.assessment.criteria["finite_dimensions"].status,
            CriterionStatus::Passed
        );
        assert_eq!(
            report.assessment.criteria["wall_thickness"].status,
            CriterionStatus::Unmeasured
        );
        assert_eq!(
            report.assessment.criteria["physical_performance"].status,
            CriterionStatus::PhysicalTestRequired
        );
        assert_eq!(report.assessment.criteria["wall_thickness"].evidence, None);
    }

    #[test]
    fn valid_tilted_solid_retains_overhang_failure_and_warning() {
        let mut mesh = cube(10.0, [0.0; 3]);
        let (sin, cos) = 60.0_f64.to_radians().sin_cos();
        for vertex in &mut mesh.vertices {
            let [x, y, z] = *vertex;
            *vertex = [cos * x - sin * z, y, sin * x + cos * z];
        }
        let report = analyze_mesh(&mesh, ValidationOptions::default()).unwrap();
        assert!(report.solid_geometry);
        assert!(report.printable);
        assert!(report.overhang.requires_support);
        assert_eq!(report.assessment.status, AssessmentStatus::Failed);
        assert_eq!(
            report.assessment.criteria["support_free_orientation"].status,
            CriterionStatus::Failed
        );
        assert_eq!(
            report.assessment.criteria["support_free_orientation"].evidence,
            Some("/overhang")
        );
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "support_recommended")
        );
    }

    #[test]
    fn open_cube_reports_boundary_edges_and_no_solid_properties() {
        let mut mesh = cube(10.0, [0.0, 0.0, 0.0]);
        mesh.triangles.drain(2..4);
        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("open report");

        assert!(!report.solid_geometry);
        assert_eq!(report.assessment.status, AssessmentStatus::Failed);
        assert_eq!(
            report.assessment.criteria["solid_topology"].status,
            CriterionStatus::Failed
        );
        assert!(!report.topology.watertight);
        assert!(report.topology.consistently_oriented);
        assert_eq!(report.topology.boundary_edges, Some(4));
        assert!(report.solid_properties.is_none());
        assert!(report.issues.iter().any(|issue| issue.code == "open_mesh"));
        assert!(
            !report
                .issues
                .iter()
                .any(|issue| issue.code == "non_positive_volume")
        );
    }

    #[test]
    fn inward_winding_is_actionable() {
        let mut mesh = cube(2.0, [0.0, 0.0, 0.0]);
        for triangle in &mut mesh.triangles {
            triangle.swap(1, 2);
        }
        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("inward report");

        assert!(report.signed_volume_mm3 < 0.0);
        assert!(!report.solid_geometry);
        assert!(!report.topology.consistently_oriented);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "inconsistent_shell_orientation")
        );
    }

    #[test]
    fn disconnected_solids_are_valid_with_a_warning() {
        let mut mesh = cube(1.0, [0.0, 0.0, 0.0]);
        let second = cube(1.0, [3.0, 0.0, 0.0]);
        let offset = mesh.vertices.len() as u32;
        mesh.vertices.extend(second.vertices);
        mesh.triangles.extend(
            second
                .triangles
                .into_iter()
                .map(|triangle| triangle.map(|index| index + offset)),
        );
        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("multipart report");

        assert!(report.solid_geometry);
        assert_eq!(report.topology.connected_components, 2);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "multiple_components")
        );
    }

    #[test]
    fn inward_component_is_not_hidden_by_larger_outward_component() {
        let mut mesh = cube(2.0, [0.0, 0.0, 0.0]);
        let mut inward = cube(1.0, [4.0, 0.0, 0.0]);
        for triangle in &mut inward.triangles {
            triangle.swap(1, 2);
        }
        let offset = mesh.vertices.len() as u32;
        mesh.vertices.extend(inward.vertices);
        mesh.triangles.extend(
            inward
                .triangles
                .into_iter()
                .map(|triangle| triangle.map(|index| index + offset)),
        );

        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("mixed winding");

        assert!((report.signed_volume_mm3 - 7.0).abs() < 1e-12);
        assert_eq!(report.topology.connected_components, 2);
        assert!(!report.topology.consistently_oriented);
        assert!(!report.solid_geometry);
        assert!(report.issues.iter().any(|issue| {
            issue.code == "inconsistent_shell_orientation"
                && issue.message.contains("1 connected surface shells")
        }));
    }

    #[test]
    fn hollow_solid_accepts_an_inward_cavity_shell() {
        let hollow = &Manifold::cube(3.0, 3.0, 3.0, true) - &Manifold::cube(1.0, 1.0, 1.0, true);
        let mesh = mesh_from_manifold(&hollow);

        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("hollow report");

        assert_eq!(report.topology.connected_components, 2);
        assert!(report.topology.consistently_oriented);
        assert!(report.solid_geometry);
        assert!(report.printable);
        assert!((report.solid_properties.expect("properties").volume_mm3 - 26.0).abs() < 1e-9);
        assert!(!report.issues.iter().any(|issue| {
            issue.code == "inconsistent_shell_orientation" || issue.code == "multiple_components"
        }));
    }

    #[test]
    fn nested_material_island_uses_alternating_shell_orientation() {
        let mut mesh = cube(4.0, [0.0, 0.0, 0.0]);
        let mut cavity = cube(2.0, [1.0, 1.0, 1.0]);
        for triangle in &mut cavity.triangles {
            triangle.swap(1, 2);
        }
        append_mesh(&mut mesh, cavity);
        append_mesh(&mut mesh, cube(0.5, [1.75, 1.75, 1.75]));

        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("nested report");

        assert_eq!(report.topology.connected_components, 3);
        assert!(report.topology.consistently_oriented);
        assert!(report.solid_geometry);
        assert!((report.solid_properties.expect("properties").volume_mm3 - 56.125).abs() < 1e-9);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "multiple_components")
        );
    }

    #[test]
    fn translated_build_plate_is_still_bed_contact() {
        let report = analyze_mesh(&cube(1.0, [3.0, -4.0, 2.0]), ValidationOptions::default())
            .expect("translated cube");

        assert_eq!(report.overhang.bed_contact.faces, 2);
        assert!(!report.overhang.requires_support);
    }

    #[test]
    fn translation_and_scale_obey_mass_property_invariants() {
        let base = analyze_mesh(&cube(1.0, [0.0, 0.0, 0.0]), ValidationOptions::default())
            .expect("base")
            .solid_properties
            .expect("base properties");
        let translated = analyze_mesh(&cube(1.0, [1e6, -2e6, 3e6]), ValidationOptions::default())
            .expect("translated")
            .solid_properties
            .expect("translated properties");
        let scaled = analyze_mesh(&cube(2.0, [0.0, 0.0, 0.0]), ValidationOptions::default())
            .expect("scaled")
            .solid_properties
            .expect("scaled properties");

        assert!((translated.volume_mm3 - base.volume_mm3).abs() < 1e-9);
        assert!((translated.surface_area_mm2 - base.surface_area_mm2).abs() < 1e-9);
        assert!((scaled.volume_mm3 - base.volume_mm3 * 8.0).abs() < 1e-9);
        assert!((scaled.surface_area_mm2 - base.surface_area_mm2 * 4.0).abs() < 1e-9);
    }

    #[test]
    fn floating_downward_face_requires_support() {
        let mesh = TriangleMesh {
            vertices: vec![
                [0.0, 0.0, 1.0],
                [0.0, 1.0, 1.0],
                [1.0, 1.0, 1.0],
                [1.0, 0.0, 1.0],
                [0.0, 0.0, 0.0],
            ],
            triangles: vec![[0, 1, 2], [0, 2, 3], [0, 4, 3]],
        };
        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("overhang report");

        assert!(report.overhang.requires_support);
        assert_eq!(report.overhang.severe.faces, 2);
        assert!((report.overhang.severe.area_mm2 - 1.0).abs() < 1e-12);
        assert_eq!(report.overhang.warning.faces, 0);
        assert_eq!(report.overhang.bed_contact.faces, 0);
    }

    #[test]
    fn overhang_classification_is_translation_invariant() {
        fn floating_face(z: f64) -> TriangleMesh {
            TriangleMesh {
                vertices: vec![
                    [0.0, 0.0, z],
                    [0.0, 0.0, z + 0.5],
                    [0.0, 1.0, z + 0.5],
                    [1.0, 1.0, z + 0.5],
                ],
                triangles: vec![[1, 2, 3]],
            }
        }

        let origin = analyze_mesh(&floating_face(0.0), ValidationOptions::default())
            .expect("origin report")
            .overhang;
        let translated = analyze_mesh(&floating_face(1_000_000.0), ValidationOptions::default())
            .expect("translated report")
            .overhang;

        assert_eq!(translated.bed_contact, origin.bed_contact);
        assert_eq!(translated.supported, origin.supported);
        assert_eq!(translated.warning, origin.warning);
        assert_eq!(translated.severe, origin.severe);
        assert_eq!(translated.requires_support, origin.requires_support);
        assert_eq!(translated.bed_contact.faces, 0);
        assert_eq!(translated.severe.faces, 1);
        assert!(translated.requires_support);
    }

    #[test]
    fn maximum_and_tiny_finite_build_directions_normalize() {
        for direction in [[f64::MAX; 3], [1e-300, 0.0, 0.0]] {
            let report = analyze_mesh(
                &cube(1.0, [0.0, 0.0, 0.0]),
                ValidationOptions {
                    build_direction: direction,
                    ..ValidationOptions::default()
                },
            )
            .expect("finite direction");
            let length = report
                .overhang
                .build_direction
                .iter()
                .map(|component| component * component)
                .sum::<f64>()
                .sqrt();
            assert!((length - 1.0).abs() < 1e-12);
        }
    }

    #[test]
    fn geometry_error_codes_are_stable() {
        let errors = [
            (GeometryError::InvalidStl("bad".to_string()), "invalid_stl"),
            (GeometryError::EmptyMesh, "empty_mesh"),
            (
                GeometryError::NonFiniteVertex { index: 3 },
                "non_finite_geometry",
            ),
            (
                GeometryError::InvalidIndex { triangle: 2 },
                "invalid_mesh_index",
            ),
            (GeometryError::TooManyVertices, "mesh_too_large"),
            (
                GeometryError::InvalidOptions("bad".to_string()),
                "validation",
            ),
            (GeometryError::Kernel("bad".to_string()), "geometry"),
            (
                GeometryError::InvalidAssemblyPart {
                    part: "fixed",
                    reason: "bad".to_string(),
                },
                "invalid_assembly_part",
            ),
        ];

        for (error, code) in errors {
            assert_eq!(error.code(), code);
        }
    }

    #[test]
    fn invalid_mesh_shape_and_options_fail_before_analysis() {
        let empty_vertices = TriangleMesh {
            vertices: Vec::new(),
            triangles: vec![[0, 0, 0]],
        };
        let empty_triangles = TriangleMesh {
            vertices: vec![[0.0, 0.0, 0.0]],
            triangles: Vec::new(),
        };
        for mesh in [&empty_vertices, &empty_triangles] {
            assert_eq!(
                analyze_mesh(mesh, ValidationOptions::default())
                    .expect_err("empty mesh")
                    .code(),
                "empty_mesh"
            );
        }

        let mesh = cube(1.0, [0.0, 0.0, 0.0]);
        for build_direction in [
            [0.0, 0.0, 0.0],
            [f64::NAN, 0.0, 1.0],
            [0.0, f64::INFINITY, 1.0],
        ] {
            let error = analyze_mesh(
                &mesh,
                ValidationOptions {
                    build_direction,
                    ..ValidationOptions::default()
                },
            )
            .expect_err("invalid direction");
            assert_eq!(error.code(), "validation");
        }
        for overhang_angle_degrees in [f64::NAN, -0.1, 90.1] {
            let error = analyze_mesh(
                &mesh,
                ValidationOptions {
                    overhang_angle_degrees,
                    ..ValidationOptions::default()
                },
            )
            .expect_err("invalid angle");
            assert_eq!(error.code(), "validation");
        }
        for density_g_cm3 in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let error = analyze_mesh(
                &mesh,
                ValidationOptions {
                    density_g_cm3: Some(density_g_cm3),
                    ..ValidationOptions::default()
                },
            )
            .expect_err("invalid density");
            assert_eq!(error.code(), "validation");
        }
    }

    #[test]
    fn invalid_vertices_and_indices_report_their_location() {
        for (vertex_index, coordinate) in [
            (0, [f64::NAN, 0.0, 0.0]),
            (2, [0.0, f64::INFINITY, 0.0]),
            (5, [0.0, 0.0, f64::NEG_INFINITY]),
        ] {
            let mut mesh = cube(1.0, [0.0, 0.0, 0.0]);
            mesh.vertices[vertex_index] = coordinate;
            assert!(matches!(
                analyze_mesh(&mesh, ValidationOptions::default()),
                Err(GeometryError::NonFiniteVertex { index }) if index == vertex_index
            ));
        }
        for (position, invalid_index) in [(0, 8), (1, 9), (2, u32::MAX)] {
            let mut mesh = cube(1.0, [0.0, 0.0, 0.0]);
            mesh.triangles[3][position] = invalid_index;
            assert!(matches!(
                analyze_mesh(&mesh, ValidationOptions::default()),
                Err(GeometryError::InvalidIndex { triangle: 3 })
            ));
        }
    }

    #[test]
    fn bounds_surface_area_and_defects_match_direct_geometry() {
        let mesh = TriangleMesh {
            vertices: vec![
                [-3.0, 5.0, 2.0],
                [1.0, -1.0, 2.0],
                [1.0, 2.0, 8.0],
                [2.0, 0.0, 0.0],
                [5.0, 0.0, 0.0],
                [2.0, 4.0, 0.0],
            ],
            triangles: vec![[3, 4, 5]],
        };
        let bounds = mesh_bounds(&mesh.vertices);
        assert_eq!(bounds.minimum_mm, [-3.0, -1.0, 0.0]);
        assert_eq!(bounds.maximum_mm, [5.0, 5.0, 8.0]);
        assert_eq!(bounds.dimensions_mm, [8.0, 6.0, 8.0]);
        assert!((mesh_surface_area(&mesh) - 6.0).abs() < 1e-12);

        let defect_mesh = TriangleMesh {
            vertices: vec![
                [1.0, 1.0, 0.0],
                [2.0, 1.0, 0.0],
                [3.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 2.0, 0.0],
            ],
            triangles: vec![
                [0, 0, 1],
                [0, 1, 0],
                [0, 1, 1],
                [0, 1, 2],
                [3, 4, 5],
                [5, 3, 4],
                [4, 5, 3],
            ],
        };
        let vertices = defect_mesh
            .vertices
            .iter()
            .map(|vertex| Vector::from_array(*vertex))
            .collect::<Vec<_>>();
        assert_eq!(mesh_defects(&defect_mesh, &vertices), (4, 3));
    }

    #[test]
    fn overhang_categories_preserve_face_counts_and_areas() {
        fn face(angle_degrees: f64, x_offset: f64) -> ([[f64; 3]; 3], [u32; 3]) {
            let radians = angle_degrees.to_radians();
            let points = [
                [x_offset, 0.0, 1.0],
                [x_offset, 2.0, 1.0],
                [x_offset + radians.sin(), 0.0, 1.0 + radians.cos()],
            ];
            (points, [0, 1, 2])
        }

        let mut mesh = TriangleMesh {
            vertices: vec![[0.0, 0.0, 0.0]],
            triangles: Vec::new(),
        };
        for (angle, offset) in [(30.0, 0.0), (50.0, 2.0), (70.0, 4.0)] {
            let (points, triangle) = face(angle, offset);
            let base = mesh.vertices.len() as u32;
            mesh.vertices.extend(points);
            mesh.triangles
                .push(triangle.map(|index| index.saturating_add(base)));
        }
        let bounds = mesh_bounds(&mesh.vertices);
        let report = analyze_overhang(&mesh, [0.0, 0.0, 1.0], 45.0, &bounds);

        assert_eq!(report.bed_contact.faces, 0);
        assert_eq!(report.supported.faces, 1);
        assert_eq!(report.warning.faces, 1);
        assert_eq!(report.severe.faces, 1);
        for category in [report.supported, report.warning, report.severe] {
            assert!((category.area_mm2 - 1.0).abs() < 1e-12);
        }
        assert!(report.requires_support);
    }

    #[test]
    fn warning_faces_alone_require_support() {
        let angle = 50.0_f64.to_radians();
        let mesh = TriangleMesh {
            vertices: vec![
                [0.0, 0.0, 0.0],
                [0.0, 0.0, 1.0],
                [0.0, 2.0, 1.0],
                [angle.sin(), 0.0, 1.0 + angle.cos()],
            ],
            triangles: vec![[1, 2, 3]],
        };
        let bounds = mesh_bounds(&mesh.vertices);
        let report = analyze_overhang(&mesh, [0.0, 0.0, 1.0], 45.0, &bounds);

        assert_eq!(report.warning.faces, 1);
        assert_eq!(report.severe.faces, 0);
        assert!(report.requires_support);
    }

    #[test]
    fn vertical_face_on_build_plane_is_not_bed_contact() {
        let mesh = TriangleMesh {
            vertices: vec![[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            triangles: vec![[0, 1, 2]],
        };
        let bounds = mesh_bounds(&mesh.vertices);
        let report = analyze_overhang(&mesh, [0.0, 0.0, 1.0], 45.0, &bounds);

        assert_eq!(report.bed_contact.faces, 0);
        assert_eq!(report.supported.faces, 1);
    }

    #[test]
    fn bed_tolerance_absorbs_f32_export_noise_without_hiding_floating_faces() {
        let near_bed = TriangleMesh {
            vertices: vec![
                [0.0, 0.0, 0.0],
                [0.0, 0.0, 5e-7],
                [0.0, 1.0, 5e-7],
                [1.0, 1.0, 5e-7],
            ],
            triangles: vec![[1, 2, 3]],
        };
        let bounds = mesh_bounds(&near_bed.vertices);
        let report = analyze_overhang(&near_bed, [0.0, 0.0, 1.0], 45.0, &bounds);

        assert_eq!(report.bed_contact.faces, 1);
        assert_eq!(report.severe.faces, 0);
    }

    #[test]
    fn a_shell_passing_through_itself_is_not_solid_geometry() {
        let mut mesh = cube(1.0, [0.0, 0.0, 0.0]);
        // Push the top corner down through the bottom face.
        mesh.vertices[6] = [0.6, 0.6, -0.5];
        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("report");

        assert!(
            report.topology.self_intersections.unwrap() > 0,
            "{report:?}"
        );
        assert!(!report.solid_geometry);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "self_intersection")
        );
        let clean = analyze_mesh(&cube(1.0, [0.0, 0.0, 0.0]), ValidationOptions::default())
            .expect("report");
        assert_eq!(clean.topology.self_intersections, Some(0));
        assert_eq!(clean.topology.shell_intersections, Some(0));
    }

    #[test]
    fn open_surfaces_are_checked_for_self_intersections_too() {
        let mut mesh = cube(1.0, [0.0, 0.0, 0.0]);
        mesh.vertices[6] = [0.6, 0.6, -0.5];
        mesh.triangles.remove(0);
        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("report");
        assert!(!report.topology.watertight);
        assert!(
            report.topology.self_intersections.unwrap() > 0,
            "{report:?}"
        );
    }

    #[test]
    fn overlapping_shells_are_reported_without_failing_the_solid() {
        let mut mesh = cube(1.0, [0.0, 0.0, 0.0]);
        append_mesh(&mut mesh, cube(1.0, [0.5, 0.5, 0.5]));
        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("report");

        assert_eq!(report.topology.self_intersections, Some(0));
        assert!(
            report.topology.shell_intersections.unwrap() > 0,
            "{report:?}"
        );
        assert!(report.solid_geometry, "{report:?}");
        assert!(
            report
                .issues
                .iter()
                .all(|issue| issue.severity != IssueSeverity::Error),
            "{report:?}"
        );
        assert!(
            report
                .issues
                .iter()
                .all(|issue| issue.code != "multiple_components"),
            "{report:?}"
        );
        // Measured as the united solid: two unit cubes overlapping in a
        // half-unit cube.
        let solid = report.solid_properties.expect("solid properties");
        assert!((solid.volume_mm3 - 1.875).abs() < 1e-9, "{solid:?}");
        assert!(
            (solid.center_of_mass_mm[0] - 0.75).abs() < 1e-9,
            "{solid:?}"
        );
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "intersecting_shells")
        );
    }

    #[test]
    fn degenerate_and_duplicate_faces_are_actionable() {
        let mut mesh = cube(1.0, [0.0, 0.0, 0.0]);
        mesh.triangles.push([0, 0, 1]);
        mesh.triangles.push(mesh.triangles[2]);
        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("defect report");

        assert_eq!(report.topology.degenerate_triangles, 1);
        assert_eq!(report.topology.duplicate_triangles, 1);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "degenerate_triangles")
        );
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.code == "duplicate_triangles")
        );
        assert!(!report.solid_geometry);
    }

    #[test]
    fn open_surface_does_not_invent_a_global_winding_diagnosis() {
        let mesh = TriangleMesh {
            vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            triangles: vec![[0, 1, 2]],
        };
        let report = analyze_mesh(&mesh, ValidationOptions::default()).expect("flat report");

        assert!(report.topology.consistently_oriented);
        assert!(!report.solid_geometry);
        assert!(report.issues.iter().any(|issue| issue.code == "open_mesh"));
        assert!(!report.issues.iter().any(|issue| {
            issue.code == "non_positive_volume" || issue.code == "inconsistent_shell_orientation"
        }));
    }

    #[test]
    fn density_that_overflows_mass_is_rejected() {
        let error = analyze_mesh(
            &cube(10.0, [0.0, 0.0, 0.0]),
            ValidationOptions {
                density_g_cm3: Some(f64::MAX),
                ..ValidationOptions::default()
            },
        )
        .expect_err("non-finite mass must fail");

        assert_eq!(error.code(), "validation");
        assert!(
            error
                .to_string()
                .contains("mass outside the finite numeric range")
        );
    }

    #[test]
    fn non_finite_kernel_properties_are_rejected_independently() {
        for (volume, surface, center) in [
            (f64::INFINITY, 1.0, [0.0; 3]),
            (1.0, f64::NAN, [0.0; 3]),
            (1.0, 1.0, [0.0, f64::NEG_INFINITY, 0.0]),
        ] {
            let error = validate_solid_properties(volume, surface, center)
                .expect_err("non-finite property must fail");
            assert_eq!(error.code(), "geometry");
        }
    }

    #[test]
    fn invalid_stl_uses_machine_readable_error() {
        let error = analyze_stl(b"not an STL", ValidationOptions::default())
            .expect_err("invalid STL must fail");
        assert_eq!(error.code(), "invalid_stl");
    }

    #[test]
    fn binary_stl_decodes_into_the_validation_pipeline() {
        let mesh = cube(1.0, [0.0, 0.0, 0.0]);
        let triangles: Vec<_> = mesh
            .triangles
            .iter()
            .map(|triangle| stl_io::Triangle {
                normal: stl_io::Normal::new([0.0, 0.0, 0.0]),
                vertices: triangle.map(|index| {
                    stl_io::Vertex::new(mesh.vertices[index as usize].map(|value| value as f32))
                }),
            })
            .collect();
        let mut bytes = Vec::new();
        stl_io::write_stl(&mut bytes, triangles.iter()).expect("write STL");

        let report = analyze_stl(&bytes, ValidationOptions::default()).expect("analyze STL");
        assert_eq!(report.vertices, 8);
        assert_eq!(report.triangles, 12);
        assert!((report.signed_volume_mm3 - 1.0).abs() < 1e-12);
        assert!(report.printable);
    }

    #[test]
    fn inscribed_sphere_intersection_matches_analytic_volume() {
        let (volume, valid) = cube_sphere_intersection(2.0, 1.0, 256);
        assert!(valid);
        assert!((volume - 4.0 / 3.0 * std::f64::consts::PI).abs() < 0.1);
    }

    #[test]
    fn partial_overlap_is_clipped() {
        let (volume, valid) = cube_sphere_intersection(2.0, 1.5, 128);
        assert!(valid);
        assert!(volume > 4.0 && volume < 8.0);
    }

    #[test]
    fn checking_nested_shells_stops_at_the_time_limit() {
        let mut nested = TriangleMesh {
            vertices: Vec::new(),
            triangles: Vec::new(),
        };
        for step in 0..3 {
            let shell = cube(10.0 - 2.0 * step as f64, [step as f64; 3]);
            let base = nested.vertices.len() as u32;
            nested.vertices.extend(shell.vertices);
            nested
                .triangles
                .extend(shell.triangles.iter().map(|t| t.map(|i| i + base)));
        }
        let expired = limit::WorkLimit::new(std::time::Duration::ZERO, || false);
        let stopped = expired.apply(|| analyze_mesh(&nested, ValidationOptions::default()));
        assert!(
            matches!(stopped, Err(GeometryError::TimeLimit { .. })),
            "{stopped:?}"
        );
        assert!(analyze_mesh(&nested, ValidationOptions::default()).is_ok());
    }
}
