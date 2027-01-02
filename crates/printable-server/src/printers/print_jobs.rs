use super::{PrintRequest, PrinterService, validate_id};
use crate::{error::ToolError, projects, provenance};
use bambuddy_api::{BambuddyApi, jobs::StageJob};
use printable_workspace::{Workspace, WsError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportParams {
    pub project_id: String,
    /// Project-relative printer-ready .gcode.3mf artifact.
    pub path: String,
    /// Optional retained slice and toolpath review references for these exact bytes.
    #[serde(default)]
    pub evidence: provenance::ImportEvidence,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListJobsParams {
    #[serde(default)]
    pub collection: super::records::Collection,
    pub folder_id: Option<u64>,
    pub batch_id: Option<u64>,
    #[serde(default)]
    pub detail: bool,
    pub printer_id: Option<u64>,
    pub status: Option<JobStatus>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1))]
    pub limit: usize,
}
fn default_limit() -> usize {
    25
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Printing,
    Completed,
    Failed,
    Skipped,
    Cancelled,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HistoryParams {
    /// Select individual runs for one archive instead of archive summaries.
    pub archive_id: Option<u64>,
    #[serde(default)]
    pub detail: bool,
    pub printer_id: Option<u64>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1))]
    pub limit: usize,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StageParams {
    pub library_file_id: Option<u64>,
    pub archive_id: Option<u64>,
    #[serde(default = "one")]
    pub quantity: u16,
    pub batch_id: Option<u64>,
    #[serde(default)]
    pub options: bambuddy_api::job_options::JobOptions,
    pub printer_id: u64,
    pub plate: u16,
    /// Global AMS tray IDs in the slice's material-slot order; -1 is unused.
    pub ams_mapping: Vec<i32>,
    pub use_ams: bool,
    #[serde(default = "enabled")]
    pub bed_levelling: bool,
    #[serde(default = "enabled")]
    pub flow_calibration: bool,
    #[serde(default = "enabled")]
    pub vibration_calibration: bool,
    #[serde(default)]
    pub timelapse: bool,
}
fn one() -> u16 {
    1
}
fn enabled() -> bool {
    true
}

impl PrinterService {
    async fn check_print_target(
        &self,
        file_id: u64,
        archive: bool,
        printer_id: u64,
    ) -> Result<Value, ToolError> {
        let (file_type, model) = if archive {
            let file = self.read.archive(file_id).await?;
            (None, file.sliced_for_model)
        } else {
            let file = self.read.library_file(file_id).await?;
            (
                Some(file.file_type),
                file.metadata
                    .and_then(|m| m.sliced_for_model)
                    .or(file.sliced_for_model),
            )
        };
        let printers = self.read.printers().await?;
        let printer = printers
            .iter()
            .find(|p| p.id == printer_id && p.is_active)
            .ok_or_else(|| invalid("selected printer is missing or disabled"))?;
        if file_type.as_deref().is_some_and(|kind| kind != "gcode.3mf") {
            return Err(invalid("select a printer-ready .gcode.3mf file"));
        }
        let models = super::materials::Observation::from_result(self.read.printer_models().await);
        let sliced_for = model.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let target = printer
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let compatibility =
            match super::review::model_finding(sliced_for, target, models.data.as_ref()).result {
                super::review::MatchResult::Mismatch => {
                    return Err(invalid(
                        "slice and selected printer declare different models",
                    ));
                }
                super::review::MatchResult::Match => super::schema::CompatibilityStatus::Matched,
                super::review::MatchResult::Unknown => super::schema::CompatibilityStatus::Unknown,
            };
        Ok(
            json!({"status":compatibility,"sliced_for_model":sliced_for,"printer_model":target,"model_lookup_unavailable":models.problem()}),
        )
    }

    pub(super) async fn dispatch_job(
        &self,
        request: PrintRequest,
        workspace: &std::sync::Arc<Workspace>,
    ) -> Result<Value, ToolError> {
        match request {
            PrintRequest::Review(params) => self.review(params).await,
            PrintRequest::Update(params) => self.update(params).await,
            PrintRequest::Control(params) => self.command(params).await,
            PrintRequest::Import(params) => {
                if !params.path.ends_with(".gcode.3mf") {
                    return Err(invalid("import requires a printer-ready .gcode.3mf slice"));
                }
                let path = projects::resolve(workspace, &params.project_id, &params.path)?;
                let snapshot_workspace = std::sync::Arc::clone(workspace);
                let snapshot_path = path.clone();
                let (source, source_sha256) = tokio::task::spawn_blocking(move || {
                    let source = snapshot_workspace
                        .snapshot_artifact_bounded(&snapshot_path, 1024 * 1024 * 1024)?;
                    let sha256 = crate::slicing::hash_file(source.path())?;
                    Ok::<_, ToolError>((source, sha256))
                })
                .await
                .map_err(|error| {
                    std::io::Error::other(format!("print source snapshot task failed: {error}"))
                })??;
                let filename = std::path::Path::new(&path)
                    .file_name()
                    .and_then(|v| v.to_str())
                    .ok_or_else(|| invalid("invalid print filename"))?
                    .to_owned();
                let checked = provenance::verify_import(
                    workspace,
                    &params.project_id,
                    &source_sha256,
                    source.meta().size_bytes,
                    &params.evidence,
                )?;
                let slice_check = checked["slice_check"].clone();
                let import_id = crate::upload::random_hex_id()?;
                let retain_workspace = std::sync::Arc::clone(workspace);
                let (sha256, attempt) = (source_sha256.clone(), import_id.clone());
                let (source, retained_path) = tokio::task::spawn_blocking(move || {
                    let path = retain(&retain_workspace, source.path(), &sha256, &attempt)?;
                    Ok::<_, ToolError>((source, path))
                })
                .await
                .map_err(|error| {
                    std::io::Error::other(format!("print source retention task failed: {error}"))
                })??;
                let intent = provenance::store(
                    workspace,
                    provenance::Kind::ImportIntent,
                    &params.project_id,
                    json!({"attempt_id":import_id,"source":path,"retained_source":retained_path,
                        "sha256":source_sha256,"size_bytes":source.meta().size_bytes,"evidence":params.evidence,
                        "applicability":checked,"backend_digest_verification":"unverified","outcome":"unknown"}),
                )?;
                let size_bytes = source.meta().size_bytes;
                let stream = crate::file_transfer::snapshot_stream(source, ())?;
                let file = self
                    .control
                    .upload_print(reqwest::Body::wrap_stream(stream), size_bytes, filename)
                    .await?;
                let receipt = provenance::store(workspace, provenance::Kind::ImportReceipt, &params.project_id,
                    json!({"intent":intent,"library_file_id":file.id,"outcome":"import_accepted",
                        "backend_digest_verification":"unverified","execution":"not_observed"}))
                    .map_err(|error| invalid(&format!("library file {} was uploaded but its receipt could not be saved; inspect the retained import intent before retrying: {error}", file.id)))?;
                workspace.write_reserved_artifact(
                    &format!(".printable/bambuddy-library/{}.json", file.id),
                    &serde_json::to_vec(&json!({"project_id":params.project_id,"source":path,"delivery":receipt,"slice_check":slice_check}))?, false,
                ).map_err(|error| invalid(&format!("library file {} was uploaded but its project association could not be saved; inspect before retrying: {error}", file.id)))?;
                Ok(
                    json!({"library_file":file,"project_id":params.project_id,"source":path,"starts_printing":false,
                        "provenance":receipt,"local_sha256":source_sha256,"backend_digest_verification":"unverified",
                        "slice_check":slice_check}),
                )
            }
            PrintRequest::Stage(mut params) => {
                validate_id(params.printer_id)?;
                // Nozzle offset calibration is on unless the caller turns it off, like
                // the other calibrations. Bambuddy sends it only to dual-nozzle printers.
                params.options.nozzle_offset_cali.get_or_insert(true);
                let (source_id, is_archive) = match (params.library_file_id, params.archive_id) {
                    (Some(id), None) => (id, false),
                    (None, Some(id)) => (id, true),
                    _ => return Err(invalid("select library_file_id or archive_id")),
                };
                validate_id(source_id)?;
                if params.quantity == 0 {
                    return Err(invalid("quantity must be positive"));
                }
                if params
                    .options
                    .preheat_chamber_target_override
                    .is_some_and(|n| n > 60)
                {
                    return Err(invalid("chamber preheat target must be 0–60 Celsius"));
                }
                if params.plate == 0
                    || params.ams_mapping.len() > 16
                    || params.ams_mapping.iter().any(|v| *v < -1 || *v > 255)
                    || (params.use_ams && params.ams_mapping.is_empty())
                {
                    return Err(invalid(
                        "select a positive plate and explicit supported AMS mapping",
                    ));
                }
                let compatibility = self
                    .check_print_target(source_id, is_archive, params.printer_id)
                    .await?;
                let setup = serde_json::to_value(&params)?;
                let job = StageJob {
                    printer_id: params.printer_id,
                    library_file_id: params.library_file_id,
                    archive_id: params.archive_id,
                    quantity: params.quantity,
                    batch_id: params.batch_id,
                    options: params.options,
                    plate_id: params.plate,
                    ams_mapping: params.ams_mapping,
                    use_ams: params.use_ams,
                    bed_levelling: params.bed_levelling,
                    flow_cali: params.flow_calibration,
                    vibration_cali: params.vibration_calibration,
                    timelapse: params.timelapse,
                    manual_start: true,
                };
                let intent = super::delivery::begin(
                    workspace,
                    job.library_file_id,
                    "stage",
                    serde_json::to_value(&job)?,
                )?;
                let staged = self.control.stage_print(&job).await?;
                let evidence = super::delivery::accepted(workspace, intent, &staged)
                    .map_err(|error| invalid(&format!("print {} was staged but its receipt could not be saved; inspect the retained attempt before retrying: {error}", staged.id)))?;
                Ok(
                    json!({"print":job_result(workspace,staged)?,"starts_printing":false,"setup":setup,
                    "compatibility":compatibility,"delivery_evidence":evidence}),
                )
            }
            PrintRequest::List(params) => self.record_list(params, workspace).await,
            PrintRequest::History(params) => {
                if params.limit == 0 {
                    return Err(invalid("limit must be positive"));
                }
                if let Some(id) = params.printer_id {
                    validate_id(id)?;
                }
                if let Some(id) = params.archive_id {
                    validate_id(id)?;
                    let runs = self.read.archive_runs(id).await?;
                    let runs = runs
                        .items
                        .into_iter()
                        .filter(|run| {
                            params
                                .printer_id
                                .is_none_or(|id| run.printer_id == Some(id))
                        })
                        .collect();
                    return super::materials::page(runs, params.offset, params.limit);
                }
                let maximum = super::materials::database_limit(usize::MAX);
                if params.offset > maximum {
                    return Err(invalid("history offset exceeds the database integer range"));
                }
                let effective = super::materials::database_limit(params.limit);
                let submitted = effective.saturating_add(1).min(maximum);
                let mut archives = self
                    .read
                    .print_history(params.printer_id, params.offset, submitted)
                    .await?;
                let has_more = archives.len() > effective
                    || (submitted == effective && archives.len() == effective);
                archives.truncate(effective);
                Ok(
                    json!({"requested_limit":params.limit,"effective_limit":effective,"returned":archives.len(),"archives":archives.into_iter().map(|a|serde_json::to_value(a).map(|a|super::records::archive(a,params.detail))).collect::<Result<Vec<_>,_>>()?,"next_offset":has_more.then_some(params.offset.saturating_add(effective))}),
                )
            }
            PrintRequest::Status(params) => self.record_status(params, workspace).await,
            PrintRequest::Start(params) => {
                validate_id(params.print_id)?;
                let job = self.read.print_job(params.print_id).await?;
                if job.status != "pending" || !job.manual_start {
                    return Err(invalid("only a staged pending print can be started"));
                }
                let printer_id = job
                    .printer_id
                    .ok_or_else(|| invalid("print has no assigned printer"))?;
                let (file_id, is_archive) = job
                    .library_file_id
                    .map(|id| (id, false))
                    .or(job.archive_id.map(|id| (id, true)))
                    .ok_or_else(|| invalid("staged print has no source"))?;
                let compatibility = self
                    .check_print_target(file_id, is_archive, printer_id)
                    .await?;
                let printer = self.read.printer_status(printer_id).await?;
                if printer.awaiting_plate_clear {
                    return Err(invalid(
                        "printer requires plate-clear acknowledgement in Bambuddy",
                    ));
                }
                if self.read.print_job(params.print_id).await? != job {
                    return Err(invalid(
                        "staged print changed during inspection; inspect it again before starting",
                    ));
                }
                let intent = super::delivery::begin(
                    workspace,
                    job.library_file_id,
                    "start",
                    json!({"inspected_job":job,"skip_filament_check":params.skip_filament_check}),
                )?;
                let started = self
                    .control
                    .start_with_options(params.print_id, params.skip_filament_check)
                    .await?;
                let evidence = super::delivery::accepted(workspace,intent,&started)
                    .map_err(|error| invalid(&format!("print {} start was accepted but its receipt could not be saved; inspect the retained attempt before retrying: {error}", params.print_id)))?;
                Ok(
                    json!({"print":job_result(workspace,started)?,"may_start_printing":true,
                    "compatibility":compatibility,"delivery_evidence":evidence}),
                )
            }
            PrintRequest::Cancel(params) => self.cancel(params).await,
            _ => Err(invalid("printer control does not use the queue workflow")),
        }
    }
}

/// Keep the imported bytes and return where they are. Identical imports share
/// one copy named by its digest; each import's intent still records its own
/// attempt. A stored copy that no longer matches its name is left alone, and
/// this attempt keeps its own.
fn retain(
    workspace: &Workspace,
    source: &std::path::Path,
    sha256: &str,
    attempt: &str,
) -> Result<String, ToolError> {
    let stored = |name: &str| format!(".printable/evidence/import_files/{name}.gcode.3mf");
    let commit = |path: &str| {
        workspace.commit_reserved_generated_artifact_bounded(
            path,
            source,
            false,
            1024 * 1024 * 1024,
        )
    };
    let shared = stored(sha256);
    // The import that stores the copy then removes its temporary name, which
    // can interrupt one reader once, so an unsuccessful check is repeated.
    let held = || {
        (0..2).any(|_| {
            projects::families::file_hash(workspace, &shared).is_ok_and(|held| held == sha256)
        })
    };
    // Look before copying, so a repeated import needs no room for a copy.
    if held() {
        return Ok(shared);
    }
    match commit(&shared) {
        Ok(_) => Ok(shared),
        // Another import stored the same bytes first.
        Err(WsError::AlreadyExists(_)) if held() => Ok(shared),
        Err(WsError::AlreadyExists(_)) => {
            tracing::warn!(path = shared, "stored print file failed its digest check");
            let own = stored(attempt);
            commit(&own)?;
            Ok(own)
        }
        Err(error) => Err(error.into()),
    }
}

fn invalid(message: &str) -> ToolError {
    ToolError::Validation(message.into())
}

pub(super) fn job_result(
    workspace: &Workspace,
    job: bambuddy_api::jobs::QueueItem,
) -> Result<Value, ToolError> {
    let source = match job.library_file_id {
        Some(id) => {
            match workspace.read_artifact(&format!(".printable/bambuddy-library/{id}.json")) {
                Ok((_, bytes)) => serde_json::from_slice(&bytes)?,
                Err(printable_workspace::WsError::NotFound(_)) => Value::Null,
                Err(error) => return Err(error.into()),
            }
        }
        None => Value::Null,
    };
    let mut result = serde_json::to_value(job)?;
    result["project_source"] = source;
    Ok(result)
}
