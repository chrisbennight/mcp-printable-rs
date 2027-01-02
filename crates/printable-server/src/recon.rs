//! Photograph-based heads, depth and object shapes, delegated to the worker.
//!
//! The worker runs one Python reconstruction at a time with a deadline. Input
//! photographs are copied out of the workspace into private snapshots first,
//! and the displacement map is committed back through the workspace, so the
//! Python process never touches workspace paths.

use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use printable_workspace::Workspace;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command, sync::Semaphore};

use crate::error::ToolError;

mod analysis;
mod compare;
mod geometry;
mod image_to_3d;
pub use image_to_3d::{EditImagePlanRequest, ImageTo3dRequest};
mod photo_jobs;
mod trellis;
pub(crate) use analysis::CACHE_ROOT as ANALYSIS_CACHE_ROOT;
pub use compare::{
    CompanionPaths, CompareInput, CompareJob, CompareMode, CompareRequest, DepthKind,
    MAX_COMPARE_INPUTS, MESH_SUFFIXES,
};
pub use geometry::{GeometryConfig, GeometryOutputs, GeometryReadiness, GeometryRun};
use photo_jobs::{JobControl, Phase, PhotoJobs};
pub use photo_jobs::{PhotoJobListRequest, PhotoJobRequest};
pub use trellis::{PreparationState, PreparationStatus, TrellisConfig};

/// Photographs accepted in one request.
pub const MAX_IMAGES: usize = 8;
/// Largest JSON response read from the Python process. Each photograph's
/// pixel labels travel in it as a small PNG.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Largest displacement map committed to the workspace.
const MAX_MAP_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const IMAGE_SUFFIXES: &[&str] = &[".jpg", ".jpeg", ".png", ".webp"];
/// How long the worker waits for one job's model file check. The checks run
/// together and finish well inside the server's readiness deadline, so one
/// check that hangs reports only its own job missing.
const MODEL_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the server waits for the worker's readiness answer.
const READINESS_TIMEOUT: Duration = Duration::from_secs(60);
const _: () = assert!(MODEL_CHECK_TIMEOUT.as_secs() * 2 < READINESS_TIMEOUT.as_secs());

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReconRequest {
    /// Workspace JPEG, PNG or WebP photographs of one person. All set the
    /// identity; the primary one sets the expression and surface detail. A
    /// front and two three-quarter views, evenly lit, with the ears clear and a
    /// relaxed expression, work best.
    pub images: Vec<String>,
    /// An index into `images`, or `most_frontal`; the first by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_image: Option<PrimaryImage>,
    /// Workspace path for the 16-bit PNG displacement map.
    pub displacement_path: String,
    /// Replace existing files at `displacement_path` and `texture_path`.
    #[serde(default)]
    pub overwrite: bool,
    /// Workspace path for an RGB PNG colour map in FLAME's texture layout,
    /// projected from the photographs; `scalp`, `lighting`, `texture_size` and
    /// `eyes` shape it. Needs the FLAME 2020 generic model with its texture
    /// layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture_path: Option<String>,
    /// Colour-map scalp: `hair` (default) paints the hair colour where no bare
    /// scalp shows, `skin` paints skin, `photo` keeps what the photographs
    /// show. `hair` and `skin` need a model converted with masks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scalp: Option<ScalpChoice>,
    /// sRGB scalp colour in place of the measured hair colour, with `scalp`
    /// `hair`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hair_colour: Option<[u8; 3]>,
    /// `remove` (default) divides out each photograph's smooth shading over the
    /// skin; `keep` leaves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lighting: Option<LightingChoice>,
    /// Colour map side in texels: 512, 1024 (default) or 2048.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture_size: Option<u32>,
    /// `photo` (default) takes the photographs' eyeball colour; `painted`
    /// paints a clean iris, pupil and white along each gaze.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eyes: Option<EyeChoice>,
    /// sRGB iris colour for `painted` eyes; measured from the photographs when
    /// omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iris_colour: Option<[u8; 3]>,
    /// sRGB white of `painted` eyes (default 240, 236, 230).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sclera_colour: Option<[u8; 3]>,
    /// Workspace path for an RGB PNG showing the fitted head's outline over
    /// each photograph, beside the head alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fit_path: Option<String>,
    /// Share, 0 to 1 (default 0), of the primary photograph's head pitch and
    /// roll to keep in a suggested `pose.neck`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neck_tilt: Option<f64>,
    /// Share, 0 to 1 (default 0), of the primary photograph's head yaw to keep
    /// in a suggested `pose.neck`; a turn often reflects the camera position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neck_turn: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum PrimaryImage {
    Index(usize),
    Rule(PrimaryRule),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrimaryRule {
    MostFrontal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LightingChoice {
    #[default]
    Remove,
    Keep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EyeChoice {
    #[default]
    Photo,
    Painted,
}

/// Colour map sides a caller may ask for, in texels.
pub const TEXTURE_SIZES: [u32; 3] = [512, 1024, 2048];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScalpChoice {
    #[default]
    Hair,
    Skin,
    Photo,
}

impl ReconRequest {
    /// The request without the options the server applies itself.
    fn for_worker(&self) -> Self {
        Self {
            neck_tilt: None,
            neck_turn: None,
            texture_size: None,
            eyes: None,
            iris_colour: None,
            sclera_colour: None,
            fit_path: None,
            ..self.clone()
        }
    }

    /// Checks that need no file access.
    pub fn validate(&self) -> Result<(), ToolError> {
        if self.images.is_empty() || self.images.len() > MAX_IMAGES {
            return Err(ToolError::Validation(format!(
                "images must name between 1 and {MAX_IMAGES} photographs"
            )));
        }
        if let Some(image) = self
            .images
            .iter()
            .find(|image| !IMAGE_SUFFIXES.iter().any(|suffix| image.ends_with(suffix)))
        {
            return Err(ToolError::Validation(format!(
                "{image} is not a .jpg, .jpeg, .png or .webp photograph"
            )));
        }
        if let Some(PrimaryImage::Index(index)) = self.primary_image
            && index >= self.images.len()
        {
            return Err(ToolError::Validation(format!(
                "primary_image {index} is not one of the {} images",
                self.images.len()
            )));
        }
        if !self.displacement_path.ends_with(".png") {
            return Err(ToolError::Validation(
                "displacement_path must end in .png".into(),
            ));
        }
        if let Some(texture) = &self.texture_path {
            if !texture.ends_with(".png") {
                return Err(ToolError::Validation(
                    "texture_path must end in .png".into(),
                ));
            }
            if *texture == self.displacement_path {
                return Err(ToolError::Validation(
                    "texture_path and displacement_path must differ".into(),
                ));
            }
        } else if self.scalp.is_some()
            || self.hair_colour.is_some()
            || self.lighting.is_some()
            || self.texture_size.is_some()
            || self.eyes.is_some()
        {
            return Err(ToolError::Validation(
                "scalp, hair_colour, lighting, texture_size and eyes need texture_path".into(),
            ));
        }
        if self.hair_colour.is_some() && self.scalp.unwrap_or_default() != ScalpChoice::Hair {
            return Err(ToolError::Validation("hair_colour needs scalp hair".into()));
        }
        if let Some(fit) = &self.fit_path {
            if !fit.ends_with(".png") {
                return Err(ToolError::Validation("fit_path must end in .png".into()));
            }
            if *fit == self.displacement_path || self.texture_path.as_ref() == Some(fit) {
                return Err(ToolError::Validation(
                    "fit_path must differ from displacement_path and texture_path".into(),
                ));
            }
        }
        if self
            .texture_size
            .is_some_and(|size| !TEXTURE_SIZES.contains(&size))
        {
            return Err(ToolError::Validation(
                "texture_size must be 512, 1024 or 2048".into(),
            ));
        }
        if (self.iris_colour.is_some() || self.sclera_colour.is_some())
            && self.eyes.unwrap_or_default() != EyeChoice::Painted
        {
            return Err(ToolError::Validation(
                "iris_colour and sclera_colour need eyes painted".into(),
            ));
        }
        for (name, share) in [("neck_tilt", self.neck_tilt), ("neck_turn", self.neck_turn)] {
            if share.is_some_and(|share| !(0.0..=1.0).contains(&share)) {
                return Err(ToolError::Validation(format!(
                    "{name} must be between 0 and 1"
                )));
            }
        }
        Ok(())
    }
}

/// Longest side, in pixels, that depth is estimated at unless a request
/// chooses otherwise.
pub const DEPTH_DEFAULT_MAX_SIDE: u32 = 1024;
/// Longest sides a depth request may choose.
pub const DEPTH_MAX_SIDES: std::ops::RangeInclusive<u32> = 256..=2048;
/// Largest depth map committed to the workspace: a 2048-pixel 16-bit map.
const MAX_DEPTH_MAP_BYTES: u64 = 32 * 1024 * 1024;
/// Largest normal map committed to the workspace: a 2048-pixel 16-bit RGB map.
const MAX_NORMAL_MAP_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DepthRequest {
    /// Workspace JPEG, PNG or WebP photograph; transparency is flattened onto
    /// black.
    pub image: String,
    /// Workspace path for the 16-bit greyscale depth PNG, nearest brightest:
    /// pixel p is relative log depth far - (far - near) * p / 65535, with near
    /// and far reported; true scale and offset are unknown.
    pub depth_path: String,
    /// Workspace path for a 16-bit RGB PNG of camera-frame unit normals (x
    /// right, y up, z towards the camera), each component c stored as (c + 1) /
    /// 2 * 65535; runs the model a second time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normals_path: Option<String>,
    /// Longest side to estimate at, 256 to 2048 pixels (default 1024);
    /// photographs are scaled down, never up, to multiples of 16.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_side: Option<u32>,
    /// Replace existing files at `depth_path` and `normals_path`.
    #[serde(default)]
    pub overwrite: bool,
}

impl DepthRequest {
    /// Checks that need no file access.
    pub fn validate(&self) -> Result<(), ToolError> {
        if !IMAGE_SUFFIXES
            .iter()
            .any(|suffix| self.image.ends_with(suffix))
        {
            return Err(ToolError::Validation(format!(
                "{} is not a .jpg, .jpeg, .png or .webp photograph",
                self.image
            )));
        }
        if !self.depth_path.ends_with(".png") {
            return Err(ToolError::Validation("depth_path must end in .png".into()));
        }
        if let Some(normals) = &self.normals_path {
            if !normals.ends_with(".png") {
                return Err(ToolError::Validation(
                    "normals_path must end in .png".into(),
                ));
            }
            if *normals == self.depth_path {
                return Err(ToolError::Validation(
                    "normals_path and depth_path must differ".into(),
                ));
            }
        }
        if self
            .max_side
            .is_some_and(|side| !DEPTH_MAX_SIDES.contains(&side))
        {
            return Err(ToolError::Validation(format!(
                "max_side must be between {} and {}",
                DEPTH_MAX_SIDES.start(),
                DEPTH_MAX_SIDES.end()
            )));
        }
        Ok(())
    }
}

// How deep the photographed subject is, which chooses the default depth
// model and processing size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    Shallow,
    Deep,
}

// `best` adds mirrored and rescaled passes of the depth model as consistency
// checks; `fast` skips them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisQuality {
    #[default]
    Best,
    Fast,
}

// Geometry models with a depth output, by their names in the worker's model
// list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DepthModel {
    Da3MonoLarge,
    Dp2H,
    Dp2L,
    Moge3Vitg,
    Moge3Vitl,
    Moge2VitlNormal,
}

// Geometry models with a subject mask output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum MaskModel {
    Moge3Vitg,
    Moge3Vitl,
    Moge2VitlNormal,
}

// Geometry models with a focal-length output; both share one estimator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FocalModel {
    Dp2H,
    Dp2L,
}

// Geometry models that make a normal map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum NormalsModel {
    MarigoldV2,
}

// Where the models run; `auto` is the GPU unless the worker is configured
// for the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisDevice {
    #[default]
    Auto,
    Cuda,
    Cpu,
}

/// Known focal lengths a caller may give, in pixels of the photograph.
pub const ANALYSIS_FOCAL_LENGTHS_PX: std::ops::RangeInclusive<f64> = 10.0..=100_000.0;
/// Longest sides, in pixels, the depth model may process a photograph at.
pub const ANALYSIS_SIDES: [u32; 2] = [1024, 2048];

// Optional fields are advertised without `null`; omitting one takes the
// default the worker fills in.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnalyzeRequest {
    /// Workspace JPEG, PNG or WebP photograph.
    pub image: String,
    /// shallow (reliefs, coins, artwork) or deep (heads, objects).
    pub subject: Subject,
    /// Default: shallow da3-mono-large (3.8 deg, 15.3% relief error); deep
    /// dp2-h (21.1 mm head error, ~10 GB at 2048 px) or dp2-l at 1024 px
    /// (~3 GB). MoGe reads art as flat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "DepthModel")]
    pub depth_model: Option<DepthModel>,
    /// Depth model side; default 2048 for deep on a GPU, else 1024.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "analysis_side_schema")]
    pub side: Option<u32>,
    /// Default moge3-vitg (best, 6.7 GB); moge3-vitl uses 2.5 GB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "MaskModel")]
    pub mask_model: Option<MaskModel>,
    /// Default the Depth Pro 2 depth model, else dp2-l (8.3% error vs EXIF).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "FocalModel")]
    pub focal_model: Option<FocalModel>,
    /// Add a predicted normal map.
    #[serde(default)]
    pub normals: bool,
    /// marigold-v2 (4.0 deg, best measured).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "NormalsModel")]
    pub normals_model: Option<NormalsModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "AnalysisDevice")]
    pub device: Option<AnalysisDevice>,
    /// best (default) adds consistency passes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "AnalysisQuality")]
    pub quality: Option<AnalysisQuality>,
    /// Known focal length in photograph px.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "f64")]
    pub focal_length_px: Option<f64>,
}

fn analysis_side_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"enum": ANALYSIS_SIDES})
}

impl AnalyzeRequest {
    /// Checks that need no file access or knowledge of the worker.
    pub fn validate(&self) -> Result<(), ToolError> {
        let refuse = |message: &str| Err(ToolError::Validation(message.into()));
        if !IMAGE_SUFFIXES
            .iter()
            .any(|suffix| self.image.ends_with(suffix))
        {
            return Err(ToolError::Validation(format!(
                "{} is not a .jpg, .jpeg, .png or .webp photograph",
                self.image
            )));
        }
        if self
            .side
            .is_some_and(|side| !ANALYSIS_SIDES.contains(&side))
        {
            return refuse("side must be 1024 or 2048");
        }
        if let Some(focal) = self.focal_length_px {
            if !ANALYSIS_FOCAL_LENGTHS_PX.contains(&focal) {
                return Err(ToolError::Validation(format!(
                    "focal_length_px must be between {} and {}",
                    ANALYSIS_FOCAL_LENGTHS_PX.start(),
                    ANALYSIS_FOCAL_LENGTHS_PX.end()
                )));
            }
            if self.focal_model.is_some() {
                return refuse("give either focal_model or focal_length_px, not both");
            }
        }
        if self.normals_model.is_some() && !self.normals {
            return refuse("normals_model needs normals: true");
        }
        if self.device == Some(AnalysisDevice::Cpu)
            && (matches!(
                self.depth_model,
                Some(DepthModel::Moge3Vitg | DepthModel::Moge3Vitl)
            ) || matches!(
                self.mask_model,
                Some(MaskModel::Moge3Vitg | MaskModel::Moge3Vitl)
            ))
        {
            return refuse("MoGe-3 needs an NVIDIA GPU; on the CPU use moge2-vitl-normal");
        }
        Ok(())
    }
}

/// Surface resolutions an object request may choose.
pub const OBJECT_RESOLUTIONS: [u32; 3] = [512, 1024, 1536];
pub const OBJECT_DEFAULT_RESOLUTION: u32 = 1024;
/// Sampling steps per generation stage an object request may choose.
pub const OBJECT_STEPS: std::ops::RangeInclusive<u32> = 1..=50;
/// Horizontal fields of view, in degrees, an object request may give.
pub const OBJECT_FOV_DEGREES: std::ops::RangeInclusive<f64> = 5.0..=90.0;
/// Longest sides, in millimetres, an object request may choose.
pub const OBJECT_SIZES_MM: std::ops::RangeInclusive<f64> = 5.0..=2000.0;
/// The longest side of an object when the request gives none.
const OBJECT_DEFAULT_SIZE_MM: f64 = 100.0;
/// Triangle counts an object request may simplify its mesh towards.
pub const OBJECT_TARGET_TRIANGLES: std::ops::RangeInclusive<u32> = 10_000..=4_000_000;
/// Generated objects are checked for overhangs steeper than this, and for
/// walls thinner than a common FDM nozzle.
const OBJECT_OVERHANG_DEGREES: f64 = 45.0;
const OBJECT_MINIMUM_WALL_MM: f64 = 0.4;
/// Largest object mesh committed to the workspace: a binary STL of about 5
/// million triangles.
const MAX_OBJECT_MESH_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub enum ObjectModel {
    #[default]
    #[serde(rename = "pixal3d")]
    Pixal3d,
    #[serde(rename = "trellis2")]
    Trellis2,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObjectRequest {
    /// `pixal3d` (default) or the optional `trellis2`, which downloads its
    /// model files on first use.
    #[serde(default)]
    pub model: ObjectModel,
    /// Run as a retained job; Pixal3D defaults to false, and TRELLIS.2 always
    /// runs as one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    /// Workspace JPEG, PNG or WebP photograph of one object, figure or
    /// character; the background is removed unless the photograph has
    /// transparency.
    pub image: String,
    /// Workspace path for the binary STL: millimetres, Z up, facing -Y as
    /// photographed, centred on the origin and standing on Z = 0.
    pub mesh_path: String,
    /// Voxels across: 512, 1024 (default) or 1536; higher is slower and uses
    /// more GPU memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<u32>,
    /// Sampling steps per stage, 1 to 50 (default the published pipeline's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<u32>,
    /// Noise seed (default 42); another seed gives another plausible shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u32>,
    /// Pixal3D only: horizontal field of view framing the subject, 5 to 90
    /// degrees; from the photograph's focal length, or 20, when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fov_degrees: Option<f64>,
    /// Longest side, 5 to 2000 mm (default 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_mm: Option<f64>,
    /// Simplify towards this many triangles, 10,000 to 4,000,000 (default
    /// 1,000,000); the result reports both counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_triangles: Option<u32>,
    /// TRELLIS.2 only (default true); false keeps every triangle, can exceed 1
    /// GB and excludes `target_triangles`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simplify: Option<bool>,
    /// Skip the solid rebuild; default false, true with `simplify` false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_surface: Option<bool>,
    /// Replace an existing file at `mesh_path`.
    #[serde(default)]
    pub overwrite: bool,
}

impl ObjectRequest {
    /// Whether the generator's surface is written without the rebuild: by
    /// default only TRELLIS.2's full-detail output, which exists to keep
    /// every generated triangle.
    fn keeps_raw_surface(&self) -> bool {
        self.raw_surface.unwrap_or(self.simplify == Some(false))
    }

    /// Checks that need no file access.
    pub fn validate(&self) -> Result<(), ToolError> {
        if self.model == ObjectModel::Trellis2 && self.background == Some(false) {
            return Err(ToolError::Validation(
                "TRELLIS.2 runs as a retained job; omit background or set it to true".into(),
            ));
        }
        if self.model == ObjectModel::Trellis2 && self.fov_degrees.is_some() {
            return Err(ToolError::Validation(
                "fov_degrees is supported only by Pixal3D".into(),
            ));
        }
        if self.model == ObjectModel::Pixal3d && self.simplify.is_some() {
            return Err(ToolError::Validation(
                "simplify is supported only by TRELLIS.2".into(),
            ));
        }
        if self.simplify == Some(false) && self.target_triangles.is_some() {
            return Err(ToolError::Validation(
                "target_triangles requires simplification".into(),
            ));
        }
        if !IMAGE_SUFFIXES
            .iter()
            .any(|suffix| self.image.ends_with(suffix))
        {
            return Err(ToolError::Validation(format!(
                "{} is not a .jpg, .jpeg, .png or .webp photograph",
                self.image
            )));
        }
        if !self.mesh_path.ends_with(".stl") {
            return Err(ToolError::Validation("mesh_path must end in .stl".into()));
        }
        if self
            .resolution
            .is_some_and(|resolution| !OBJECT_RESOLUTIONS.contains(&resolution))
        {
            return Err(ToolError::Validation(
                "resolution must be 512, 1024 or 1536".into(),
            ));
        }
        if self
            .steps
            .is_some_and(|steps| !OBJECT_STEPS.contains(&steps))
        {
            return Err(ToolError::Validation(format!(
                "steps must be between {} and {}",
                OBJECT_STEPS.start(),
                OBJECT_STEPS.end()
            )));
        }
        if self.seed.is_some_and(|seed| seed > i32::MAX as u32) {
            return Err(ToolError::Validation(format!(
                "seed must be at most {}",
                i32::MAX
            )));
        }
        if self
            .fov_degrees
            .is_some_and(|fov| !OBJECT_FOV_DEGREES.contains(&fov))
        {
            return Err(ToolError::Validation(format!(
                "fov_degrees must be between {} and {}",
                OBJECT_FOV_DEGREES.start(),
                OBJECT_FOV_DEGREES.end()
            )));
        }
        if self
            .size_mm
            .is_some_and(|size| !OBJECT_SIZES_MM.contains(&size))
        {
            return Err(ToolError::Validation(format!(
                "size_mm must be between {} and {}",
                OBJECT_SIZES_MM.start(),
                OBJECT_SIZES_MM.end()
            )));
        }
        if self
            .target_triangles
            .is_some_and(|target| !OBJECT_TARGET_TRIANGLES.contains(&target))
        {
            return Err(ToolError::Validation(format!(
                "target_triangles must be between {} and {}",
                OBJECT_TARGET_TRIANGLES.start(),
                OBJECT_TARGET_TRIANGLES.end()
            )));
        }
        Ok(())
    }
}

/// SHA-256 of a file read in pieces, as lowercase hexadecimal.
pub(crate) fn file_digest(path: &std::path::Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex(&digest.finalize()));
        }
        digest.update(&buffer[..read]);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Where the reconstruction runtime and its operator-supplied files live.
#[derive(Debug, Clone)]
pub struct ReconConfig {
    pub python: PathBuf,
    pub script: PathBuf,
    pub checkpoints: PathBuf,
    pub landmarker: PathBuf,
    /// MediaPipe's multiclass selfie segmenter, which labels hair, skin and
    /// clothing for the colour map.
    pub segmenter: PathBuf,
    pub device: String,
    pub timeout: Duration,
    /// The depth estimation runtime and its converted Marigold V2 model.
    pub depth_script: PathBuf,
    pub depth_model: PathBuf,
    pub depth_timeout: Duration,
    /// The object generation runtime and its Pixal3D model directory.
    pub object_script: PathBuf,
    pub object_model: PathBuf,
    pub object_timeout: Duration,
    pub slicer_endpoint: Option<String>,
    /// Optional downloaded, disk-streamed TRELLIS.2 runtime.
    pub trellis: Option<TrellisConfig>,
    /// Optional photograph geometry models, prepared on first use.
    pub geometry: Option<GeometryConfig>,
    /// CPU threads each photograph script may use for numerical work.
    pub cpu_threads: u16,
    pub photo_queue_depth: usize,
    /// The isolated geometry worker that rebuilds generated objects as
    /// printable solids, and its address-space limit.
    pub geometry_worker: PathBuf,
    pub geometry_worker_memory_bytes: u64,
}

/// A focal length from a cached photograph analysis.
struct CachedFocal {
    /// The analysis's cache key.
    key: String,
    /// In the photograph's pixels.
    px: f64,
    /// Whether the caller gave it to the analysis, rather than a model
    /// estimating it.
    given: bool,
}

pub struct ReconWorker {
    pub workspace: Arc<Workspace>,
    pub config: ReconConfig,
    pub admission: Semaphore,
    photo_jobs: Arc<PhotoJobs>,
}

impl ReconWorker {
    pub fn new(workspace: Arc<Workspace>, config: ReconConfig) -> Self {
        let photo_jobs = Arc::new(PhotoJobs::new(Arc::clone(&workspace)));
        Self {
            workspace,
            config,
            admission: Semaphore::new(1),
            photo_jobs,
        }
    }

    /// Checkpoint files the operator has not yet supplied.
    pub async fn missing_checkpoints(&self) -> Result<Vec<String>, ToolError> {
        let mut missing = self
            .check(&self.config.script, &self.config.checkpoints)
            .await?;
        if !self.config.landmarker.is_file() {
            missing.push("face landmarker model".into());
        }
        if !self.config.segmenter.is_file() {
            missing.push("person segmenter model".into());
        }
        Ok(missing)
    }

    /// Files of the converted Marigold V2 model the operator has not yet
    /// supplied.
    pub async fn missing_depth_files(&self) -> Result<Vec<String>, ToolError> {
        self.check(&self.config.depth_script, &self.config.depth_model)
            .await
    }

    /// Files of the Pixal3D model directory the operator has not yet
    /// supplied.
    pub async fn missing_object_files(&self) -> Result<Vec<String>, ToolError> {
        self.check(&self.config.object_script, &self.config.object_model)
            .await
    }

    /// Whether the worker can run any job, and its readiness answer:
    /// `capabilities` says which jobs can run and `missing` lists each job's
    /// absent files. Each job's check stands alone, so a check that fails
    /// withholds only its own job.
    pub async fn readiness(&self) -> (bool, Value) {
        let planner = self.image_to_3d_script();
        let assets = planner.with_file_name("image_to_3d");
        let (reconstruct, depth, object, preparation, geometry, image) = tokio::join!(
            self.missing_checkpoints(),
            self.missing_depth_files(),
            self.missing_object_files(),
            self.preparation_status(),
            self.geometry_readiness(),
            self.check(&planner, &assets)
        );
        let present = |check: &Result<Vec<String>, ToolError>| matches!(check, Ok(missing) if missing.is_empty());
        let describe = |check: Result<Vec<String>, ToolError>| match check {
            Ok(missing) => json!(missing),
            Err(error) => json!({"error": worker_message(&error)}),
        };
        let workspace = self.workspace.ready();
        let workspace_ready = workspace.is_ok();
        let capabilities = Readiness {
            image_to_3d: workspace_ready
                && present(&image)
                && matches!(
                    self.photo_jobs.history(),
                    PhotoJobHistory::Empty | PhotoJobHistory::Retained
                ),
            reconstruct: present(&reconstruct),
            depth: present(&depth),
            object: self.config.device != "cpu" && present(&object),
            trellis2: self.config.device != "cpu"
                && self
                    .config
                    .trellis
                    .as_ref()
                    .is_some_and(|config| config.available()),
            trellis2_preparation: preparation,
            device: Some(self.config.device.clone()),
            // Without its workspace the worker cannot reach its job records,
            // even if it opened the history earlier.
            photo_jobs: if workspace_ready {
                self.photo_jobs.history()
            } else {
                PhotoJobHistory::Unreadable
            },
            geometry: geometry
                .as_ref()
                .and_then(|answer| answer.as_ref().ok())
                .cloned(),
        };
        let mut missing = json!({
            "image_to_3d": describe(image),
            "reconstruct": describe(reconstruct),
            "depth": describe(depth),
            "object": describe(object),
        });
        if let Some(answer) = geometry {
            missing["geometry"] = describe(answer.map(|_| Vec::new()));
        }
        if workspace_ready
            && (capabilities.image_to_3d
                || capabilities.reconstruct
                || capabilities.depth
                || capabilities.object
                || capabilities.trellis2
                || capabilities.photo_jobs == PhotoJobHistory::Retained
                || capabilities.geometry.is_some())
        {
            (
                true,
                json!({
                    "ready": true,
                    "busy": self.admission.available_permits() == 0,
                    "capabilities": capabilities,
                    "missing": missing,
                }),
            )
        } else {
            (
                false,
                json!({
                    "ready": false,
                    "capabilities": capabilities,
                    "missing": missing,
                    "workspace_ready": workspace_ready,
                    "workspace_error": workspace.err().map(|error| error.to_string()),
                }),
            )
        }
    }

    /// Ask a runtime script which of its files `directory` lacks.
    async fn check(&self, script: &Path, directory: &Path) -> Result<Vec<String>, ToolError> {
        let mut command = self.python_command(script);
        command.arg("--check").arg(directory);
        let output = tokio::time::timeout(MODEL_CHECK_TIMEOUT, command.output())
            .await
            .map_err(|_| {
                reconstruction_error("timeout", "the model file check did not finish")
            })??;
        #[derive(Deserialize)]
        struct Check {
            missing: Vec<String>,
        }
        let check: Check = serde_json::from_slice(&output.stdout)
            .map_err(|error| unanswered_check("the model file check", &output, error))?;
        Ok(check.missing)
    }

    /// Refuse an output path that is unsafe or, unless `overwrite`, taken.
    fn check_destination(&self, path: &str, overwrite: bool) -> Result<(), ToolError> {
        self.workspace.validate_public_mutation_path(path)?;
        if !overwrite && self.workspace.stat_artifact(path).is_ok() {
            return Err(printable_workspace::WsError::AlreadyExists(path.to_owned()).into());
        }
        Ok(())
    }

    /// Refuse to generate an object on a worker configured for the
    /// processor: TRELLIS.2 cannot run there and Pixal3D is too slow to offer.
    fn require_object_gpu(&self) -> Result<(), ToolError> {
        if self.config.device == "cpu" {
            return Err(reconstruction_error(
                "unavailable",
                "object generation needs an NVIDIA GPU, and this photograph worker is \
                 configured to run on the processor",
            ));
        }
        Ok(())
    }

    /// One photograph job runs at a time, so they share the GPU in turn.
    fn permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, ToolError> {
        self.admission.try_acquire().map_err(|_| {
            reconstruction_error("busy", "another photograph job is running; retry shortly")
        })
    }

    pub async fn reconstruct(&self, request: ReconRequest) -> Result<Value, ToolError> {
        request.validate()?;
        self.check_destination(&request.displacement_path, request.overwrite)?;
        let _permit = self.permit()?;

        let mut snapshots = Vec::with_capacity(request.images.len());
        for image in &request.images {
            snapshots.push(
                self.workspace
                    .snapshot_artifact_bounded(image, crate::limits::limits().photo_bytes)?,
            );
        }
        let staging = tempfile::Builder::new()
            .prefix("printable-recon-")
            .tempdir()?;
        let map = staging.path().join("displacement.png");
        let mut job = json!({
            "images": snapshots.iter().map(|snapshot| snapshot.path()).collect::<Vec<_>>(),
            "checkpoints": self.config.checkpoints,
            "landmarker": self.config.landmarker,
            "segmenter": self.config.segmenter,
            "displacement": map,
            "device": self.config.device,
            "seed": 0,
        });
        if let Some(primary) = request.primary_image {
            job["primary"] = json!(primary);
        }
        let mut result = self
            .run(
                &self.config.script,
                &job,
                staging.path(),
                self.config.timeout,
                "reconstruction",
            )
            .await?;
        let artifact = self.workspace.commit_generated_artifact_bounded(
            &request.displacement_path,
            &map,
            request.overwrite,
            MAX_MAP_BYTES,
        )?;
        result["displacement"]["artifact"] = json!(artifact);
        // Callers that read the photographs themselves can confirm they saw
        // the same bytes.
        let digests = snapshots
            .iter()
            .map(|snapshot| file_digest(snapshot.path()))
            .collect::<Result<Vec<_>, _>>()?;
        result["image_sha256"] = json!(digests);
        Ok(result)
    }

    /// Estimate relative depth, and optionally surface normals, for one
    /// photograph with Marigold V2.
    pub async fn estimate_depth(&self, request: DepthRequest) -> Result<Value, ToolError> {
        request.validate()?;
        self.check_destination(&request.depth_path, request.overwrite)?;
        if let Some(normals) = &request.normals_path {
            self.check_destination(normals, request.overwrite)?;
        }
        let _permit = self.permit()?;

        let snapshot = self
            .workspace
            .snapshot_artifact_bounded(&request.image, crate::limits::limits().photo_bytes)?;
        let staging = tempfile::Builder::new()
            .prefix("printable-depth-")
            .tempdir()?;
        let depth = staging.path().join("depth.png");
        let normals = staging.path().join("normals.png");
        let mut job = json!({
            "image": snapshot.path(),
            "model": self.config.depth_model,
            "depth": depth,
            "max_side": request.max_side.unwrap_or(DEPTH_DEFAULT_MAX_SIDE),
            "device": self.config.device,
            "seed": 0,
        });
        if request.normals_path.is_some() {
            job["normals"] = json!(normals);
        }
        let mut result = self
            .run(
                &self.config.depth_script,
                &job,
                staging.path(),
                self.config.depth_timeout,
                "depth estimation",
            )
            .await?;
        let artifact = self.workspace.commit_generated_artifact_bounded(
            &request.depth_path,
            &depth,
            request.overwrite,
            MAX_DEPTH_MAP_BYTES,
        )?;
        result["depth"]["artifact"] = json!(artifact);
        if let Some(path) = &request.normals_path {
            // The depth map is already in the workspace, so a failure here
            // reports it with the values needed to decode it.
            let artifact = self
                .workspace
                .commit_generated_artifact_bounded(
                    path,
                    &normals,
                    request.overwrite,
                    MAX_NORMAL_MAP_BYTES,
                )
                .map_err(|error| {
                    reconstruction_error(
                        "failed",
                        format!(
                            "the depth map was written to {}, with near {} and far {}, but the normal map could not be written: {}",
                            request.depth_path,
                            result["depth"]["near"],
                            result["depth"]["far"],
                            ToolError::from(error)
                        ),
                    )
                })?;
            result["normals"]["artifact"] = json!(artifact);
        }
        result["image_sha256"] = json!(file_digest(snapshot.path())?);
        Ok(result)
    }

    /// Generate the shape of the object with the selected model and
    /// write it as a binary STL.
    pub async fn generate_object(&self, request: ObjectRequest) -> Result<Value, ToolError> {
        self.generate_object_controlled(request, None).await
    }

    async fn generate_object_controlled(
        &self,
        request: ObjectRequest,
        control: Option<&JobControl>,
    ) -> Result<Value, ToolError> {
        request.validate()?;
        self.require_object_gpu()?;
        self.check_destination(&request.mesh_path, request.overwrite)?;
        if request.model == ObjectModel::Trellis2 {
            return self.generate_trellis(request, control).await;
        }
        let _permit = self.job_permit(control).await?;
        let snapshot = self
            .workspace
            .snapshot_artifact_bounded(&request.image, crate::limits::limits().photo_bytes)?;
        if let Some(control) = control {
            control.verify_input(snapshot.path())?;
        }
        // Hashing and reading the cache block, so they run off the async
        // threads.
        let workspace = Arc::clone(&self.workspace);
        let image = snapshot.path().to_path_buf();
        let wants_focal = request.fov_degrees.is_none();
        let cancel = control.map(|control| control.cancel.clone());
        let (image_sha256, analysis) = tokio::task::spawn_blocking(move || {
            let digest = file_digest(&image)?;
            let cancelled = || cancel.as_ref().is_some_and(|token| token.is_cancelled());
            let analysis = wants_focal
                .then(|| cached_focal_length(&workspace, &digest, cancelled))
                .transpose()?;
            Ok::<_, ToolError>((digest, analysis))
        })
        .await
        .map_err(|error| {
            reconstruction_error(
                "failed",
                format!("reading the photograph stopped unexpectedly: {error}"),
            )
        })??;
        let staging = tempfile::Builder::new()
            .prefix("printable-object-")
            .tempdir()?;
        let mesh = staging.path().join("object.stl");
        let mut job = json!({
            "image": snapshot.path(),
            "model": self.config.object_model,
            "mesh": mesh,
            "resolution": request.resolution.unwrap_or(OBJECT_DEFAULT_RESOLUTION),
            "seed": request.seed.unwrap_or(42),
            "device": self.config.device,
        });
        for (key, value) in [
            ("steps", request.steps.map(|steps| json!(steps))),
            ("fov_degrees", request.fov_degrees.map(|fov| json!(fov))),
            ("size_mm", request.size_mm.map(|size| json!(size))),
            (
                "target_triangles",
                request.target_triangles.map(|target| json!(target)),
            ),
        ] {
            if let Some(value) = value {
                job[key] = value;
            }
        }
        if let Some(Some(focal)) = &analysis {
            job["focal_length_px"] = json!(focal.px);
            job["focal_length_given"] = json!(focal.given);
        }
        if let Some(control) = control {
            control.enter(Phase::Generating)?;
        }
        // Generation and the rebuild share the request's deadline.
        let deadline = std::time::Instant::now() + self.config.object_timeout;
        let mut result = self
            .run_command(
                self.python_command(&self.config.object_script),
                &job,
                staging.path(),
                self.config.object_timeout,
                "object generation",
                control,
            )
            .await?;
        let source = match result["fov_source"].as_str() {
            Some("photograph") => "the photograph's own focal length",
            _ => "the default field of view",
        };
        match analysis {
            // The runtime reports whether the cached focal length set the view.
            Some(Some(focal)) if result["fov_source"] == "analysis" => {
                result["photo_analysis"] = json!({"cache_key": focal.key,
                    "focal_length_px": focal.px, "given": focal.given});
            }
            Some(Some(_)) => {
                result["photo_analysis"] = json!({"note": format!(
                    "a cached photo analyze estimate was not used; the view came from {source}"
                )});
            }
            Some(None) => {
                result["photo_analysis"] = json!({"note": format!(
                    "no cached photo analyze result for this photograph; the view came from {source}"
                )});
            }
            None => {}
        }
        self.prepare_object(
            &request,
            &mesh,
            &mut result,
            control,
            (deadline, MAX_OBJECT_MESH_BYTES),
        )
        .await?;
        if let Some(control) = control {
            control.enter(Phase::Publishing)?;
        }
        let artifact = self.workspace.commit_generated_artifact_bounded(
            &request.mesh_path,
            &mesh,
            request.overwrite,
            MAX_OBJECT_MESH_BYTES,
        )?;
        result["artifact"] = json!(artifact);
        result["image_sha256"] = json!(image_sha256);
        Ok(result)
    }

    /// Unless the request keeps the raw surface, rebuild the generated
    /// surface at `mesh` in place as a printable solid with the isolated
    /// geometry worker, and refuse a result that fails the strict print check.
    /// Thin walls are measured against a 0.4 mm nozzle. The rebuild has
    /// until `deadline`; `max_bytes` bounds the generated surface published
    /// when the rebuild fails, as the backend bounds its own publication.
    async fn prepare_object(
        &self,
        request: &ObjectRequest,
        mesh: &Path,
        result: &mut Value,
        control: Option<&JobControl>,
        (deadline, max_bytes): (std::time::Instant, u64),
    ) -> Result<(), ToolError> {
        if request.keeps_raw_surface() {
            result["raw_surface"] = json!(true);
            return Ok(());
        }
        if let Some(control) = control {
            control.enter(Phase::Delivering)?;
        }
        let worker = self.config.geometry_worker.clone();
        let memory = self.config.geometry_worker_memory_bytes;
        let source = mesh.to_path_buf();
        let cancel = control.map(|control| control.cancel.clone());
        // A request that goes away stops the rebuild and its worker.
        let dropped = tokio_util::sync::CancellationToken::new();
        let _stop_when_dropped = dropped.clone().drop_guard();
        let time_limit = deadline.saturating_duration_since(std::time::Instant::now());
        let size_mm = request.size_mm.unwrap_or(OBJECT_DEFAULT_SIZE_MM);
        let target_triangles = request.target_triangles;
        let rebuilt = tokio::task::spawn_blocking(move || {
            let limit = printable_geom::limit::WorkLimit::new(time_limit, move || {
                dropped.is_cancelled() || cancel.as_ref().is_some_and(|token| token.is_cancelled())
            });
            limit.apply(|| -> Result<_, ToolError> {
                let output = source.with_file_name("prepared.stl");
                let options = printable_geom::PrintPrepOptions {
                    edge_length_mm: None,
                    target_triangles: target_triangles.map(u64::from),
                    keep_cavities: false,
                    // One photographed subject: generator debris goes.
                    parts: printable_geom::KeptParts::Largest,
                    plinth: None,
                    hollow: None,
                    checks: Some(printable_geom::PrintChecks {
                        overhang_degrees: OBJECT_OVERHANG_DEGREES,
                        min_feature_mm: Some(OBJECT_MINIMUM_WALL_MM),
                    }),
                    // Removed debris no longer counts towards the size.
                    longest_side_mm: Some(size_mm),
                };
                let prepared = crate::tools::print_prep::run_worker(
                    &worker,
                    memory,
                    &source,
                    (options, OBJECT_OVERHANG_DEGREES, "object"),
                    &output,
                )?;
                std::fs::rename(&output, &source)?;
                Ok(prepared)
            })
        })
        .await
        .map_err(|error| {
            reconstruction_error(
                "failed",
                format!("the solid rebuild stopped unexpectedly: {error}"),
            )
        })
        .and_then(|rebuilt| rebuilt);
        let prepared = match rebuilt {
            Ok(prepared) => prepared,
            Err(error) if error.code() == "cancelled" => return Err(error),
            Err(error) => {
                return Err(self.keep_raw_surface(request, mesh, error, control, max_bytes));
            }
        };
        let (report, validation) = (prepared.preparation, prepared.validation);
        // The published mesh is the rebuilt one.
        result["triangles"] = report["triangles"].clone();
        result["size_mm"] = report["size_mm"].clone();
        result["solid_rebuild"] = report;
        // The whole report, so the assessment's evidence pointers resolve.
        result["validation"] = validation;
        Ok(())
    }

    /// After a failed rebuild, publish the generated surface beside the
    /// requested path under a new name, `NAME.raw-ID.stl` with a random ID,
    /// or `raw-ID.stl` when that name would be too long, which replaces
    /// nothing, and name it in the error, so that it can be
    /// prepared with other settings without generating it again. A failure to
    /// publish it is returned as it is, so that an interrupted publication is
    /// reported as such.
    fn keep_raw_surface(
        &self,
        request: &ObjectRequest,
        mesh: &Path,
        error: ToolError,
        control: Option<&JobControl>,
        max_bytes: u64,
    ) -> ToolError {
        let stem = request
            .mesh_path
            .strip_suffix(".stl")
            .unwrap_or(&request.mesh_path);
        let id = match crate::upload::random_hex_id() {
            Ok(id) => id,
            Err(failed) => return failed,
        };
        let id = &id[..12];
        let mut raw_path = format!("{stem}.raw-{id}.stl");
        // A file name may have at most 255 bytes; a long one keeps only the ID.
        if raw_path
            .rsplit('/')
            .next()
            .is_some_and(|name| name.len() > 255)
        {
            raw_path = match stem.rsplit_once('/') {
                Some((directory, _)) => format!("{directory}/raw-{id}.stl"),
                None => format!("raw-{id}.stl"),
            };
        }
        // A cancelled job publishes nothing; a retained job records the
        // path before publishing, so an interrupted publication names it.
        if let Some(control) = control
            && let Err(cancelled) = control.enter_recovery(&raw_path)
        {
            return cancelled;
        }
        if let Err(failed) = self
            .workspace
            .commit_generated_artifact_bounded(&raw_path, mesh, false, max_bytes)
        {
            return failed.into();
        }
        reconstruction_error(
            error.code(),
            format!(
                "{}; the generated surface was kept at {raw_path}: prepare it with scene prepare_print and other settings",
                worker_message(&error)
            ),
        )
    }
}

/// The focal length of a cached analysis of the photograph with this digest.
/// Only each cache directory's manifest is read. A focal length the caller
/// gave the analysis is returned at once; otherwise the first estimate found.
fn cached_focal_length(
    workspace: &Workspace,
    image_sha256: &str,
    cancelled: impl Fn() -> bool,
) -> Result<Option<CachedFocal>, ToolError> {
    let root = match workspace.resolve(analysis::CACHE_ROOT, true) {
        Ok(root) => root,
        Err(printable_workspace::WsError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut keys: Vec<String> = std::fs::read_dir(root)?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    keys.sort_unstable();
    let mut estimate = None;
    for key in keys {
        if cancelled() {
            return Err(reconstruction_error(
                "cancelled",
                "photograph job was cancelled before publication",
            ));
        }
        let path = format!("{}/{key}/manifest.json", analysis::CACHE_ROOT);
        // A directory without a readable manifest is not a cached result.
        let Ok((_, bytes)) = workspace.read_generated_bytes(&path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let focal = &manifest["focal_length"];
        let Some(px) = focal["photograph_px"].as_f64() else {
            continue;
        };
        if manifest["image_sha256"] != image_sha256
            || manifest["cache"]["key"] != key.as_str()
            || !(px.is_finite() && px > 0.0)
        {
            continue;
        }
        let found = CachedFocal {
            key,
            px,
            given: focal["source"] == "given",
        };
        if found.given {
            return Ok(Some(found));
        }
        estimate.get_or_insert(found);
    }
    Ok(estimate)
}

impl ReconWorker {
    /// Run one job in a fresh Python process with a deadline and return the
    /// result object it prints. The process and any helpers it starts are
    /// killed if the deadline passes, and its memory returns when it exits.
    async fn run(
        &self,
        script: &Path,
        job: &Value,
        staging: &Path,
        timeout: Duration,
        activity: &str,
    ) -> Result<Value, ToolError> {
        self.run_command(
            self.python_command(script),
            job,
            staging,
            timeout,
            activity,
            None,
        )
        .await
    }

    async fn run_command(
        &self,
        mut command: Command,
        job: &Value,
        staging: &Path,
        timeout: Duration,
        activity: &str,
        control: Option<&JobControl>,
    ) -> Result<Value, ToolError> {
        if control.is_some_and(|control| control.cancel.is_cancelled()) {
            return Err(reconstruction_error(
                "cancelled",
                "photograph job was cancelled",
            ));
        }
        let request_path = staging.join("request.json");
        std::fs::write(&request_path, serde_json::to_vec(job)?)?;

        // Error output goes to a file in the run's own directory, so the
        // runtime never blocks on it and nothing waits for it to close. It is
        // logged when the run ends.
        let errors_path = staging.join("errors.log");
        command
            .arg(&request_path)
            .current_dir(staging)
            .env("HOME", staging)
            .stderr(std::fs::File::create(&errors_path)?);
        command.as_std_mut().process_group(0);
        let mut child = command.spawn().map_err(|error| {
            reconstruction_error(
                "unavailable",
                format!("the {activity} runtime could not start: {error}"),
            )
        })?;
        let mut group = ProcessGroup(child.id());
        let stdout = child.stdout.take().expect("piped stdout");
        // Owns the pipe, so that it closes after the last byte that is wanted
        // and a runtime with more to say stops instead of waiting.
        let read = async move {
            let mut response = Vec::new();
            stdout
                .take(MAX_RESPONSE_BYTES as u64 + 1)
                .read_to_end(&mut response)
                .await?;
            Ok::<_, std::io::Error>(response)
        };
        let run = async {
            let (status, response) = tokio::join!(child.wait(), read);
            Ok::<_, std::io::Error>((status?, response?))
        };
        let cancelled = async {
            match control {
                Some(control) => control.cancel.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let outcome = tokio::select! {
            biased;
            _ = cancelled => None,
            outcome = tokio::time::timeout(timeout, run) => Some(outcome),
        };
        let (status, response) = match outcome {
            Some(Ok(result)) => {
                let result = result?;
                group.disarm();
                result
            }
            outcome => {
                drop(group);
                // Keep the GPU lane until the killed process has actually
                // exited, including on explicit job cancellation.
                child.wait().await?;
                log_error_output(activity, &errors_path).await;
                return Err(reconstruction_error(
                    if outcome.is_none() {
                        "cancelled"
                    } else {
                        "timeout"
                    },
                    if outcome.is_none() {
                        format!("{activity} was cancelled")
                    } else {
                        format!(
                            "{activity} did not finish within {} seconds",
                            timeout.as_secs()
                        )
                    },
                ));
            }
        };
        let errors = log_error_output(activity, &errors_path).await;
        let stopped = || stopped_without_answer(activity, status, &errors);
        let envelope: Value = serde_json::from_slice(&response).map_err(|error| {
            if status.success() {
                reconstruction_error(
                    "protocol",
                    format!("the {activity} runtime returned no usable answer: {error}"),
                )
            } else {
                stopped()
            }
        })?;
        if let Some(error) = envelope.get("error") {
            let reported = error.get("code").and_then(Value::as_str);
            let code = RUNTIME_CODES
                .into_iter()
                .find(|known| reported == Some(*known))
                .unwrap_or("failed");
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| format!("{activity} failed"), str::to_owned);
            return Err(reconstruction_error(code, message));
        }
        if !status.success() {
            return Err(stopped());
        }
        envelope
            .get("result")
            .cloned()
            .filter(Value::is_object)
            .ok_or_else(|| {
                reconstruction_error("protocol", format!("the {activity} answer has no result"))
            })
    }

    fn python_command(&self, script: &Path) -> Command {
        let mut command = Command::new(&self.config.python);
        command
            .arg("-I")
            .arg("-B")
            .arg(script)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("OMP_NUM_THREADS", self.config.cpu_threads.to_string())
            // Inference reads mounted files. Only the model preparation
            // command explicitly enables downloads with an allowlisted environment.
            .env("HF_HUB_OFFLINE", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // The NVIDIA container runtime selects devices through the first two;
        // kernels compiled at run time must be cached where files may execute.
        for name in [
            "CUDA_VISIBLE_DEVICES",
            "NVIDIA_VISIBLE_DEVICES",
            "TRITON_CACHE_DIR",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
    }
}

/// Let a model preparation command download pinned files. Only the operator's
/// Hub endpoint, token and transfer settings pass through, and no token stored
/// on disk is read implicitly.
fn allow_downloads(command: &mut Command) {
    command
        .env("HF_HUB_OFFLINE", "0")
        .env("HF_HUB_DISABLE_IMPLICIT_TOKEN", "1");
    for name in [
        "HF_ENDPOINT",
        "HF_TOKEN",
        "HF_HUB_DISABLE_XET",
        "HF_HUB_DOWNLOAD_TIMEOUT",
        "HF_HUB_ETAG_TIMEOUT",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

/// The text the worker reports for an error, without the server's prefix.
pub fn worker_message(error: &ToolError) -> String {
    match error {
        ToolError::Reconstruction { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// The codes a reconstruction runtime may report for its own failure. Any
/// other code it reports becomes `failed`.
const RUNTIME_CODES: [&str; 6] = [
    "no_face",
    "no_shape",
    "checkpoints",
    "validation",
    "unavailable",
    "resource_limit",
];

/// The code of a photograph worker refusal, kept as the worker gave it when
/// it is one the worker reports, including the geometry worker's codes from
/// a solid rebuild, as a retained job's failure keeps it. Every code this
/// module names must be on the list; a test reads the module's source to
/// hold that rule. Anything else becomes `failed`.
fn foreground_code(code: Option<&str>) -> &'static str {
    match code {
        Some("no_face") => "no_face",
        Some("no_shape") => "no_shape",
        Some("busy") => "busy",
        Some("timeout") => "timeout",
        Some("checkpoints") => "checkpoints",
        Some("resource_limit") => "resource_limit",
        Some("validation") => "validation",
        Some("already_exists") => "already_exists",
        Some("unavailable") => "unavailable",
        Some("jobs_unavailable") => "jobs_unavailable",
        Some("job_not_found") => "job_not_found",
        Some("outcome_unknown") => "outcome_unknown",
        Some("input_changed") => "input_changed",
        Some("scratch_cleanup_pending") => "scratch_cleanup_pending",
        Some("protocol") => "protocol",
        Some("cancelled") => "cancelled",
        Some("print_check_failed") => "print_check_failed",
        Some("slice_rejected") => "slice_rejected",
        Some("geometry") => "geometry",
        Some("geometry_resource_limit") => "geometry_resource_limit",
        Some("geometry_time_limit") => "geometry_time_limit",
        Some("geometry_worker_unavailable") => "geometry_worker_unavailable",
        Some("geometry_worker_protocol") => "geometry_worker_protocol",
        _ => "failed",
    }
}

/// A status command that printed no usable answer: how it ended and its error
/// output.
fn unanswered_check(
    check: &str,
    output: &std::process::Output,
    error: serde_json::Error,
) -> ToolError {
    reconstruction_error(
        "protocol",
        format!(
            "{check} returned no usable answer ({}): {error}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    )
}

fn reconstruction_error(code: &'static str, message: impl Into<String>) -> ToolError {
    ToolError::Reconstruction {
        code,
        message: message.into(),
    }
}

/// Kills the child's whole process group, including any helpers it started,
/// unless the child has already been reaped.
struct ProcessGroup(Option<u32>);

impl ProcessGroup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(id) = self.0.and_then(|id| i32::try_from(id).ok()) {
            // SAFETY: kill has no memory-safety preconditions; the group was
            // created for this child alone.
            unsafe {
                libc::kill(-id, libc::SIGKILL);
            }
        }
    }
}

/// Log a runtime's error output, also when the run succeeded, and return it.
/// Of an output over the tool log limit, the end is kept: it has the exception
/// that stopped the runtime.
async fn log_error_output(activity: &str, path: &Path) -> String {
    let mut bytes = Vec::new();
    let read = async {
        use std::io::{Seek as _, SeekFrom};
        let mut file = std::fs::File::open(path)?;
        let limit = crate::limits::limits().tool_log_bytes;
        let skipped = file.metadata()?.len().saturating_sub(limit);
        if skipped > 0 {
            file.seek(SeekFrom::Start(skipped))?;
            let setting = printable_scad::LOG_SETTING;
            bytes.extend_from_slice(
                format!(
                    "[{skipped} earlier bytes were not kept anywhere; {setting} sets how much is]\n"
                )
                .as_bytes(),
            );
        }
        crate::limits::read_tool_log(tokio::fs::File::from_std(file), &mut bytes).await
    }
    .await;
    let mut output = String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    if let Err(error) = read {
        output.push_str(&format!("the error output could not be read: {error}"));
    }
    if !output.trim().is_empty() {
        tracing::warn!(activity, error_output = %output, "photograph runtime error output");
    }
    output
}

/// The error for a runtime that exited unsuccessfully without an answer: how
/// it ended and its error output. A kill by SIGKILL, which the
/// kernel sends when the worker reaches its memory limit, or a reported
/// memory error is a resource limit; any other stop is a failure.
fn stopped_without_answer(
    activity: &str,
    status: std::process::ExitStatus,
    output: &str,
) -> ToolError {
    use std::os::unix::process::ExitStatusExt;
    let output = output.trim();
    // An uncaught exception ends the output with its type and message.
    let last_line = output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let lowered = last_line.to_ascii_lowercase();
    let memory_error = [
        "memoryerror",
        "outofmemoryerror",
        "cuda_error_out_of_memory",
        "out of memory",
    ]
    .iter()
    .any(|sign| lowered.contains(sign));
    let (killed, ending) = match (status.signal(), status.code()) {
        (Some(9), _) => (
            true,
            format!(
                "{activity} was killed by signal 9 (SIGKILL), as the kernel does when the photograph worker reaches its memory limit (PRINTABLE_RECON_MEMORY)"
            ),
        ),
        (Some(signal), _) => (false, format!("{activity} stopped on signal {signal}")),
        (None, Some(code)) => (false, format!("{activity} exited with status {code}")),
        (None, None) => (false, format!("{activity} stopped unexpectedly")),
    };
    tracing::warn!(
        activity,
        signal = status.signal(),
        exit_code = status.code(),
        "photograph runtime stopped without an answer"
    );
    let message = if output.is_empty() {
        format!("{ending}; it wrote no error output")
    } else {
        format!("{ending}; its error output: {output}")
    };
    reconstruction_error(
        if killed || memory_error {
            "resource_limit"
        } else {
            "failed"
        },
        message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in reconstruction runtime: it echoes the request through the
    /// worker protocol, choosing its behaviour from the first image's name.
    const FAKE_RUNTIME: &str = r#"
import json, sys, time
if sys.argv[1:] == ["--check", sys.argv[-1]] and len(sys.argv) == 3:
    print(json.dumps({"missing": []}))
    sys.exit(0)
request = json.load(open(sys.argv[1]))
name = request["images"][0]
if "noface" in name:
    print(json.dumps({"error": {"code": "no_face", "message": "no face was found"}}))
    sys.exit(2)
if "slow" in name:
    time.sleep(30)
if "crash" in name:
    print("ValueError: the photograph could not be decoded", file=sys.stderr)
    sys.exit(1)
if "killed" in name:
    import os, signal
    if "answer" in name:
        print("{}", flush=True)
    os.kill(os.getpid(), signal.SIGKILL)
if "memory" in name:
    if "worded" in name:
        raise RuntimeError("Out of memory while loading the model")
    raise MemoryError()
if "endless" in name:
    while True:
        print("x" * 65536)
if "lingering" in name:
    import subprocess
    subprocess.Popen(["sleep", "30"], stdout=subprocess.DEVNULL)
open(request["displacement"], "wb").write(b"\x89PNG\r\n\x1a\nfake")
print(json.dumps({"result": {"identity": [0.5] * 300, "expression": [0.0] * 50, "jaw": [0.1, 0.0, 0.0],
    "images": len(request["images"]), "device": request["device"], "primary": request.get("primary", "absent"),
    "displacement": {"offset_mm": -1.0, "scale_mm": 2.0, "width": 256, "height": 256}}}))
"#;

    /// A stand-in depth runtime: it answers the file check by whether the
    /// model directory exists and otherwise echoes the request, choosing its
    /// behaviour from the photograph's name.
    const FAKE_DEPTH_RUNTIME: &str = r#"
import json, os, sys, time
if len(sys.argv) == 3 and sys.argv[1] == "--check":
    print(json.dumps({"missing": [] if os.path.isdir(sys.argv[2]) else ["manifest.json"]}))
    sys.exit(0)
request = json.load(open(sys.argv[1]))
name = request["image"]
if "slow" in name:
    time.sleep(30)
if "oom" in name:
    print(json.dumps({"error": {"code": "resource_limit", "message": "the GPU ran out of memory"}}))
    sys.exit(2)
open(request["depth"], "wb").write(b"\x89PNG\r\n\x1a\ndepth")
result = {"width": 64, "height": 48, "depth": {"near": -1.0, "far": 1.0}, "device": request["device"],
    "max_side": request["max_side"], "model": request["model"]}
if "normals" in request:
    open(request["normals"], "wb").write(b"\x89PNG\r\n\x1a\nnormals")
    result["normals"] = {"encoding": "c = 2 * p / 65535 - 1", "frame": "x right, y up, z towards the camera"}
print(json.dumps({"result": result}))
"#;

    /// A stand-in object runtime: it answers the file check by whether the
    /// model directory exists and otherwise echoes the request, choosing its
    /// behaviour from the photograph's name.
    const FAKE_OBJECT_RUNTIME: &str = r#"
import json, os, sys
if len(sys.argv) == 3 and sys.argv[1] == "--check":
    print(json.dumps({"missing": [] if os.path.isdir(sys.argv[2]) else ["pipeline.json"]}))
    sys.exit(0)
request = json.load(open(sys.argv[1]))
if "blank" in request["image"]:
    print(json.dumps({"error": {"code": "no_shape", "message": "no subject was found in the photograph"}}))
    sys.exit(2)
open(request["mesh"], "wb").write(b"solid".ljust(80) + bytes(4))
result = {"triangles": 0, "resolution": request["resolution"], "seed": request["seed"],
    "device": request["device"], "model": request["model"],
    "fov_source": "analysis" if request.get("focal_length_given") else "photograph",
    "options": {key: request[key] for key in ("steps", "fov_degrees", "size_mm", "target_triangles", "focal_length_px", "focal_length_given") if key in request}}
print(json.dumps({"result": result}))
"#;

    pub(super) fn worker(timeout: Duration) -> (tempfile::TempDir, ReconWorker) {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::write(runtime.join("reconstruct.py"), FAKE_RUNTIME).unwrap();
        std::fs::write(runtime.join("estimate_depth.py"), FAKE_DEPTH_RUNTIME).unwrap();
        std::fs::create_dir(runtime.join("marigold")).unwrap();
        std::fs::write(runtime.join("generate_object.py"), FAKE_OBJECT_RUNTIME).unwrap();
        std::fs::create_dir(runtime.join("pixal3d")).unwrap();
        std::fs::write(runtime.join("face_landmarker.task"), b"model").unwrap();
        std::fs::write(runtime.join("segmenter.tflite"), b"model").unwrap();
        let workspace_root = root.path().join("workspace");
        std::fs::create_dir(&workspace_root).unwrap();
        for name in [
            "face.jpg",
            "side.png",
            "noface.jpg",
            "slow.jpg",
            "crash.jpg",
            "killed.jpg",
            "killed-answer.jpg",
            "memory.jpg",
            "memory-worded.jpg",
            "lingering.jpg",
            "endless.jpg",
            "oom.jpg",
            "blank.png",
        ] {
            std::fs::write(workspace_root.join(name), b"image bytes").unwrap();
        }
        let workspace = Arc::new(Workspace::open(Some(&workspace_root), None).unwrap());
        let worker = ReconWorker::new(
            workspace,
            ReconConfig {
                python: "python3".into(),
                script: runtime.join("reconstruct.py"),
                checkpoints: runtime.clone(),
                landmarker: runtime.join("face_landmarker.task"),
                segmenter: runtime.join("segmenter.tflite"),
                device: "auto".into(),
                timeout,
                depth_script: runtime.join("estimate_depth.py"),
                depth_model: runtime.join("marigold"),
                depth_timeout: timeout,
                object_script: runtime.join("generate_object.py"),
                object_model: runtime.join("pixal3d"),
                object_timeout: timeout,
                slicer_endpoint: None,
                trellis: None,
                geometry: None,
                cpu_threads: 4,
                photo_queue_depth: 8,
                geometry_worker: runtime.join("absent-geometry-worker"),
                geometry_worker_memory_bytes: 1 << 30,
            },
        );
        (root, worker)
    }

    fn depth_request(image: &str, normals: Option<&str>) -> DepthRequest {
        DepthRequest {
            image: image.into(),
            depth_path: "relief/depth.png".into(),
            normals_path: normals.map(Into::into),
            max_side: None,
            overwrite: false,
        }
    }

    #[tokio::test]
    async fn depth_maps_are_committed_with_the_photographs_digest() {
        let (root, worker) = worker(Duration::from_secs(60));
        assert!(worker.missing_depth_files().await.unwrap().is_empty());
        let result = worker
            .estimate_depth(depth_request("face.jpg", Some("relief/normals.png")))
            .await
            .unwrap();
        assert_eq!(result["depth"]["artifact"]["path"], "relief/depth.png");
        assert_eq!(result["normals"]["artifact"]["path"], "relief/normals.png");
        assert_eq!(result["max_side"], DEPTH_DEFAULT_MAX_SIDE);
        assert_eq!(result["device"], "auto");
        assert!(root.path().join("workspace/relief/depth.png").is_file());
        assert!(root.path().join("workspace/relief/normals.png").is_file());
        let digest = file_digest(&root.path().join("workspace/face.jpg")).unwrap();
        assert_eq!(result["image_sha256"], digest);
        // Without normals_path the runtime is not asked for them.
        let mut plain = depth_request("side.png", None);
        plain.depth_path = "relief/plain.png".into();
        let result = worker.estimate_depth(plain).await.unwrap();
        assert!(result.get("normals").is_none());
        // Existing maps are kept unless overwrite is requested.
        for normals in [None, Some("relief/normals.png")] {
            let mut repeat = depth_request("face.jpg", normals);
            if normals.is_some() {
                repeat.depth_path = "relief/other.png".into();
            }
            let error = worker.estimate_depth(repeat).await.unwrap_err();
            assert_eq!(error.code(), "already_exists");
        }
        let mut overwrite = depth_request("face.jpg", Some("relief/normals.png"));
        overwrite.overwrite = true;
        overwrite.max_side = Some(2048);
        let result = worker.estimate_depth(overwrite).await.unwrap();
        assert_eq!(result["max_side"], 2048);
    }

    #[tokio::test]
    async fn a_worker_without_a_gpu_refuses_objects_before_starting_anything() {
        let (root, mut worker) = worker(Duration::from_secs(60));
        worker.config.device = "cpu".into();
        let marker = root.path().join("started");
        std::fs::write(
            &worker.config.object_script,
            format!("open({marker:?}, 'w').close()\nprint('{{\"missing\": []}}')\n"),
        )
        .unwrap();
        let worker = Arc::new(worker);
        for model in [ObjectModel::Pixal3d, ObjectModel::Trellis2] {
            let request = ObjectRequest {
                model,
                ..object_request("side.png")
            };
            for error in [
                worker.generate_object(request.clone()).await.unwrap_err(),
                worker.submit_object(request).unwrap_err(),
            ] {
                assert_eq!(error.code(), "unavailable", "{model:?}");
                let message = worker_message(&error);
                assert!(message.contains("NVIDIA GPU"), "{model:?}: {message}");
            }
        }
        assert!(!marker.exists(), "object generation started a process");
        let (_, answer) = worker.readiness().await;
        assert_eq!(answer["capabilities"]["object"], false, "{answer}");
        assert_eq!(answer["capabilities"]["device"], "cpu", "{answer}");
        // Depth is slow on the processor but finishes, so it stays available.
        assert_eq!(answer["capabilities"]["depth"], true, "{answer}");
    }

    #[tokio::test]
    async fn a_depth_map_written_before_a_failed_normal_map_is_reported() {
        let (root, worker) = worker(Duration::from_secs(60));
        let request = DepthRequest {
            depth_path: "relief.png".into(),
            ..depth_request("face.jpg", Some("relief.png/normals.png"))
        };
        let error = worker.estimate_depth(request).await.unwrap_err();
        let message = worker_message(&error);
        assert!(
            message
                .starts_with("the depth map was written to relief.png, with near -1.0 and far 1.0"),
            "{message}"
        );
        assert!(root.path().join("workspace/relief.png").is_file());
    }

    #[tokio::test]
    async fn depth_failures_keep_their_cause() {
        let (_root, worker) = worker(Duration::from_secs(60));
        let error = worker
            .estimate_depth(depth_request("oom.jpg", None))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "resource_limit");
        assert_eq!(worker_message(&error), "the GPU ran out of memory");
        drop(worker);
        let (_short_root, short) = super::tests::worker(Duration::from_secs(1));
        let error = short
            .estimate_depth(depth_request("slow.jpg", None))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "timeout");
        assert!(worker_message(&error).starts_with("depth estimation did not finish"));
        std::fs::remove_dir(&short.config.depth_model).unwrap();
        assert_eq!(
            short.missing_depth_files().await.unwrap(),
            ["manifest.json"]
        );
    }

    #[tokio::test]
    async fn photograph_jobs_take_turns() {
        let (_root, worker) = worker(Duration::from_secs(60));
        let worker = Arc::new(worker);
        let slow = {
            let worker = Arc::clone(&worker);
            tokio::spawn(
                async move { worker.estimate_depth(depth_request("slow.jpg", None)).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        let busy = worker
            .reconstruct(request(&["face.jpg"], "detail/map.png"))
            .await
            .unwrap_err();
        assert_eq!(busy.code(), "busy");
        slow.abort();
    }

    #[tokio::test]
    async fn each_job_is_ready_on_its_own_files() {
        let (root, worker) = worker(Duration::from_secs(60));
        let (ready, answer) = worker.readiness().await;
        assert!(ready);
        assert_eq!(
            answer["capabilities"],
            json!({"image_to_3d": false, "reconstruct": true, "depth": true, "object": true, "trellis2": false, "trellis2_preparation": null, "device": "auto", "photo_jobs": "empty", "geometry": null})
        );
        // A depth check that cannot run withholds depth alone.
        let mut broken = worker.config.clone();
        broken.depth_script = root.path().join("absent.py");
        let worker = ReconWorker::new(Arc::clone(&worker.workspace), broken);
        let (ready, answer) = worker.readiness().await;
        assert!(ready);
        // The first worker still owns the shared job history, so this one
        // cannot read it and must not call it empty.
        assert_eq!(
            answer["capabilities"],
            json!({"image_to_3d": false, "reconstruct": true, "depth": false, "object": true, "trellis2": false, "trellis2_preparation": null, "device": "auto", "photo_jobs": "unreadable", "geometry": null})
        );
        assert!(answer["missing"]["depth"]["error"].is_string());
        // Without any job's files the worker is not ready and says why.
        let mut bare = worker.config.clone();
        bare.depth_script = root.path().join("runtime/estimate_depth.py");
        bare.landmarker = root.path().join("absent.task");
        bare.depth_model = root.path().join("absent");
        bare.object_model = root.path().join("absent");
        let worker = ReconWorker::new(Arc::clone(&worker.workspace), bare);
        let (ready, answer) = worker.readiness().await;
        assert!(!ready);
        // A worker that is not ready still reports its job history.
        assert!(answer["capabilities"]["photo_jobs"].is_string(), "{answer}");
        // Without a usable workspace its job records cannot be reached.
        let detached = ReconWorker::new(
            Arc::new(Workspace::open(None, None).unwrap()),
            worker.config.clone(),
        );
        let (ready, answer) = detached.readiness().await;
        assert!(!ready);
        assert_eq!(answer["workspace_ready"], false);
        assert_eq!(answer["capabilities"]["photo_jobs"], "unreadable");
        assert_eq!(answer["missing"]["depth"], json!(["manifest.json"]));
        assert_eq!(answer["missing"]["object"], json!(["pipeline.json"]));
        assert_eq!(
            answer["missing"]["reconstruct"],
            json!(["face landmarker model"])
        );
    }

    /// A stand-in worker that answers every readiness check with `status`
    /// and `body`.
    async fn readiness_endpoint(status: u16, body: Value) -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let status = axum::http::StatusCode::from_u16(status).unwrap();
        let app = axum::Router::new().route(
            "/readyz",
            axum::routing::get(move || {
                let body = body.to_string();
                async move { (status, body) }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        endpoint
    }

    fn client(endpoint: &str) -> Arc<ReconClient> {
        ReconClient::configure(&|name| {
            (name == "PRINTABLE_RECON_ENDPOINT").then(|| endpoint.to_owned())
        })
        .unwrap()
        .unwrap()
    }

    #[tokio::test]
    async fn the_server_reports_job_history_only_as_far_as_the_worker_answered() {
        let capabilities = |photo_jobs: &str| {
            json!({"reconstruct": false, "depth": true, "object": false,
                "photo_jobs": photo_jobs})
        };
        // Before any answer the history is unknown.
        let unreachable = client("http://127.0.0.1:9");
        assert_eq!(
            unreachable.photo_job_history(),
            PhotoJobHistory::Unreachable
        );
        assert_eq!(
            unreachable.refresh().await.photo_jobs,
            PhotoJobHistory::Unreachable
        );

        let ready = client(
            &readiness_endpoint(
                200,
                json!({"ready": true, "capabilities": capabilities("retained")}),
            )
            .await,
        );
        let answer = ready.refresh().await;
        assert_eq!(answer.photo_jobs, PhotoJobHistory::Retained);
        assert!(answer.depth);

        // A worker that is not ready runs nothing, but its history answer
        // is still taken.
        let idle = client(
            &readiness_endpoint(
                503,
                json!({"ready": false, "capabilities": capabilities("empty")}),
            )
            .await,
        );
        let answer = idle.refresh().await;
        assert_eq!(answer.photo_jobs, PhotoJobHistory::Empty);
        assert!(!answer.depth);
        assert_eq!(idle.photo_job_history(), PhotoJobHistory::Empty);

        // An answer the server cannot read leaves the history unknown,
        // including one that leaves out the history or claims a state only
        // the server can know.
        for body in [
            json!({"ready": false}),
            json!({"ready": true, "capabilities": {"reconstruct": false, "depth": true}}),
            json!({"ready": true, "capabilities": capabilities("not_configured")}),
            json!({"ready": true, "capabilities": capabilities("unreachable")}),
        ] {
            let status = if body["ready"] == true { 200 } else { 503 };
            let garbled = client(&readiness_endpoint(status, body).await);
            assert_eq!(
                garbled.refresh().await.photo_jobs,
                PhotoJobHistory::Unreachable
            );
        }
    }

    #[test]
    fn status_reports_unknown_history_with_a_reason_never_as_empty() {
        assert_eq!(
            PhotoJobHistory::Retained.report(),
            json!({"configured": true, "available": true})
        );
        assert_eq!(
            PhotoJobHistory::Empty.report(),
            json!({"configured": true, "available": false})
        );
        for (history, reason, configured) in [
            (PhotoJobHistory::Unreadable, "history_unreadable", true),
            (PhotoJobHistory::Unreachable, "worker_unreachable", true),
            (PhotoJobHistory::NotConfigured, "not_configured", false),
        ] {
            assert_eq!(
                history.report(),
                json!({"configured": configured, "available": null, "reason": reason})
            );
        }
    }

    pub(super) fn object_request(image: &str) -> ObjectRequest {
        ObjectRequest {
            model: ObjectModel::Pixal3d,
            background: None,
            image: image.into(),
            mesh_path: "objects/figure.stl".into(),
            resolution: None,
            steps: None,
            seed: None,
            fov_degrees: None,
            size_mm: None,
            target_triangles: None,
            simplify: None,
            // The stand-in runtime writes no surface to rebuild.
            raw_surface: Some(true),
            overwrite: false,
        }
    }

    #[tokio::test]
    async fn object_meshes_are_committed_with_the_photographs_digest() {
        let (root, worker) = worker(Duration::from_secs(60));
        assert!(worker.missing_object_files().await.unwrap().is_empty());
        let result = worker
            .generate_object(object_request("side.png"))
            .await
            .unwrap();
        assert_eq!(result["artifact"]["path"], "objects/figure.stl");
        assert_eq!(result["resolution"], OBJECT_DEFAULT_RESOLUTION);
        assert_eq!(result["seed"], 42);
        assert_eq!(result["device"], "auto");
        // Options the request leaves out are left to the runtime's defaults.
        assert_eq!(result["options"], json!({}));
        assert!(root.path().join("workspace/objects/figure.stl").is_file());
        let digest = file_digest(&root.path().join("workspace/side.png")).unwrap();
        assert_eq!(result["image_sha256"], digest);
        let error = worker
            .generate_object(object_request("side.png"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "already_exists");
        let chosen = ObjectRequest {
            resolution: Some(512),
            steps: Some(8),
            seed: Some(7),
            fov_degrees: Some(35.0),
            size_mm: Some(60.0),
            target_triangles: Some(200_000),
            overwrite: true,
            ..object_request("side.png")
        };
        let result = worker.generate_object(chosen).await.unwrap();
        assert_eq!(result["resolution"], 512);
        assert_eq!(result["seed"], 7);
        assert_eq!(
            result["options"],
            json!({"steps": 8, "fov_degrees": 35.0, "size_mm": 60.0, "target_triangles": 200_000})
        );
    }

    #[tokio::test]
    async fn a_cached_analysis_supplies_the_focal_length() {
        let (root, worker) = worker(Duration::from_secs(60));
        let digest = file_digest(&root.path().join("workspace/side.png")).unwrap();
        for (key, image, source, px) in [
            ("aaa", digest.as_str(), "estimated", 900.0),
            ("bbb", digest.as_str(), "given", 1200.0),
            ("ccc", "another photograph", "given", 600.0),
        ] {
            let manifest = json!({"image_sha256": image, "cache": {"key": key},
                "focal_length": {"source": source, "photograph_px": px}});
            worker
                .workspace
                .write_reserved_artifact(
                    &format!(".printable/photo-analysis/{key}/manifest.json"),
                    &serde_json::to_vec(&manifest).unwrap(),
                    true,
                )
                .unwrap();
        }
        let result = worker
            .generate_object(object_request("side.png"))
            .await
            .unwrap();
        // A focal length given to the analysis is preferred to an estimate.
        assert_eq!(result["options"]["focal_length_px"], 1200.0);
        assert_eq!(result["options"]["focal_length_given"], true);
        assert_eq!(
            result["photo_analysis"],
            json!({"cache_key": "bbb", "focal_length_px": 1200.0, "given": true})
        );
        // With only an estimate cached, a photograph with its own focal
        // length keeps it, and the result does not name the analysis.
        std::fs::remove_dir_all(root.path().join("workspace/.printable/photo-analysis/bbb"))
            .unwrap();
        let estimated = ObjectRequest {
            overwrite: true,
            ..object_request("side.png")
        };
        let result = worker.generate_object(estimated).await.unwrap();
        assert_eq!(result["options"]["focal_length_given"], false);
        assert!(result["photo_analysis"].get("cache_key").is_none());
        assert!(
            result["photo_analysis"]["note"]
                .as_str()
                .unwrap()
                .contains("photograph's own focal length")
        );
        let given = ObjectRequest {
            fov_degrees: Some(30.0),
            overwrite: true,
            ..object_request("side.png")
        };
        let result = worker.generate_object(given).await.unwrap();
        assert!(result["options"].get("focal_length_px").is_none());
        assert!(result.get("photo_analysis").is_none());
    }

    #[tokio::test]
    async fn a_failed_rebuild_keeps_the_generated_surface_beside_the_request() {
        let (root, worker) = worker(Duration::from_secs(60));
        let objects = root.path().join("workspace/objects");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::write(objects.join("figure.raw.stl"), b"the caller's own file").unwrap();
        // The stand-in worker has no geometry worker, so the rebuild fails.
        let rebuilt = ObjectRequest {
            raw_surface: None,
            overwrite: true,
            ..object_request("side.png")
        };
        let mut kept = Vec::new();
        for _ in 0..2 {
            let error = worker.generate_object(rebuilt.clone()).await.unwrap_err();
            assert_eq!(error.code(), "geometry_worker_unavailable");
            let message = worker_message(&error);
            let path = message
                .split_once("was kept at ")
                .and_then(|(_, rest)| rest.split_once(':'))
                .map(|(path, _)| path.to_owned())
                .unwrap_or_else(|| panic!("{message}"));
            assert!(path.starts_with("objects/figure.raw-") && path.ends_with(".stl"));
            assert!(root.path().join("workspace").join(&path).is_file());
            kept.push(path);
        }
        // Each failure keeps its own copy and replaces nothing.
        assert_ne!(kept[0], kept[1]);
        assert_eq!(
            std::fs::read(objects.join("figure.raw.stl")).unwrap(),
            b"the caller's own file"
        );
        assert!(!objects.join("figure.stl").exists());
        // A name too long to extend keeps only the ID.
        let long = ObjectRequest {
            mesh_path: format!("objects/{}.stl", "n".repeat(245)),
            ..rebuilt
        };
        let message = worker_message(&worker.generate_object(long).await.unwrap_err());
        assert!(message.contains("was kept at objects/raw-"), "{message}");
    }

    #[test]
    fn foreground_refusals_keep_the_workers_code() {
        for code in [
            "geometry_resource_limit",
            "geometry_worker_unavailable",
            "print_check_failed",
            "busy",
        ] {
            assert_eq!(foreground_code(Some(code)), code);
        }
        assert_eq!(foreground_code(Some("something else")), "failed");
        assert_eq!(foreground_code(None), "failed");
    }

    /// The worker runs this module, so any code it names here can come back
    /// to the server as a refusal. Reading the source, together with the
    /// runtime's code table, keeps the list in `foreground_code` from falling
    /// behind when a new code is added. The scan reads codes written as the
    /// first argument of a call; a code chosen in some other way belongs in
    /// a table like `RUNTIME_CODES` so this test can see it.
    #[test]
    fn every_code_this_module_names_is_kept() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![src.join("recon.rs")];
        for entry in std::fs::read_dir(src.join("recon")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
        // Built in two parts so this test's own text does not match.
        let call = concat!("reconstruction_error", "(");
        // A first argument that is not a literal must be one of these forms,
        // listed with the codes it can choose. Any other form, including a
        // literal after a comment, fails the test, so the scan never skips a
        // code without saying so.
        let other_forms: [(&str, &[&str]); 5] = [
            // The function's own definition.
            ("code: &'static str", &[]),
            // A code from `RUNTIME_CODES`, or one that has already been
            // through `foreground_code`.
            ("code", &[]),
            ("if killed || memory_error {", &["resource_limit", "failed"]),
            ("if outcome.is_none() {", &["cancelled", "timeout"]),
            // A failed rebuild's own code, passed on unchanged. Those codes
            // come from other crates and are not checked here.
            ("error.code()", &[]),
        ];
        let mut codes = std::collections::BTreeSet::new();
        for file in &files {
            let text = std::fs::read_to_string(file).unwrap();
            for (start, _) in text.match_indices(call) {
                // Accept raw string literals too, such as r"code" or r#"code"#.
                let argument = text[start + call.len()..].trim_start();
                let (literal, hashes) = match argument.strip_prefix('r') {
                    Some(raw) => {
                        let hashes = raw.len() - raw.trim_start_matches('#').len();
                        (raw[hashes..].strip_prefix('"'), hashes)
                    }
                    None => (argument.strip_prefix('"'), 0),
                };
                let Some(literal) = literal else {
                    let form = argument.lines().next().unwrap_or_default();
                    let form = form.split(',').next().unwrap_or_default().trim();
                    let (_, chosen) = other_forms
                        .iter()
                        .find(|(known, _)| *known == form)
                        .unwrap_or_else(|| {
                            panic!(
                                "unrecognised first argument {form:?} in {}; list the codes it can choose in this test",
                                file.display()
                            )
                        });
                    codes.extend(chosen.iter().map(|code| (*code).to_owned()));
                    continue;
                };
                let end = format!("\"{}", "#".repeat(hashes));
                let code = &literal[..literal.find(&end).unwrap()];
                assert!(
                    !code.is_empty()
                        && code
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                    "unexpected code {code:?} in {}",
                    file.display()
                );
                codes.insert(code.to_owned());
            }
        }
        codes.extend(RUNTIME_CODES.map(str::to_owned));
        // A scan that stopped finding calls would otherwise pass.
        for known in [
            "job_not_found",
            "outcome_unknown",
            "jobs_unavailable",
            "busy",
        ] {
            assert!(codes.contains(known), "the scan missed {known}: {codes:?}");
        }
        for code in &codes {
            assert_eq!(foreground_code(Some(code)), code, "{code} becomes failed");
        }
    }

    /// A well-formed photograph job identifier.
    const JOB_ID: &str = "0123456789abcdef0123456789abcdef";

    /// A stand-in worker that refuses photograph job status requests with
    /// `status` and cancel requests with `cancel`, as the photograph worker
    /// does. Like the worker, it refuses any other job ID with `validation`,
    /// and it serves no other route.
    async fn refusing_endpoint(status: &'static str, cancel: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let refuse = |code: &'static str| {
            move |axum::Json(request): axum::Json<Value>| async move {
                let code = if request["job_id"] == JOB_ID {
                    code
                } else {
                    "validation"
                };
                (
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"code": code, "message": format!("refused with {code}")}).to_string(),
                )
            }
        };
        let app = axum::Router::new()
            .route("/photo/jobs/status", axum::routing::post(refuse(status)))
            .route("/photo/jobs/cancel", axum::routing::post(refuse(cancel)));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        endpoint
    }

    #[tokio::test]
    async fn photograph_job_refusals_keep_the_workers_code() {
        let request = PhotoJobRequest {
            job_id: JOB_ID.into(),
            detail: false,
        };
        // Each route refuses with its own code, so a request sent to the
        // wrong route fails the test.
        let worker = client(&refusing_endpoint("job_not_found", "outcome_unknown").await);
        let error = worker.photo_job_status(&request).await.unwrap_err();
        assert_eq!(error.code(), "job_not_found");
        assert_eq!(worker_message(&error), "refused with job_not_found");
        let error = worker.cancel_photo_job(&request).await.unwrap_err();
        assert_eq!(error.code(), "outcome_unknown");
        // The worker's own message, not the server's lost-connection advice.
        assert_eq!(worker_message(&error), "refused with outcome_unknown");

        let worker = client(&refusing_endpoint("busy", "job_not_found").await);
        let error = worker.cancel_photo_job(&request).await.unwrap_err();
        assert_eq!(error.code(), "job_not_found");
    }

    #[tokio::test]
    async fn object_failures_keep_their_cause() {
        let (root, worker) = worker(Duration::from_secs(60));
        let error = worker
            .generate_object(object_request("blank.png"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "no_shape");
        assert_eq!(
            worker_message(&error),
            "no subject was found in the photograph"
        );
        assert!(!root.path().join("workspace/objects/figure.stl").exists());
        std::fs::remove_dir(&worker.config.object_model).unwrap();
        assert_eq!(
            worker.missing_object_files().await.unwrap(),
            ["pipeline.json"]
        );
    }

    #[test]
    fn object_requests_are_checked_before_any_work() {
        assert!(object_request("a.jpg").validate().is_ok());
        for (request, message) in [
            (object_request("a.gif"), "not a .jpg"),
            (
                ObjectRequest {
                    mesh_path: "figure.obj".into(),
                    ..object_request("a.jpg")
                },
                "mesh_path must end in .stl",
            ),
            (
                ObjectRequest {
                    resolution: Some(768),
                    ..object_request("a.jpg")
                },
                "resolution must be 512, 1024 or 1536",
            ),
            (
                ObjectRequest {
                    steps: Some(0),
                    ..object_request("a.jpg")
                },
                "steps must be between 1 and 50",
            ),
            (
                ObjectRequest {
                    seed: Some(u32::MAX),
                    ..object_request("a.jpg")
                },
                "seed must be at most",
            ),
            (
                ObjectRequest {
                    fov_degrees: Some(120.0),
                    ..object_request("a.jpg")
                },
                "fov_degrees must be between 5 and 90",
            ),
            (
                ObjectRequest {
                    size_mm: Some(f64::NAN),
                    ..object_request("a.jpg")
                },
                "size_mm must be between 5 and 2000",
            ),
            (
                ObjectRequest {
                    target_triangles: Some(5_000_000),
                    ..object_request("a.jpg")
                },
                "target_triangles must be between 10000 and 4000000",
            ),
        ] {
            let error = request.validate().unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn depth_requests_are_checked_before_any_work() {
        assert!(depth_request("a.jpg", Some("n.png")).validate().is_ok());
        for (request, message) in [
            (depth_request("a.gif", None), "not a .jpg"),
            (
                DepthRequest {
                    depth_path: "d.tif".into(),
                    ..depth_request("a.jpg", None)
                },
                "depth_path must end in .png",
            ),
            (
                depth_request("a.jpg", Some("n.jpg")),
                "normals_path must end in .png",
            ),
            (
                depth_request("a.jpg", Some("relief/depth.png")),
                "must differ",
            ),
            (
                DepthRequest {
                    max_side: Some(4096),
                    ..depth_request("a.jpg", None)
                },
                "between 256 and 2048",
            ),
        ] {
            let error = request.validate().unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
        }
    }

    #[tokio::test]
    async fn photographs_are_snapshotted_and_the_map_is_committed() {
        let (root, worker) = worker(Duration::from_secs(60));
        assert!(worker.missing_checkpoints().await.unwrap().is_empty());
        let result = worker
            .reconstruct(request(&["face.jpg", "side.png"], "detail/map.png"))
            .await
            .unwrap();
        assert_eq!(result["images"], 2);
        assert_eq!(result["device"], "auto");
        assert_eq!(result["displacement"]["artifact"]["path"], "detail/map.png");
        assert!(root.path().join("workspace/detail/map.png").is_file());
        // The digests identify the bytes the runtime was given.
        let digests: Vec<String> = ["face.jpg", "side.png"]
            .iter()
            .map(|name| file_digest(&root.path().join("workspace").join(name)).unwrap())
            .collect();
        assert_eq!(result["image_sha256"], json!(digests));
        // An existing map is kept unless overwrite is requested.
        let repeat = worker
            .reconstruct(request(&["face.jpg"], "detail/map.png"))
            .await;
        assert_eq!(repeat.unwrap_err().code(), "already_exists");
        let mut overwrite = request(&["face.jpg"], "detail/map.png");
        overwrite.overwrite = true;
        assert!(worker.reconstruct(overwrite).await.is_ok());
    }

    #[tokio::test]
    async fn the_primary_photograph_is_passed_to_the_runtime() {
        let (_root, worker) = worker(Duration::from_secs(60));
        for (primary, expected) in [
            (None, json!("absent")),
            (Some(PrimaryImage::Index(1)), json!(1)),
            (
                Some(PrimaryImage::Rule(PrimaryRule::MostFrontal)),
                json!("most_frontal"),
            ),
        ] {
            let mut asked = request(&["face.jpg", "side.png"], "map.png");
            asked.primary_image = primary;
            asked.overwrite = true;
            let result = worker.reconstruct(asked).await.unwrap();
            assert_eq!(result["primary"], expected);
        }
        let mut outside = request(&["face.jpg", "side.png"], "map.png");
        outside.primary_image = Some(PrimaryImage::Index(2));
        let error = worker.reconstruct(outside).await.unwrap_err();
        assert!(
            error.to_string().contains("not one of the 2 images"),
            "{error}"
        );
        // The wire form is a number or the rule's name.
        let parsed: ReconRequest = serde_json::from_value(json!({
            "images": ["a.jpg"], "displacement_path": "d.png", "primary_image": "most_frontal"
        }))
        .unwrap();
        assert_eq!(
            parsed.primary_image,
            Some(PrimaryImage::Rule(PrimaryRule::MostFrontal))
        );
        assert!(
            serde_json::from_value::<ReconRequest>(json!({
                "images": ["a.jpg"], "displacement_path": "d.png", "primary_image": "first"
            }))
            .is_err()
        );
    }

    #[tokio::test]
    async fn an_answer_is_kept_when_a_helper_holds_the_error_output_open() {
        let (_root, worker) = worker(Duration::from_secs(5));
        let started = std::time::Instant::now();
        let result = worker
            .reconstruct(request(&["lingering.jpg"], "g.png"))
            .await
            .unwrap();
        assert_eq!(result["images"], 1);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_runtime_with_too_long_an_answer_stops() {
        let (_root, worker) = worker(Duration::from_secs(20));
        let error = worker
            .reconstruct(request(&["endless.jpg"], "g.png"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "failed");
    }

    #[tokio::test]
    async fn failures_are_reported_with_their_cause() {
        let (_root, worker) = worker(Duration::from_secs(2));
        let code = |result: Result<Value, ToolError>| result.unwrap_err().code();
        assert_eq!(
            code(worker.reconstruct(request(&["noface.jpg"], "a.png")).await),
            "no_face"
        );
        // A runtime that stops without an answer reports how it ended and
        // the end of its error output; only a kill or a memory error is a
        // resource limit.
        let crash = worker
            .reconstruct(request(&["crash.jpg"], "b.png"))
            .await
            .unwrap_err();
        assert_eq!(crash.code(), "failed");
        let message = worker_message(&crash);
        assert!(message.contains("exited with status 1"), "{message}");
        assert!(message.contains("could not be decoded"), "{message}");
        let killed = worker
            .reconstruct(request(&["killed.jpg"], "e.png"))
            .await
            .unwrap_err();
        assert_eq!(killed.code(), "resource_limit");
        let message = worker_message(&killed);
        assert!(message.contains("signal 9 (SIGKILL)"), "{message}");
        assert!(message.contains("no error output"), "{message}");
        // A partial answer does not hide how the runtime ended.
        let killed = worker
            .reconstruct(request(&["killed-answer.jpg"], "h.png"))
            .await
            .unwrap_err();
        assert_eq!(killed.code(), "resource_limit");
        assert!(worker_message(&killed).contains("signal 9 (SIGKILL)"));
        let memory = worker
            .reconstruct(request(&["memory.jpg"], "f.png"))
            .await
            .unwrap_err();
        assert_eq!(memory.code(), "resource_limit");
        assert!(worker_message(&memory).contains("MemoryError"));
        let worded = worker
            .reconstruct(request(&["memory-worded.jpg"], "i.png"))
            .await
            .unwrap_err();
        assert_eq!(worded.code(), "resource_limit");
        assert_eq!(
            code(worker.reconstruct(request(&["absent.jpg"], "c.png")).await),
            "not_found"
        );
        let started = std::time::Instant::now();
        assert_eq!(
            code(worker.reconstruct(request(&["slow.jpg"], "d.png")).await),
            "timeout"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_memory_error_after_a_long_error_output_is_a_resource_limit() {
        use std::os::unix::process::ExitStatusExt;
        let file = tempfile::NamedTempFile::new().unwrap();
        let end = b"\nMemoryError\n";
        let limit = crate::limits::limits().tool_log_bytes as usize;
        let mut output = vec![b'x'; limit];
        output.extend_from_slice(end);
        std::fs::write(file.path(), output).unwrap();
        let errors = log_error_output("the model", file.path()).await;
        let notice = format!("[{} earlier bytes were not kept", end.len());
        assert!(errors.starts_with(&notice), "{}", &errors[..100]);
        assert!(errors.ends_with("\nMemoryError\n"));
        let status = std::process::ExitStatus::from_raw(1 << 8);
        let error = stopped_without_answer("the model", status, &errors);
        assert_eq!(error.code(), "resource_limit");
    }

    #[tokio::test]
    async fn one_reconstruction_runs_at_a_time() {
        let (_root, worker) = worker(Duration::from_secs(60));
        let _permit = worker.admission.try_acquire().unwrap();
        let busy = worker.reconstruct(request(&["face.jpg"], "e.png")).await;
        assert_eq!(busy.unwrap_err().code(), "busy");
    }

    fn request(images: &[&str], displacement: &str) -> ReconRequest {
        ReconRequest {
            images: images.iter().map(|image| (*image).to_owned()).collect(),
            primary_image: None,
            displacement_path: displacement.into(),
            overwrite: false,
            texture_path: None,
            scalp: None,
            hair_colour: None,
            lighting: None,
            texture_size: None,
            eyes: None,
            iris_colour: None,
            sclera_colour: None,
            fit_path: None,
            neck_tilt: None,
            neck_turn: None,
        }
    }

    #[test]
    fn options_the_server_applies_stay_with_the_server() {
        let request = ReconRequest {
            neck_tilt: Some(0.5),
            neck_turn: Some(1.0),
            texture_path: Some("colour.png".into()),
            texture_size: Some(2048),
            eyes: Some(EyeChoice::Painted),
            iris_colour: Some([1, 2, 3]),
            sclera_colour: Some([4, 5, 6]),
            fit_path: Some("fit.png".into()),
            ..request(&["a.jpg"], "map.png")
        };
        let sent = serde_json::to_value(request.for_worker()).unwrap();
        for name in [
            "fit_path",
            "neck_tilt",
            "neck_turn",
            "texture_size",
            "eyes",
            "iris_colour",
            "sclera_colour",
        ] {
            assert!(sent.get(name).is_none(), "{name}: {sent}");
        }
        assert_eq!(sent["texture_path"], "colour.png");
    }

    #[test]
    fn colour_map_options_are_checked() {
        let textured = ReconRequest {
            texture_path: Some("colour.png".into()),
            ..request(&["a.jpg"], "map.png")
        };
        for size in TEXTURE_SIZES {
            let sized = ReconRequest {
                texture_size: Some(size),
                ..textured.clone()
            };
            assert!(sized.validate().is_ok());
        }
        let painted = ReconRequest {
            eyes: Some(EyeChoice::Painted),
            iris_colour: Some([1, 2, 3]),
            sclera_colour: Some([4, 5, 6]),
            ..textured.clone()
        };
        assert!(painted.validate().is_ok());
        for (refused, message) in [
            (
                ReconRequest {
                    texture_size: Some(4096),
                    ..textured.clone()
                },
                "512, 1024 or 2048",
            ),
            (
                ReconRequest {
                    texture_path: None,
                    texture_size: Some(1024),
                    ..textured.clone()
                },
                "need texture_path",
            ),
            (
                ReconRequest {
                    texture_path: None,
                    eyes: Some(EyeChoice::Photo),
                    ..textured.clone()
                },
                "need texture_path",
            ),
            (
                ReconRequest {
                    iris_colour: Some([1, 2, 3]),
                    ..textured.clone()
                },
                "eyes painted",
            ),
            (
                ReconRequest {
                    eyes: Some(EyeChoice::Photo),
                    sclera_colour: Some([1, 2, 3]),
                    ..textured.clone()
                },
                "eyes painted",
            ),
        ] {
            let error = refused.validate().unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn requests_name_photographs_and_a_png_map() {
        assert!(request(&["a.jpg", "b.png"], "map.png").validate().is_ok());
        assert!(request(&[], "map.png").validate().is_err());
        assert!(request(&["a.gif"], "map.png").validate().is_err());
        assert!(request(&["a.jpg"], "map.tif").validate().is_err());
        let many: Vec<String> = (0..=MAX_IMAGES)
            .map(|index| format!("{index}.jpg"))
            .collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(request(&many, "map.png").validate().is_err());
        let with_texture = |texture: &str| ReconRequest {
            texture_path: Some(texture.into()),
            ..request(&["a.jpg"], "map.png")
        };
        assert!(with_texture("colour.png").validate().is_ok());
        assert!(with_texture("colour.jpg").validate().is_err());
        assert!(with_texture("map.png").validate().is_err());
        let coloured =
            |scalp: Option<ScalpChoice>, hair: Option<[u8; 3]>, texture: bool| ReconRequest {
                scalp,
                hair_colour: hair,
                texture_path: texture.then(|| "colour.png".into()),
                ..request(&["a.jpg"], "map.png")
            };
        assert!(
            coloured(Some(ScalpChoice::Skin), None, true)
                .validate()
                .is_ok()
        );
        assert!(coloured(None, Some([1, 2, 3]), true).validate().is_ok());
        assert!(
            coloured(Some(ScalpChoice::Hair), Some([1, 2, 3]), true)
                .validate()
                .is_ok()
        );
        for (scalp, hair, texture, message) in [
            (Some(ScalpChoice::Photo), None, false, "need texture_path"),
            (None, Some([1, 2, 3]), false, "need texture_path"),
            (
                Some(ScalpChoice::Skin),
                Some([1, 2, 3]),
                true,
                "needs scalp hair",
            ),
        ] {
            let error = coloured(scalp, hair, texture).validate().unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
        let unlit = ReconRequest {
            lighting: Some(LightingChoice::Keep),
            ..request(&["a.jpg"], "map.png")
        };
        assert!(
            unlit
                .validate()
                .unwrap_err()
                .to_string()
                .contains("need texture_path")
        );
    }
}

/// How often the server asks the worker whether it can reconstruct.
const READINESS_INTERVAL: Duration = Duration::from_secs(30);
/// The worker enforces its own deadline; this only bounds a lost connection.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3660);

/// What is known about the photograph worker's retained job history. The
/// worker reports `Retained`, `Empty` or `Unreadable`; the server adds
/// `Unreachable` when the worker gave no readiness answer and
/// `NotConfigured` when no photograph worker is configured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PhotoJobHistory {
    /// At least one retained job can be inspected.
    Retained,
    /// The history was read and holds no jobs.
    Empty,
    /// The history exists but could not be opened or read.
    Unreadable,
    /// The worker did not give a readiness answer, so the history is unknown.
    /// Only the server records this; a worker answer cannot carry it.
    #[serde(skip_deserializing)]
    Unreachable,
    /// No photograph worker is configured. Only the server records this; a
    /// worker answer cannot carry it.
    #[default]
    #[serde(skip_deserializing)]
    NotConfigured,
}

impl PhotoJobHistory {
    /// The `photo_jobs` section of the `status` tool: `available` is true
    /// when retained jobs can be inspected, false when there are none, and
    /// null with a `reason` when that cannot be determined.
    pub fn report(self) -> Value {
        let unknown = |reason: &str| json!({"available": null, "reason": reason});
        let mut report = match self {
            Self::Retained => json!({"available": true}),
            Self::Empty => json!({"available": false}),
            Self::Unreadable => unknown("history_unreadable"),
            Self::Unreachable => unknown("worker_unreachable"),
            Self::NotConfigured => unknown("not_configured"),
        };
        report["configured"] = json!(self != Self::NotConfigured);
        report
    }
}

/// Which of the photograph worker's jobs it last reported it can run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Readiness {
    /// CPU filament planning is installed and retained jobs are available.
    #[serde(default)]
    pub image_to_3d: bool,
    /// Every reconstruction checkpoint is present.
    pub reconstruct: bool,
    /// The converted Marigold V2 model is present.
    pub depth: bool,
    /// Every Pixal3D model file is present.
    #[serde(default)]
    pub object: bool,
    /// TRELLIS.2 is configured with persistent model and scratch directories;
    /// model data can be downloaded on first use.
    #[serde(default)]
    pub trellis2: bool,
    /// State of the most recent verification attempt; inference checks every
    /// model byte again before use.
    #[serde(default)]
    pub trellis2_preparation: Option<PreparationStatus>,
    /// Where the worker is configured to run models: `cuda`, `cpu` or
    /// `auto`; absent until it answers.
    #[serde(default)]
    pub device: Option<String>,
    /// Whether retained photograph jobs can be inspected; they remain
    /// queryable even if model mounts change. Required: an answer without it
    /// is unreadable, not a sign that no worker is configured.
    pub photo_jobs: PhotoJobHistory,
    /// How far each geometry model is prepared; absent when the models are
    /// not configured or their check failed.
    #[serde(default)]
    pub geometry: Option<GeometryReadiness>,
}

impl Readiness {
    /// The server's view before, or without, a readiness answer: no job can
    /// run and the retained job history is unknown.
    fn unanswered() -> Self {
        Self {
            photo_jobs: PhotoJobHistory::Unreachable,
            ..Self::default()
        }
    }
}

/// The server's view of the reconstruction worker.
#[derive(Debug)]
pub struct ReconClient {
    endpoint: String,
    http: reqwest::Client,
    /// The worker's last readiness answer; subscribers hear each change.
    ready: tokio::sync::watch::Sender<Readiness>,
    /// Building a colour map holds a photograph, its depth buffer and the map
    /// in the server's memory, so the server builds one at a time.
    colour_maps: Arc<Semaphore>,
}

impl ReconClient {
    /// A client for `PRINTABLE_RECON_ENDPOINT`, or `None` when it is unset.
    pub fn configure(get: &impl Fn(&str) -> Option<String>) -> Result<Option<Arc<Self>>, String> {
        let Some(endpoint) =
            get("PRINTABLE_RECON_ENDPOINT").filter(|value| !value.trim().is_empty())
        else {
            return Ok(None);
        };
        let url = reqwest::Url::parse(endpoint.trim())
            .map_err(|error| format!("PRINTABLE_RECON_ENDPOINT must be an http URL: {error}"))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err("PRINTABLE_RECON_ENDPOINT must be an http URL".into());
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|error| format!("cannot initialize the reconstruction client: {error}"))?;
        Ok(Some(Arc::new(Self {
            endpoint: endpoint.trim().trim_end_matches('/').to_owned(),
            http,
            ready: tokio::sync::watch::Sender::new(Readiness::unanswered()),
            colour_maps: Arc::new(Semaphore::new(1)),
        })))
    }

    /// Whether the worker last reported every reconstruction checkpoint
    /// present.
    pub fn can_reconstruct(&self) -> bool {
        self.ready.borrow().reconstruct
    }

    /// Whether the worker last reported the depth model present.
    pub fn can_estimate_depth(&self) -> bool {
        self.ready.borrow().depth
    }

    /// Whether the worker can serve an object generator, including one whose
    /// model data will be downloaded on first use.
    pub fn can_generate_objects(&self) -> bool {
        let ready = self.ready.borrow();
        ready.object || ready.trellis2
    }

    /// Where the worker last reported it runs models.
    pub fn device(&self) -> Option<String> {
        self.ready.borrow().device.clone()
    }

    pub fn object_models(&self) -> Vec<ObjectModel> {
        let ready = self.ready.borrow();
        let mut models = Vec::new();
        if ready.object {
            models.push(ObjectModel::Pixal3d);
        }
        if ready.trellis2 {
            models.push(ObjectModel::Trellis2);
        }
        models
    }

    pub fn trellis_preparation(&self) -> Option<PreparationStatus> {
        self.ready.borrow().trellis2_preparation
    }

    pub fn geometry(&self) -> Option<GeometryReadiness> {
        self.ready.borrow().geometry.clone()
    }

    /// Whether the worker last reported configured geometry models; a model
    /// that is not yet prepared is prepared inside the analysis job.
    pub fn can_analyze(&self) -> bool {
        self.ready.borrow().geometry.is_some()
    }

    /// What the worker last reported about its retained job history.
    pub fn photo_job_history(&self) -> PhotoJobHistory {
        self.ready.borrow().photo_jobs
    }

    /// Permission to build a colour map, or a busy error while another is
    /// being built.
    pub fn colour_map_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit, ToolError> {
        Arc::clone(&self.colour_maps)
            .try_acquire_owned()
            .map_err(|_| {
                reconstruction_error("busy", "another colour map is being made; retry shortly")
            })
    }

    /// A receiver that wakes whenever readiness changes.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Readiness> {
        self.ready.subscribe()
    }

    /// Ask the worker now and remember the answer.
    pub async fn refresh(&self) -> Readiness {
        #[derive(Deserialize)]
        struct Answer {
            capabilities: Readiness,
        }
        let asked = async {
            let response = self
                .http
                .get(format!("{}/readyz", self.endpoint))
                .timeout(READINESS_TIMEOUT)
                .send()
                .await?;
            let (status, body) = (response.status(), response.text().await?);
            // Only a ready answer or a not-ready answer carries capabilities.
            if !status.is_success() && status != reqwest::StatusCode::SERVICE_UNAVAILABLE {
                anyhow::bail!("HTTP {status}: {body}");
            }
            let answer = serde_json::from_str::<Answer>(&body)
                .map_err(|error| anyhow::anyhow!("HTTP {status}: {error}: {body}"))?;
            Ok((status, body, answer.capabilities))
        };
        let (ready, answer) = match asked.await {
            Ok((status, body, capabilities)) if status.is_success() => (capabilities, body),
            // A worker that is not ready runs no jobs, but its answer still
            // says whether its job history exists.
            Ok((_, body, capabilities)) => (
                Readiness {
                    photo_jobs: capabilities.photo_jobs,
                    device: capabilities.device,
                    ..Readiness::unanswered()
                },
                body,
            ),
            Err(error) => (Readiness::unanswered(), format!("{error:#}")),
        };
        let changed = self.ready.send_if_modified(|current| {
            let changed = *current != ready;
            if changed {
                *current = ready.clone();
            }
            changed
        });
        if changed {
            tracing::info!(
                reconstruct = ready.reconstruct,
                depth = ready.depth,
                object = ready.object,
                trellis2 = ready.trellis2,
                photo_jobs = ?ready.photo_jobs,
                answer,
                "photograph worker availability changed"
            );
        }
        ready
    }

    /// Keep the readiness answer current until `cancel` fires.
    pub fn watch(self: Arc<Self>, cancel: tokio_util::sync::CancellationToken) {
        tokio::spawn(async move {
            loop {
                self.refresh().await;
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(READINESS_INTERVAL) => {}
                }
            }
        });
    }

    pub async fn reconstruct(&self, request: &ReconRequest) -> Result<Value, ToolError> {
        request.validate()?;
        self.post(
            "reconstruct",
            &request.for_worker(),
            "check displacement_path before retrying, because the map may have been written",
        )
        .await
    }

    pub async fn estimate_depth(&self, request: &DepthRequest) -> Result<Value, ToolError> {
        request.validate()?;
        self.post(
            "depth",
            request,
            "check depth_path before retrying, because the map may have been written",
        )
        .await
    }

    pub async fn generate_object(&self, request: &ObjectRequest) -> Result<Value, ToolError> {
        request.validate()?;
        self.post(
            "object",
            request,
            "list photograph jobs and inspect mesh_path before retrying, because the request may have been retained or the mesh written",
        )
        .await
    }

    pub async fn analyze(&self, request: &AnalyzeRequest) -> Result<Value, ToolError> {
        request.validate()?;
        self.post(
            "photo/analyze",
            request,
            "list photograph jobs before retrying, because the request may have been retained",
        )
        .await
    }

    pub async fn photo_job_status(&self, request: &PhotoJobRequest) -> Result<Value, ToolError> {
        self.post(
            "photo/jobs/status",
            request,
            "retry the status query to inspect the retained job",
        )
        .await
    }

    pub async fn list_photo_jobs(&self, request: &PhotoJobListRequest) -> Result<Value, ToolError> {
        self.post(
            "photo/jobs/list",
            request,
            "retry the list query to inspect retained jobs",
        )
        .await
    }

    pub async fn cancel_photo_job(&self, request: &PhotoJobRequest) -> Result<Value, ToolError> {
        self.post(
            "photo/jobs/cancel",
            request,
            "inspect the retained job before requesting cancellation again",
        )
        .await
    }

    /// Send one job to the worker. A request the worker may have received
    /// but whose answer was lost has an unknown outcome; `advice` tells the
    /// caller what to inspect before retrying.
    async fn post(
        &self,
        route: &str,
        body: &impl Serialize,
        advice: &str,
    ) -> Result<Value, ToolError> {
        let response = self
            .http
            .post(format!("{}/{route}", self.endpoint))
            .timeout(REQUEST_TIMEOUT)
            .json(body)
            .send()
            .await
            .map_err(|error| {
                reconstruction_error(
                    "outcome_unknown",
                    format!(
                        "the photograph worker could not be reached or the connection was lost; {advice}: {:#}",
                        anyhow::anyhow!(error)
                    ),
                )
            })?;
        let status = response.status();
        let body = response.bytes().await.map_err(|error| {
            reconstruction_error(
                "outcome_unknown",
                format!(
                    "the photograph worker's answer was interrupted; {advice}: {:#}",
                    anyhow::anyhow!(error)
                ),
            )
        })?;
        let value: Value = serde_json::from_slice(&body).map_err(|error| {
            reconstruction_error(
                "protocol",
                format!(
                    "the photograph worker returned HTTP {status} without a readable answer ({error}): {}",
                    String::from_utf8_lossy(&body)
                ),
            )
        })?;
        if status.is_success() {
            return Ok(value);
        }
        let code = foreground_code(value.get("code").and_then(Value::as_str));
        let message = value.get("message").and_then(Value::as_str).map_or_else(
            || format!("the photograph worker refused the request with HTTP {status}: {value}"),
            str::to_owned,
        );
        Err(reconstruction_error(code, message))
    }
}
