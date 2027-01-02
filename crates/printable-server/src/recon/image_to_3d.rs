//! Plan layered colour prints on the CPU and optionally prepare them with Printable’s slicer.
//! The planner only reads snapshots and writes to its private working directory.

use super::*;
use crate::{
    projects,
    slicing::{self, SliceHandle, SliceRequest, setup::BuildPlate},
};
use photo_jobs::JobInput;
use std::collections::HashSet;

/// How long a detailed picture takes depends on the picture and the machine,
/// so only cancelling stops a job. Requests need a number: one century.
const UNTIL_CANCELLED: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Spool {
    /// Unique label. Without color, a Bambu Lab filament name or code.
    #[schemars(length(min = 1, max = 80))]
    name: String,
    /// #RRGGBB, or the eight digits a printer reports.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = "^#?[0-9a-fA-F]{6}([0-9a-fA-F]{2})?$"))]
    color: Option<String>,
    /// As the printer reports it, with color.
    #[serde(skip_serializing_if = "Option::is_none")]
    filament_id: Option<String>,
    /// Transmission distance in millimetres.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 100.0), extend("exclusiveMinimum" = 0.0))]
    td: Option<f64>,
    /// Your own fitted red, green and blue values.
    #[serde(skip_serializing_if = "Option::is_none")]
    measured: Option<Measured>,
    /// Fixed 3MF filament position, one-based.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 64))]
    slot: Option<u8>,
    /// Reported global tray ID for the loading guide.
    #[serde(skip_serializing_if = "Option::is_none")]
    mapping_id: Option<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Measured {
    /// Linear RGB of a solid block, 0 to 1.
    solid: [f64; 3],
    /// Absorption per millimetre.
    absorption: [f64; 3],
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum FilamentSet {
    Table,
    Measured,
    Cmykw,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ColorModel {
    #[default]
    Auto,
    Td,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "UPPERCASE")]
enum Material {
    #[default]
    Pla,
    Petg,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
enum Printer {
    A1,
    #[serde(rename = "A1 mini")]
    A1Mini,
    P1P,
    P1S,
    P2S,
    #[serde(rename = "X1 Carbon")]
    X1Carbon,
    X1E,
    H2S,
    H2D,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Quality {
    Fast,
    #[default]
    Standard,
    High,
}

fn nozzle() -> f64 {
    0.4
}
fn layer() -> f64 {
    0.04
}
fn swaps() -> Option<u32> {
    Some(12)
}
fn plans() -> u32 {
    1
}
fn height() -> f64 {
    2.6
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageTo3dRequest {
    /// Workspace JPEG, PNG or WebP artwork.
    pub image: String,
    /// Existing Printable project for the generated files.
    pub project_id: String,
    /// New project-relative directory for model.3mf, preview.png, report.json and plan.zip.
    pub output_dir: String,
    printer: Printer,
    /// Long side in millimetres, subject to the printer's usable area.
    #[schemars(range(max = 350), extend("exclusiveMinimum" = 0))]
    size_mm: f64,
    /// Nozzle diameter in millimetres, 0.4 or 0.2.
    #[serde(default = "nozzle")]
    nozzle_diameter: f64,
    /// Thinnest layer in millimetres. Layers are thicker where colours allow.
    #[serde(default = "layer")]
    #[schemars(extend("exclusiveMinimum" = 0))]
    layer_height: f64,
    #[serde(default)]
    material: Material,
    /// Candidate spools of the chosen material.
    #[serde(skip_serializing_if = "Option::is_none")]
    filaments: Option<Vec<Spool>>,
    /// Candidates instead of filaments: the whole table (default), measured ones, or cyan, magenta, yellow, black and white.
    #[serde(skip_serializing_if = "Option::is_none")]
    filament_set: Option<FilamentSet>,
    /// Names or codes every plan must use.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    require: Vec<String>,
    /// Names, codes or product lines no plan may use.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    exclude: Vec<String>,
    /// Default no limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    max_colors: Option<u32>,
    /// Greatest print height in millimetres.
    #[serde(default = "height")]
    #[schemars(extend("exclusiveMinimum" = 0))]
    max_height_mm: f64,
    /// Filament changes. null for no limit.
    #[serde(default = "swaps")]
    max_swaps: Option<u32>,
    /// How many clearly different plans to return, best first.
    #[serde(default = "plans")]
    #[schemars(range(min = 1))]
    plans: u32,
    #[serde(default)]
    quality: Quality,
    /// td ignores measured filament values.
    #[serde(default)]
    color_model: ColorModel,
    /// Installed surface for optional slicing and verification.
    #[serde(skip_serializing_if = "Option::is_none")]
    build_plate: Option<BuildPlate>,
}

impl ImageTo3dRequest {
    pub(crate) fn validate(&self) -> Result<(), ToolError> {
        let invalid = |message: &str| ToolError::Validation(message.into());
        if !IMAGE_SUFFIXES
            .iter()
            .any(|suffix| self.image.ends_with(suffix))
        {
            return Err(invalid("image must be a JPEG, PNG or WebP workspace file"));
        }
        if !(self.size_mm > 0.0 && self.size_mm <= 350.0)
            || ![0.2, 0.4].contains(&self.nozzle_diameter)
            || !(self.layer_height > 0.0 && self.max_height_mm > 0.0)
        {
            return Err(invalid(
                "use a long side above 0 and up to 350 mm, a 0.2 or 0.4 mm nozzle and a layer_height and max_height_mm above 0",
            ));
        }
        if self.max_colors == Some(0) || self.plans == 0 {
            return Err(invalid("max_colors and plans must be at least 1"));
        }
        if self.filament_set.is_some() && self.filaments.is_some() {
            return Err(invalid("give either filaments or filament_set"));
        }
        if self.filaments.as_ref().is_some_and(Vec::is_empty) {
            return Err(invalid(
                "filaments is empty. List at least one spool, or leave it out to choose from the whole table",
            ));
        }
        validate_spools(self.filaments.iter().flatten())
    }

    fn destination(&self, workspace: &Workspace) -> Result<String, ToolError> {
        let path = projects::resolve(
            workspace,
            &self.project_id,
            &format!("{}/model.3mf", self.output_dir),
        )?;
        Ok(path
            .strip_suffix("/model.3mf")
            .expect("resolved model path")
            .to_owned())
    }
}

fn is_color(text: &str) -> bool {
    let hex = text.strip_prefix('#').unwrap_or(text);
    [6, 8].contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_spools<'a>(spools: impl Iterator<Item = &'a Spool>) -> Result<(), ToolError> {
    let invalid = |message: &str| ToolError::Validation(message.into());
    let mut names = HashSet::new();
    let mut slots = HashSet::new();
    let mut trays = HashSet::new();
    for spool in spools {
        if spool.name.trim().is_empty()
            || spool.name.chars().count() > 80
            || spool.name.chars().any(char::is_control)
            || !names.insert(spool.name.trim())
            || spool
                .slot
                .is_some_and(|slot| !(1..=64).contains(&slot) || !slots.insert(slot))
            || spool.mapping_id.is_some_and(|tray| !trays.insert(tray))
        {
            return Err(invalid(
                "give every spool a unique name of 1 to 80 characters and use each fixed slot (1 to 64) and tray ID only once",
            ));
        }
        if spool.color.as_ref().is_some_and(|color| !is_color(color))
            || spool.td.is_some_and(|td| !(td > 0.0 && td <= 100.0))
        {
            return Err(invalid(
                "give color as #RRGGBB or RRGGBBAA and td as a positive distance up to 100 mm",
            ));
        }
        if spool.measured.as_ref().is_some_and(|m| {
            m.solid.iter().any(|c| !(0.0..=1.0).contains(c))
                || m.absorption.iter().any(|k| *k < 0.0)
        }) {
            return Err(invalid(
                "measured needs solid values from 0 to 1 and absorption of 0 or more",
            ));
        }
    }
    Ok(())
}

fn tolerance() -> f64 {
    15.0
}

/// One change to a plan. A section is a stretch of layers with one filament,
/// numbered from 1 at the bottom after the earlier edits.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "edit", rename_all = "snake_case", deny_unknown_fields)]
enum PlanEdit {
    /// Print another filament in place of one, everywhere or in one section. Heights stay.
    Swap {
        /// Name or code. Give this or section.
        #[serde(skip_serializing_if = "Option::is_none")]
        filament: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        section: Option<u32>,
        with: Spool,
    },
    /// Move a section to another place in the order.
    Move { section: u32, to: u32 },
    /// Set thickness_mm or add_layers.
    Thickness {
        section: u32,
        /// 0 removes the section.
        #[serde(skip_serializing_if = "Option::is_none")]
        thickness_mm: Option<f64>,
        /// Layers of layer_height to add, or to remove if negative.
        #[serde(skip_serializing_if = "Option::is_none")]
        add_layers: Option<i32>,
    },
    /// Recolour part of the picture. Shading stays.
    Recolor {
        /// #RRGGBB
        color: String,
        /// Two opposite corners of a box or the corners of a polygon, as [x, y] from 0 to 1 from the top left. Default everywhere.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schemars(length(min = 2))]
        area: Option<Vec<[f64; 2]>>,
        /// Only where the picture is close to this #RRGGBB.
        #[serde(skip_serializing_if = "Option::is_none")]
        like: Option<String>,
        /// How close, in dE2000.
        #[serde(default = "tolerance")]
        tolerance: f64,
    },
    /// Plan again, keeping the given sections and filaments.
    PlanAgain {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        keep_sections: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        keep_filaments: Vec<String>,
        /// Names, codes or product lines not to use.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exclude: Vec<String>,
        /// Default as in the plan.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 1))]
        max_colors: Option<u32>,
        /// Default as in the plan.
        #[serde(skip_serializing_if = "Option::is_none")]
        max_swaps: Option<u32>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditImagePlanRequest {
    /// Workspace plan.zip from image_to_3d or an earlier edit. It stays as it is.
    pub plan: String,
    /// Existing Printable project for the generated files.
    pub project_id: String,
    /// New project-relative directory.
    pub output_dir: String,
    /// Made in order. Leave out to print the plan as it is.
    #[serde(default)]
    edits: Vec<PlanEdit>,
    /// Installed surface for optional slicing and verification.
    #[serde(skip_serializing_if = "Option::is_none")]
    build_plate: Option<BuildPlate>,
}

/// The most of `plan.json` that is read. `heights.png` has room for 65,536 layers,
/// which take about 1.2 MiB. A candidate spool takes about 0.5 KiB with every
/// field filled in and 1.4 KiB with the longest name, so the rest has room for
/// over 10,000 of those. The whole built-in filament table takes under 10 KiB.
const MAX_PLAN_JSON: u64 = 16 << 20;

/// The sections of a saved plan, as the planner reads them.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedSection {
    filament: String,
    layer_heights_mm: Vec<f64>,
}

/// `plan.json` in a plan file. Its settings are those of a request.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedPlan {
    #[serde(rename = "format")]
    _format: String,
    #[serde(rename = "version")]
    _version: u32,
    settings: serde_json::Map<String, Value>,
    print_size_mm: [f64; 2],
    sections: Vec<SavedSection>,
}

impl EditImagePlanRequest {
    pub(crate) fn validate(&self) -> Result<(), ToolError> {
        let invalid = |message: &str| ToolError::Validation(message.into());
        if !self.plan.ends_with(".zip") {
            return Err(invalid("plan must be the plan.zip of an Image to 3D plan"));
        }
        for edit in &self.edits {
            match edit {
                PlanEdit::Swap {
                    filament,
                    section,
                    with,
                } => {
                    if filament.is_some() == section.is_some() {
                        return Err(invalid("swap needs either filament or section"));
                    }
                    validate_spools(std::iter::once(with))?;
                }
                PlanEdit::Thickness {
                    thickness_mm,
                    add_layers,
                    ..
                } => {
                    if thickness_mm.is_some() == add_layers.is_some()
                        || thickness_mm.is_some_and(|mm| mm < 0.0)
                    {
                        return Err(invalid(
                            "thickness needs either thickness_mm of 0 or more, or add_layers",
                        ));
                    }
                }
                PlanEdit::Recolor {
                    color, area, like, ..
                } => {
                    if !is_color(color) || like.as_ref().is_some_and(|like| !is_color(like)) {
                        return Err(invalid("recolor needs color and like as #RRGGBB"));
                    }
                    if area.as_ref().is_some_and(|corners| {
                        corners.len() < 2
                            || corners.iter().flatten().any(|at| !(0.0..=1.0).contains(at))
                    }) {
                        return Err(invalid(
                            "area needs two or more corners as [x, y] from 0 to 1",
                        ));
                    }
                }
                PlanEdit::PlanAgain {
                    max_colors: Some(0),
                    ..
                } => return Err(invalid("max_colors must be at least 1")),
                PlanEdit::Move { .. } | PlanEdit::PlanAgain { .. } => {}
            }
        }
        Ok(())
    }

    /// Check `plan.json` and return its settings as a request, and the other
    /// fields the planner needs.
    fn open(&self, path: &Path) -> Result<(ImageTo3dRequest, Value), ToolError> {
        let invalid = |message: String| {
            ToolError::Validation(format!("{} is not a usable plan: {message}", self.plan))
        };
        let mut archive = zip::ZipArchive::new(std::fs::File::open(path)?)
            .map_err(|error| invalid(error.to_string()))?;
        let member = archive
            .by_name("plan.json")
            .map_err(|error| invalid(error.to_string()))?;
        let mut text = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(member, MAX_PLAN_JSON + 1),
            &mut text,
        )
        .map_err(|error| invalid(error.to_string()))?;
        if text.len() as u64 > MAX_PLAN_JSON {
            return Err(invalid(format!(
                "its plan.json is larger than {} MiB, which is more than any print needs",
                MAX_PLAN_JSON >> 20
            )));
        }
        let document: Value =
            serde_json::from_slice(&text).map_err(|error| invalid(error.to_string()))?;
        if document["format"] != "printable-image-plan" || document["version"] != 1 {
            return Err(invalid(
                "plan.json needs the format printable-image-plan, version 1".into(),
            ));
        }
        let mut saved: SavedPlan =
            serde_json::from_value(document).map_err(|error| invalid(error.to_string()))?;
        for (key, value) in [
            ("image", "picture.png"),
            ("project_id", &self.project_id),
            ("output_dir", &self.output_dir),
        ] {
            saved.settings.insert(key.into(), json!(value));
        }
        let mut settings: ImageTo3dRequest = serde_json::from_value(Value::Object(saved.settings))
            .map_err(|error| invalid(error.to_string()))?;
        settings
            .validate()
            .map_err(|error| invalid(error.to_string()))?;
        if settings.filaments.is_none()
            || saved.print_size_mm.iter().any(|mm| *mm <= 0.0)
            || saved.sections.is_empty()
            || saved.sections.iter().any(|section| {
                section.layer_heights_mm.is_empty()
                    || section.layer_heights_mm.iter().any(|mm| *mm <= 0.0)
            })
        {
            return Err(invalid(
                "it needs filaments, a size, and sections with layers above 0 mm".into(),
            ));
        }
        settings.build_plate = self.build_plate.or(settings.build_plate);
        Ok((
            settings,
            json!({"print_size_mm":saved.print_size_mm,"sections":saved.sections,"edits":self.edits}),
        ))
    }
}

/// Where a plan's file is, relative to the output directory.
fn within(result: &Value, name: &str) -> String {
    match result["plan"]["directory"].as_str() {
        Some(directory) if !directory.is_empty() => format!("{directory}/{name}"),
        _ => name.into(),
    }
}

impl ReconClient {
    pub fn can_plan_image(&self) -> bool {
        self.ready.borrow().image_to_3d
    }
    pub(crate) async fn image_to_3d(&self, request: &ImageTo3dRequest) -> Result<Value, ToolError> {
        self.post(
            "photo/image_to_3d",
            request,
            "list photograph jobs before retrying, because the request may have been retained",
        )
        .await
    }
    pub(crate) async fn edit_image_plan(
        &self,
        request: &EditImagePlanRequest,
    ) -> Result<Value, ToolError> {
        self.post(
            "photo/edit_image_plan",
            request,
            "list photograph jobs before retrying, because the request may have been retained",
        )
        .await
    }
}

impl ReconWorker {
    pub(super) fn image_to_3d_script(&self) -> PathBuf {
        self.config.script.with_file_name("run_image_to_3d.py")
    }

    fn require_planner(&self, slicer: bool) -> Result<(), ToolError> {
        if !self.image_to_3d_script().is_file() || (slicer && self.config.slicer_endpoint.is_none())
        {
            return Err(reconstruction_error(
                "unavailable",
                "the filament planner or requested slicer is not configured",
            ));
        }
        self.ensure_queue_space()
    }

    pub fn submit_edit_image_plan(
        self: &Arc<Self>,
        request: EditImagePlanRequest,
    ) -> Result<Value, ToolError> {
        request.validate()?;
        let snapshot = self.workspace.snapshot_artifact(&request.plan)?;
        let (settings, _) = request.open(snapshot.path())?;
        settings.destination(&self.workspace)?;
        self.require_planner(request.build_plate.is_some())?;
        self.admit(
            JobInput::EditImagePlan(request),
            snapshot.path(),
            file_digest(snapshot.path())?,
            json!({"device":"cpu"}),
        )
    }

    pub fn submit_image_to_3d(
        self: &Arc<Self>,
        request: ImageTo3dRequest,
    ) -> Result<Value, ToolError> {
        request.validate()?;
        request.destination(&self.workspace)?;
        self.require_planner(request.build_plate.is_some())?;
        let snapshot = self.workspace.snapshot_artifact(&request.image)?;
        self.admit(
            JobInput::ImageTo3d(request),
            snapshot.path(),
            file_digest(snapshot.path())?,
            json!({"device":"cpu"}),
        )
    }

    pub(super) async fn plan_image_controlled(
        &self,
        request: ImageTo3dRequest,
        control: &JobControl,
    ) -> Result<Value, ToolError> {
        let snapshot = self.workspace.snapshot_artifact(&request.image)?;
        let slice = request.build_plate;
        self.run_planner(request, snapshot.path(), json!({}), slice, control)
            .await
    }

    pub(super) async fn edit_image_plan_controlled(
        &self,
        request: EditImagePlanRequest,
        control: &JobControl,
    ) -> Result<Value, ToolError> {
        let snapshot = self.workspace.snapshot_artifact(&request.plan)?;
        let (settings, plan) = request.open(snapshot.path())?;
        self.run_planner(
            settings,
            snapshot.path(),
            plan,
            request.build_plate,
            control,
        )
        .await
    }

    /// Plan, publish and, on the plate given by `slice`, slice. `source` is
    /// the picture, or the plan file that `plan` has the other contents of.
    async fn run_planner(
        &self,
        request: ImageTo3dRequest,
        source: &Path,
        mut plan: Value,
        slice: Option<BuildPlate>,
        control: &JobControl,
    ) -> Result<Value, ToolError> {
        let staging = self.workspace.scratch(0, "image_to_3d")?;
        let mut job = serde_json::to_value(&request)?;
        if let Some(fields) = job.as_object_mut() {
            fields.remove("output_dir");
            fields.remove("project_id");
            fields.append(plan.as_object_mut().expect("plan fields"));
        }
        control.verify_input(source)?;
        job["image"] = json!(source);
        job["device"] = json!("cpu");
        if let Some(plate) = request.build_plate {
            job["temperature_key"] = json!(plate.temperature_key());
        }
        // Keep queued image jobs from racing for the single native slicer.
        let _permit = self
            .wait_for_worker(control, Phase::WaitingForWorker)
            .await?;
        control.enter(Phase::Generating)?;
        let mut plan = self
            .run_command(
                self.python_command(&self.image_to_3d_script()),
                &job,
                staging.path(),
                UNTIL_CANCELLED,
                "filament planning",
                Some(control),
            )
            .await?;
        let destination = request.destination(&self.workspace)?;
        control.enter(Phase::Publishing)?;
        if !self.workspace.create_public_directory(&destination)? {
            return Err(reconstruction_error(
                "already_exists",
                "output_dir exists, choose a new directory for a revision",
            ));
        }
        let alternatives = plan["alternatives"].take();
        if let Some(fields) = plan.as_object_mut() {
            fields.remove("alternatives");
        }
        let mut result = self.publish_plan(plan, staging.path(), &destination)?;
        let mut others = Vec::new();
        for plan in alternatives.as_array().into_iter().flatten() {
            others.push(self.publish_plan(plan.clone(), staging.path(), &destination)?);
        }
        if let Some(plate) = slice {
            self.slice_plan(&request, plate, staging.path(), &mut result, control)
                .await?;
            // The plan from measured colours is there to compare with.
            for other in others
                .iter_mut()
                .filter(|other| other["plan"]["directory"] != "measured")
            {
                self.slice_plan(&request, plate, staging.path(), other, control)
                    .await?;
            }
        }
        if !others.is_empty() {
            result["alternatives"] = json!(others);
        }
        Ok(result)
    }

    /// The best plan is in the output directory and every other one in its own subdirectory.
    fn publish_plan(
        &self,
        plan: Value,
        staging: &Path,
        destination: &str,
    ) -> Result<Value, ToolError> {
        let mut result = json!({"plan":plan,"artifacts":{}});
        for (key, name) in [
            ("project", "model.3mf"),
            ("preview", "preview.png"),
            ("report", "report.json"),
            ("plan", "plan.zip"),
            ("comparison", "comparison.png"),
        ] {
            let name = within(&result, name);
            let path = staging.join(&name);
            if key == "comparison" && !path.is_file() {
                continue; // only an edited plan has one
            }
            let meta = self.workspace.commit_generated_artifact(
                &format!("{destination}/{name}"),
                &path,
                false,
            )?;
            result["artifacts"][key] = json!(meta);
            result["artifacts"][key]["sha256"] = json!(slicing::hash_file(&path)?);
        }
        Ok(result)
    }

    async fn slice_plan(
        &self,
        request: &ImageTo3dRequest,
        plate: BuildPlate,
        staging: &Path,
        result: &mut Value,
        control: &JobControl,
    ) -> Result<(), ToolError> {
        let output = format!(
            "{}/{}",
            request.destination(&self.workspace)?,
            within(result, "slice")
        );
        control.enter(Phase::Slicing)?;
        let state = self.slice_image(request, plate, result, control).await?;
        control.enter(Phase::Verifying)?;
        let snapshot_output = |name: &str| {
            let artifact = &state["artifacts"][name];
            let snapshot = self
                .workspace
                .snapshot_artifact(&format!("{output}/{name}"))?;
            if artifact["sha256"] != slicing::hash_file(snapshot.path())? {
                return Err(reconstruction_error(
                    "input_changed",
                    "sliced artifact differs from its recorded hash",
                ));
            }
            Ok(snapshot)
        };
        let gcode = snapshot_output("plate_1.gcode")?;
        let package = snapshot_output("model.gcode.3mf")?;
        let check = json!({"project_3mf":staging.join(within(result, "model.3mf")),"gcode":gcode.path(),"package_3mf":package.path(),"plan":result["plan"]});
        let verification = self
            .run_command(
                self.python_command(&self.image_to_3d_script()),
                &check,
                staging,
                UNTIL_CANCELLED,
                "filament change verification",
                Some(control),
            )
            .await?;
        if verification["ok"] != true {
            return Err(reconstruction_error(
                "print_check_failed",
                "the filament changes could not be verified",
            ));
        }
        result["estimates"] = slicing::comparison::native_estimates(gcode.path(), || {
            if control.cancel.is_cancelled() {
                return Err(reconstruction_error("cancelled", "verification cancelled"));
            }
            Ok(())
        })?;
        result["verification"] = verification;
        result["slice"] = json!({"handle":state["slice"],"preflight":state["preflight"]["status"],"native_warnings":state["native_warnings"],"settings_substitutions":state["settings_substitutions"]});
        let package = &state["artifacts"]["model.gcode.3mf"];
        if package["artifact"]["path"] != format!("{output}/model.gcode.3mf") {
            return Err(reconstruction_error(
                "protocol",
                "slicer reported a different package path",
            ));
        }
        result["package"] = package["artifact"].clone();
        result["package"]["sha256"] = package["sha256"].clone();
        Ok(())
    }

    async fn slice_image(
        &self,
        request: &ImageTo3dRequest,
        plate: BuildPlate,
        result: &Value,
        control: &JobControl,
    ) -> Result<Value, ToolError> {
        let profiles = &result["plan"]["prepare"];
        let handle = SliceHandle {
            project_id: request.project_id.clone(),
            output_dir: format!("{}/{}", request.output_dir, within(result, "slice")),
        };
        let params = serde_json::from_value(json!({
            "printer":profiles["printer"],"process":profiles["process"],"filaments":profiles["filaments"],
            "project_id":request.project_id,"output_dir":handle.output_dir,"build_plate":plate,
            "timeout_seconds":UNTIL_CANCELLED.as_secs(),
            "clearance":{"timeout_seconds":UNTIL_CANCELLED.as_secs()},
            "source":format!("{}/{}",request.output_dir,within(result, "model.3mf"))
        }))?;
        let endpoint = self.config.slicer_endpoint.as_deref();
        let mut state = slicing::forward(endpoint, SliceRequest::Prepare(Box::new(params)))
            .await
            .map_err(|error| {
                if let ToolError::SliceRejected(message) = error {
                    return reconstruction_error("slice_rejected", message);
                }
                // The slicer can admit work before the response is lost. Report the handle
                // for reconciliation without submitting another preparation.
                reconstruction_error(
                    "outcome_unknown",
                    format!(
                        "{error}. Check slice_read status for {} before trying again",
                        handle.output_dir
                    ),
                )
            })?;
        let id = state["id"].clone();
        let mut stopping = false;
        while state["status"] == "running" {
            let next = tokio::select! {
                _=control.cancel.cancelled(), if !stopping=>{
                    stopping=true;
                    SliceRequest::Cancel(handle.clone())
                }
                _=tokio::time::sleep(Duration::from_secs(2))=>SliceRequest::Status(handle.clone())
            };
            state = slicing::forward(endpoint, next).await.map_err(|e| {
                reconstruction_error(
                    "outcome_unknown",
                    format!("{e}. Inspect the slice subdirectory before retrying"),
                )
            })?;
            if state["id"] != id {
                return Err(reconstruction_error(
                    "outcome_unknown",
                    "the retained slice identity changed",
                ));
            }
        }
        if state["status"] == "interrupted" {
            return Err(reconstruction_error(
                "outcome_unknown",
                "slicer completion is uncertain. Inspect the slice subdirectory before retrying",
            ));
        }
        if state["status"] == "cancelled" {
            return Err(reconstruction_error("cancelled", "slicing was cancelled"));
        }
        if state["status"] != "completed" {
            return Err(reconstruction_error(
                "print_check_failed",
                format!("slicing did not complete: {}", state["error"]),
            ));
        }
        if state["source_sha256"] != result["artifacts"]["project"]["sha256"] {
            return Err(reconstruction_error(
                "input_changed",
                "the slicer received a different project",
            ));
        }
        if state["final_layout"]["state"] != "passed" {
            let reason = ["source_layout", "final_layout"]
                .iter()
                .find_map(|check| state[check]["error"]["message"].as_str());
            return Err(reconstruction_error(
                "print_check_failed",
                match reason {
                    Some(reason) => {
                        format!("the slicer could not confirm the planned placement: {reason}")
                    }
                    None => "the slicer could not confirm the planned placement".into(),
                },
            ));
        }
        if !matches!(
            state["preflight"]["status"].as_str(),
            Some("modeled_checks_passed" | "unresolved")
        ) {
            return Err(reconstruction_error(
                "print_check_failed",
                "slicer checks blocked this package. Inspect the slice preflight report",
            ));
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_partial_json, method, path},
    };

    fn request() -> ImageTo3dRequest {
        let request = json!({"action":"image_to_3d","params":{
            "project_id":"part","image":"face.jpg","output_dir":"one","size_mm":40,"printer":"P1S",
            "filaments":[{"name":"Black","color":"#010203","td":1.2,"slot":1},{"name":"10603"},
             {"name":"A1","filament_id":"GFA00","color":"0086D6FF","mapping_id":0}]
        }});
        let contract = crate::resources::contracts::read(
            "printable://contracts/photo/image_to_3d",
            Default::default(),
        )
        .unwrap();
        assert_eq!(contract["output_schema_scope"], "action");
        let schema = jsonschema::validator_for(&contract["inputSchema"]).unwrap();
        schema.validate(&request).unwrap();
        let mut unlimited = request.clone();
        unlimited["params"]["max_swaps"] = Value::Null;
        schema.validate(&unlimited).unwrap();
        let call = crate::tools::workflows::resolve("photo", request).unwrap();
        assert_eq!(call.name, "printable_photo_image_to_3d");
        serde_json::from_value(call.arguments).unwrap()
    }

    fn fixture() -> (tempfile::TempDir, ReconWorker) {
        let (root, worker) = super::super::tests::worker(Duration::from_secs(20));
        projects::dispatch(
            &worker.workspace,
            projects::ProjectRequest::Create(projects::CreateParams {
                project_id: "part".into(),
                name: "Part".into(),
                description: String::new(),
                adopt_existing: false,
                collection_id: None,
            }),
        )
        .unwrap();
        std::fs::write(worker.image_to_3d_script(),r#"
from pathlib import Path
import json, sys
job = json.loads(Path(sys.argv[1]).read_text())
if "project_3mf" in job:
    assert Path(job["gcode"]).read_bytes().startswith(b"; estimated printing")
    assert Path(job["package_3mf"]).read_bytes() == b"package"
    assert Path(job["project_3mf"]).read_bytes() == b"model"
    print(json.dumps({"result": {"ok": True}}))
elif "sections" in job:
    assert Path(job["image"]).read_bytes().startswith(b"PK")
    assert job["sections"] == [{"filament": "Black", "layer_heights_mm": [0.2, 0.08]}]
    assert job["print_size_mm"] == [40, 20] and job["filaments"][0]["name"] == "Black"
    assert job["edits"] == [{"edit": "swap", "section": 1, "with": {"name": "Cyan"}}]
    for name in ("model.3mf", "preview.png", "report.json", "plan.zip", "comparison.png"):
        Path(name).write_bytes(b"{}")
    print(json.dumps({"result": {"directory": "", "alternatives": []}}))
else:
    assert Path(job["image"]).read_bytes() == b"image bytes"
    assert job["nozzle_diameter"] == 0.4 and job["layer_height"] == 0.04 and job["max_height_mm"] == 2.6
    assert job["max_swaps"] == (None if job["plans"] == 2 else 12)
    plans = []
    for directory in ["", "plan-2", "measured"] if job["plans"] == 2 else [""]:
        Path(directory).mkdir(exist_ok=True)
        Path(directory, "model.3mf").write_bytes(b"model")
        Path(directory, "preview.png").write_bytes(b"preview")
        Path(directory, "report.json").write_bytes(b"{}")
        Path(directory, "plan.zip").write_bytes(b"plan")
        plans.append({"directory":directory,"prepare":{"printer":{"name":"printer"},"process":{"name":"process"},"filaments":[{"name":"PLA"}]}})
    print(json.dumps({"result":plans[0] | {"alternatives":plans[1:]}}))
"#).unwrap();
        (root, worker)
    }

    async fn finish(worker: &Arc<ReconWorker>, request: ImageTo3dRequest) -> Value {
        let response = worker.submit_image_to_3d(request).unwrap();
        wait(worker, response).await
    }

    async fn wait(worker: &Arc<ReconWorker>, response: Value) -> Value {
        let validate = |tool: &str, value: &Value| {
            let schema = Value::Object(crate::tools::output::schema(tool).as_ref().clone());
            jsonschema::validator_for(&schema)
                .unwrap()
                .validate(value)
                .unwrap()
        };
        validate("photo", &response);
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let record = worker
                    .photo_job_status(PhotoJobRequest {
                        job_id: response["job_id"].as_str().unwrap().into(),
                        detail: true,
                    })
                    .unwrap();
                if !matches!(record["state"].as_str(), Some("queued" | "running")) {
                    validate("photo_read", &record);
                    return record;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn image_to_3d_validates_before_admission_and_never_overwrites() {
        let (_root, worker) = fixture();
        let worker = Arc::new(worker);
        let mut bad = request();
        bad.output_dir = "../escape".into();
        assert!(worker.submit_image_to_3d(bad).is_err());
        let mut bad = request();
        let spools = bad.filaments.as_mut().unwrap();
        spools.push(Spool {
            name: "Red".into(),
            ..spools[0].clone()
        });
        assert!(worker.submit_image_to_3d(bad).is_err());
        let mut bad = request();
        bad.filaments.as_mut().unwrap()[1].measured = Some(Measured {
            solid: [0.5, 0.5, 1.5],
            absorption: [1.0; 3],
        });
        assert!(worker.submit_image_to_3d(bad).is_err());
        let mut bad = request();
        bad.filament_set = Some(FilamentSet::Table);
        assert!(worker.submit_image_to_3d(bad).is_err());
        let mut bad = request();
        bad.filaments = Some(vec![]);
        assert!(worker.submit_image_to_3d(bad).is_err());
        let done = finish(&worker, request()).await;
        assert_eq!(done["state"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["artifacts"]["project"]["path"],
            "projects/part/one/model.3mf"
        );
        assert!(done["result"]["package"].is_null());
        let repeat = finish(&worker, request()).await;
        assert_eq!(repeat["failure"]["code"], "already_exists", "{repeat}");
    }

    fn save_plan(worker: &ReconWorker, change: impl FnOnce(&mut Value)) {
        let mut plan = json!({"format":"printable-image-plan","version":1,
            "settings":{"printer":"P1S","size_mm":40,"filaments":[{"name":"Black"}]},
            "print_size_mm":[40,20],
            "sections":[{"filament":"Black","layer_heights_mm":[0.2,0.08]}]});
        change(&mut plan);
        let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        archive
            .start_file("plan.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut archive, plan.to_string().as_bytes()).unwrap();
        let bytes = archive.finish().unwrap().into_inner();
        worker
            .workspace
            .write_artifact("projects/part/plan.zip", &bytes, true)
            .unwrap();
    }

    fn edit(params: Value) -> EditImagePlanRequest {
        let mut request = json!({"action":"edit_image_plan","params":{
            "plan":"projects/part/plan.zip","project_id":"part","output_dir":"edited"}});
        for (key, value) in params.as_object().unwrap() {
            request["params"][key] = value.clone();
        }
        let contract = crate::resources::contracts::read(
            "printable://contracts/photo/edit_image_plan",
            Default::default(),
        )
        .unwrap();
        jsonschema::validator_for(&contract["inputSchema"])
            .unwrap()
            .validate(&request)
            .unwrap();
        let call = crate::tools::workflows::resolve("photo", request).unwrap();
        serde_json::from_value(call.arguments).unwrap()
    }

    #[tokio::test]
    async fn edit_image_plan_publishes_a_new_plan_and_refuses_an_unusable_one() {
        let (_root, worker) = fixture();
        let worker = Arc::new(worker);
        save_plan(&worker, |_| ());
        let swap = json!({"edits":[{"edit":"swap","section":1,"with":{"name":"Cyan"}}]});
        let done = wait(
            &worker,
            worker.submit_edit_image_plan(edit(swap.clone())).unwrap(),
        )
        .await;
        assert_eq!(done["state"], "succeeded", "{done}");
        let artifacts = &done["result"]["artifacts"];
        assert_eq!(artifacts["plan"]["path"], "projects/part/edited/plan.zip");
        assert!(artifacts["comparison"].is_object());
        for params in [
            json!({"plan":"projects/part/plan.3mf"}),
            json!({"edits":[{"edit":"swap","with":{"name":"Cyan"}}]}),
            json!({"edits":[{"edit":"thickness","section":1}]}),
            json!({"edits":[{"edit":"recolor","color":"blue"}]}),
            json!({"edits":[{"edit":"recolor","color":"#0000FF","area":[[0,0],[2,1]]}]}),
        ] {
            assert!(worker.submit_edit_image_plan(edit(params)).is_err());
        }
        let mut none = edit(swap.clone());
        none.edits = serde_json::from_value(json!([{"edit":"plan_again","max_colors":0}])).unwrap();
        assert!(none.validate().is_err());
        let changes: [fn(&mut Value); 6] = [
            |plan| plan["version"] = json!(2),
            |plan| plan["sections"] = json!([]),
            |plan| plan["sections"][0]["layer_heights_mm"][1] = json!(-1),
            |plan| plan["settings"]["size_mm"] = json!(0),
            |plan| plan["settings"]["filaments"] = Value::Null,
            |plan| plan["settings"]["command"] = json!("x"),
        ];
        for change in changes {
            save_plan(&worker, change);
            let error = worker
                .submit_edit_image_plan(edit(swap.clone()))
                .unwrap_err();
            assert!(error.to_string().contains("not a usable plan"), "{error}");
        }
        save_plan(&worker, |plan| {
            plan["sections"][0]["filament"] = json!("x".repeat(17 << 20))
        });
        let error = worker.submit_edit_image_plan(edit(swap)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("plan.json is larger than 16 MiB"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn image_to_3d_cancels_before_publication() {
        let (_root, worker) = fixture();
        let worker = Arc::new(worker);
        let _busy = worker.admission.acquire().await.unwrap();
        let submitted = worker.submit_image_to_3d(request()).unwrap();
        let cancel = worker
            .cancel_photo_job(PhotoJobRequest {
                job_id: submitted["job_id"].as_str().unwrap().into(),
                detail: false,
            })
            .unwrap();
        assert_eq!(cancel["cancellation_requested"], true);
        let done = wait(&worker, submitted).await;
        assert_eq!(done["state"], "cancelled", "{done}");
        assert!(
            worker
                .workspace
                .stat_artifact("projects/part/one/model.3mf")
                .is_err()
        );
    }

    #[tokio::test]
    async fn image_to_3d_publishes_every_plan_and_slices_the_requested_ones() {
        let (_root, mut worker) = fixture();
        let server = MockServer::start().await;
        worker.config.slicer_endpoint = Some(server.uri());
        let worker = Arc::new(worker);
        let workspace = Arc::clone(&worker.workspace);
        Mock::given(method("POST")).and(path("/slice"))
        .respond_with(move |request:&wiremock::Request|{
            let params=request.body_json::<Value>().unwrap()["params"].clone();
            let output=params["output_dir"].as_str().unwrap();
            assert_eq!(params["source"], format!("{}/model.3mf", output.strip_suffix("/slice").unwrap()));
            let mut artifacts=json!({});
            for (name,bytes) in [("plate_1.gcode",b"; estimated printing time (normal mode) = 2m\n".as_slice()),("model.gcode.3mf",b"package".as_slice())]{
                let meta=workspace.write_artifact(&format!("projects/part/{output}/{name}"),bytes,false).unwrap();
                artifacts[name]=json!({"artifact":meta,"sha256":crate::provenance::digest(bytes)});
            }
            ResponseTemplate::new(200).set_body_json(json!({"id":"one","status":"completed","source_sha256":crate::provenance::digest(b"model"),"slice":{"project_id":"part","output_dir":output},"preflight":{"status":"modeled_checks_passed"},"final_layout":{"state":"passed"},"artifacts":artifacts}))
        }).expect(2).mount(&server).await;
        let job = serde_json::from_value(json!({
            "project_id":"part","image":"face.jpg","output_dir":"one","size_mm":40,"printer":"P1S",
            "plans":2,"max_swaps":null,"require":["Black"],"build_plate":"Textured PEI Plate"
        }))
        .unwrap();
        let done = finish(&worker, job).await;
        assert_eq!(done["state"], "succeeded", "{done}");
        let result = &done["result"];
        assert!(result["plan"]["alternatives"].is_null());
        assert_eq!(
            result["package"]["path"],
            "projects/part/one/slice/model.gcode.3mf"
        );
        let second = &result["alternatives"][0];
        assert_eq!(
            second["package"]["path"],
            "projects/part/one/plan-2/slice/model.gcode.3mf"
        );
        assert_eq!(second["estimates"]["time_native"], "2m");
        let measured = &result["alternatives"][1];
        assert_eq!(
            measured["artifacts"]["preview"]["path"],
            "projects/part/one/measured/preview.png"
        );
        assert!(measured["package"].is_null());
    }

    #[tokio::test]
    async fn image_to_3d_verifies_the_sliced_package_and_checks_source_identity() {
        let (_root, mut worker) = fixture();
        let server = MockServer::start().await;
        worker.config.slicer_endpoint = Some(server.uri());
        let worker = Arc::new(worker);
        let workspace = Arc::clone(&worker.workspace);
        Mock::given(method("POST")).and(path("/slice")).and(body_partial_json(json!({"action":"prepare","params":{"source":"one/model.3mf","build_plate":"Textured PEI Plate","output_dir":"one/slice"}})))
        .respond_with(move |_:&wiremock::Request|{
            let mut artifacts=json!({});
            for (name,bytes) in [("plate_1.gcode",b"; estimated printing time (normal mode) = 2m\n".as_slice()),("model.gcode.3mf",b"package".as_slice())]{
                let meta=workspace.write_artifact(&format!("projects/part/one/slice/{name}"),bytes,false).unwrap();
                artifacts[name]=json!({"artifact":meta,"sha256":crate::provenance::digest(bytes)});
            }
            ResponseTemplate::new(200).set_body_json(json!({"id":"one","status":"completed","source_sha256":crate::provenance::digest(b"model"),"slice":{"project_id":"part","output_dir":"one/slice"},"preflight":{"status":"modeled_checks_passed"},"final_layout":{"state":"passed"},"artifacts":artifacts}))
        }).expect(1).mount(&server).await;
        let mut job = request();
        job.build_plate = Some(BuildPlate::TexturedPei);
        let done = finish(&worker, job.clone()).await;
        assert_eq!(done["state"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["package"]["path"],
            "projects/part/one/slice/model.gcode.3mf"
        );
        assert_eq!(done["result"]["estimates"]["time_native"], "2m");
        Mock::given(body_partial_json(
            json!({"params":{"source":"busy/model.3mf"}}),
        ))
        .respond_with(
            ResponseTemplate::new(422).set_body_json(json!({"code":"slice","error":"busy"})),
        )
        .mount(&server)
        .await;
        job.output_dir = "busy".into();
        let refused = finish(&worker, job.clone()).await;
        assert_eq!(refused["failure"]["code"], "slice_rejected", "{refused}");
        job.output_dir = "two".into();
        Mock::given(body_partial_json(
            json!({"params":{"source":"two/model.3mf"}}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"id":"two","status":"completed","source_sha256":"different"}),
            ),
        )
        .expect(1)
        .mount(&server)
        .await;
        let failed = finish(&worker, job.clone()).await;
        assert_eq!(failed["failure"]["code"], "input_changed", "{failed}");
        assert!(failed["result"].is_null());
        job.output_dir = "three".into();
        Mock::given(body_partial_json(
            json!({"params":{"source":"three/model.3mf"}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"three","status":"completed","source_sha256":crate::provenance::digest(b"model"),
            "source_layout":{"state":"passed","error":null},
            "final_layout":{"state":"unmeasured","error":{"code":"x","message":"out of memory"}}
        })))
        .expect(1)
        .mount(&server)
        .await;
        let failed = finish(&worker, job).await;
        assert_eq!(failed["failure"]["code"], "print_check_failed", "{failed}");
        assert!(
            failed.to_string().contains("placement: out of memory"),
            "{failed}"
        );
    }
}
