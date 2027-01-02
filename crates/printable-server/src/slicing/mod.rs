//! Durable, explicitly configured Orca preparation in an isolated native worker.

pub mod capture;
pub mod comparison;
mod definitions;
pub mod layout;
pub mod model;
pub(crate) mod native_warnings;
mod nozzles;
pub mod package;
pub mod paint;
pub mod placement;
pub mod preflight;
mod processing;
pub mod profiles;
mod reach;
pub mod review;
pub mod setup;
pub mod summary;
#[cfg(test)]
mod tests;
mod tower;

use crate::{error::ToolError, projects, provenance, upload::random_hex_id};
use native_warnings::NativeWarnings;
use printable_workspace::Workspace;
use profiles::{Category, FilamentSelection, ProfileQuery, ProfileSelection, Profiles};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    net::unix::pipe,
    process::Command,
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
};
use tokio_util::sync::CancellationToken;

pub const ENGINE_VERSION: &str = "2.5.4";
pub const ENGINE_SOURCE_REVISION: &str = "79d61e47701cf6517c4b1437a6a229a4140a6722";

pub async fn forward(endpoint: Option<&str>, request: SliceRequest) -> Result<Value, ToolError> {
    let operation = match &request {
        SliceRequest::Capture(_) => Some("native Orca capture"),
        SliceRequest::Review(_) => Some("toolpath review"),
        SliceRequest::InspectLayout(_) => Some("source layout inspection"),
        SliceRequest::InspectPaint(_) => Some("native Orca paint inspection"),
        SliceRequest::Compare(_) => Some("preparation comparison"),
        _ => None,
    };
    if let Some(operation) = operation {
        let cancellation = crate::tools::REQUEST_CANCELLATION
            .try_with(Clone::clone)
            .unwrap_or_default();
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(slice_error(&format!("{operation} cancelled"))),
            result = forward_inner(endpoint, request) => result,
        }
    } else {
        forward_inner(endpoint, request).await
    }
}

async fn forward_inner(endpoint: Option<&str>, request: SliceRequest) -> Result<Value, ToolError> {
    let endpoint = endpoint.ok_or_else(|| slice_error("slicer worker is not configured"))?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| {
            slice_error(&format!(
                "cannot initialize slicer connection: {:#}",
                anyhow::anyhow!(error)
            ))
        })?;
    let mut response=client.post(format!("{}/slice",endpoint.trim_end_matches('/'))).json(&request).send().await
        .map_err(|error| slice_error(&format!("slicer connection failed; inspect the output directory before retrying preparation: {:#}", anyhow::anyhow!(error))))?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        slice_error(&format!(
            "slicer response interrupted; inspect the retained state: {:#}",
            anyhow::anyhow!(error)
        ))
    })? {
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    if !status.is_success() {
        if value["code"] == "native_capture_unavailable" {
            let message = value["error"]
                .as_str()
                .unwrap_or("the configured worker does not provide native workspace capture");
            return Err(ToolError::NativeCaptureUnavailable(
                message
                    .strip_prefix("native Orca capture is unavailable: ")
                    .unwrap_or(message)
                    .into(),
            ));
        }
        if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY
            && let Some(message) = value["error"].as_str()
        {
            return Err(ToolError::SliceRejected(message.into()));
        }
        return Err(slice_error(
            value["error"]
                .as_str()
                .unwrap_or("slicer rejected the request"),
        ));
    }
    Ok(value)
}

/// Longest OrcaSlicer may take to export a plate preview.
pub const PREVIEW_TIMEOUT: Duration = Duration::from_secs(300);
/// Largest preview answer read: a base64 thumbnail and its JSON envelope.
const MAX_PREVIEW_RESPONSE: usize = 24 * 1024 * 1024;

/// A request for OrcaSlicer's plate picture of one model, made without
/// slicing it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewParams {
    pub project_id: String,
    /// Project-relative STL, OBJ or 3MF.
    pub source: String,
}

/// Why a plate preview was not made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreviewError {
    /// The slicer is running other work; ask again later.
    #[error("the slicer is busy")]
    Busy,
    #[error("{0}")]
    Failed(String),
}

/// Ask the slicer worker for OrcaSlicer's plate picture of a model. The
/// answer is the PNG that OrcaSlicer stores as `Metadata/plate_1.png`.
pub async fn preview(endpoint: &str, params: &PreviewParams) -> Result<Vec<u8>, PreviewError> {
    let failed = |message: &str| PreviewError::Failed(message.to_owned());
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PREVIEW_TIMEOUT + Duration::from_secs(30))
        .build()
        .map_err(|error| {
            failed(&format!(
                "cannot initialize slicer connection: {:#}",
                anyhow::anyhow!(error)
            ))
        })?;
    let mut response = client
        .post(format!("{}/preview", endpoint.trim_end_matches('/')))
        .json(params)
        .send()
        .await
        .map_err(|error| {
            failed(&format!(
                "slicer connection failed: {:#}",
                anyhow::anyhow!(error)
            ))
        })?;
    let status = response.status();
    if status == reqwest::StatusCode::CONFLICT {
        return Err(PreviewError::Busy);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        failed(&format!(
            "slicer response interrupted: {:#}",
            anyhow::anyhow!(error)
        ))
    })? {
        if bytes.len() + chunk.len() > MAX_PREVIEW_RESPONSE {
            return Err(failed("slicer answered with a preview that is too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
        failed(&format!(
            "slicer answered with an unreadable preview: {error}"
        ))
    })?;
    if !status.is_success() {
        return Err(failed(
            value["error"]
                .as_str()
                .unwrap_or("slicer refused the preview"),
        ));
    }
    use base64::Engine as _;
    value["png_base64"]
        .as_str()
        .and_then(|encoded| {
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()
        })
        .ok_or_else(|| failed("slicer answered without a preview picture"))
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrepareParams {
    pub project_id: String,
    /// Project-relative STL or 3MF. STEP must first be converted by cad_build.
    pub source: String,
    /// Optional retained CAD measurement reference for the exact source artifact.
    pub design_record: Option<provenance::RecordRef>,
    /// New project-relative directory retaining source, settings, state and outputs.
    pub output_dir: String,
    /// Physical upward-facing surface, independent of the numbered project plate.
    pub build_plate: setup::BuildPlate,
    pub printer: ProfileSelection,
    /// Compatible baseline process plus deliberate overrides. Load prepare-fdm-print
    /// through skill.get for orientation, strength, fit and surface-finish choices.
    pub process: ProfileSelection,
    /// Ordered material slots, matching the source plate's filament indices.
    pub filaments: Vec<FilamentSelection>,
    /// Instead of naming each nozzle, take it from the spool loaded on a
    /// configured printer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_on: Option<LoadedOn>,
    /// Orca plate index, one-based; zero slices every plate.
    #[serde(default = "default_plate")]
    pub plate: u16,
    /// Native automatic orientation; leave false to preserve an orientation selected
    /// for loads, fitting faces or surface finish. This does not optimize strength.
    #[serde(default)]
    pub auto_orient: bool,
    #[serde(default)]
    pub auto_arrange: bool,
    /// Collision checks on the final native output. Missing machine geometry
    /// remains unmeasured; supplied component envelopes are relative to the nozzle.
    #[serde(default)]
    pub clearance: preflight::PreflightOptions,
    /// Preserve every instance except explicit rigid placements. Automatic
    /// arrangement/orientation must be disabled when these controls are present.
    pub layout: Option<placement::LayoutControls>,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}
fn default_plate() -> u16 {
    1
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadedOn {
    pub printer_id: u64,
    /// One tray ID per filament, in request order, as in print.stage.
    pub ams_mapping: Vec<i32>,
    /// When the server read the printer. Any caller value is replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(skip)]
    pub read_at_unix_ms: Option<u64>,
}
fn default_timeout() -> u64 {
    1800
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SliceHandle {
    pub project_id: String,
    pub output_dir: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "action",
    content = "params",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SliceRequest {
    Profiles(ProfileQuery),
    Settings(profiles::SettingsQuery),
    Prepare(Box<PrepareParams>),
    Status(SliceHandle),
    Cancel(SliceHandle),
    Review(review::ReviewParams),
    Capture(capture::CaptureParams),
    InspectLayout(layout::InspectParams),
    InspectPaint(paint::InspectPaintParams),
    Compare(Box<comparison::CompareParams>),
}

crate::tools::workflows::routed_request! {
    // The read-only `slice_read` tool.
    pub enum SliceReadTool {
        Read Profiles(ProfileQuery) => "printable_slice" as SliceRequest::Profiles,
        Read Settings(profiles::SettingsQuery) => "printable_slice" as SliceRequest::Settings,
        Read Status(SliceHandle) => "printable_slice" as SliceRequest::Status,
        Read InspectPaint(paint::InspectPaintParams) => "printable_slice" as SliceRequest::InspectPaint,
    }
}

crate::tools::workflows::routed_request! {
    // The writing `slice` tool. Every action saves files or stops work.
    pub enum SliceTool {
        Write Prepare(Box<PrepareParams>) => "printable_slice" as SliceRequest::Prepare,
        Write Cancel(SliceHandle) => "printable_slice" as SliceRequest::Cancel,
        Write Review(review::ReviewParams) => "printable_slice" as SliceRequest::Review,
        Write Capture(capture::CaptureParams) => "printable_slice" as SliceRequest::Capture,
        Write InspectLayout(layout::InspectParams) => "printable_slice" as SliceRequest::InspectLayout,
        Write Compare(Box<comparison::CompareParams>) => "printable_slice" as SliceRequest::Compare,
    }
}

struct Active {
    output: String,
    state: Value,
    cancel: CancellationToken,
}

struct SliceOutputs {
    artifacts: Value,
    preflight: Value,
    settings_substitutions: Option<SettingsSubstitutions>,
    native_warnings: Option<NativeWarnings>,
    nozzles: Option<Value>,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum SettingsSubstitutions {
    Reported {
        keys: Vec<String>,
        /// The slicer's own text for each replacement.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        messages: Vec<String>,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Deserialize, Serialize)]
struct NativeProgress {
    message: String,
    total_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plate_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plate_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plate_count: Option<u32>,
}

pub struct SliceWorker {
    workspace: Arc<Workspace>,
    profiles: Profiles,
    binary: PathBuf,
    geometry_worker_bin: Option<PathBuf>,
    geometry_worker_memory_bytes: u64,
    admission: Arc<Semaphore>,
    active: Mutex<Option<Active>>,
    /// Final records that could not be saved, by output directory.
    unsaved: std::sync::Mutex<BTreeMap<String, Value>>,
    /// True while a plate preview holds admission. A preview takes admission
    /// and sets this under its lock, and an interactive request tries
    /// admission and reads it under the same lock, so the request never sees
    /// a preview's permit without the flag.
    previewing: Arc<std::sync::Mutex<bool>>,
}

/// Admission held by a plate preview. Admission is released before the
/// preview flag, so an interactive request waiting on the preview is
/// admitted rather than refused.
struct PreviewAdmission {
    permit: Option<OwnedSemaphorePermit>,
    previewing: Arc<std::sync::Mutex<bool>>,
}

impl Drop for PreviewAdmission {
    fn drop(&mut self) {
        // Under the lock, so a preview admitted next sets its flag after this
        // one clears it.
        let mut previewing = self
            .previewing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        drop(self.permit.take());
        *previewing = false;
    }
}

impl SliceWorker {
    pub async fn probe_engine(&self) -> crate::worker_health::WorkerReadiness {
        use crate::worker_health::{CapabilityState, NativeEngine, WorkerReadiness, probe_native};
        let mut command = Command::new(&self.binary);
        command.arg("--help");
        let output = probe_native(command).await;
        let compatible = output.as_ref().is_ok_and(|text| {
            text.split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
                .any(|version| version == ENGINE_VERSION)
                && text.contains("--slice")
                && text.contains("--export-3mf")
        });
        let mut readiness = WorkerReadiness::new(
            NativeEngine::OrcaSlicer,
            match &output {
                Ok(_) if compatible => Ok(ENGINE_VERSION.to_owned()),
                Ok(text) => Err(format!(
                    "the engine is not OrcaSlicer {ENGINE_VERSION} with --slice and --export-3mf; its help text is: {text}"
                )),
                Err(error) => Err(error.clone()),
            },
        );
        if output.is_ok() && !compatible {
            readiness.state = CapabilityState::Incompatible;
        }
        readiness.profile_counts = Some(self.profiles.counts());
        readiness.native_capture = Some(
            compatible
                && output
                    .as_ref()
                    .is_ok_and(|text| text.contains("--capture-workspace")),
        );
        readiness.native_toolpath_capture = Some(
            readiness.native_capture == Some(true)
                && output
                    .as_ref()
                    .is_ok_and(|text| text.contains("select_lines")),
        );
        readiness
    }

    pub fn readiness(
        &self,
        startup: &crate::worker_health::WorkerReadiness,
    ) -> crate::worker_health::WorkerReadiness {
        startup.clone().runtime(
            self.workspace.ready().map_err(|error| error.to_string()),
            self.admission.available_permits() == 0,
        )
    }

    pub fn new(workspace: Arc<Workspace>, profiles: Profiles, binary: PathBuf) -> Self {
        Self {
            workspace,
            profiles,
            binary,
            geometry_worker_bin: None,
            geometry_worker_memory_bytes: 1024 * 1024 * 1024,
            admission: Arc::new(Semaphore::new(1)),
            active: Mutex::new(None),
            unsaved: std::sync::Mutex::default(),
            previewing: Arc::new(std::sync::Mutex::new(false)),
        }
    }

    /// Use the same explicitly configured isolation limits as assembly analysis.
    pub fn with_geometry_worker(
        mut self,
        binary: Option<PathBuf>,
        memory_bytes: u64,
    ) -> Result<Self, ToolError> {
        if memory_bytes == 0 {
            return Err(invalid("geometry worker memory budget must be positive"));
        }
        self.geometry_worker_bin = binary;
        self.geometry_worker_memory_bytes = memory_bytes;
        Ok(self)
    }

    /// Admit an interactive operation. A plate preview is bounded, so an
    /// interactive request waits for a running one to finish instead of being
    /// refused; other work refuses it at once with `busy`.
    async fn admit(&self, busy: &str) -> Result<OwnedSemaphorePermit, ToolError> {
        {
            let previewing = self
                .previewing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Ok(permit) = Arc::clone(&self.admission).try_acquire_owned() {
                return Ok(permit);
            }
            if !*previewing {
                return Err(slice_error(busy));
            }
        }
        tokio::time::timeout(
            PREVIEW_TIMEOUT + Duration::from_secs(5),
            Arc::clone(&self.admission).acquire_owned(),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| slice_error(busy))
    }

    /// Export OrcaSlicer's plate picture of a project model without slicing
    /// it. Previews are background work: one is refused as busy while any
    /// other operation holds the slicer.
    pub async fn preview(&self, params: PreviewParams) -> Result<Vec<u8>, PreviewError> {
        let failed = |error: ToolError| PreviewError::Failed(error.to_string());
        let extension = Path::new(&params.source)
            .extension()
            .and_then(|x| x.to_str())
            .filter(|x| ["stl", "obj", "3mf"].contains(x))
            .ok_or_else(|| PreviewError::Failed("a plate preview needs an STL, OBJ or 3MF".into()))?
            .to_owned();
        let source = projects::resolve(&self.workspace, &params.project_id, &params.source)
            .map_err(failed)?;
        let permit = {
            let mut previewing = self
                .previewing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let permit = Arc::clone(&self.admission)
                .try_acquire_owned()
                .map_err(|_| PreviewError::Busy)?;
            *previewing = true;
            permit
        };
        let admission = Arc::new(PreviewAdmission {
            permit: Some(permit),
            previewing: Arc::clone(&self.previewing),
        });
        // The whole preview, copying included, keeps to the deadline that an
        // interactive request waiting on it allows for.
        tokio::time::timeout(
            PREVIEW_TIMEOUT,
            self.export_preview(&source, &extension, admission),
        )
        .await
        .map_err(|_| PreviewError::Failed("plate preview exceeded its deadline".into()))?
        .map_err(failed)
    }

    async fn export_preview(
        &self,
        source: &str,
        extension: &str,
        admission: Arc<PreviewAdmission>,
    ) -> Result<Vec<u8>, ToolError> {
        use std::os::unix::process::CommandExt;
        let staging = Arc::new(
            self.workspace
                .scratch(self.workspace.stat_artifact(source)?.size_bytes, "preview")?,
        );
        let local_source = staging.path().join(format!("source.{extension}"));
        let workspace = Arc::clone(&self.workspace);
        let (from, to) = (source.to_owned(), local_source.clone());
        let owners = (Arc::clone(&staging), Arc::clone(&admission));
        tokio::task::spawn_blocking(move || -> Result<(), ToolError> {
            let _owners = owners;
            let snapshot = workspace.snapshot_artifact(&from)?;
            std::fs::copy(snapshot.path(), &to)?;
            Ok(())
        })
        .await
        .map_err(|error| slice_error(&format!("preview source snapshot task failed: {error}")))??;
        let output = staging.path().join("output");
        std::fs::create_dir(&output)?;
        let mut command = Command::new(&self.binary);
        // A 3MF keeps its own arrangement; a bare mesh is placed on the plate.
        command
            .args([
                "--arrange",
                if extension == "3mf" { "0" } else { "1" },
                "--export-3mf",
                "preview.3mf",
                "--outputdir",
            ])
            .arg(&output)
            .arg(&local_source)
            .current_dir(staging.path())
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", staging.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true);
        command.as_std_mut().process_group(0);
        staging.retain_for_command(command.as_std_mut())?;
        let mut child = command.spawn()?;
        let group = ProcessGroup(child.id().expect("spawned child"));
        let waited = tokio::time::timeout(PREVIEW_TIMEOUT, child.wait()).await;
        drop(group);
        let _ = child.wait().await;
        match waited {
            Err(_) => return Err(slice_error("plate preview exceeded its deadline")),
            Ok(Err(error)) => return Err(error.into()),
            Ok(Ok(status)) if !status.success() => {
                return Err(ToolError::Slice(format!(
                    "OrcaSlicer could not export a plate preview ({status})"
                )));
            }
            Ok(Ok(_)) => {}
        }
        let package = output.join("preview.3mf");
        tokio::task::spawn_blocking(move || {
            let _staging = staging;
            let _admission = admission;
            package::plate_thumbnail(&package, 1)
        })
        .await
        .map_err(|error| slice_error(&format!("preview thumbnail task failed: {error}")))?
    }

    pub async fn dispatch(self: &Arc<Self>, request: SliceRequest) -> Result<Value, ToolError> {
        match request {
            SliceRequest::Profiles(query) => self.profiles.discover(query),
            SliceRequest::Settings(query) => self.profiles.settings(query),
            SliceRequest::Prepare(params) => self.prepare(*params).await,
            SliceRequest::Status(handle) => self.status(handle, false).await,
            SliceRequest::Cancel(handle) => self.status(handle, true).await,
            SliceRequest::Review(params) => self.review(params).await,
            SliceRequest::Capture(params) => self.capture(params).await,
            SliceRequest::InspectLayout(params) => self.inspect_layout(params).await,
            SliceRequest::InspectPaint(params) => self.inspect_paint(params).await,
            SliceRequest::Compare(params) => self.compare(*params).await,
        }
    }

    async fn review(&self, params: review::ReviewParams) -> Result<Value, ToolError> {
        let state = self.status(params.slice.clone(), false).await?;
        if state["status"] != "completed" {
            return Err(slice_error("toolpath review requires a completed slice"));
        }
        if !params.toolpath.ends_with(".gcode") {
            return Err(invalid("review requires a G-code artifact from the slice"));
        }
        let selected = state["artifacts"]
            .get(&params.toolpath)
            .ok_or_else(|| invalid("toolpath is not an artifact of this slice"))?;
        let path = selected["artifact"]["path"]
            .as_str()
            .ok_or_else(|| slice_error("slice artifact has no path"))?
            .to_owned();
        let expected_hash = selected["sha256"]
            .as_str()
            .ok_or_else(|| slice_error("slice artifact has no hash"))?
            .to_owned();
        let output = slice_directory(
            &self.workspace,
            &params.slice.project_id,
            &params.slice.output_dir,
        )?;
        if path != format!("{output}/{}", params.toolpath) || params.toolpath.contains('/') {
            return Err(invalid(
                "toolpath must belong to the selected slice directory",
            ));
        }
        let permit = self
            .admit("slicer is busy; retry review after the active operation completes")
            .await?;
        let workspace = Arc::clone(&self.workspace);
        let slice_provenance = state.get("provenance").cloned();
        let limit = review::processing_limit(&params)?;
        let _cancel = limit.cancellation.clone().drop_guard();
        let selection_limit = limit.clone();
        let native_request = params
            .camera
            .as_ref()
            .map(|camera| camera.request(params.size))
            .transpose()?;
        let admission = Arc::new(permit);
        let lease = Arc::clone(&admission);
        let original_path = path.clone();
        let source_hash = expected_hash.clone();
        let (snapshot, params, staging, mut bytes, mut evidence) =
            tokio::task::spawn_blocking(move || -> Result<_, ToolError> {
                let _permit = lease;
                selection_limit.check()?;
                let snapshot = workspace.snapshot_artifact(&path)?;
                if processing::copy_and_hash(
                    &mut std::fs::File::open(snapshot.path())?,
                    &mut std::io::sink(),
                    &selection_limit,
                )? != expected_hash
                {
                    return Err(slice_error(
                        "toolpath changed since slicing; prepare a new revision",
                    ));
                }
                if let Some(reference) = &slice_provenance {
                    let reference: provenance::RecordRef =
                        serde_json::from_value(reference.clone())?;
                    let retained = provenance::read(
                        &workspace,
                        &reference,
                        provenance::Kind::Slice,
                        &params.slice.project_id,
                    )?;
                    if retained.data["slice"] != json!(params.slice)
                        || retained.data["artifacts"][&params.toolpath]["sha256"] != expected_hash
                        || retained.data["artifacts"][&params.toolpath]["artifact"]["path"] != path
                    {
                        return Err(invalid(
                            "slice state does not match its retained provenance",
                        ));
                    }
                }
                let staging = (params.export_segments || params.camera.is_some())
                    .then(|| workspace.scratch(0, "review"))
                    .transpose()?;
                let (bytes, mut evidence) = review::render_before(
                    snapshot.path(),
                    &params,
                    staging.as_ref(),
                    &selection_limit,
                )?;
                evidence["slice_provenance"] = json!(slice_provenance);
                Ok((snapshot, params, staging, bytes, evidence))
            })
            .await
            .map_err(|error| slice_error(&format!("toolpath selection task failed: {error}")))??;
        limit.check()?;
        if let Some(request) = &native_request {
            let scratch = staging.as_ref().expect("native review staging");
            tokio::time::timeout_at(limit.deadline.into(), async {
                let engine = self.probe_engine().await;
                if engine.native_toolpath_capture != Some(true) {
                    return Err(ToolError::NativeCaptureUnavailable(
                        engine.error.unwrap_or_else(|| {
                            "this Orca build cannot capture selected G-code moves".into()
                        }),
                    ));
                }
                capture::run_capture(
                    &self.binary,
                    &self.workspace,
                    &params.slice.project_id,
                    scratch,
                    snapshot.path(),
                    request,
                    Some(snapshot.child_lease()?),
                )
                .await
            })
            .await
            .map_err(|_| {
                slice_error("native toolpath review exceeded its processing deadline")
            })??;
        }
        let workspace = Arc::clone(&self.workspace);
        tokio::task::spawn_blocking(move || {
            let _lease = admission;
            if let Some(request) = native_request {
                let scratch = staging.as_ref().expect("native review staging");
                let (png, mut native) = capture::read_capture(
                    scratch.path(),
                    snapshot.path(),
                    &source_hash,
                    params.size,
                    params.size,
                    &limit,
                )?;
                let legend = native
                    .as_object_mut()
                    .and_then(|map| map.remove("legend_rgb"))
                    .unwrap_or_default();
                if native["kind"] != "native_orca_toolpaths"
                    || native["representation"] != "gcode_extrusions"
                    || native["coloring"] != request["coloring"]
                    || native["camera"]["projection"] != "orthographic"
                    || legend.as_object().is_none_or(|map| map.is_empty())
                {
                    return Err(slice_error(
                        "native capture did not return the requested G-code view",
                    ));
                }
                bytes = png;
                evidence["projection"] = json!("orthographic");
                evidence["legend_rgb"] = legend;
                evidence["native"] = native;
            }
            limit.check()?;
            let review_id = random_hex_id()?;
            let image_path = format!("{output}/review-{review_id}.png");
            let artifact = workspace.write_generated_bytes(&image_path, &bytes, false)?;
            evidence["source_sha256"] = json!(source_hash);
            evidence["slice"] = json!(params.slice);
            evidence["toolpath"] = json!(original_path);
            evidence["image"] = json!(artifact);
            evidence["request"] = json!(params);
            let image_sha256 = provenance::digest(&bytes);
            let retained_image = format!(".printable/evidence/review_media/{review_id}.png");
            let image = workspace.write_reserved_artifact(&retained_image, &bytes, false)?;
            let mut retained = evidence.clone();
            retained["image"] = json!({"artifact":image,"sha256":image_sha256});
            let reference = provenance::store(
                &workspace,
                provenance::Kind::ToolpathReview,
                &params.slice.project_id,
                retained,
            )?;
            evidence["provenance"] = json!(reference);
            let metadata_path = format!("{output}/review-{review_id}.json");
            workspace.write_generated_bytes(
                &metadata_path,
                &serde_json::to_vec(&evidence)?,
                false,
            )?;
            evidence["metadata_path"] = json!(metadata_path);
            if let Some(scratch) = staging.as_ref().filter(|_| params.export_segments) {
                let file = scratch.path().join("segments.json");
                let path = format!("{output}/review-{review_id}-segments.json");
                evidence["segment_file"] =
                    json!(workspace.commit_generated_artifact(&path, &file, false)?);
            }
            Ok(evidence)
        })
        .await
        .map_err(|error| slice_error(&format!("toolpath review task failed: {error}")))?
    }

    async fn status(&self, handle: SliceHandle, cancel: bool) -> Result<Value, ToolError> {
        let output = slice_directory(&self.workspace, &handle.project_id, &handle.output_dir)?;
        let active = self.active.lock().await;
        if let Some(job) = active.as_ref().filter(|job| job.output == output) {
            if cancel {
                job.cancel.cancel();
            }
            let mut state = job.state.clone();
            state["cancel_requested"] = json!(job.cancel.is_cancelled());
            return Ok(state);
        }
        // Retained state needs no lock; summarising an older slice can take a
        // while and must not delay the active slice's progress or controls.
        drop(active);
        if let Some(state) = self.unsaved.lock().expect("unsaved records").get(&output) {
            return Ok(state.clone());
        }
        let (_, bytes) = self
            .workspace
            .read_generated_bytes(&format!("{output}/state.json"))?;
        let mut state: Value = serde_json::from_slice(&bytes)?;
        if state["status"] == "running" {
            state["status"] = json!("interrupted");
            state["error"] = json!(
                "worker restarted or could not persist completion; inspect retained outputs before preparing a new revision"
            );
        }
        if state["status"] == "completed" {
            // Only a recorded summary is returned here: computing one for an
            // older slice copies its whole package, which is background work.
            match self
                .workspace
                .read_generated_bytes(&format!("{output}/{}", summary::FILE))
            {
                Ok((_, bytes)) => state["summary"] = serde_json::from_slice(&bytes)?,
                Err(printable_workspace::WsError::NotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(state)
    }

    async fn prepare(self: &Arc<Self>, params: PrepareParams) -> Result<Value, ToolError> {
        params.clearance.validate()?;
        if let Some(layout) = &params.layout {
            layout.validate()?;
            if params.auto_arrange || params.auto_orient {
                return Err(invalid(
                    "precise layout preservation requires automatic arrangement and orientation to be disabled",
                ));
            }
        }
        if params.timeout_seconds == 0
            || params.filaments.is_empty()
            || std::time::Instant::now()
                .checked_add(Duration::from_secs(params.timeout_seconds))
                .is_none()
        {
            return Err(invalid(
                "slicing requires material profiles and a positive runtime-representable budget",
            ));
        }
        let extension = Path::new(&params.source)
            .extension()
            .and_then(|x| x.to_str())
            .filter(|x| ["stl", "3mf"].contains(x))
            .ok_or_else(|| invalid("slicing accepts STL or 3MF"))?;
        if params.layout.is_some() && extension != "3mf" {
            return Err(invalid(
                "precise instance placement requires an authored 3MF",
            ));
        }
        let source_path = projects::resolve(&self.workspace, &params.project_id, &params.source)?;
        let output = slice_directory(&self.workspace, &params.project_id, &params.output_dir)?;
        let printer = self.profiles.resolve(Category::Printer, &params.printer)?;
        let process = self.profiles.resolve(Category::Process, &params.process)?;
        let filaments = params
            .filaments
            .iter()
            .map(|x| self.profiles.resolve(Category::Filament, &x.profile()))
            .collect::<Result<Vec<_>, _>>()?;
        let colours = params
            .filaments
            .iter()
            .map(FilamentSelection::colour)
            .collect::<Result<Vec<_>, _>>()?;
        if !profiles::compatible(&process, &params.printer.name)
            || filaments
                .iter()
                .any(|x| !profiles::compatible(x, &params.printer.name))
        {
            return Err(invalid(
                "process and filament profiles must explicitly support the selected printer/nozzle profile",
            ));
        }
        let two_nozzles = printer["nozzle_diameter"]
            .as_array()
            .is_some_and(|nozzles| nozzles.len() == 2);
        let chosen = params
            .filaments
            .iter()
            .filter(|x| x.nozzle.is_some())
            .count();
        if chosen != 0 && chosen != params.filaments.len() {
            return Err(invalid("set nozzle on every filament or on none"));
        }
        if chosen != 0 && !two_nozzles {
            return Err(invalid(
                "choosing a nozzle requires a printer profile with two nozzles",
            ));
        }
        if printer["machine_start_gcode"]
            .as_str()
            .is_none_or(str::is_empty)
        {
            return Err(invalid(
                "resolved printer profile lacks its native start G-code",
            ));
        }
        let permit = self
            .admit("slicer is busy; inspect the active slice before retrying")
            .await?;
        let staging = Arc::new(self.workspace.scratch(
            self.workspace.stat_artifact(&source_path)?.size_bytes,
            "slice",
        )?);
        let source_name = format!("source.{extension}");
        let local_source = staging.path().join(&source_name);
        let workspace = Arc::clone(&self.workspace);
        let copy_to = local_source.clone();
        let source_path_for_evidence = source_path.clone();
        let staging_owner = Arc::clone(&staging);
        let source_hash = tokio::task::spawn_blocking(move || {
            let _staging_owner = staging_owner;
            let snapshot = workspace.snapshot_artifact(&source_path)?;
            std::fs::copy(snapshot.path(), &copy_to)?;
            hash_file(&copy_to)
        })
        .await
        .map_err(|error| slice_error(&format!("source snapshot task failed: {error}")))??;
        if params
            .layout
            .as_ref()
            .is_some_and(|layout| layout.source_sha256 != source_hash)
        {
            return Err(invalid(
                "source changed since layout selection; inspect the current source before preparing placements",
            ));
        }
        let design_evidence = provenance::design_evidence(
            &self.workspace,
            params.design_record.as_ref(),
            &source_path_for_evidence,
            &source_hash,
        )?;
        let summary = setup::summary(&params, &printer, &process, &filaments, &colours);
        let settings = json!({"build_plate":params.build_plate,"printer":printer,"process":process,"filaments":filaments,
            "filament_colours":colours});
        for (name, value) in [
            ("printer.json", &settings["printer"]),
            ("process.json", &settings["process"]),
        ] {
            std::fs::write(staging.path().join(name), serde_json::to_vec(value)?)?;
        }
        for (index, value) in filaments.iter().enumerate() {
            std::fs::write(
                staging.path().join(format!("filament-{index}.json")),
                serde_json::to_vec(value)?,
            )?;
        }
        let native_output = staging.path().join("output");
        std::fs::create_dir(&native_output)?;
        let id = random_hex_id()?;
        let handle = SliceHandle {
            project_id: params.project_id.clone(),
            output_dir: params.output_dir.clone(),
        };
        let state = json!({"id":id,"slice":handle,"status":"running","engine":{"name":"OrcaSlicer","version":ENGINE_VERSION},
            "source_sha256":source_hash,"setup":summary,"cancel_requested":false,"progress":null});
        if !self.workspace.create_public_directory(&output)? {
            return Err(invalid(
                "slice output directory exists; inspect its state and choose a new directory for a revision",
            ));
        }
        self.workspace.commit_generated_artifact_bounded(
            &format!("{output}/{source_name}"),
            &local_source,
            false,
            u64::MAX,
        )?;
        self.workspace.write_generated_bytes(
            &format!("{output}/request.json"),
            &serde_json::to_vec(&params)?,
            false,
        )?;
        self.workspace.write_generated_bytes(
            &format!("{output}/settings.json"),
            &serde_json::to_vec(&settings)?,
            false,
        )?;
        self.workspace.write_generated_bytes(
            &format!("{output}/state.json"),
            &serde_json::to_vec(&state)?,
            false,
        )?;
        self.unsaved
            .lock()
            .expect("unsaved records")
            .remove(&output);
        let cancel = CancellationToken::new();
        *self.active.lock().await = Some(Active {
            output: output.clone(),
            state: state.clone(),
            cancel: cancel.clone(),
        });
        let worker = Arc::clone(self);
        let response = state.clone();
        tokio::spawn(async move {
            let admission = permit;
            let result = worker
                .execute(
                    &staging,
                    &local_source,
                    &params,
                    &colours,
                    two_nozzles,
                    &cancel,
                )
                .await;
            let mut active = worker.active.lock().await;
            let mut terminal = active
                .as_ref()
                .expect("active slice owns admission")
                .state
                .clone();
            match result {
                Ok(outputs) => {
                    let artifacts = outputs.artifacts;
                    let preflight = outputs.preflight;
                    let mut data = json!({"slice":handle,"source_sha256":source_hash,"source":source_path_for_evidence,
                        "settings":settings,"settings_sha256":provenance::digest(&serde_json::to_vec(&settings).expect("JSON value serializes")),
                        "request":params,"engine":{"name":"OrcaSlicer","version":ENGINE_VERSION,
                            "source_revision":ENGINE_SOURCE_REVISION,"runtime_source_verified":false},
                        "design_evidence":design_evidence,"artifacts":artifacts,"preflight":preflight,"source_layout":terminal["source_layout"],"final_layout":terminal["final_layout"]});
                    let substitutions = outputs.settings_substitutions.map(|value| json!(value));
                    if let Some(substitutions) = &substitutions {
                        data["settings_substitutions"] = substitutions.clone();
                    }
                    let native_warnings = outputs.native_warnings.map(|value| json!(value));
                    if let Some(warnings) = &native_warnings {
                        data["native_warnings"] = warnings.clone();
                    }
                    if let Some(nozzles) = &outputs.nozzles {
                        data["nozzles"] = nozzles.clone();
                    }
                    match provenance::store(
                        &worker.workspace,
                        provenance::Kind::Slice,
                        &params.project_id,
                        data,
                    ) {
                        Ok(reference) => {
                            terminal["status"] = json!("completed");
                            terminal["artifacts"] = artifacts;
                            terminal["preflight"] = preflight;
                            terminal["provenance"] = json!(reference);
                            if let Some(substitutions) = substitutions {
                                terminal["settings_substitutions"] = substitutions;
                            }
                            if let Some(warnings) = native_warnings {
                                terminal["native_warnings"] = warnings;
                            }
                            if let Some(nozzles) = outputs.nozzles {
                                terminal["nozzles"] = nozzles;
                            }
                        }
                        Err(error) => {
                            terminal["status"] = json!("failed");
                            terminal["error"] = json!(error.to_string());
                        }
                    }
                }
                Err(error) => {
                    terminal["status"] = json!(if cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    });
                    terminal["error"] = json!(error.to_string());
                }
            }
            terminal["cancel_requested"] = json!(cancel.is_cancelled());
            terminal["finished_unix_ms"] = json!(projects::unix_ms());
            let completed = terminal["status"] == "completed";
            let persisted = serde_json::to_vec(&terminal)
                .map_err(ToolError::from)
                .and_then(|bytes| {
                    worker
                        .workspace
                        .write_generated_bytes(&format!("{output}/state.json"), &bytes, true)
                        .map(|_| ())
                        .map_err(ToolError::from)
                });
            let persisted = match persisted {
                Ok(()) => true,
                Err(error) => {
                    tracing::error!(
                        code = error.code(),
                        %error,
                        "could not persist terminal slice state"
                    );
                    terminal["persistence_error"] = json!(format!(
                        "the final slice record could not be saved: {error}"
                    ));
                    worker
                        .unsaved
                        .lock()
                        .expect("unsaved records")
                        .insert(output.clone(), terminal.clone());
                    false
                }
            };
            *active = None;
            drop(active);
            // The slice is finished; admit new work before the optional summary.
            drop(admission);
            if completed && persisted {
                // The summary is a convenience copy: status computes it again
                // when this write fails, so a failure is logged, not raised.
                let workspace = Arc::clone(&worker.workspace);
                let written = tokio::task::spawn_blocking(move || {
                    summary::write(&workspace, &output, &terminal)
                })
                .await;
                match written {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(
                        code = error.code(),
                        %error,
                        "could not record slice summary; status computes it on request"
                    ),
                    Err(error) => tracing::warn!(%error, "slice summary task did not complete"),
                }
            }
        });
        Ok(response)
    }

    async fn execute(
        self: &Arc<Self>,
        staging_owner: &printable_workspace::ManagedScratch,
        source: &Path,
        params: &PrepareParams,
        colours: &[Option<String>],
        two_nozzles: bool,
        cancel: &CancellationToken,
    ) -> Result<SliceOutputs, ToolError> {
        use std::os::unix::process::CommandExt;
        let staging = staging_owner.path();
        let output = staging.join("output");
        let source_report = if source
            .extension()
            .is_some_and(|extension| extension == "3mf")
        {
            let options = layout::InspectOptions {
                minimum_gap_mm: params
                    .layout
                    .as_ref()
                    .and_then(|layout| layout.minimum_gap_mm)
                    .unwrap_or(0.),
                intended_interfaces: params
                    .layout
                    .as_ref()
                    .map(|layout| layout.intended_interfaces.clone())
                    .unwrap_or_default(),
                timeout_seconds: params.timeout_seconds,
                ..Default::default()
            };
            let inspected = tokio::select! {
                _ = cancel.cancelled() => return Err(slice_error("source layout inspection cancelled")),
                inspected = layout::run_worker(self,source,staging,&options,params.layout.as_ref()) => inspected,
            };
            match inspected {
                Ok(report) => report,
                Err(error) if params.layout.is_some() => return Err(error),
                Err(error) => json!({"state":"unmeasured","scope":"authored_source_solids",
                    "findings":[],"unresolved":["source_inspection_failed"],
                    "error":{"code":error.code(),"message":error.to_string()}}),
            }
        } else {
            json!({"state":"unmeasured","scope":"authored_source_solids","findings":[],
                "unresolved":["source_instance_inspection_requires_3mf"]})
        };
        let prepared_source = params.layout.as_ref().map(|_| staging.join("prepared.3mf"));
        let source = prepared_source.as_deref().unwrap_or(source);
        let prepared_source_sha256 = hash_file(source)?;
        let destination = slice_directory(&self.workspace, &params.project_id, &params.output_dir)?;
        let report_bytes = serde_json::to_vec(&source_report)?;
        let report_sha256 = provenance::digest(&report_bytes);
        let report_artifact = self.workspace.write_generated_bytes(
            &format!("{destination}/source-layout.json"),
            &report_bytes,
            false,
        )?;
        if let Some(prepared) = &prepared_source {
            self.workspace.commit_generated_artifact_bounded(
                &format!("{destination}/prepared.3mf"),
                prepared,
                false,
                u64::MAX,
            )?;
        }
        let findings = source_report["findings"]
            .as_array()
            .ok_or_else(|| slice_error("source layout report omitted findings"))?;
        let mut source_layout = json!({"state":source_report["state"],
                "scope":"authored_source_solids_before_native_transforms",
                "findings":findings,"findings_count":findings.len(),
                "unresolved":source_report["unresolved"],"error":source_report["error"],"report_sha256":report_sha256,
                "report_artifact":report_artifact,"prepared_source_sha256":prepared_source_sha256,
                "final_layout_preservation":"unmeasured"});
        if let Some(active) = self.active.lock().await.as_mut() {
            active.state["source_layout"] = source_layout.clone();
        }
        let progress_path = staging.join("progress.fifo");
        if !Command::new("/usr/bin/mkfifo")
            .arg(&progress_path)
            .status()
            .await?
            .success()
        {
            return Err(slice_error("cannot create native progress pipe"));
        }
        let progress_pipe = pipe::OpenOptions::new()
            .read_write(true)
            .open_receiver(&progress_path)?;
        let profile_paths = (0..params.filaments.len())
            .map(|i| {
                staging
                    .join(format!("filament-{i}.json"))
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>()
            .join(";");
        let mut command = Command::new(&self.binary);
        command
            .args([
                "--curr-bed-type",
                params.build_plate.native_name(),
                "--slice",
                &params.plate.to_string(),
                "--allow-newer-file",
                "--export-3mf",
                "model.gcode.3mf",
                "--outputdir",
            ])
            .arg(&output)
            .arg("--pipe")
            .arg(progress_path)
            .arg("--load-settings")
            .arg(format!(
                "{};{}",
                staging.join("printer.json").display(),
                staging.join("process.json").display()
            ))
            .args([
                "--load-filaments",
                &profile_paths,
                "--arrange",
                if params.auto_arrange { "1" } else { "0" },
                "--orient",
                if params.auto_orient { "1" } else { "0" },
            ]);
        if colours.iter().any(Option::is_some) {
            // Orca keeps the source colour for a slot whose entry is empty.
            command.arg("--filament-colour").arg(
                colours
                    .iter()
                    .map(|colour| colour.as_deref().unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join(";"),
            );
        }
        // Preparation admits a choice for every filament or for none.
        let requested: Option<Vec<_>> = params.filaments.iter().map(|x| x.nozzle).collect();
        if let Some(nozzles) = &requested {
            command
                .args(["--filament-map-mode", "Manual", "--filament-map"])
                .arg(
                    nozzles
                        .iter()
                        .map(|nozzle| nozzle.orca().to_string())
                        .collect::<Vec<_>>()
                        .join(","),
                );
        }
        command
            .arg(source)
            .current_dir(staging)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", staging)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        command.as_std_mut().process_group(0);
        staging_owner.retain_for_command(command.as_std_mut())?;
        let mut child = command.spawn()?;
        let group = ProcessGroup(child.id().expect("spawned child"));
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let out_task = tokio::spawn(read_log(stdout));
        let err_task = tokio::spawn(read_log(stderr));
        let worker = Arc::clone(self);
        let progress_task = tokio::spawn(async move {
            if let Err(error) = worker.read_progress(progress_pipe).await {
                tracing::warn!(%error, "native slicer progress stream failed");
            }
        });
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(slice_error("slice cancelled")),
            _ = tokio::time::sleep(Duration::from_secs(params.timeout_seconds)) => Err(slice_error("slice exceeded its deadline")),
            status = child.wait() => match status {
                Ok(status) if status.success() => Ok(()),
                Ok(status) => Err(native_failure(&output, status, &self.active).await),
                Err(error) => Err(ToolError::from(error)),
            }
        };
        drop(group);
        let _ = child.wait().await;
        progress_task.abort();
        let _ = progress_task.await;
        let stdout = out_task
            .await
            .map_err(|error| slice_error(&format!("stdout collection failed: {error}")))??;
        let stderr = err_task
            .await
            .map_err(|error| slice_error(&format!("stderr collection failed: {error}")))??;
        let destination = slice_directory(&self.workspace, &params.project_id, &params.output_dir)?;
        self.workspace.write_generated_bytes(
            &format!("{destination}/build-log.json"),
            &serde_json::to_vec(&json!({"stdout":stdout,"stderr":stderr}))?,
            false,
        )?;
        result?;
        let final_staging = staging.join("final-layout");
        std::fs::create_dir(&final_staging)?;
        let native_package = output.join("model.gcode.3mf");
        let native_package_sha256 = hash_file(&native_package)?;
        let final_options = layout::InspectOptions {
            timeout_seconds: params.timeout_seconds,
            ..Default::default()
        };
        let exported = tokio::select! {
            _ = cancel.cancelled() => return Err(slice_error("final layout inspection cancelled")),
            result = layout::run_worker(self,&native_package,&final_staging,&final_options,None) => result,
        };
        let mut exported = match exported {
            Ok(report) => report,
            Err(error) => {
                json!({"state":"unmeasured","findings":[],"unresolved":["exported_layout_inspection_failed"],
                "error":{"code":error.code(),"message":error.to_string()}})
            }
        };
        layout::apply_final_interfaces(&source_report, &mut exported, params.layout.as_ref());
        let mut preservation = layout::compare_final(
            &source_report,
            &exported,
            params.auto_arrange || params.auto_orient,
        );
        layout::check_requested_towers(&mut preservation, &exported, params.layout.as_ref());
        let tower_context = self.profiles.native_tower_context(
            exported["native_metadata"]["project_settings"]
                .as_object()
                .map(|_| &exported["native_metadata"]["project_settings"]),
        );
        let final_report = json!({"format_version":1,"scope":"native_exported_source_solids",
            "native_package_sha256":native_package_sha256,"prepared_source_sha256":prepared_source_sha256,
            "source_report_sha256":report_sha256,"layout":exported,"preservation":preservation,
            "tower_context":tower_context,"generated_footprints_source":"preflight.json:plates"});
        let bytes = serde_json::to_vec(&final_report)?;
        let final_artifact = self.workspace.write_generated_bytes(
            &format!("{destination}/final-layout.json"),
            &bytes,
            false,
        )?;
        let final_findings = preservation["findings"]
            .as_array()
            .expect("comparison findings");
        let final_layout = json!({"state":preservation["state"],"findings":final_findings,
            "findings_count":final_findings.len(),
            "unresolved":preservation["unresolved"],"error":exported["error"],"authored_feature_preservation":preservation["authored_feature_preservation"],
            "material_assignment_preservation":preservation["material_assignment_preservation"],
            "report_artifact":final_artifact,"report_sha256":provenance::digest(&bytes),
            "native_package_sha256":native_package_sha256});
        let native_solids = json!({"state":exported["state"],"scope":"native_exported_source_solids",
            "findings":exported["findings"].as_array().into_iter().flatten().collect::<Vec<_>>(),
            "findings_count":exported["findings"].as_array().map_or(0,Vec::len),
            "report_artifact":final_artifact,"report_sha256":provenance::digest(&bytes),"unresolved":exported["unresolved"]});
        let source_conflicts_resolved = (params.auto_arrange || params.auto_orient)
            && source_layout["state"] == "failed"
            && exported["state"] == "passed"
            && preservation["state"] == "passed";
        source_layout["final_layout_preservation"] = preservation["state"].clone();
        if let Some(active) = self.active.lock().await.as_mut() {
            active.state["final_layout"] = final_layout.clone();
            active.state["source_layout"] = source_layout.clone();
        }
        let workspace = Arc::clone(&self.workspace);
        let clearance = params.clearance.clone();
        let deadline = clearance.deadline();
        let cancellation = cancel.clone();
        let slots = params.filaments.len();
        let chosen_by = if params.loaded_on.is_some() {
            "printer_lookup"
        } else {
            "caller"
        };
        tokio::task::spawn_blocking(move || {
            // Checked before publication, so a wrong map leaves nothing to print.
            let nozzles = if two_nozzles {
                nozzles::report(&output, requested.as_deref(), slots, chosen_by)?
            } else {
                None
            };
            let mut artifacts = BTreeMap::new();
            let mut settings_substitutions = None;
            let mut native_warnings = None;
            let mut sliced_plates = BTreeSet::new();
            let (mut archive, native_settings) = match package::open(&native_package) {
                Ok(mut archive) => {
                    let settings = package::collision_settings(&mut archive);
                    (Some(archive), settings)
                }
                Err(error) => (None, Err(error)),
            };
            let mut entries = std::fs::read_dir(&output)?.collect::<Result<Vec<_>, _>>()?;
            entries.sort_by_key(|entry| entry.file_name());
            let mut plates = BTreeMap::new();
            for entry in entries {
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|name| invalid(&format!("native output name is not UTF-8: {}", name.display())))?;
                if ![Some("gcode"), Some("3mf"), Some("json")]
                    .contains(&entry.path().extension().and_then(|x| x.to_str()))
                {
                    continue;
                }
                if name == "result.json" {
                    let (bytes, substitutions, warnings) = public_native_result(&entry.path())?;
                    let artifact = workspace.write_generated_bytes(
                        &format!("{destination}/{name}"), &bytes, false,
                    )?;
                    artifacts.insert(
                        name,
                        json!({"artifact":artifact,"sha256":provenance::digest(&bytes)}),
                    );
                    settings_substitutions = substitutions;
                    native_warnings = warnings;
                    // An unreadable report is told in `native_warnings`.
                    let result: Value = serde_json::from_slice(&bytes).unwrap_or_default();
                    if result["return_code"] == 0 {
                        sliced_plates.extend(result["sliced_plates"].as_array().into_iter().flatten()
                            .filter_map(|item| item["id"].as_u64()));
                    }
                    continue;
                }
                let hash = hash_file(&entry.path())?;
                if name.ends_with(".gcode") {
                    let mut report = preflight::analyze(
                        &entry.path(),
                        native_settings.as_ref().unwrap_or(&Value::Null),
                        &clearance,
                        deadline,
                        &cancellation,
                    );
                    report["toolpath_sha256"] = json!(hash);
                    report["bed_settings_source"] =
                        json!("model.gcode.3mf:Metadata/project_settings.config");
                    if let Err(error) = &native_settings {
                        report["native_settings_error"] =
                            json!({"code":error.code(),"message":error.to_string()});
                    }
                    plates.insert(name.clone(), report);
                }
                let artifact = workspace.commit_generated_artifact_bounded(
                    &format!("{destination}/{name}"),
                    &entry.path(),
                    false,
                    u64::MAX,
                )?;
                artifacts.insert(name, json!({"artifact":artifact,"sha256":hash}));
            }
            if !artifacts.contains_key("model.gcode.3mf")
                || !artifacts.keys().any(|x| x.ends_with(".gcode"))
            {
                return Err(slice_error(
                    "native slice omitted its 3MF or toolpath; retained outputs require inspection",
                ));
            }
            // Match by native plate number after collecting all files. The CLI refuses
            // path conflicts before export, but a successful exit cannot prove clearance.
            for (name, report) in &mut plates {
                let number = name.strip_prefix("plate_").and_then(|s| s.strip_suffix(".gcode"))
                    .and_then(|s| s.parse::<u32>().ok()).filter(|&n| n > 0 && *name == format!("plate_{n}.gcode"));
                let reported = number.is_some_and(|n| sliced_plates.contains(&u64::from(n)));
                let bounds = number.and_then(|n| package::first_layer_bounds(archive.as_mut()?, n));
                report["orca"] = json!({
                    "path_conflicts": if reported { "none_reported" } else { "unavailable" },
                    "first_layer_estimate": bounds,
                    "toolhead_clearance_verified": false,
                });
            }
            let source_failed = source_layout["state"] == "failed" && !source_conflicts_resolved;
            let native_solids_failed = native_solids["state"] == "failed";
            let layout_failed = final_layout["state"] == "failed";
            let status = if source_failed || native_solids_failed || layout_failed || plates.values().any(|p| p["status"] == "blocked") {
                "blocked"
            } else if plates
                .values()
                .all(|p| p["status"] == "modeled_checks_passed")
                && (source_layout["state"] == "passed" || source_conflicts_resolved) && native_solids["state"]=="passed" && final_layout["state"] == "passed"
            {
                "modeled_checks_passed"
            } else {
                "unresolved"
            };
            let preflight = json!({"format_version":1,"status":status,
                "engine":{"name":"OrcaSlicer","version":ENGINE_VERSION,"source_revision":ENGINE_SOURCE_REVISION},
                "tower_context":tower_context,"source_layout":source_layout,
                "native_solids":native_solids,"source_conflicts_resolved_by_verified_native_layout":source_conflicts_resolved,
                "final_layout":final_layout,"plates":plates,"physical_result":"not_observed"});
            let bytes = serde_json::to_vec(&preflight)?;
            let artifact = workspace.write_generated_bytes(
                &format!("{destination}/preflight.json"),
                &bytes,
                false,
            )?;
            artifacts.insert(
                "preflight.json".into(),
                json!({"artifact":artifact,"sha256":provenance::digest(&bytes)}),
            );
            let mut preflight = preflight::compact(preflight);
            preflight["report_artifact"] = artifacts["preflight.json"]["artifact"].clone();
            preflight["report_sha256"] = json!(provenance::digest(&bytes));
            Ok(SliceOutputs {
                artifacts: json!(artifacts),
                preflight,
                settings_substitutions,
                native_warnings,
                nozzles,
            })
        })
        .await
        .map_err(|error| slice_error(&format!("slice publication task failed: {error}")))?
    }

    async fn read_progress(&self, pipe: pipe::Receiver) -> Result<(), std::io::Error> {
        let mut reader = BufReader::new(pipe);
        let mut line = Vec::new();
        let mut oversized = false;
        loop {
            line.clear();
            if (&mut reader)
                .take(4097)
                .read_until(b'\n', &mut line)
                .await?
                == 0
            {
                return Ok(());
            }
            oversized |= line.len() > 4096;
            if line.last() != Some(&b'\n') {
                oversized = true;
                continue;
            }
            if std::mem::take(&mut oversized) {
                continue;
            }
            let Ok(progress) = serde_json::from_slice::<NativeProgress>(&line) else {
                continue;
            };
            if !(0.0..=100.0).contains(&progress.total_percent)
                || progress
                    .plate_percent
                    .is_some_and(|percent| !(0.0..=100.0).contains(&percent))
            {
                continue;
            }
            let value = serde_json::to_value(progress).map_err(std::io::Error::other)?;
            self.active
                .lock()
                .await
                .as_mut()
                .expect("progress reader belongs to active slice")
                .state["progress"] = value;
        }
    }
}

fn slice_directory(
    workspace: &Workspace,
    project_id: &str,
    directory: &str,
) -> Result<String, ToolError> {
    let path = projects::resolve(workspace, project_id, &format!("{directory}/state.json"))?;
    Ok(path
        .strip_suffix("/state.json")
        .expect("resolved state path")
        .to_owned())
}

pub fn hash_file(path: &Path) -> Result<String, ToolError> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(slice_error("slice artifact requires a regular file"));
    }
    let mut digest = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

async fn read_log(pipe: impl tokio::io::AsyncRead + Unpin) -> Result<String, std::io::Error> {
    let mut output = Vec::new();
    crate::limits::read_tool_log(pipe, &mut output).await?;
    Ok(String::from_utf8_lossy(&output).into_owned())
}
struct ProcessGroup(u32);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}
fn invalid(message: &str) -> ToolError {
    ToolError::Validation(message.into())
}
fn slice_error(message: &str) -> ToolError {
    ToolError::Slice(message.into())
}

type PublicNativeResult = (
    Vec<u8>,
    Option<SettingsSubstitutions>,
    Option<NativeWarnings>,
);

/// The slicer's report as it is, with its setting substitutions and warnings.
fn public_native_result(path: &Path) -> Result<PublicNativeResult, ToolError> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(slice_error("native slice result requires a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let report: Value = match serde_json::from_slice(&bytes) {
        Ok(report) => report,
        Err(error) => {
            let reason = format!("the slicer's result.json is not valid JSON: {error}");
            return Ok((
                bytes,
                Some(SettingsSubstitutions::Unavailable {
                    reason: reason.clone(),
                }),
                Some(NativeWarnings::Unavailable { reason }),
            ));
        }
    };
    let substitutions = match &report["warnings"] {
        Value::Null => None,
        Value::Array(warnings) => Some(settings_substitutions(warnings)),
        other => Some(SettingsSubstitutions::Unavailable {
            reason: format!("the slicer's warnings are not a list: {other}"),
        }),
    };
    Ok((bytes, substitutions, NativeWarnings::read(&report)))
}

/// The setting and the text of each substitution, or the whole warning where it
/// has none.
fn settings_substitutions(warnings: &[Value]) -> SettingsSubstitutions {
    let each = |field: &str| {
        warnings
            .iter()
            .filter(|warning| warning["class"] == "config_value_substituted")
            .map(|warning| {
                warning[field]
                    .as_str()
                    .map_or_else(|| warning.to_string(), str::to_owned)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    SettingsSubstitutions::Reported {
        keys: each("key"),
        messages: each("text"),
    }
}

/// OrcaSlicer records each deliberate refusal in `result.json` with a nonzero
/// return code. A failed exit without that record is most likely a crash, so an
/// absent, unreadable or successful record is reported as one.
async fn native_failure(
    output: &Path,
    status: std::process::ExitStatus,
    active: &Mutex<Option<Active>>,
) -> ToolError {
    use std::os::unix::process::ExitStatusExt;
    let result = tokio::fs::read(output.join("result.json"))
        .await
        .and_then(|bytes| Ok(serde_json::from_slice::<Value>(&bytes)?));
    let unread = match &result {
        Ok(result) => format!("result.json says {result}"),
        Err(error) => format!("result.json: {error}"),
    };
    let reported = result.ok().and_then(|result| {
        let code = result["return_code"].as_i64().filter(|code| *code != 0)?;
        let message = result["error_string"].as_str().unwrap_or("").trim();
        Some((
            code,
            message.to_owned(),
            result["plate_index"].as_u64().filter(|n| *n > 0),
        ))
    });
    ToolError::Slice(match reported {
        Some((-101, message, plate)) => {
            // CLI_GCODE_PATH_CONFLICTS does not identify either path in result.json.
            if let Some(job) = active.lock().await.as_mut() {
                job.state["preflight"] = json!({"status":"blocked","physical_result":"not_observed",
                    "orca":{"path_conflicts":"detected","plate":plate,"return_code":-101}});
            }
            let location = plate.map_or_else(String::new, |n| format!(" on plate {n}"));
            let reason = if message.is_empty() {
                "G-code conflicts detected. Check object spacing and the prime tower position if one is present."
            } else {
                &message
            };
            format!(
                "OrcaSlicer refused the slice{location}: {reason} (return code -101); inspect build-log.json"
            )
        }
        Some((code, message, _)) if !message.is_empty() => format!(
            "OrcaSlicer refused the slice: {message} (return code {code}); inspect build-log.json"
        ),
        Some((code, _, _)) => {
            format!("OrcaSlicer refused the slice with return code {code}; inspect build-log.json")
        }
        // Only the kernel sends this signal to a slice that was not cancelled.
        // The launcher reports it as an exit status of 128 plus the signal.
        None if status.signal() == Some(libc::SIGKILL)
            || status.code() == Some(128 + libc::SIGKILL) =>
        {
            format!(
                "OrcaSlicer was stopped because the slicer ran out of memory. Raise PRINTABLE_SLICER_MEMORY, or print a smaller or simpler model ({status}; {unread}); inspect build-log.json"
            )
        }
        None => format!(
            "OrcaSlicer exited without reporting a failure ({status}; {unread}), which usually means it crashed; inspect build-log.json"
        ),
    })
}
