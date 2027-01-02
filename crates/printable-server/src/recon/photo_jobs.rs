//! Retained object and analysis jobs, independent of rendering and the live
//! Blender scene.

use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::fd::OwnedFd;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

const ROOT: &str = ".printable/photo-jobs";
const INDEX: &str = ".printable/photo-jobs/index.json";

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PhotoJobRequest {
    pub job_id: String,
    /// Include the retained request and source identity; false by default.
    #[serde(default)]
    pub detail: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PhotoJobListRequest {
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1))]
    pub limit: usize,
}

fn default_limit() -> usize {
    100
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum JobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
    OutcomeUnknown,
}

impl JobState {
    fn terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Queued,
    PreparingModels,
    WaitingForGpu,
    WaitingForWorker,
    Foreground,
    Generating,
    Slicing,
    Verifying,
    Delivering,
    Publishing,
    Finished,
}

/// Each job has distinct required fields. Keeping requests untagged preserves older records.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum JobInput {
    Object(ObjectRequest),
    Analysis(AnalyzeRequest),
    ImageTo3d(ImageTo3dRequest),
    EditImagePlan(EditImagePlanRequest),
}

impl JobInput {
    fn validate(&self) -> Result<(), ToolError> {
        match self {
            Self::Object(request) => request.validate(),
            Self::Analysis(request) => request.validate(),
            Self::ImageTo3d(request) => request.validate(),
            Self::EditImagePlan(request) => request.validate(),
        }
    }

    fn image(&self) -> &str {
        match self {
            Self::Object(request) => &request.image,
            Self::Analysis(request) => &request.image,
            Self::ImageTo3d(request) => &request.image,
            Self::EditImagePlan(request) => &request.plan,
        }
    }

    fn with_image(&self, image: String) -> Self {
        match self {
            Self::ImageTo3d(request) => {
                let mut retained = request.clone();
                retained.image = image;
                Self::ImageTo3d(retained)
            }
            Self::EditImagePlan(request) => {
                let mut retained = request.clone();
                retained.plan = image;
                Self::EditImagePlan(retained)
            }
            Self::Object(request) => Self::Object(ObjectRequest {
                image,
                ..request.clone()
            }),
            Self::Analysis(request) => Self::Analysis(AnalyzeRequest {
                image,
                ..request.clone()
            }),
        }
    }

    /// Whether an error while publishing leaves the caller's destination in
    /// an unknown state. An analysis publishes into its own cache directory
    /// and writes its manifest last, so an unfinished one is simply absent.
    fn publication_can_be_partial(&self) -> bool {
        !matches!(self, Self::Analysis(_))
    }

    /// What to inspect after an interruption.
    fn advice(&self) -> &'static str {
        match self {
            Self::ImageTo3d(_) | Self::EditImagePlan(_) => {
                "inspect output_dir and its slice subdirectory before submitting again"
            }
            Self::Object(_) => "inspect mesh_path before submitting again",
            Self::Analysis(_) => {
                "submit the analysis again; a completed analysis is returned from its cache"
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Record {
    format_version: u8,
    job_id: String,
    state: JobState,
    phase: Phase,
    created_unix_ms: u64,
    updated_unix_ms: u64,
    request: JobInput,
    image_sha256: String,
    execution: Value,
    cancellation_requested: bool,
    result: Option<Value>,
    failure: Option<Value>,
}

impl Record {
    fn response(&self, detail: bool) -> Value {
        let mut value = match &self.request {
            JobInput::Object(request) => {
                json!({"job_id":self.job_id, "state":self.state, "phase":self.phase,
                    "model":request.model, "mesh_path":request.mesh_path})
            }
            JobInput::ImageTo3d(request) => {
                json!({"job_id":self.job_id,"state":self.state,"phase":self.phase,"action":"image_to_3d","image":request.image,"project_id":request.project_id,"output_dir":request.output_dir})
            }
            JobInput::EditImagePlan(request) => {
                json!({"job_id":self.job_id,"state":self.state,"phase":self.phase,"action":"edit_image_plan","plan":request.plan,"project_id":request.project_id,"output_dir":request.output_dir})
            }
            JobInput::Analysis(request) => {
                json!({"job_id":self.job_id, "state":self.state, "phase":self.phase,
                    "action":"analyze", "image":request.image, "subject":request.subject,
                    "cache_key":self.execution["cache_key"]})
            }
        };
        for (key, field) in [
            ("created_unix_ms", json!(self.created_unix_ms)),
            ("updated_unix_ms", json!(self.updated_unix_ms)),
            ("cancellation_requested", json!(self.cancellation_requested)),
            (
                "cancellable",
                json!(!self.state.terminal() && self.phase != Phase::Publishing),
            ),
            ("result", json!(self.result)),
            ("failure", json!(self.failure)),
        ] {
            value[key] = field;
        }
        if let Some(path) = self.execution.get("recovery_path") {
            value["recovery_path"] = path.clone();
        }
        if detail {
            value["request"] = json!(self.request);
            value["image_sha256"] = json!(self.image_sha256);
            value["execution"] = self.execution.clone();
        }
        value
    }
}

#[derive(Default)]
struct Store {
    lease: Option<OwnedFd>,
    /// Why the history could not be opened, kept only in memory so a read
    /// can report the cause without opening the history itself.
    open_error: Option<String>,
    order: Vec<String>,
    records: BTreeMap<String, Record>,
    active: HashMap<String, CancellationToken>,
}

#[derive(Deserialize, Serialize)]
struct Index {
    format_version: u8,
    jobs: Vec<String>,
}

pub(super) struct PhotoJobs {
    workspace: Arc<Workspace>,
    store: Mutex<Store>,
}

fn identifier(value: &str) -> Result<(), ToolError> {
    if value.len() != 32
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(ToolError::Validation(
            "job_id must be a photograph job identifier".into(),
        ));
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn record_path(id: &str) -> String {
    format!("{ROOT}/{id}/job.json")
}

impl PhotoJobs {
    pub(super) fn new(workspace: Arc<Workspace>) -> Self {
        Self {
            workspace,
            store: Mutex::new(Store::default()),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Store>, ToolError> {
        self.store.lock().map_err(|error| {
            reconstruction_error(
                "jobs_unavailable",
                format!("photograph job history is unavailable: {error}"),
            )
        })
    }

    fn persist(&self, record: &Record) -> Result<(), ToolError> {
        self.workspace.write_reserved_artifact(
            &record_path(&record.job_id),
            &serde_json::to_vec(record)?,
            true,
        )?;
        Ok(())
    }

    /// Open the history: take its lease and save unfinished jobs from an
    /// earlier run as interrupted. This writes, so it runs only at worker
    /// startup, in the readiness check and before a job is submitted or
    /// cancelled, never for `status` or `list`.
    pub(super) fn initialize(&self) -> Result<(), ToolError> {
        let mut store = self.lock()?;
        if store.lease.is_some() {
            return Ok(());
        }
        let opened = self.load(&mut store);
        store.open_error = opened.as_ref().err().map(super::worker_message);
        opened
    }

    fn load(&self, store: &mut Store) -> Result<(), ToolError> {
        let lease = self
            .workspace
            .try_lock_reserved(&format!("{ROOT}/owner.lock"))?;
        let index = match self.workspace.read_generated_bytes(INDEX) {
            Ok((_, bytes)) => serde_json::from_slice::<Index>(&bytes)?,
            Err(printable_workspace::WsError::NotFound(_)) => Index {
                format_version: 1,
                jobs: Vec::new(),
            },
            Err(error) => return Err(error.into()),
        };
        if index.format_version != 1 {
            return Err(reconstruction_error(
                "jobs_unavailable",
                "unsupported photograph job history format",
            ));
        }
        let mut records = BTreeMap::new();
        let mut seen = HashSet::new();
        for id in &index.jobs {
            identifier(id)?;
            if !seen.insert(id) {
                return Err(reconstruction_error(
                    "jobs_unavailable",
                    "photograph job history contains duplicate identifiers",
                ));
            }
            let (_, bytes) = self.workspace.read_generated_bytes(&record_path(id))?;
            let mut record: Value = serde_json::from_slice(&bytes)?;
            // Image to 3D jobs used to limit the number of layers, the first 0.16 mm high.
            if let Some(request) = record.get_mut("request").and_then(Value::as_object_mut)
                && let Some(layers) = request.remove("max_layers")
                && let Some(layers) = layers.as_f64()
                && let Some(height) = request.get("layer_height").and_then(Value::as_f64)
            {
                let limit = 0.16 + (layers - 1.0) * height;
                request.insert("max_height_mm".into(), json!(limit));
            }
            let mut record: Record = serde_json::from_value(record)?;
            if record.format_version != 1 || &record.job_id != id {
                return Err(reconstruction_error(
                    "jobs_unavailable",
                    "photograph job metadata does not match its index",
                ));
            }
            record.request.validate()?;
            if !record.state.terminal() {
                record.state = if matches!(
                    record.phase,
                    Phase::Publishing | Phase::Slicing | Phase::Verifying
                ) && record.request.publication_can_be_partial()
                {
                    JobState::OutcomeUnknown
                } else {
                    JobState::Interrupted
                };
                record.failure = Some(json!({"code":"interrupted", "message":format!(
                    "the worker restarted; this job was not replayed; {}",
                    record.request.advice()
                )}));
                record.updated_unix_ms = now();
                self.persist(&record)?;
            }
            records.insert(id.clone(), record);
        }
        store.order = index.jobs;
        store.records = records;
        store.lease = Some(lease);
        Ok(())
    }

    /// Whether retained jobs can be inspected. A history that cannot be
    /// opened is reported as unreadable, never as empty.
    pub(super) fn history(&self) -> super::PhotoJobHistory {
        use super::PhotoJobHistory::{Empty, Retained, Unreadable};
        if self.initialize().is_err() {
            return Unreadable;
        }
        match self.lock() {
            Ok(store) if store.order.is_empty() => Empty,
            Ok(_) => Retained,
            Err(_) => Unreadable,
        }
    }

    /// Open the history for `cancel`. A history that cannot be opened is
    /// refused with its cause and where to check whether earlier jobs can be
    /// reached.
    fn open(&self) -> Result<(), ToolError> {
        self.initialize()
            .map_err(|error| history_unreadable(&super::worker_message(&error)))
    }

    /// Require an already open history for `status` and `list`, which only
    /// read. Opening it would save unfinished jobs as interrupted, so a
    /// history that is not open yet is refused with the last cause.
    fn opened(&self) -> Result<(), ToolError> {
        let store = self.lock()?;
        if store.lease.is_some() {
            return Ok(());
        }
        Err(history_unreadable(store.open_error.as_deref().unwrap_or(
            "it has not been opened yet; the worker opens it at its next readiness check",
        )))
    }

    fn status(&self, request: PhotoJobRequest) -> Result<Value, ToolError> {
        identifier(&request.job_id)?;
        self.opened()?;
        self.lock()?
            .records
            .get(&request.job_id)
            .map(|record| record.response(request.detail))
            .ok_or_else(job_not_found)
    }

    fn list(&self, request: PhotoJobListRequest) -> Result<Value, ToolError> {
        if request.limit == 0 {
            return Err(ToolError::Validation("limit must be positive".into()));
        }
        self.opened()?;
        let store = self.lock()?;
        let records: Vec<_> = store
            .order
            .iter()
            .rev()
            .skip(request.offset)
            .take(request.limit)
            .map(|id| store.records[id].response(false))
            .collect();
        let next = request.offset.saturating_add(records.len());
        Ok(
            json!({"jobs":records,"requested_limit":request.limit,"returned":records.len(),"next_offset":if next<store.order.len() {Some(next)} else {None}}),
        )
    }

    fn cancel(&self, request: PhotoJobRequest) -> Result<Value, ToolError> {
        identifier(&request.job_id)?;
        self.open()?;
        let mut store = self.lock()?;
        let mut record = store
            .records
            .get(&request.job_id)
            .cloned()
            .ok_or_else(job_not_found)?;
        if !record.state.terminal() && record.phase != Phase::Publishing {
            record.cancellation_requested = true;
            record.updated_unix_ms = now();
            let persisted = self.persist(&record);
            store.records.insert(request.job_id.clone(), record.clone());
            if let Some(cancel) = store.active.get(&request.job_id) {
                cancel.cancel();
            }
            persisted.map_err(|error| reconstruction_error("outcome_unknown", format!("cancellation was requested but its record could not be saved; inspect the retained job: {error}")))?;
        }
        Ok(record.response(request.detail))
    }

    fn finish(&self, id: &str, outcome: Result<Value, ToolError>) -> Result<(), ToolError> {
        let mut store = self.lock()?;
        let mut record = store.records.get(id).cloned().ok_or_else(job_not_found)?;
        match outcome {
            Ok(value) => {
                record.state = JobState::Succeeded;
                record.phase = Phase::Finished;
                record.result = Some(value);
            }
            Err(error) => {
                record.state = if error.code() == "outcome_unknown"
                    || record.phase == Phase::Publishing
                        && record.request.publication_can_be_partial()
                        && matches!(
                            &error,
                            ToolError::Io(_)
                                | ToolError::Workspace(printable_workspace::WsError::Io(_))
                        ) {
                    JobState::OutcomeUnknown
                } else if error.code() == "cancelled" {
                    JobState::Cancelled
                } else {
                    JobState::Failed
                };
                record.failure =
                    Some(json!({"code":error.code(),"message":worker_message(&error)}));
            }
        }
        record.updated_unix_ms = now();
        store.active.remove(id);
        if let Err(error) = self.persist(&record) {
            record.state = JobState::OutcomeUnknown;
            let earlier = record.failure.as_ref().map_or_else(String::new, |failure| {
                format!(
                    "; before that the job ended with {}: {}",
                    failure["code"].as_str().unwrap_or_default(),
                    failure["message"].as_str().unwrap_or_default()
                )
            });
            record.failure = Some(json!({"code":"persistence","message":format!(
                "the final job record could not be saved: {}{earlier}; {}",
                worker_message(&error),
                record.request.advice()
            )}));
            store.records.insert(id.to_owned(), record);
            return Err(error);
        }
        store.records.insert(id.to_owned(), record);
        Ok(())
    }
}

pub(super) struct JobControl {
    jobs: Arc<PhotoJobs>,
    id: String,
    pub(super) cancel: CancellationToken,
    image_sha256: String,
}

impl JobControl {
    pub(super) fn verify_input(&self, path: &Path) -> Result<(), ToolError> {
        if file_digest(path)? != self.image_sha256 {
            return Err(reconstruction_error(
                "input_changed",
                "the retained photograph no longer matches its submitted snapshot",
            ));
        }
        Ok(())
    }

    pub(super) fn enter(&self, phase: Phase) -> Result<(), ToolError> {
        self.enter_recording(phase, None)
    }

    /// Enter publishing a generated surface kept after a failed rebuild,
    /// recording its path first so that an interrupted publication can name
    /// it.
    pub(super) fn enter_recovery(&self, path: &str) -> Result<(), ToolError> {
        self.enter_recording(Phase::Publishing, Some(path))
    }

    fn enter_recording(&self, phase: Phase, recovery: Option<&str>) -> Result<(), ToolError> {
        let mut store = self.jobs.lock()?;
        let mut record = store
            .records
            .get(&self.id)
            .cloned()
            .ok_or_else(job_not_found)?;
        if record.cancellation_requested || self.cancel.is_cancelled() {
            return Err(reconstruction_error(
                "cancelled",
                "photograph job was cancelled before publication",
            ));
        }
        record.state = JobState::Running;
        record.phase = phase;
        if let Some(path) = recovery {
            record.execution["recovery_path"] = json!(path);
        }
        record.updated_unix_ms = now();
        self.jobs.persist(&record)?;
        store.records.insert(self.id.clone(), record);
        Ok(())
    }
}

/// A refusal for a job ID the history does not hold. The job may have
/// existed and been removed since, so the message points to where the
/// retained jobs can be checked instead of saying the ID was never used.
fn job_not_found() -> ToolError {
    reconstruction_error(
        "job_not_found",
        "no retained photograph job has this ID; `photo_read` `list` shows the jobs that are \
         still kept, and the `status` tool's `photo_jobs` section shows whether the job \
         history is available",
    )
}

fn history_unreadable(cause: &str) -> ToolError {
    reconstruction_error(
        "jobs_unavailable",
        format!(
            "the photograph job history cannot be read ({cause}), so earlier jobs cannot be \
             inspected now; the `status` tool reports photo_jobs"
        ),
    )
}

impl ReconWorker {
    pub fn initialize_photo_jobs(&self) -> Result<(), ToolError> {
        self.photo_jobs.initialize()
    }

    pub fn photo_job_status(&self, request: PhotoJobRequest) -> Result<Value, ToolError> {
        self.photo_jobs.status(request)
    }

    pub fn list_photo_jobs(&self, request: PhotoJobListRequest) -> Result<Value, ToolError> {
        self.photo_jobs.list(request)
    }

    pub fn cancel_photo_job(&self, request: PhotoJobRequest) -> Result<Value, ToolError> {
        self.photo_jobs.cancel(request)
    }

    pub fn submit_object(self: &Arc<Self>, request: ObjectRequest) -> Result<Value, ToolError> {
        request.validate()?;
        self.require_object_gpu()?;
        self.check_destination(&request.mesh_path, request.overwrite)?;
        if request.model == ObjectModel::Trellis2
            && !self
                .config
                .trellis
                .as_ref()
                .is_some_and(|config| config.available())
        {
            return Err(reconstruction_error(
                "unavailable",
                "TRELLIS.2 needs configured persistent model and scratch storage",
            ));
        }
        self.ensure_queue_space()?;
        let snapshot = self
            .workspace
            .snapshot_artifact_bounded(&request.image, crate::limits::limits().photo_bytes)?;
        let image_sha256 = file_digest(snapshot.path())?;
        let settings = match self
            .config
            .trellis
            .as_ref()
            .filter(|_| request.model == ObjectModel::Trellis2)
        {
            Some(config) => {
                json!({"generation_timeout_seconds":config.timeout.as_secs(),"preparation_timeout_seconds":config.preparation_timeout.as_secs(),"gpu_allocation_budget_bytes":config.vram_budget_bytes})
            }
            None => json!({"generation_timeout_seconds":self.config.object_timeout.as_secs()}),
        };
        self.admit(
            JobInput::Object(request),
            snapshot.path(),
            image_sha256,
            settings,
        )
    }

    /// Refuse a submission while the job queue is full.
    pub(super) fn ensure_queue_space(&self) -> Result<(), ToolError> {
        self.photo_jobs.initialize()?;
        if self.photo_jobs.lock()?.active.len() >= self.config.photo_queue_depth {
            return Err(reconstruction_error(
                "busy",
                "the photograph job queue is full",
            ));
        }
        Ok(())
    }

    /// Retain the photograph and request durably, then start the job.
    pub(super) fn admit(
        self: &Arc<Self>,
        request: JobInput,
        snapshot: &Path,
        image_sha256: String,
        settings: Value,
    ) -> Result<Value, ToolError> {
        let id = crate::upload::random_hex_id()?;
        // Validation accepts a name that is only a suffix, such as ".jpg",
        // which has no extension in `Path` terms.
        let suffix = request
            .image()
            .rsplit_once('.')
            .map(|(_, suffix)| suffix)
            .filter(|suffix| !suffix.contains('/'))
            .ok_or_else(|| {
                ToolError::Validation("the photograph needs a JPEG, PNG or WebP suffix".into())
            })?;
        let input = format!("{ROOT}/{id}/input.{suffix}");
        let execution = request.with_image(input.clone());
        let cancel = CancellationToken::new();
        let record = Record {
            format_version: 1,
            job_id: id.clone(),
            state: JobState::Queued,
            phase: Phase::Queued,
            created_unix_ms: now(),
            updated_unix_ms: now(),
            request,
            image_sha256,
            execution: settings,
            cancellation_requested: false,
            result: None,
            failure: None,
        };
        {
            let mut store = self.photo_jobs.lock()?;
            if store.active.len() >= self.config.photo_queue_depth {
                return Err(reconstruction_error(
                    "busy",
                    "the photograph job queue is full",
                ));
            }
            let mut order = store.order.clone();
            order.push(id.clone());
            let admission = (|| -> Result<(), ToolError> {
                self.workspace.commit_reserved_generated_artifact_bounded(
                    &input,
                    snapshot,
                    false,
                    // Each kind of job limits its own input.
                    u64::MAX,
                )?;
                self.photo_jobs.persist(&record)?;
                self.workspace.write_reserved_artifact(
                    INDEX,
                    &serde_json::to_vec(&Index {
                        format_version: 1,
                        jobs: order.clone(),
                    })?,
                    true,
                )?;
                Ok(())
            })();
            if let Err(error) = admission {
                // A durability error may follow index replacement. Never
                // remove evidence that the on-disk index could reference.
                let unlisted = match self.workspace.read_generated_bytes(INDEX) {
                    Ok((_, bytes)) => serde_json::from_slice::<Index>(&bytes)
                        .is_ok_and(|index| index.format_version == 1 && !index.jobs.contains(&id)),
                    Err(printable_workspace::WsError::NotFound(_)) => true,
                    Err(_) => false,
                };
                if unlisted {
                    let mut cleanup_failed = false;
                    for path in [record_path(&id), input.clone()] {
                        if let Err(cleanup) = self.workspace.remove_reserved_artifact(&path) {
                            cleanup_failed = true;
                            tracing::error!(job_id=%id, code=cleanup.code(), error=%cleanup, "rejected photograph admission cleanup failed");
                        }
                    }
                    if !cleanup_failed {
                        return Err(error);
                    }
                }
                let mut uncertain = record.clone();
                uncertain.state = JobState::OutcomeUnknown;
                let message = format!(
                    "admission persistence could not be confirmed: {}; generation was not started; inspect retained job storage before retrying",
                    worker_message(&error)
                );
                uncertain.failure = Some(json!({"code":"persistence","message":message}));
                if let Err(error) = self.photo_jobs.persist(&uncertain) {
                    tracing::error!(job_id=%id, %error, "uncertain photograph admission could not be persisted");
                    uncertain.failure = Some(json!({"code":"persistence","message":format!(
                        "{message}; this record could not be saved either: {}",
                        worker_message(&error)
                    )}));
                }
                store.order = order;
                store.records.insert(id, uncertain.clone());
                return Ok(uncertain.response(false));
            }
            store.order = order;
            store.records.insert(id.clone(), record.clone());
            store.active.insert(id.clone(), cancel.clone());
        }
        let worker = Arc::clone(self);
        let control = JobControl {
            jobs: Arc::clone(&self.photo_jobs),
            id: id.clone(),
            cancel,
            image_sha256: record.image_sha256.clone(),
        };
        // The immutable input and request are durable before work is enqueued.
        tokio::spawn(async move {
            let outcome = match execution {
                JobInput::Object(request) => {
                    worker
                        .generate_object_controlled(request, Some(&control))
                        .await
                }
                JobInput::ImageTo3d(request) => {
                    worker.plan_image_controlled(request, &control).await
                }
                JobInput::EditImagePlan(request) => {
                    worker.edit_image_plan_controlled(request, &control).await
                }
                JobInput::Analysis(request) => worker.analyze_controlled(request, &control).await,
            };
            if let Err(error) = worker.photo_jobs.finish(&control.id, outcome) {
                tracing::error!(job_id=%control.id, code=error.code(), %error, "photograph job completion could not be persisted");
            }
        });
        Ok(record.response(false))
    }

    pub(super) async fn job_permit<'a>(
        &'a self,
        control: Option<&JobControl>,
    ) -> Result<tokio::sync::SemaphorePermit<'a>, ToolError> {
        let Some(control) = control else {
            return self.permit();
        };
        self.wait_for_worker(control, Phase::WaitingForGpu).await
    }

    pub(super) async fn wait_for_worker(
        &self,
        control: &JobControl,
        phase: Phase,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, ToolError> {
        control.enter(phase)?;
        tokio::select! {
            biased;
            _ = control.cancel.cancelled() => Err(reconstruction_error("cancelled", "photograph job was cancelled while waiting for the worker")),
            permit = self.admission.acquire() => permit.map_err(|error| reconstruction_error("unavailable", format!("the photograph worker is stopping: {error}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Check a result against the contract of the tool that returns it:
    /// `photo` for submission and cancellation, `photo_read` for status and
    /// listing.
    fn check_output(tool: &str, value: &Value) {
        let schema = Value::Object(crate::tools::output::schema(tool).as_ref().clone());
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(value)
            .unwrap();
    }

    const RUNTIME: &str = r#"
import json, os, sys, time
from pathlib import Path
if sys.argv[1] == '--check':
    print(json.dumps({'missing':[]}))
    sys.exit(0)
request=json.load(open(sys.argv[1]))
image=Path(request['image']).read_bytes()
if image == b'block':
    Path(__file__).with_suffix('.pid').write_text(str(os.getpid()))
    time.sleep(60)
Path(request['mesh']).write_bytes(image)
print(json.dumps({'result':{'seed':request['seed'],'triangles':1}}))
"#;

    fn fixture() -> (tempfile::TempDir, Arc<ReconWorker>, ObjectRequest) {
        let (root, worker) = super::super::tests::worker(Duration::from_secs(60));
        std::fs::write(&worker.config.object_script, RUNTIME).unwrap();
        let mut request = super::super::tests::object_request("side.png");
        request.background = Some(true);
        request.seed = Some(7);
        (root, Arc::new(worker), request)
    }

    fn query(id: &str) -> PhotoJobRequest {
        PhotoJobRequest {
            job_id: id.to_owned(),
            detail: true,
        }
    }

    async fn wait_for(worker: &ReconWorker, id: &str, field: &str, value: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = worker.photo_job_status(query(id)).unwrap();
                check_output("photo_read", &state);
                if state[field] == value {
                    return state;
                }
                if matches!(
                    state["state"].as_str(),
                    Some("failed" | "cancelled" | "outcome_unknown")
                ) && field != "state"
                {
                    panic!("job stopped before expected phase: {state}");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("photograph job reached expected state")
    }

    #[tokio::test]
    async fn inputs_and_settings_are_retained_before_enqueue_and_source_edits_do_not_change_the_job()
     {
        let (root, worker, request) = fixture();
        let permit = worker.permit().unwrap();
        let accepted = worker.submit_object(request.clone()).unwrap();
        check_output("photo", &accepted);
        let id = accepted["job_id"].as_str().unwrap();
        let detail = worker.photo_job_status(query(id)).unwrap();
        check_output("photo_read", &detail);
        assert_eq!(detail["request"]["seed"], 7);
        let input = format!("{ROOT}/{id}/input.png");
        assert_eq!(
            worker.workspace.read_artifact(&input).unwrap().1,
            b"image bytes"
        );
        worker
            .workspace
            .write_artifact("side.png", b"changed source", true)
            .unwrap();
        drop(permit);
        let complete = wait_for(&worker, id, "state", "succeeded").await;
        assert_eq!(complete["result"]["seed"], 7);
        assert_eq!(
            std::fs::read(root.path().join("workspace/objects/figure.stl")).unwrap(),
            b"image bytes"
        );
        assert_eq!(
            complete["image_sha256"],
            file_digest(&worker.workspace.resolve(&input, true).unwrap()).unwrap()
        );
        assert_eq!(
            worker.readiness().await.1["capabilities"]["photo_jobs"],
            "retained"
        );
        let page = worker
            .list_photo_jobs(PhotoJobListRequest {
                offset: 0,
                limit: 1,
            })
            .unwrap();
        assert_eq!(page["returned"], 1);
        check_output("photo_read", &page);
        assert_eq!(page["jobs"][0]["job_id"], id);
    }

    #[tokio::test]
    async fn a_failed_rebuild_records_where_the_generated_surface_was_kept() {
        let (root, worker, mut request) = fixture();
        // The stand-in worker has no geometry worker, so the rebuild fails.
        request.raw_surface = None;
        let accepted = worker.submit_object(request).unwrap();
        let id = accepted["job_id"].as_str().unwrap();
        let failed = wait_for(&worker, id, "state", "failed").await;
        let kept = failed["recovery_path"].as_str().unwrap();
        assert!(kept.starts_with("objects/figure.raw-"), "{failed}");
        assert!(
            failed["failure"]["message"]
                .as_str()
                .unwrap()
                .contains(kept)
        );
        assert!(root.path().join("workspace").join(kept).is_file());
    }

    #[tokio::test]
    async fn rejected_admission_releases_the_retained_input_storage() {
        let (_root, worker, request) = fixture();
        worker.initialize_photo_jobs().unwrap();
        let initial = worker.workspace.storage_usage().unwrap();
        worker
            .workspace
            .configure_storage_budget(Some(initial.charged_bytes + 4096 + 222))
            .unwrap();
        assert_eq!(
            worker.submit_object(request).unwrap_err().code(),
            "storage_budget_exceeded"
        );
        assert!(worker.photo_jobs.lock().unwrap().order.is_empty());
        assert!(worker.photo_jobs.lock().unwrap().active.is_empty());
        let root = worker.workspace.resolve(ROOT, true).unwrap();
        let directories: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.path().is_dir())
            .collect();
        assert_eq!(directories.len(), 1);
        for directory in directories {
            assert!(!directory.path().join("input.png").exists());
            assert!(!directory.path().join("job.json").exists());
        }
        // Managed input snapshots have their own leased cleanup lifecycle.
        // Rejected admission must not retain its separate input or job record.
        let final_usage = worker.workspace.storage_usage().unwrap();
        let retained = |usage: &printable_workspace::StorageUsage| {
            usage
                .by_class
                .get("retained_internal")
                .copied()
                .unwrap_or(0)
        };
        assert!(
            retained(&final_usage) <= retained(&initial) + 32,
            "{final_usage:?}"
        );
    }

    #[test]
    fn an_unsaved_final_record_names_the_cause_and_the_earlier_failure() {
        let (_root, worker, request) = fixture();
        worker.initialize_photo_jobs().unwrap();
        let id = "a".repeat(32);
        let record = Record {
            format_version: 1,
            job_id: id.clone(),
            state: JobState::Running,
            phase: Phase::Generating,
            created_unix_ms: now(),
            updated_unix_ms: now(),
            request: JobInput::Object(request),
            image_sha256: "0".repeat(64),
            execution: json!({}),
            cancellation_requested: false,
            result: None,
            failure: None,
        };
        // A directory in the record's place makes every save fail.
        let path = worker.workspace.resolve(ROOT, true).unwrap();
        std::fs::create_dir_all(path.join(&id).join("job.json")).unwrap();
        let jobs = &worker.photo_jobs;
        jobs.lock().unwrap().records.insert(id.clone(), record);
        let cause = jobs
            .finish(
                &id,
                Err(reconstruction_error(
                    "failed",
                    "the model ran out of memory",
                )),
            )
            .unwrap_err()
            .to_string();
        let state = jobs.status(query(&id)).unwrap();
        check_output("photo_read", &state);
        assert_eq!(state["state"], "outcome_unknown");
        let message = state["failure"]["message"].as_str().unwrap();
        assert!(
            message.contains(&cause) && message.contains("failed: the model ran out of memory"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn uncertain_index_publication_keeps_evidence_without_starting_generation() {
        let (_root, worker, request) = fixture();
        worker.initialize_photo_jobs().unwrap();
        std::fs::create_dir(worker.workspace.resolve(INDEX, false).unwrap()).unwrap();
        let cause = worker
            .workspace
            .write_reserved_artifact(INDEX, b"{}", true)
            .map_err(ToolError::from)
            .unwrap_err()
            .to_string();
        let outcome = worker.submit_object(request).unwrap();
        check_output("photo", &outcome);
        assert_eq!(outcome["state"], "outcome_unknown");
        let message = outcome["failure"]["message"].as_str().unwrap();
        assert!(message.contains(&cause), "{message} lacks {cause}");
        let id = outcome["job_id"].as_str().unwrap();
        assert_eq!(
            worker.photo_job_status(query(id)).unwrap()["state"],
            "outcome_unknown"
        );
        assert!(worker.photo_jobs.lock().unwrap().active.is_empty());
        assert_eq!(worker.admission.available_permits(), 1);
        assert_eq!(
            worker
                .workspace
                .read_artifact(&format!("{ROOT}/{id}/input.png"))
                .unwrap()
                .1,
            b"image bytes"
        );
        assert!(
            worker
                .workspace
                .stat_artifact("objects/figure.stl")
                .is_err()
        );
    }

    #[tokio::test]
    async fn admission_and_waiting_cancellation_do_not_start_extra_work() {
        let (_root, mut worker, request) = fixture();
        Arc::get_mut(&mut worker).unwrap().config.photo_queue_depth = 1;
        let permit = worker.permit().unwrap();
        let job = worker.submit_object(request.clone()).unwrap();
        let id = job["job_id"].as_str().unwrap();
        let mut second = request;
        second.mesh_path = "objects/second.stl".into();
        assert_eq!(worker.submit_object(second).unwrap_err().code(), "busy");
        wait_for(&worker, id, "phase", "waiting_for_gpu").await;
        let requested = worker.cancel_photo_job(query(id)).unwrap();
        check_output("photo", &requested);
        assert_eq!(requested["cancellation_requested"], true);
        wait_for(&worker, id, "state", "cancelled").await;
        drop(permit);
        assert!(
            worker
                .workspace
                .stat_artifact("objects/figure.stl")
                .is_err()
        );
        assert!(worker.photo_jobs.lock().unwrap().active.is_empty());
    }

    #[tokio::test]
    async fn cancellation_reaps_a_running_native_process_before_releasing_the_gpu_lane() {
        let (_root, worker, request) = fixture();
        worker
            .workspace
            .write_artifact("side.png", b"block", true)
            .unwrap();
        let job = worker.submit_object(request).unwrap();
        let id = job["job_id"].as_str().unwrap();
        let marker = worker.config.object_script.with_extension("pid");
        let pid: i32 = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(value) = std::fs::read_to_string(&marker)
                    && let Ok(pid) = value.parse()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        worker.cancel_photo_job(query(id)).unwrap();
        wait_for(&worker, id, "state", "cancelled").await;
        // SAFETY: signal zero only queries the isolated fixture's child id.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(worker.admission.available_permits(), 1);
        assert!(
            worker
                .workspace
                .stat_artifact("objects/figure.stl")
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_destination_created_while_waiting_is_preserved() {
        let (_root, worker, request) = fixture();
        let permit = worker.permit().unwrap();
        let accepted = worker.submit_object(request).unwrap();
        let id = accepted["job_id"].as_str().unwrap();
        wait_for(&worker, id, "phase", "waiting_for_gpu").await;
        worker
            .workspace
            .write_artifact("objects/figure.stl", b"another writer", false)
            .unwrap();
        drop(permit);
        let failed = wait_for(&worker, id, "state", "failed").await;
        assert_eq!(failed["failure"]["code"], "already_exists");
        assert_eq!(
            worker
                .workspace
                .read_artifact("objects/figure.stl")
                .unwrap()
                .1,
            b"another writer"
        );
    }

    #[test]
    fn history_that_cannot_be_read_is_never_reported_as_empty() {
        use crate::recon::PhotoJobHistory;
        let (_root, worker, _) = fixture();
        let owner = PhotoJobs::new(Arc::clone(&worker.workspace));
        assert_eq!(owner.history(), PhotoJobHistory::Empty);
        // Another owner holds the history, so this one cannot open it.
        let other = PhotoJobs::new(Arc::clone(&worker.workspace));
        assert_eq!(other.history(), PhotoJobHistory::Unreadable);

        let (_root, worker, _) = fixture();
        worker
            .workspace
            .write_reserved_artifact(
                INDEX,
                &serde_json::to_vec(&Index {
                    format_version: 2,
                    jobs: Vec::new(),
                })
                .unwrap(),
                false,
            )
            .unwrap();
        let jobs = PhotoJobs::new(Arc::clone(&worker.workspace));
        assert_eq!(jobs.history(), PhotoJobHistory::Unreadable);
        // Job actions on that history say why and where to check.
        let id = "0".repeat(32);
        for refused in [
            jobs.status(query(&id)).unwrap_err(),
            jobs.list(PhotoJobListRequest {
                offset: 0,
                limit: 1,
            })
            .unwrap_err(),
            jobs.cancel(query(&id)).unwrap_err(),
        ] {
            assert_eq!(refused.code(), "jobs_unavailable");
            let message = refused.to_string();
            assert!(
                message.contains("unsupported photograph job history format"),
                "{message}"
            );
            assert!(
                message.contains("the `status` tool reports photo_jobs"),
                "{message}"
            );
        }
    }

    #[test]
    fn an_image_job_saved_with_a_layer_limit_still_loads() {
        let (_root, worker, _) = fixture();
        let id = "0".repeat(32);
        let record = json!({
            "format_version":1,"job_id":id,"state":"succeeded","phase":"finished","created_unix_ms":1,
            "updated_unix_ms":1,"image_sha256":"0".repeat(64),"execution":{},
            "cancellation_requested":false,"result":{},"failure":null,
            "request":{"image":"a.png","project_id":"part","output_dir":"one","printer":"P1S",
                "size_mm":40.0,"nozzle_diameter":0.4,"layer_height":0.08,"material":"PLA",
                "filaments":[{"name":"White"}],"max_colors":4,"max_layers":32,"quality":"standard"}
        });
        for (path, value) in [
            (record_path(&id), record),
            (INDEX.to_owned(), json!({"format_version":1,"jobs":[id]})),
        ] {
            let bytes = serde_json::to_vec(&value).unwrap();
            worker
                .workspace
                .write_reserved_artifact(&path, &bytes, false)
                .unwrap();
        }
        worker.photo_jobs.initialize().unwrap();
        let job = worker
            .photo_jobs
            .status(PhotoJobRequest {
                detail: true,
                ..query(&id)
            })
            .unwrap();
        assert_eq!(job["state"], "succeeded");
        let height = job["request"]["max_height_mm"].as_f64().unwrap();
        assert!((height - 2.64).abs() < 1e-9, "{height}");
    }

    #[test]
    fn restart_reports_interrupted_and_uncertain_publication_without_replaying() {
        let (root, worker, request) = fixture();
        let workspace = Arc::clone(&worker.workspace);
        let mut ids = Vec::new();
        for (index, phase) in [Phase::Queued, Phase::Generating, Phase::Publishing]
            .into_iter()
            .enumerate()
        {
            let id = format!("{index:032x}");
            let record = Record {
                format_version: 1,
                job_id: id.clone(),
                state: JobState::Running,
                phase,
                created_unix_ms: now(),
                updated_unix_ms: now(),
                request: JobInput::Object(request.clone()),
                image_sha256: "0".repeat(64),
                execution: json!({}),
                cancellation_requested: false,
                result: None,
                failure: None,
            };
            worker.photo_jobs.persist(&record).unwrap();
            ids.push(id);
        }
        workspace
            .write_reserved_artifact(
                INDEX,
                &serde_json::to_vec(&Index {
                    format_version: 1,
                    jobs: ids.clone(),
                })
                .unwrap(),
                false,
            )
            .unwrap();
        drop(worker);
        let jobs = PhotoJobs::new(workspace);
        // Reading jobs before the history is opened changes nothing: the
        // unfinished records stay as they were and the lease is not taken.
        let records = || {
            ids.iter()
                .map(|id| {
                    jobs.workspace
                        .read_generated_bytes(&record_path(id))
                        .unwrap()
                        .1
                })
                .collect::<Vec<_>>()
        };
        let before = records();
        for refused in [
            jobs.status(query(&ids[0])).unwrap_err(),
            jobs.list(PhotoJobListRequest {
                offset: 0,
                limit: 1,
            })
            .unwrap_err(),
        ] {
            assert_eq!(refused.code(), "jobs_unavailable");
            assert!(
                refused.to_string().contains("not been opened yet"),
                "{refused}"
            );
        }
        assert_eq!(records(), before);
        assert!(jobs.lock().unwrap().lease.is_none());
        jobs.initialize().unwrap();
        for (index, id) in ids.iter().enumerate() {
            let state = jobs.status(query(id)).unwrap();
            check_output("photo_read", &state);
            assert_eq!(
                state["state"],
                if index == 2 {
                    "outcome_unknown"
                } else {
                    "interrupted"
                }
            );
        }
        assert!(jobs.lock().unwrap().active.is_empty());
        assert!(!root.path().join("workspace/objects/figure.stl").exists());
    }
}
