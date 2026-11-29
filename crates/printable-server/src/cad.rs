//! Project CAD builds delegated to a dedicated native worker.

pub mod inspection;
mod progress;
pub mod qualification;

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use printable_workspace::Workspace;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{Mutex, Semaphore, oneshot},
};
use tokio_util::sync::CancellationToken;

use crate::{error::ToolError, projects};

const MAX_LOG_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildParams {
    pub project_id: String,
    /// Project-relative Python script or STEP source, retained with the build.
    pub source: String,
    /// New project-relative directory for this build's inputs, outputs, and report.
    pub output_dir: String,
    /// JSON values available to a modeling script as the parameters dictionary.
    #[serde(default)]
    pub parameters: BTreeMap<String, Value>,
    /// Additional project-relative input files, copied with their relative paths.
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default = "linear_tolerance")]
    pub linear_tolerance_mm: f64,
    #[serde(default = "angular_tolerance")]
    pub angular_tolerance_rad: f64,
    #[serde(default = "timeout_seconds")]
    pub timeout_seconds: u64,
    /// Build the exact retained source and parameters of this design revision.
    pub revision: Option<projects::revisions::Identity>,
    /// Return retained admission state immediately, then poll status by output_dir.
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub qualification: qualification::Requirements,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportParams {
    pub project_id: String,
    /// Project-relative STEP source; every assembly instance is retained.
    pub source: String,
    pub output_dir: String,
    #[serde(default = "linear_tolerance")]
    pub linear_tolerance_mm: f64,
    #[serde(default = "angular_tolerance")]
    pub angular_tolerance_rad: f64,
    #[serde(default = "timeout_seconds")]
    pub timeout_seconds: u64,
    pub revision: Option<projects::revisions::Identity>,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub qualification: qualification::Requirements,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildHandle {
    pub project_id: String,
    pub output_dir: String,
}

fn linear_tolerance() -> f64 {
    0.05
}
fn angular_tolerance() -> f64 {
    0.1
}
fn timeout_seconds() -> u64 {
    600
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(
    tag = "action",
    content = "params",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum CadRequest {
    Model(BuildParams),
    ImportStep(ImportParams),
    Inspect(inspection::InspectParams),
    Export(inspection::InspectParams),
    Status(BuildHandle),
    Cancel(BuildHandle),
}

crate::tools::workflows::routed_request! {
    // The read-only `cad_build_read` tool.
    pub enum CadBuildReadTool {
        Read Status(BuildHandle) => "printable_cad_build" as CadRequest::Status,
    }
}

crate::tools::workflows::routed_request! {
    // The writing `cad_build` tool.
    pub enum CadBuildTool {
        Write Model(BuildParams) => "printable_cad_build" as CadRequest::Model,
        Write ImportStep(ImportParams) => "printable_cad_build" as CadRequest::ImportStep,
        Write Inspect(inspection::InspectParams) => "printable_cad_build" as CadRequest::Inspect,
        Write Export(inspection::InspectParams) => "printable_cad_build" as CadRequest::Export,
        Write Cancel(BuildHandle) => "printable_cad_build" as CadRequest::Cancel,
    }
}

impl CadRequest {
    fn parts(&self) -> Result<(&str, std::borrow::Cow<'_, BuildParams>), ToolError> {
        Ok(match self {
            Self::Model(params) => ("model", std::borrow::Cow::Borrowed(params)),
            Self::Inspect(params) => ("inspect", std::borrow::Cow::Owned(params.build_params())),
            Self::Export(params) => ("export", std::borrow::Cow::Owned(params.build_params())),
            Self::ImportStep(params) => (
                "import_step",
                std::borrow::Cow::Owned(BuildParams {
                    project_id: params.project_id.clone(),
                    source: params.source.clone(),
                    output_dir: params.output_dir.clone(),
                    parameters: BTreeMap::new(),
                    inputs: Vec::new(),
                    linear_tolerance_mm: params.linear_tolerance_mm,
                    angular_tolerance_rad: params.angular_tolerance_rad,
                    timeout_seconds: params.timeout_seconds,
                    revision: params.revision.clone(),
                    background: params.background,
                    qualification: params.qualification.clone(),
                }),
            ),
            Self::Status(_) | Self::Cancel(_) => {
                return Err(ToolError::Validation(
                    "CAD status and cancellation do not contain build parameters".into(),
                ));
            }
        })
    }

    fn validate(&self, workspace: &Workspace) -> Result<String, ToolError> {
        if let Self::Status(handle) | Self::Cancel(handle) = self {
            return build_directory(workspace, handle);
        }
        if let Self::Inspect(params) | Self::Export(params) = self {
            params.validate()?;
            if matches!(self, Self::Export(_)) && params.exports.is_empty() {
                return Err(ToolError::Validation(
                    "CAD export requires at least one requested format".into(),
                ));
            }
        }
        let (action, p) = self.parts()?;
        p.qualification.validate()?;
        if let Some(identity) = &p.revision {
            let revision = projects::revisions::get(workspace, &p.project_id, identity)?;
            let mut inputs = p.inputs.clone();
            inputs.push(p.source.clone());
            inputs.sort();
            inputs.dedup();
            let parameters_match = p.parameters.len() == revision.manifest.parameters.len()
                && revision.manifest.parameters.iter().all(|(key, parameter)| {
                    p.parameters.get(key).and_then(Value::as_f64) == Some(parameter.value)
                });
            if p.source != revision.source
                || !parameters_match
                || inputs != revision.files.keys().cloned().collect::<Vec<_>>()
            {
                return Err(ToolError::Validation(
                    "CAD source, inputs, and parameters must match the selected immutable revision"
                        .into(),
                ));
            }
        }
        let extension = Path::new(&p.source)
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if (action == "model" && extension != "py")
            || (action == "import_step" && !matches!(extension.as_str(), "step" | "stp"))
            || (matches!(action, "inspect" | "export")
                && !match self {
                    Self::Inspect(p) | Self::Export(p) if p.model.is_some() => {
                        extension == "cadmodel"
                    }
                    _ => matches!(extension.as_str(), "py" | "step" | "stp"),
                })
            || !(0.001..=10.0).contains(&p.linear_tolerance_mm)
            || !(0.01..=1.0).contains(&p.angular_tolerance_rad)
            || p.timeout_seconds == 0
            || std::time::Instant::now()
                .checked_add(Duration::from_secs(p.timeout_seconds))
                .is_none()
        {
            return Err(ToolError::Validation("CAD requires a Python/STEP source, linear tolerance 0.001–10 mm, angular tolerance 0.01–1 rad, a positive runtime-representable timeout".into()));
        }
        projects::resolve(workspace, &p.project_id, &p.source)?;
        for input in &p.inputs {
            projects::resolve(workspace, &p.project_id, input)?;
        }
        let report = projects::resolve(
            workspace,
            &p.project_id,
            &format!("{}/report.json", p.output_dir),
        )?;
        Ok(report
            .strip_suffix("/report.json")
            .expect("known suffix")
            .into())
    }
}

pub async fn forward(
    workspace: &Workspace,
    endpoint: Option<&str>,
    request: CadRequest,
) -> Result<Value, ToolError> {
    request.validate(workspace)?;
    let endpoint = endpoint.ok_or_else(|| ToolError::Cad("CAD worker is not configured".into()))?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| ToolError::Cad("cannot initialize CAD connection".into()))?;
    let mut response = client
        .post(format!("{}/build", endpoint.trim_end_matches('/')))
        .json(&request)
        .send()
        .await
        .map_err(|_| {
            ToolError::Cad(
                "CAD connection failed; query cad_build_read.status with the same project_id and output_dir before deciding whether to submit again".into(),
            )
        })?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| {
        ToolError::Cad(
            "CAD response interrupted; query cad_build_read.status with the same build handle"
                .into(),
        )
    })? {
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    if !status.is_success() {
        return Err(ToolError::Cad(
            value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("CAD worker rejected build")
                .into(),
        ));
    }
    Ok(value)
}

pub struct CadWorker {
    pub workspace: Arc<Workspace>,
    pub python: std::path::PathBuf,
    pub script: std::path::PathBuf,
    pub admission: Arc<Semaphore>,
    active: Mutex<Option<Active>>,
}

struct Active {
    output: String,
    state: Value,
    cancel: CancellationToken,
    alive: Arc<std::sync::atomic::AtomicBool>,
    native_directory: Option<std::path::PathBuf>,
}

struct ExecutionGuard(Arc<std::sync::atomic::AtomicBool>);
impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

fn build_directory(workspace: &Workspace, handle: &BuildHandle) -> Result<String, ToolError> {
    let path = projects::resolve(
        workspace,
        &handle.project_id,
        &format!("{}/state.json", handle.output_dir),
    )?;
    Ok(path
        .strip_suffix("/state.json")
        .expect("known suffix")
        .to_owned())
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

impl CadWorker {
    pub fn new(
        workspace: Arc<Workspace>,
        python: std::path::PathBuf,
        script: std::path::PathBuf,
    ) -> Self {
        Self {
            workspace,
            python,
            script,
            admission: Arc::new(Semaphore::new(1)),
            active: Mutex::new(None),
        }
    }

    pub async fn build(self: &Arc<Self>, request: CadRequest) -> Result<Value, ToolError> {
        match request {
            CadRequest::Status(handle) => return self.status(handle, false).await,
            CadRequest::Cancel(handle) => return self.status(handle, true).await,
            _ => {}
        }
        let output = request.validate(&self.workspace)?;
        let (_, params) = request.parts()?;
        let background = params.background;
        let permit = Arc::clone(&self.admission).try_acquire_owned().map_err(|_| {
            ToolError::Cad("CAD worker is busy; no build was admitted. Inspect your active build with cad_build_read.status before submitting another revision".into())
        })?;
        let handle = BuildHandle {
            project_id: params.project_id.clone(),
            output_dir: params.output_dir.clone(),
        };
        let state = json!({"build":handle,"status":"admitted","phase":"input_snapshot","admitted_at_unix_ms":now_ms(),
            "execution_timeout_seconds":params.timeout_seconds,"cancel_requested":false,"progress":null});
        let mut active = self.active.lock().await;
        if !self.workspace.create_public_directory(&output)? {
            return Err(ToolError::Cad("build directory already exists; query cad_build_read.status, then use a new output_dir for a revision".into()));
        }
        self.workspace.write_generated_bytes(
            &format!("{output}/request.json"),
            &serde_json::to_vec(&json!({"request":request,"sources":null}))?,
            false,
        )?;
        self.persist_state(&output, &state, false)?;
        let cancel = CancellationToken::new();
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let execution_guard = ExecutionGuard(Arc::clone(&alive));
        *active = Some(Active {
            output: output.clone(),
            state: state.clone(),
            cancel: cancel.clone(),
            alive,
            native_directory: None,
        });
        drop(active);
        let worker = Arc::clone(self);
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let _execution_guard = execution_guard;
            let _permit = permit;
            let result = worker.run_build(request, &output, &cancel).await;
            let mut active = worker.active.lock().await;
            let job = active
                .as_ref()
                .expect("admitted build owns worker capacity");
            let mut terminal = job.state.clone();
            terminal["phase"] = json!("terminal");
            terminal["finished_at_unix_ms"] = json!(now_ms());
            terminal["cancel_requested"] = json!(cancel.is_cancelled());
            match &result {
                Ok(value) => {
                    terminal["status"] = json!("completed");
                    terminal["result"] = value.clone();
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
            let response = match worker.persist_state(&output, &terminal, true) {
                Ok(()) => result,
                Err(error) => {
                    tracing::error!(code = error.code(), "could not persist terminal CAD state");
                    Err(ToolError::Cad("CAD completion could not be recorded; inspect status and retained outputs before retrying".into()))
                }
            };
            *active = None;
            let _ = sender.send(response);
        });
        if background {
            Ok(state)
        } else {
            receiver.await.map_err(|_| {
                ToolError::Cad(
                    "CAD result delivery ended; query retained status before retrying".into(),
                )
            })?
        }
    }

    fn persist_state(&self, output: &str, state: &Value, overwrite: bool) -> Result<(), ToolError> {
        self.workspace.write_generated_bytes(
            &format!("{output}/state.json"),
            &serde_json::to_vec(state)?,
            overwrite,
        )?;
        Ok(())
    }

    async fn status(&self, handle: BuildHandle, cancel: bool) -> Result<Value, ToolError> {
        let output = build_directory(&self.workspace, &handle)?;
        let mut active = self.active.lock().await;
        if let Some(job) = active.as_mut().filter(|job| {
            job.output == output && job.alive.load(std::sync::atomic::Ordering::Acquire)
        }) {
            if cancel {
                job.cancel.cancel();
            }
            if let Some(directory) = &job.native_directory {
                progress::observe(directory, &mut job.state);
            }
            let mut state = job.state.clone();
            state["cancel_requested"] = json!(job.cancel.is_cancelled());
            return Ok(state);
        }
        match self
            .workspace
            .read_generated_bytes(&format!("{output}/state.json"))
        {
            Ok((_, bytes)) => {
                let mut state: Value = serde_json::from_slice(&bytes)?;
                if matches!(state["status"].as_str(), Some("admitted" | "running")) {
                    state["status"] = json!("interrupted");
                    state["error"] = json!(
                        "no active worker owns this build; inspect retained report and artifacts before submitting a new revision"
                    );
                }
                Ok(state)
            }
            Err(printable_workspace::WsError::NotFound(_)) => {
                // Older completed builds remain retrievable without inventing progress.
                match self.workspace.read_generated_bytes(&format!("{output}/report.json")) {
                    Ok((_, bytes)) => Ok(json!({"build":handle,"status":"completed","phase":"terminal","result":serde_json::from_slice::<Value>(&bytes)?,"history":"legacy_report"})),
                    Err(printable_workspace::WsError::NotFound(_)) => Err(ToolError::Cad("no retained CAD state or completed report was found; inspect the output directory before submitting again".into())),
                    Err(error) => Err(error.into()),
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn run_build(
        &self,
        request: CadRequest,
        output: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let workspace = Arc::clone(&self.workspace);
        let (action, params) = request.parts()?;
        let mut names = params.inputs.clone();
        names.push(params.source.clone());
        names.sort();
        names.dedup();
        let id = params.project_id.clone();
        let revision = params
            .revision
            .as_ref()
            .map(|identity| projects::revisions::get(&workspace, &id, identity))
            .transpose()?;
        let input_bytes = names.iter().try_fold(0_u64, |total, name| {
            let path = projects::resolve(&workspace, &id, name)?;
            let retained = revision
                .as_ref()
                .map_or(path.as_str(), |r| r.files[name].snapshot.as_str());
            total
                .checked_add(workspace.stat_artifact(retained)?.size_bytes)
                .ok_or_else(|| {
                    ToolError::Cad("CAD input sizes exceed the runtime integer range".into())
                })
        })?;
        let staging = Arc::new(self.workspace.scratch(input_bytes, "cad")?);
        let input_root = staging.path().join("inputs");
        std::fs::create_dir(&input_root)?;
        let staging_inputs = input_root.clone();
        let staging_owner = Arc::clone(&staging);
        let sources = tokio::task::spawn_blocking(move || {
            let _staging_owner = staging_owner;
            let mut sources = Vec::new();
            for name in names {
                let path = projects::resolve(&workspace, &id, &name)?;
                let retained = revision.as_ref().map(|r| &r.files[&name]);
                let snapshot = workspace.snapshot_artifact(retained.map_or(path.as_str(), |s| s.snapshot.as_str()))?;
                let destination = staging_inputs.join(&name);
                std::fs::create_dir_all(destination.parent().expect("input parent"))?;
                std::fs::copy(snapshot.path(), &destination)?;
                let sha256 = hash_file(&destination)?;
                if retained.is_some_and(|s| s.sha256 != sha256 || s.size_bytes != snapshot.meta().size_bytes) {
                    return Err(ToolError::Validation("retained revision source identity changed; restore verified source bytes before building".into()));
                }
                sources.push(json!({"path":path,"snapshot":format!("inputs/{name}"),"sha256":sha256}));
            }
            Ok::<_,ToolError>(sources)
        }).await.map_err(|_| ToolError::Cad("CAD input staging task failed".into()))??;
        let mut native = json!({"action":action,"source":format!("inputs/{}",params.source),"parameters":params.parameters,"linear_tolerance_mm":params.linear_tolerance_mm,"angular_tolerance_rad":params.angular_tolerance_rad});
        if let CadRequest::Inspect(inspection) | CadRequest::Export(inspection) = &request {
            native["inspection"] = serde_json::to_value(inspection)?;
            if let Some(model) = &inspection.model {
                let staged = input_root.join(&params.source);
                if !hash_file(&staged)?.eq_ignore_ascii_case(&model.sha256) {
                    return Err(ToolError::Validation("retained CAD model digest changed; use the original artifact or explicitly create a new model".into()));
                }
                native["reuse_model"] = json!(true);
            }
        }
        std::fs::write(
            staging.path().join("request.json"),
            serde_json::to_vec(&native)?,
        )?;
        let result = async {
            self.workspace.write_generated_bytes(
                &format!("{output}/request.json"),
                &serde_json::to_vec(&json!({"request":request,"sources":sources}))?,
                true,
            )?;
            let mut retained_inputs = params.inputs.clone();
            retained_inputs.push(params.source.clone());
            retained_inputs.sort();
            retained_inputs.dedup();
            for name in &retained_inputs {
                let destination = format!("{output}/inputs/{name}");
                self.workspace.commit_generated_artifact_bounded(
                    &destination,
                    &input_root.join(name),
                    false,
                    u64::MAX,
                )?;
            }
            if cancel.is_cancelled() {
                return Err(ToolError::Cad(
                    "CAD build cancelled before native execution".into(),
                ));
            }
            {
                let mut active = self.active.lock().await;
                let job = active.as_mut().expect("admitted build owns capacity");
                job.native_directory = Some(staging.path().to_owned());
                let state = &mut job.state;
                state["status"] = json!("running");
                state["phase"] = json!("native_execution");
                state["native_started_at_unix_ms"] = json!(now_ms());
                self.persist_state(output, state, true)?;
            }
            let result = self.execute(&staging, params.timeout_seconds, cancel).await;
            let progress = {
                let mut active = self.active.lock().await;
                let state = &mut active.as_mut().expect("admitted build owns capacity").state;
                progress::observe(staging.path(), state)
            };
            let log = staging.path().join("build-log.json");
            if result.is_err() {
                let mut retained = progress
                    .map(|value| value.completed_artifacts)
                    .unwrap_or_default();
                retained.sort_by_key(|name| name != "measurements.json");
                match log.try_exists() {
                    Ok(true) => retained.push("build-log.json".into()),
                    Ok(false) => {}
                    Err(error) => {
                        self.record_publication_error(
                            &format!("{output}/build-log.json"),
                            &ToolError::Io(error),
                        )
                        .await
                    }
                }
                for name in retained {
                    let (path, maximum) = if name == "build-log.json" {
                        (log.clone(), MAX_LOG_BYTES * 16)
                    } else {
                        (staging.path().join("output").join(&name), u64::MAX)
                    };
                    let destination = format!("{output}/{name}");
                    let published = (|| -> Result<Value, ToolError> {
                        let artifact = self.workspace.commit_generated_artifact_bounded(
                            &destination,
                            &path,
                            false,
                            maximum,
                        )?;
                        Ok(json!({"artifact":artifact,"sha256":hash_file(&path)?}))
                    })();
                    match published {
                        Ok(artifact) => self.record_available(artifact).await,
                        Err(error) => self.record_publication_error(&destination, &error).await,
                    }
                }
            } else if !matches!(action, "inspect" | "export") && log.try_exists()? {
                let artifact = self.workspace.commit_generated_artifact_bounded(
                    &format!("{output}/build-log.json"),
                    &log,
                    false,
                    MAX_LOG_BYTES * 16,
                )?;
                self.record_available(json!({"artifact":artifact,"sha256":hash_file(&log)?}))
                    .await;
            }
            match result {
                Ok(()) if matches!(action, "inspect" | "export") => {
                    let reference = match &request {
                        CadRequest::Inspect(p) | CadRequest::Export(p) => p.model.as_ref(),
                        _ => unreachable!("inspection action"),
                    };
                    self.commit_inspection(staging.path(), output, &params.project_id, reference)
                }
                Ok(()) => self.commit(
                    staging.path(),
                    output,
                    &params.project_id,
                    params.revision.as_ref(),
                    &params.qualification,
                ),
                Err(error) => Err(error),
            }
        }
        .await;
        if let Err(ref error) = result {
            let destination = format!("{output}/failure.json");
            if let Err(retention_error) = self.workspace.write_generated_bytes(
                &destination,
                &serde_json::to_vec(&json!({"error":error.to_string()}))?,
                false,
            ) {
                self.record_publication_error(&destination, &retention_error.into())
                    .await;
            }
        }
        result
    }

    fn commit_inspection(
        &self,
        staging: &Path,
        output: &str,
        project: &str,
        reference: Option<&inspection::ModelReference>,
    ) -> Result<Value, ToolError> {
        let mut report: inspection::Report =
            serde_json::from_reader(open_native_file(&staging.join("output/report.json"))?)?;
        for export in &report.exports {
            if matches!(export.status, inspection::ExportStatus::Completed)
                && export.filename.as_deref() != Some(export.format.filename())
            {
                return Err(ToolError::Cad(
                    "native export filename does not match its declared format".into(),
                ));
            }
        }

        // Preserve verified answers before optional publication can consume storage.
        let mut measurements = serde_json::to_value(&report)?;
        measurements
            .as_object_mut()
            .expect("inspection report")
            .remove("exports");
        measurements["scope"] = json!("cad_measurements");
        measurements["completion"] = json!("partial");
        let bytes = serde_json::to_vec(&measurements)?;
        let artifact = self.workspace.write_generated_bytes(
            &format!("{output}/measurements.json"),
            &bytes,
            false,
        )?;
        let mut artifacts =
            vec![json!({"artifact":artifact, "sha256":projects::revisions::digest(&bytes)})];
        let mut publication_errors = Vec::new();
        let mut publish = |name: &str| {
            let (path, maximum) = if name == "build-log.json" {
                (staging.join(name), MAX_LOG_BYTES * 16)
            } else {
                (staging.join("output").join(name), u64::MAX)
            };
            let attempt = (|| -> Result<Value, ToolError> {
                let artifact = self.workspace.commit_generated_artifact_bounded(
                    &format!("{output}/{name}"),
                    &path,
                    false,
                    maximum,
                )?;
                Ok(json!({"artifact":artifact,"sha256":hash_file(&path)?}))
            })();
            match attempt {
                Ok(value) => Some(value),
                Err(error) => {
                    publication_errors.push(json!({"artifact":format!("{output}/{name}"),"code":error.code(),
                        "message":"Artifact publication was not confirmed; inspect the retained output directory before retrying."}));
                    None
                }
            }
        };
        if let Some(artifact) = publish("components.json") {
            artifacts.push(artifact);
        }
        let mut model_reference = reference.map(|reference| json!({"path":reference.path,"sha256":reference.sha256.to_ascii_lowercase()}));
        let model = staging.join("output/model.cadmodel");
        if model.try_exists()?
            && let Some(artifact) = publish("model.cadmodel")
        {
            let path = format!("{output}/model.cadmodel");
            let project_root = projects::resolve(&self.workspace, project, "model.cadmodel")?;
            let root = project_root
                .strip_suffix("model.cadmodel")
                .expect("known suffix");
            model_reference = Some(
                json!({"path":path.strip_prefix(root).expect("project output"),"sha256":artifact["sha256"]}),
            );
            artifacts.push(artifact);
        }
        for export in &mut report.exports {
            if matches!(export.status, inspection::ExportStatus::Completed) {
                match publish(export.format.filename()) {
                    Some(artifact) => artifacts.push(artifact),
                    None => {
                        export.status = inspection::ExportStatus::PublicationUnconfirmed;
                        export.error = Some("Output publication was not confirmed; inspect publication_errors and the output directory before retrying.".into());
                    }
                }
            }
        }
        if staging.join("build-log.json").try_exists()?
            && let Some(artifact) = publish("build-log.json")
        {
            artifacts.push(artifact);
        }
        let partial = !publication_errors.is_empty()
            || report
                .answers
                .iter()
                .any(|answer| matches!(answer.status, inspection::AnswerStatus::Unavailable))
            || report
                .exports
                .iter()
                .any(|export| !matches!(export.status, inspection::ExportStatus::Completed));
        let mut result = json!({"completion":if partial {"partial"} else {"completed"}, "scope":"cad_inspection",
            "inspection":report,"build_directory":output,"artifacts":artifacts,"publication_errors":publication_errors});
        if let Some(reference) = model_reference {
            result["model"] = reference;
        }
        self.workspace.write_generated_bytes(
            &format!("{output}/report.json"),
            &serde_json::to_vec(&result)?,
            false,
        )?;
        Ok(result)
    }

    async fn record_available(&self, artifact: Value) {
        let mut active = self.active.lock().await;
        let state = &mut active.as_mut().expect("admitted build owns capacity").state;
        if state.get("available_artifacts").is_none() {
            state["available_artifacts"] = json!([]);
        }
        state["available_artifacts"]
            .as_array_mut()
            .expect("artifact array")
            .push(artifact);
    }

    async fn record_publication_error(&self, artifact: &str, error: &ToolError) {
        let mut active = self.active.lock().await;
        let state = &mut active.as_mut().expect("admitted build owns capacity").state;
        state.as_object_mut().expect("CAD state")
            .entry("publication_errors").or_insert_with(|| json!([]))
            .as_array_mut().expect("publication errors")
            .push(json!({"artifact":artifact,"code":error.code(),
                "message":"Artifact publication was not confirmed; inspect the output directory before retrying."}));
    }

    async fn execute(
        &self,
        staging: &printable_workspace::ManagedScratch,
        timeout: u64,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        let directory = staging.path();
        let mut command = Command::new(&self.python);
        command
            .arg("-I")
            .arg(&self.script)
            .arg(directory)
            .current_dir(directory.join("inputs"))
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", directory)
            .env("OMP_NUM_THREADS", "2")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        command.as_std_mut().process_group(0);
        staging.retain_for_command(command.as_std_mut())?;
        let mut child = command.spawn()?;
        let group = ProcessGroup(child.id().expect("spawned process"));
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let run = async {
            let (status, stdout, stderr) = tokio::join!(
                child.wait(),
                bounded_log(stdout, &mut out),
                bounded_log(stderr, &mut err),
            );
            stdout?;
            stderr?;
            if !status?.success() {
                return Err(ToolError::Cad(
                    "native CAD build failed; inspect build-log.json".into(),
                ));
            }
            Ok(())
        };
        let result = tokio::select! {
            biased;
            result = tokio::time::timeout(Duration::from_secs(timeout), run) => result
            .unwrap_or_else(|_| Err(ToolError::Cad("CAD build exceeded its native execution deadline".into()))),
            _ = cancel.cancelled() => Err(ToolError::Cad("CAD build cancelled during native execution".into())),
        };
        drop(group);
        child.start_kill()?;
        child.wait().await?;
        let log =
            json!({"stdout":String::from_utf8_lossy(&out),"stderr":String::from_utf8_lossy(&err)});
        std::fs::write(directory.join("build-log.json"), serde_json::to_vec(&log)?)?;
        result
    }

    fn commit(
        &self,
        staging: &Path,
        output: &str,
        project: &str,
        identity: Option<&projects::revisions::Identity>,
        requirements: &qualification::Requirements,
    ) -> Result<Value, ToolError> {
        let mut report_file = open_native_file(&staging.join("output/report.json"))?;
        let mut report_bytes = Vec::new();
        std::io::Read::read_to_end(&mut report_file, &mut report_bytes)?;
        let report: Value = serde_json::from_slice(&report_bytes)?;
        let mut artifacts = Vec::new();
        for name in ["model.step", "model.stl", "model.glb", "components.json"] {
            let path = staging.join("output").join(name);
            let meta = self.workspace.commit_generated_artifact_bounded(
                &format!("{output}/{name}"),
                &path,
                false,
                u64::MAX,
            )?;
            artifacts.push(json!({"artifact":meta,"sha256":hash_file(&path)?}));
        }
        let qualification = qualification::assess(&report, requirements);
        let mut result = json!({"completion":"completed","qualification":qualification,"report":report,"artifacts":artifacts,"build_directory":output});
        if let Some(identity) = identity {
            let revision = projects::revisions::get(&self.workspace, project, identity)?;
            result["revision"] = json!(identity);
            result["requirements"] = revision.manifest.assess(&report);
            let retained = format!(
                ".printable/revisions/{project}/{}/measurements/{}.json",
                identity.id,
                crate::upload::random_hex_id()?
            );
            let bytes = serde_json::to_vec(&result)?;
            self.workspace
                .write_reserved_artifact(&retained, &bytes, false)?;
            result["measurement"] =
                json!({"path":retained,"sha256":projects::revisions::digest(&bytes)});
        }
        self.workspace.write_generated_bytes(
            &format!("{output}/report.json"),
            &serde_json::to_vec(&result)?,
            false,
        )?;
        Ok(result)
    }
}

fn open_native_file(path: &Path) -> Result<std::fs::File, ToolError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(ToolError::Cad(
            "native CAD output must be a regular file".into(),
        ));
    }
    Ok(file)
}

fn hash_file(path: &Path) -> Result<String, ToolError> {
    let mut file = open_native_file(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let read = std::io::Read::read(&mut file, &mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

async fn bounded_log(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
    result: &mut Vec<u8>,
) -> Result<(), std::io::Error> {
    let mut buffer = [0; 8192];
    loop {
        let count = pipe.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let keep = count.min((MAX_LOG_BYTES as usize).saturating_sub(result.len()));
        result.extend_from_slice(&buffer[..keep]);
    }
    Ok(())
}

struct ProcessGroup(u32);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // The child creates its own process group before any user code runs.
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}

use std::os::unix::process::CommandExt;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::ProjectRequest;
    use std::os::unix::fs::PermissionsExt;

    fn workspace(root: &Path) -> Arc<Workspace> {
        let workspace = Arc::new(Workspace::open(Some(root), None).unwrap());
        projects::dispatch(
            &workspace,
            serde_json::from_value::<ProjectRequest>(
                json!({"action":"create","params":{"project_id":"cad","name":"CAD"}}),
            )
            .unwrap(),
        )
        .unwrap();
        workspace
            .write_artifact("projects/cad/source.py", b"original source", false)
            .unwrap();
        workspace
    }

    fn request() -> CadRequest {
        serde_json::from_value(json!({"action":"model","params":{"project_id":"cad","source":"source.py","output_dir":"builds/one"}})).unwrap()
    }

    #[test]
    fn inspection_admission_and_selected_contract_preserve_scope() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(root.path());
        let input = json!({"action":"inspect","params":{
            "project_id":"cad", "source":"source.py", "output_dir":"inspection/one",
            "selection":{"name_contains":"USB"}, "timeout_seconds":7200
        }});
        let request: CadRequest = serde_json::from_value(input.clone()).unwrap();
        assert!(request.parts().unwrap().1.background);
        assert_eq!(
            request.validate(&workspace).unwrap(),
            "projects/cad/inspection/one"
        );
        for change in [
            json!({"limit":0}),
            json!({"selection":{"region_mm":{"min":[1,0,0],"max":[0,1,1]}}}),
        ] {
            let mut invalid = input.clone();
            invalid["params"]
                .as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            assert!(
                serde_json::from_value::<CadRequest>(invalid)
                    .unwrap()
                    .validate(&workspace)
                    .is_err()
            );
        }
        let contract = crate::resources::contracts::read(
            "printable://contracts/cad_build/inspect",
            crate::tools::workflows::Availability::default(),
        )
        .unwrap();
        assert_eq!(contract["output_schema_scope"], "action");
        assert!(
            contract["outputSchema"]
                .to_string()
                .contains("missing_component_ids")
        );
        assert!(
            !contract["outputSchema"]
                .to_string()
                .contains("\"qualification\"")
        );
    }

    #[test]
    fn inspection_publishes_answers_without_delivery_artifacts() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(root.path());
        let worker = CadWorker::new(
            workspace.clone(),
            root.path().join("unused"),
            root.path().join("unused.py"),
        );
        let staging = root.path().join("native");
        std::fs::create_dir_all(staging.join("output")).unwrap();
        let report = json!({"cadquery_version":"test", "units":"mm", "frame":"assembly",
            "bounds_method":"native_geometry_without_triangulation", "component_count":0,
            "matched_count":0,"offset":0,"next_offset":null,"components":[],"missing_component_ids":["absent"]});
        std::fs::write(
            staging.join("output/report.json"),
            serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
        std::fs::write(
            staging.join("output/components.json"),
            b"{\"nodes\":{},\"components\":[]}",
        )
        .unwrap();
        let result = worker
            .commit_inspection(
                &staging,
                "projects/cad/inspection/one",
                "cad",
                Some(&inspection::ModelReference {
                    path: "retained.cadmodel".into(),
                    sha256: "A".repeat(64),
                }),
            )
            .unwrap();
        assert_eq!(result["scope"], "cad_inspection");
        assert_eq!(result["model"]["sha256"], "a".repeat(64));
        assert_eq!(
            result["inspection"]["missing_component_ids"],
            json!(["absent"])
        );
        assert!(result.get("qualification").is_none());
        let schema =
            serde_json::Value::Object(crate::tools::output::schema("cad_build").as_ref().clone());
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&result)
            .unwrap();
    }

    #[test]
    fn generated_reports_and_state_exceed_inline_transport_capacity() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(root.path());
        let worker = CadWorker::new(
            workspace.clone(),
            root.path().join("unused"),
            root.path().join("unused.py"),
        );
        let staging = root.path().join("native");
        std::fs::create_dir_all(staging.join("output")).unwrap();
        for name in ["model.step", "model.stl", "model.glb", "components.json"] {
            std::fs::write(staging.join("output").join(name), b"native artifact").unwrap();
        }
        let metadata = "x".repeat(printable_workspace::MAX_TRANSFER_BYTES as usize + 1);
        std::fs::write(
            staging.join("output/report.json"),
            serde_json::to_vec(&json!({"metadata": metadata})).unwrap(),
        )
        .unwrap();
        let result = worker
            .commit(
                &staging,
                "projects/cad/large",
                "cad",
                None,
                &qualification::Requirements::default(),
            )
            .unwrap();
        assert!(
            workspace
                .stat_artifact("projects/cad/large/report.json")
                .unwrap()
                .size_bytes
                > printable_workspace::MAX_TRANSFER_BYTES
        );
        let state = json!({"status":"completed","result":result});
        worker
            .persist_state("projects/cad/large", &state, false)
            .unwrap();
        assert!(
            workspace
                .stat_artifact("projects/cad/large/state.json")
                .unwrap()
                .size_bytes
                > printable_workspace::MAX_TRANSFER_BYTES
        );
    }

    #[test]
    fn publication_pressure_keeps_answers_and_smaller_requested_outputs() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(root.path());
        let worker = CadWorker::new(
            workspace.clone(),
            root.path().join("unused"),
            root.path().join("unused.py"),
        );
        let staging = root.path().join("native");
        std::fs::create_dir_all(staging.join("output")).unwrap();
        for name in ["model.cadmodel", "selected.stl"] {
            std::fs::File::create(staging.join("output").join(name))
                .unwrap()
                .set_len(1024 * 1024)
                .unwrap();
        }
        std::fs::write(
            staging.join("output/components.json"),
            b"{\"nodes\":{},\"components\":[]}",
        )
        .unwrap();
        std::fs::write(
            staging.join("output/selected.svg"),
            b"<svg xmlns='http://www.w3.org/2000/svg'/>",
        )
        .unwrap();
        let exported = |format: &str, units: &str| {
            json!({"format":format,"status":"completed","filename":format!("selected.{format}"),"error":null,
            "component_count":1,"component_scope":"components.json#/selected_component_ids","frame":"assembly","units":units,
            "representation":if format=="svg" {"projected_preview"} else {"tessellated"}, "linear_tolerance_mm":null,"angular_tolerance_rad":null})
        };
        let report = json!({"cadquery_version":"test","units":"mm","frame":"assembly","bounds_method":"native_geometry_without_triangulation",
            "component_count":1,"matched_count":1,"offset":1,"next_offset":null,"components":[],"missing_component_ids":[],
            "answers":[{"id":"kept","kind":"validity","status":"measured","frame":"assembly","method":"native_geometry_without_triangulation",
                "component_ids":["part"],"evidence":{"valid":true,"solid_count":1,"interpretation":"native validity"},"error":null}],
            "exports":[exported("stl","mm"),exported("svg","px")]});
        std::fs::write(
            staging.join("output/report.json"),
            serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
        let used = workspace.storage_usage().unwrap().charged_bytes;
        workspace
            .configure_storage_budget(Some(used + 64 * 1024))
            .unwrap();
        let result = worker
            .commit_inspection(&staging, "projects/cad/inspection/pressure", "cad", None)
            .unwrap();
        assert_eq!(result["completion"], "partial");
        assert_eq!(
            result["inspection"]["exports"][0]["status"],
            "publication_unconfirmed"
        );
        assert_eq!(result["inspection"]["exports"][1]["status"], "completed");
        assert_eq!(result["publication_errors"].as_array().unwrap().len(), 2);
        assert!(result.get("model").is_none());
        let (_, bytes) = workspace
            .read_generated_bytes("projects/cad/inspection/pressure/measurements.json")
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["answers"][0]["id"],
            "kept"
        );
        workspace
            .stat_artifact("projects/cad/inspection/pressure/selected.svg")
            .unwrap();
        let (_, bytes) = workspace
            .read_generated_bytes("projects/cad/inspection/pressure/report.json")
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), result);
        jsonschema::validator_for(&crate::tools::output::cad_action_schema("export").unwrap())
            .unwrap()
            .validate(&result)
            .unwrap();
    }

    #[test]
    fn large_input_selection_and_work_budget_reach_native_admission() {
        let root = tempfile::tempdir().unwrap();
        let workspace = workspace(root.path());
        let mut request = request();
        if let CadRequest::Model(params) = &mut request {
            params.inputs = (0..129).map(|i| format!("inputs/part-{i}.stl")).collect();
            params.timeout_seconds = 7200;
        }
        request
            .validate(&workspace)
            .expect("native capacity is not preempted");
    }

    fn lifecycle_worker(root: &Path) -> Arc<CadWorker> {
        let workspace = workspace(root);
        let python = root.join("fake-lifecycle-cad");
        std::fs::write(&python, b"#!/usr/bin/python3\nimport pathlib,sys,json,time\nmarker=pathlib.Path(sys.argv[-2])\nwith marker.open('a') as out: out.write('called\\n')\nwhile not marker.with_suffix('.release').exists(): time.sleep(0.02)\np=pathlib.Path(sys.argv[-1])/'output'\np.mkdir()\nfor name in ['model.step','model.stl','model.glb','components.json']:\n (p/name).write_text('fake artifact')\n(p/'report.json').write_text(json.dumps({'valid':True}))\n").unwrap();
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o700)).unwrap();
        Arc::new(CadWorker::new(workspace, python, root.join("native.calls")))
    }

    fn handle() -> BuildHandle {
        BuildHandle {
            project_id: "cad".into(),
            output_dir: "builds/one".into(),
        }
    }

    #[tokio::test]
    async fn changed_native_model_is_rejected_without_replaying_source_or_starting_native_work() {
        let root = tempfile::tempdir().unwrap();
        let worker = lifecycle_worker(root.path());
        worker
            .workspace
            .write_artifact("projects/cad/retained.cadmodel", b"changed snapshot", false)
            .unwrap();
        let request: CadRequest = serde_json::from_value(json!({"action":"inspect", "params":{
            "project_id":"cad", "output_dir":"inspection/stale", "background":false,
            "model":{"path":"retained.cadmodel", "sha256":"0".repeat(64)}
        }}))
        .unwrap();
        let error = worker.build(request).await.unwrap_err();
        assert!(error.to_string().contains("digest changed"));
        assert!(!root.path().join("native.calls").exists());
        let state = worker
            .status(
                BuildHandle {
                    project_id: "cad".into(),
                    output_dir: "inspection/stale".into(),
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(state["status"], "failed");
    }

    #[tokio::test]
    async fn cancellation_and_retained_status_do_not_require_free_storage() {
        let root = tempfile::tempdir().unwrap();
        let worker = lifecycle_worker(root.path());
        let output = "projects/cad/builds/one";
        worker
            .persist_state(output, &json!({"status":"completed"}), false)
            .unwrap();
        let cancel = CancellationToken::new();
        *worker.active.lock().await = Some(Active {
            output: output.into(),
            state: json!({"status":"running"}),
            cancel: cancel.clone(),
            alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            native_directory: None,
        });
        worker.workspace.configure_storage_budget(Some(1)).unwrap();
        let state = worker.build(CadRequest::Cancel(handle())).await.unwrap();
        assert_eq!(state["cancel_requested"], true);
        assert!(cancel.is_cancelled());
        *worker.active.lock().await = None;
        assert_eq!(
            worker.build(CadRequest::Status(handle())).await.unwrap()["status"],
            "completed"
        );
    }

    async fn wait_started(worker: &CadWorker) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !worker.script.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn terminal(worker: &CadWorker) -> Value {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let state = worker.status(handle(), false).await.unwrap();
                if !matches!(state["status"].as_str(), Some("admitted" | "running")) {
                    break state;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn dropped_waiter_does_not_replay_or_cancel_admitted_work() {
        let root = tempfile::tempdir().unwrap();
        let worker = lifecycle_worker(root.path());
        let waiter = tokio::spawn({
            let worker = Arc::clone(&worker);
            async move { worker.build(request()).await }
        });
        wait_started(&worker).await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        let running = worker.status(handle(), false).await.unwrap();
        assert_eq!(running["status"], "running");
        assert_eq!(running["phase"], "native_execution");
        assert!(
            running["native_started_at_unix_ms"].as_u64().unwrap()
                >= running["admitted_at_unix_ms"].as_u64().unwrap()
        );
        std::fs::write(worker.script.with_extension("release"), b"").unwrap();
        let done = terminal(&worker).await;
        assert_eq!(done["status"], "completed");
        assert_eq!(done["result"]["artifacts"].as_array().unwrap().len(), 4);
        assert_eq!(std::fs::read_to_string(&worker.script).unwrap(), "called\n");
        assert_eq!(
            worker.status(handle(), true).await.unwrap()["status"],
            "completed"
        );
        let reopened = CadWorker::new(
            Arc::clone(&worker.workspace),
            worker.python.clone(),
            worker.script.clone(),
        );
        assert_eq!(reopened.status(handle(), false).await.unwrap(), done);
        let schema = crate::resources::contracts::read(
            "printable://contracts/cad_build_read/status",
            Default::default(),
        )
        .unwrap();
        jsonschema::validator_for(&schema["outputSchema"])
            .unwrap()
            .validate(&done)
            .unwrap();
    }

    #[tokio::test]
    async fn background_cancel_is_terminal_and_busy_admission_has_no_output() {
        let root = tempfile::tempdir().unwrap();
        let worker = lifecycle_worker(root.path());
        let mut input = serde_json::to_value(request()).unwrap();
        input["params"]["background"] = json!(true);
        let admitted = worker
            .build(serde_json::from_value(input.clone()).unwrap())
            .await
            .unwrap();
        assert_eq!(admitted["status"], "admitted");
        input["params"]["output_dir"] = json!("builds/busy");
        assert!(
            worker
                .build(serde_json::from_value(input).unwrap())
                .await
                .is_err()
        );
        assert!(!root.path().join("projects/cad/builds/busy").exists());
        wait_started(&worker).await;
        let requested = worker.status(handle(), true).await.unwrap();
        assert_eq!(requested["cancel_requested"], true);
        let cancelled = terminal(&worker).await;
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(
            worker
                .workspace
                .read_artifact("projects/cad/builds/one/inputs/source.py")
                .unwrap()
                .1,
            b"original source"
        );
        assert_eq!(
            worker.status(handle(), true).await.unwrap()["status"],
            "cancelled"
        );
    }

    #[tokio::test]
    async fn cancellation_and_completion_have_one_retained_terminal_outcome() {
        let root = tempfile::tempdir().unwrap();
        let worker = lifecycle_worker(root.path());
        let mut input = serde_json::to_value(request()).unwrap();
        input["params"]["background"] = json!(true);
        worker
            .build(serde_json::from_value(input).unwrap())
            .await
            .unwrap();
        wait_started(&worker).await;
        std::fs::write(worker.script.with_extension("release"), b"").unwrap();
        worker.status(handle(), true).await.unwrap();
        let done = terminal(&worker).await;
        assert!(matches!(
            done["status"].as_str(),
            Some("completed" | "cancelled")
        ));
        if done["status"] == "completed" {
            for artifact in done["result"]["artifacts"].as_array().unwrap() {
                assert!(
                    worker
                        .workspace
                        .stat_artifact(artifact["artifact"]["path"].as_str().unwrap())
                        .is_ok()
                );
            }
        }
        assert_eq!(worker.status(handle(), false).await.unwrap(), done);
    }

    #[tokio::test]
    async fn native_deadline_and_restart_are_distinct_from_active_progress() {
        let root = tempfile::tempdir().unwrap();
        let worker = lifecycle_worker(root.path());
        let mut input = serde_json::to_value(request()).unwrap();
        input["params"]["background"] = json!(true);
        input["params"]["timeout_seconds"] = json!(1);
        worker
            .build(serde_json::from_value(input).unwrap())
            .await
            .unwrap();
        let failed = terminal(&worker).await;
        assert_eq!(failed["status"], "failed");
        assert!(
            failed["error"]
                .as_str()
                .unwrap()
                .contains("execution deadline")
        );
        worker
            .workspace
            .write_artifact(
                "projects/cad/builds/one/state.json",
                &serde_json::to_vec(
                    &json!({"build":handle(),"status":"running","phase":"native_execution"}),
                )
                .unwrap(),
                true,
            )
            .unwrap();
        let restarted = CadWorker::new(
            Arc::clone(&worker.workspace),
            worker.python.clone(),
            worker.script.clone(),
        );
        assert_eq!(
            restarted.status(handle(), false).await.unwrap()["status"],
            "interrupted"
        );
    }

    #[tokio::test]
    async fn native_timeout_retains_logs_stage_and_only_completed_outputs() {
        let root = tempfile::tempdir().unwrap();
        let worker = lifecycle_worker(root.path());
        std::fs::write(&worker.python, br##"#!/usr/bin/python3
import json,os,pathlib,sys,time
os.setpgid(0, os.getpgid(os.getppid()))
directory=pathlib.Path(sys.argv[-1])
output=directory/'output'
output.mkdir()
(output/'measurements.json').write_text(json.dumps({'scope':'cad_measurements','completion':'partial','units':'mm','bounds_mm':{'size':[10,20,30]}}))
(output/'model.step').write_text('completed STEP')
(output/'model.stl').write_text('unfinished STL')
(directory/'progress.json').write_text(json.dumps({'stage':'stl_export','completed_artifacts':['measurements.json','model.step']}))
print('native stdout before timeout',flush=True)
print('native stderr before timeout',file=sys.stderr,flush=True)
pathlib.Path(sys.argv[-2]).touch()
while True: time.sleep(0.02)
"##).unwrap();
        let mut input = serde_json::to_value(request()).unwrap();
        input["params"]["background"] = json!(true);
        input["params"]["timeout_seconds"] = json!(1);
        worker
            .build(serde_json::from_value(input).unwrap())
            .await
            .unwrap();
        wait_started(&worker).await;
        assert_eq!(
            worker.status(handle(), false).await.unwrap()["native_stage"],
            "stl_export"
        );
        let failed = terminal(&worker).await;
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["native_stage"], "stl_export");
        let paths = failed["available_artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["artifact"]["path"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(paths.contains(&"projects/cad/builds/one/measurements.json"));
        assert!(paths.contains(&"projects/cad/builds/one/model.step"));
        assert!(
            worker
                .workspace
                .stat_artifact("projects/cad/builds/one/model.stl")
                .is_err()
        );
        assert!(
            worker
                .workspace
                .stat_artifact("projects/cad/builds/one/report.json")
                .is_err()
        );
        let (_, log) = worker
            .workspace
            .read_generated_bytes("projects/cad/builds/one/build-log.json")
            .unwrap();
        let log: Value = serde_json::from_slice(&log).unwrap();
        assert!(
            log["stdout"]
                .as_str()
                .unwrap()
                .contains("native stdout before timeout")
        );
        assert!(
            log["stderr"]
                .as_str()
                .unwrap()
                .contains("native stderr before timeout")
        );
        let contract = crate::resources::contracts::read(
            "printable://contracts/cad_build_read/status",
            crate::tools::workflows::Availability::default(),
        )
        .unwrap();
        jsonschema::validator_for(&contract["outputSchema"])
            .unwrap()
            .validate(&failed)
            .unwrap();
    }

    #[tokio::test]
    async fn interrupted_recovery_keeps_answers_when_model_and_log_publication_exceed_storage() {
        let root = tempfile::tempdir().unwrap();
        let worker = lifecycle_worker(root.path());
        std::fs::write(&worker.python, br##"#!/usr/bin/python3
import json,pathlib,sys,time
directory=pathlib.Path(sys.argv[-1])
output=directory/'output'
output.mkdir()
(output/'model.cadmodel').write_bytes(b'x'*262144)
(output/'measurements.json').write_text(json.dumps({'scope':'cad_measurements','completion':'partial','units':'mm','answers':[{'id':'kept'}]}))
(directory/'progress.json').write_text(json.dumps({'stage':'measurement','completed_artifacts':['model.cadmodel','measurements.json']}))
print('x'*100000,flush=True)
pathlib.Path(sys.argv[-2]).touch()
while True: time.sleep(0.02)
"##).unwrap();
        let mut input = serde_json::to_value(request()).unwrap();
        input["params"]["background"] = json!(true);
        input["params"]["timeout_seconds"] = json!(1);
        worker
            .build(serde_json::from_value(input).unwrap())
            .await
            .unwrap();
        wait_started(&worker).await;
        let used = worker.workspace.storage_usage().unwrap().charged_bytes;
        worker
            .workspace
            .configure_storage_budget(Some(used + 160_000))
            .unwrap();
        let failed = terminal(&worker).await;
        assert_eq!(failed["status"], "failed");
        assert!(failed["error"].as_str().unwrap().contains("deadline"));
        assert_eq!(failed["publication_errors"].as_array().unwrap().len(), 2);
        assert!(
            failed["available_artifacts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value["artifact"]["path"]
                    == "projects/cad/builds/one/measurements.json")
        );
        let (_, bytes) = worker
            .workspace
            .read_generated_bytes("projects/cad/builds/one/measurements.json")
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["answers"][0]["id"],
            "kept"
        );
        let schema = crate::resources::contracts::read(
            "printable://contracts/cad_build_read/status",
            Default::default(),
        )
        .unwrap();
        jsonschema::validator_for(&schema["outputSchema"])
            .unwrap()
            .validate(&failed)
            .unwrap();
    }

    #[test]
    fn native_output_rejects_fifo_without_waiting_for_a_writer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("report.json");
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(matches!(open_native_file(&path), Err(ToolError::Cad(_))));
    }

    #[test]
    fn rejects_cross_project_paths_and_invalid_budgets_before_work() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        for (field, value) in [
            ("source", json!("../other/source.py")),
            ("output_dir", json!("../other")),
            ("linear_tolerance_mm", json!(-1)),
            ("timeout_seconds", json!(0)),
            ("qualification", json!({"dimensions_mm":[0,20,30]})),
            ("qualification", json!({"dimension_tolerance_mm":-0.1})),
            ("qualification", json!({"solid_count":0})),
        ] {
            let mut input = serde_json::to_value(request()).unwrap();
            input["params"][field] = value;
            let request: CadRequest = serde_json::from_value(input).unwrap();
            assert!(request.validate(&workspace).is_err());
        }
        assert!(!directory.path().join("projects/cad/builds").exists());
    }

    #[test]
    fn cancelled_waiter_keeps_queued_input_copy_owned_until_it_finishes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let workspace = workspace(directory.path());
            let worker = Arc::new(CadWorker::new(
                Arc::clone(&workspace),
                "/bin/false".into(),
                "unused".into(),
            ));
            let (release, waiting) = std::sync::mpsc::channel();
            let (started, ready) = tokio::sync::oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                waiting.recv().unwrap();
            });
            ready.await.unwrap();
            let caller = tokio::spawn({
                let worker = Arc::clone(&worker);
                async move { worker.build(request()).await }
            });
            tokio::time::timeout(Duration::from_secs(30), async {
                while workspace.cleanup_preview().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            let protected = workspace.cleanup_preview().unwrap();
            assert_eq!(protected.len(), 1);
            assert_eq!(protected[0].state, "protected");
            assert_eq!(
                workspace
                    .cleanup_scratch(&[protected[0].id.clone()])
                    .unwrap()[0]
                    .state,
                "protected"
            );
            release.send(()).unwrap();
            blocker.await.unwrap();
            tokio::time::timeout(Duration::from_secs(30), async {
                while !workspace.cleanup_preview().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            // Admitted work continues after its synchronous waiter disconnects.
            // The fake native process fails, leaving an honest retained outcome.
            assert_eq!(terminal(&worker).await["status"], "failed");
            assert_eq!(
                workspace
                    .read_artifact("projects/cad/builds/one/inputs/source.py")
                    .unwrap()
                    .1,
                b"original source"
            );
        });
    }

    #[tokio::test]
    async fn legacy_status_remains_readable_without_invented_qualification() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let report = json!({"build_directory":"projects/cad/builds/one","report":{"valid":true},"artifacts":[]});
        workspace
            .write_artifact(
                "projects/cad/builds/one/report.json",
                &serde_json::to_vec(&report).unwrap(),
                false,
            )
            .unwrap();
        let worker = CadWorker::new(workspace, "/bin/false".into(), "unused".into());
        let state = worker.status(handle(), false).await.unwrap();
        assert_eq!(state["history"], "legacy_report");
        assert_eq!(state["result"], report);
        let contract = crate::resources::contracts::read(
            "printable://contracts/cad_build_read/status",
            Default::default(),
        )
        .unwrap();
        let validator = jsonschema::validator_for(&contract["outputSchema"]).unwrap();
        validator.validate(&state).unwrap();
        let mut malformed = state;
        malformed["result"]["qualification"] = json!({"status":"invented"});
        assert!(!validator.is_valid(&malformed));
    }

    #[tokio::test]
    async fn retains_sources_and_publishes_terminal_report_without_overwriting_a_build() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = workspace(directory.path());
        let fake = directory.path().join("fake-cad");
        std::fs::write(&fake, b"#!/usr/bin/python3\nimport pathlib,sys,json\np=pathlib.Path(sys.argv[-1])/'output'\np.mkdir()\nfor name in ['model.step','model.stl','model.glb','components.json']:\n (p/name).write_text('fake artifact')\n(p/'report.json').write_text(json.dumps({'valid':True,'units':'mm','solid_count':1,'solid_volumes_mm3':[6000],'bounds_mm':{'size':[10,20,30]}}))\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let worker = Arc::new(CadWorker::new(
            Arc::clone(&workspace),
            fake,
            "unused".into(),
        ));
        let output = worker.build(request()).await.unwrap();
        assert_eq!(output["completion"], "completed");
        assert_eq!(output["qualification"]["status"], "passed");
        let contract = crate::resources::contracts::read(
            "printable://contracts/cad_build/model",
            Default::default(),
        )
        .unwrap();
        jsonschema::validator_for(&contract["outputSchema"])
            .unwrap()
            .validate(&output)
            .unwrap();
        assert_eq!(output["artifacts"].as_array().unwrap().len(), 4);
        let (_, retained) = workspace
            .read_artifact("projects/cad/builds/one/inputs/source.py")
            .unwrap();
        assert_eq!(retained, b"original source");
        let (_, report) = workspace
            .read_artifact("projects/cad/builds/one/report.json")
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&report).unwrap(), output);
        assert!(worker.build(request()).await.is_err());
        let (_, unchanged) = workspace
            .read_artifact("projects/cad/builds/one/report.json")
            .unwrap();
        assert_eq!(report, unchanged);

        let revision = projects::revisions::revise(&workspace, serde_json::from_value(json!({
            "project_id":"cad","expected_parent":null,"source":"source.py",
            "expected_source_sha256":projects::revisions::digest(b"original source"),
            "manifest":{"format_version":1,"units":"mm","requirements":{"fit":{"kind":"physical_test","description":"Physical fit needs a prototype"}}}
        })).unwrap()).unwrap();
        workspace
            .write_artifact("projects/cad/source.py", b"replacement source", true)
            .unwrap();
        let mut revised = serde_json::to_value(request()).unwrap();
        revised["params"]["output_dir"] = json!("builds/revision");
        revised["params"]["revision"] = revision["identity"].clone();
        let revised = worker
            .build(serde_json::from_value(revised).unwrap())
            .await
            .unwrap();
        assert_eq!(revised["revision"], revision["identity"]);
        assert_eq!(
            revised["requirements"]["criteria"]["fit"]["status"],
            "physical_test_required"
        );
        assert_eq!(
            workspace
                .read_artifact("projects/cad/builds/revision/inputs/source.py")
                .unwrap()
                .1,
            b"original source"
        );
        let measured = workspace
            .read_artifact(revised["measurement"]["path"].as_str().unwrap())
            .unwrap()
            .1;
        assert_eq!(
            projects::revisions::digest(&measured),
            revised["measurement"]["sha256"]
        );
        let measured: Value = serde_json::from_slice(&measured).unwrap();
        assert_eq!(measured["completion"], "completed");
        assert_eq!(measured["qualification"], revised["qualification"]);
        assert_eq!(measured["requirements"], revised["requirements"]);
        let state = worker
            .status(
                BuildHandle {
                    project_id: "cad".into(),
                    output_dir: "builds/revision".into(),
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(state["status"], "completed");
        assert_eq!(state["result"], revised);
        let status_contract = crate::resources::contracts::read(
            "printable://contracts/cad_build_read/status",
            Default::default(),
        )
        .unwrap();
        jsonschema::validator_for(&status_contract["outputSchema"])
            .unwrap()
            .validate(&state)
            .unwrap();
        let schema = crate::resources::contracts::read(
            "printable://contracts/cad_build/model",
            Default::default(),
        )
        .unwrap();
        jsonschema::validator_for(&schema["outputSchema"])
            .unwrap()
            .validate(&revised)
            .unwrap();
        let mut rejected = serde_json::to_value(request()).unwrap();
        rejected["params"]["output_dir"] = json!("builds/rejected");
        rejected["params"]["qualification"] =
            json!({"policy":"printable_part","dimensions_mm":[42,20,30]});
        let failed = worker
            .build(serde_json::from_value(rejected).unwrap())
            .await
            .unwrap();
        assert_eq!(failed["completion"], "completed");
        assert_eq!(failed["qualification"]["status"], "failed");
        assert_eq!(
            failed["qualification"]["criteria"]["dimensions"]["status"],
            "failed"
        );
        assert_eq!(failed["artifacts"].as_array().unwrap().len(), 4);
        assert!(
            workspace
                .read_artifact("projects/cad/builds/rejected/inputs/source.py")
                .is_ok()
        );
    }
}
