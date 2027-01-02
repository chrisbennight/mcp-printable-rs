use super::{
    materials::{Material, Observation, SourceProblem},
    observations::PrinterObservation,
    review::PrintReview,
};
use bambuddy_api::{job_types::*, material_types::*, materials::*};
use schemars::{JsonSchema, SchemaGenerator};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Serialize, JsonSchema)]
struct Page<T> {
    items: Vec<T>,
    total: Option<usize>,
    next_offset: Option<usize>,
    requested_limit: usize,
    effective_limit: Option<usize>,
    returned: usize,
}
#[derive(Serialize, JsonSchema)]
struct PrinterList {
    printers: Vec<PrinterSummary>,
    total: usize,
    next_offset: Option<usize>,
    requested_limit: usize,
    returned: usize,
}
#[derive(Serialize, JsonSchema)]
pub(super) struct PrinterSummary {
    /// Whether the printer is active, as in `is_active`.
    pub enabled: bool,
    /// The record as Bambuddy sends it.
    #[serde(flatten)]
    pub record: bambuddy_api::Printer,
}
#[derive(Serialize, JsonSchema)]
struct Artifact {
    path: String,
    size_bytes: u64,
    media_type: String,
    modified_ns: i64,
}
#[derive(Serialize, JsonSchema)]
struct Snapshot {
    printer_id: u64,
    project_id: String,
    image: Artifact,
}
#[derive(Serialize, JsonSchema)]
struct Materials<T> {
    printer_id: Option<u64>,
    connected: Option<bool>,
    last_ams_update: Option<f64>,
    #[serde(flatten)]
    page: Page<T>,
    scope: String,
    sources: Option<BTreeMap<String, Option<SourceProblem>>>,
    fetched_at_unix_ms: u64,
    cloud_status: Option<String>,
    orca_cloud_status: Option<String>,
}
#[derive(Serialize, JsonSchema)]
struct SensorHistory {
    #[serde(flatten)]
    summary: AMSHistoryResponse,
    page: Page<AMSHistoryPoint>,
    fetched_at_unix_ms: u64,
}
#[derive(Serialize, JsonSchema)]
struct QueueResult {
    #[serde(flatten)]
    print: QueueItem,
    project_source: Option<ProjectSource>,
}
#[derive(Serialize, JsonSchema)]
struct ProjectSource {
    project_id: String,
    source: String,
    delivery: Option<crate::provenance::RecordRef>,
    slice_check: Option<SliceCheck>,
}
#[derive(Serialize, JsonSchema)]
struct SliceCheck {
    /// The slice's `preflight` status, or `unverified` without slice evidence.
    status: String,
    native_warnings: Option<crate::slicing::native_warnings::NativeWarnings>,
}
#[derive(Serialize, JsonSchema)]
struct PrintStatus {
    print: QueueResult,
    delivery_evidence: Option<super::delivery::Evidence>,
    setup: Option<super::print_jobs::StageParams>,
    compatibility: Option<Compatibility>,
    starts_printing: Option<bool>,
    may_start_printing: Option<bool>,
    plates: Option<Observation<Plates>>,
    requirements: Option<Observation<FilamentRequirements>>,
    fetched_at_unix_ms: Option<u64>,
}
#[derive(Serialize, JsonSchema)]
struct Compatibility {
    status: CompatibilityStatus,
    model_lookup_unavailable: Option<SourceProblem>,
    sliced_for_model: Option<String>,
    printer_model: Option<String>,
}
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum CompatibilityStatus {
    Matched,
    Unknown,
}
#[derive(Serialize, JsonSchema)]
struct LibraryStatus {
    library_file: LibraryFile,
    provenance: Option<crate::provenance::RecordRef>,
    local_sha256: Option<String>,
    slice_check: Option<SliceCheck>,
    backend_digest_verification: Option<String>,
    project_id: Option<String>,
    source: Option<String>,
    starts_printing: Option<bool>,
    plates: Option<Observation<Plates>>,
    requirements: Option<Observation<FilamentRequirements>>,
}
#[derive(Serialize, JsonSchema)]
struct ArchiveStatus {
    archive: PrintArchive,
    plates: Option<Observation<Plates>>,
    requirements: Option<Observation<FilamentRequirements>>,
}
#[derive(Serialize, JsonSchema)]
struct BatchStatus {
    batch: PrintBatch,
}
#[derive(Serialize, JsonSchema)]
struct QueueList {
    prints: Vec<QueueResult>,
    total: usize,
    next_offset: Option<usize>,
    requested_limit: usize,
    returned: usize,
}
#[derive(Serialize, JsonSchema)]
struct ArchiveList {
    archives: Vec<PrintArchive>,
    next_offset: Option<usize>,
    requested_limit: usize,
    effective_limit: usize,
    returned: usize,
}
#[derive(Serialize, JsonSchema)]
struct Control {
    printer_id: u64,
    operation: Option<bambuddy_api::control::PrinterCommand>,
    outcome: Option<OperationOutcome>,
    action: String,
    accepted: bool,
    message: String,
    effect_note: Option<String>,
}
#[derive(Serialize, JsonSchema)]
pub(super) struct RefreshStatus {
    pub printer_id: u64,
    pub refresh_requested: bool,
    pub fresh_status_observed: bool,
    pub message: String,
}
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum OperationOutcome {
    Accepted,
    Rejected,
}
#[derive(Serialize, JsonSchema)]
struct Cancel {
    print_id: Option<u64>,
    batch_id: Option<u64>,
    result: bambuddy_api::jobs::QueueReceipt,
}
#[derive(Serialize, JsonSchema)]
struct Update {
    print_ids: Vec<u64>,
    update: bambuddy_api::job_options::UpdateReceipt,
    may_start_printing: bool,
}

#[derive(Serialize, JsonSchema)]
struct RejectedPrinterCall {
    tool: String,
    error: PrinterRejection,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "code")]
enum PrinterRejection {
    #[serde(rename = "printer_rejected")]
    Rejected {
        message: String,
        outcome: RejectedOutcome,
        details: bambuddy_api::rejection::Rejection,
    },
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum RejectedOutcome {
    Rejected,
}

pub(super) fn rejection_payload(
    tool: &str,
    message: String,
    details: bambuddy_api::rejection::Rejection,
) -> Value {
    serde_json::json!(RejectedPrinterCall {
        tool: tool.into(),
        error: PrinterRejection::Rejected {
            message,
            outcome: RejectedOutcome::Rejected,
            details,
        },
    })
}

pub(super) fn output(name: &str) -> Value {
    selected_output(name, None).expect("printer workflow has output variants")
}

pub(super) fn selected_output(name: &str, action: Option<&str>) -> Option<Value> {
    let mut generator = SchemaGenerator::default();
    let mut variants = Vec::new();
    macro_rules! variant {
        ($actions:pat, $type:ty) => {
            if action.is_none() || matches!(action, Some($actions)) {
                variants.push(generator.subschema_for::<$type>());
            }
        };
    }
    match name {
        "printer" => {
            variant!("status", PrinterObservation);
            variant!("refresh_status", RefreshStatus);
            variant!("list", PrinterList);
            variant!("materials", Materials<Material>);
            variant!("materials", Materials<Spool>);
            variant!("materials", Materials<Preset>);
            variant!("materials", Materials<FilamentName>);
            variant!("history", SensorHistory);
            variant!("history", Page<MaintenanceHistoryResponse>);
            variant!("history", Page<SpoolUsageHistoryResponse>);
            variant!("record_list", QueueList);
            variant!("archive_list", ArchiveList);
            variant!("record_list", Page<FileListResponse>);
            variant!("record_list", Page<PrintBatch>);
            variant!("archive_list", Page<PrintRun>);
            variant!("file_review", PrintReview);
        }
        "print" => {
            variant!("record_status" | "stage" | "start", PrintStatus);
            variant!("record_status" | "import", LibraryStatus);
            variant!("record_status", ArchiveStatus);
            variant!("record_status", BatchStatus);
            variant!("snapshot", Snapshot);
            variant!(
                "control" | "pause" | "resume" | "stop" | "clear_plate",
                Control
            );
            variant!("cancel", Cancel);
            variant!("update", Update);
        }
        _ => return None,
    }
    if variants.is_empty() {
        return None;
    }
    variants.push(generator.subschema_for::<RejectedPrinterCall>());
    Some(crate::tools::output::with_errors(
        name,
        serde_json::json!({"type":"object","anyOf":variants,"$defs":generator.take_definitions(true)}),
    ))
}
