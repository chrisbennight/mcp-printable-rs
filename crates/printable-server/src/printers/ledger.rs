//! Durable outcome records for prints that Printable sent to the printer backend.
//!
//! Printable records a submission when it stages or starts a print; the backend
//! owns what happens next. The follower polls each submitted print until the
//! backend reports a final state and then writes one record per print under
//! `.printable/prints/<project_id>/<print_id>.json`. A record is written once,
//! so it survives later loss of the backend's own history. A print whose final
//! state cannot be established is recorded with outcome `unknown`, never as a
//! success or failure.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use bambuddy_api::{ApiError, BambuddyApi, jobs::QueueItem};
use printable_workspace::{Workspace, WsError};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::PrinterService;
use crate::{
    config::SettingsError,
    error::ToolError,
    provenance::{self, RecordRef},
};

const LINKS: &str = ".printable/evidence/print_jobs";
const RECORDS: &str = ".printable/prints";
/// Backend states after which a print no longer changes.
const FINAL_STATES: [&str; 4] = ["completed", "failed", "cancelled", "skipped"];
const INTERVAL_KEY: &str = "PRINTABLE_PRINT_FOLLOW_INTERVAL_SECONDS";
const MAX_FOLLOW_KEY: &str = "PRINTABLE_PRINT_FOLLOW_MAX_HOURS";
const DEFAULT_INTERVAL_SECONDS: u64 = 60;
const DEFAULT_MAX_FOLLOW_HOURS: u64 = 168;
/// Submission records embed a backend acknowledgement of at most 1 MiB in a
/// small envelope; anything larger is refused.
const MAX_SUBMISSION_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowSettings {
    pub interval: Duration,
    /// How long after it was last sent or started a print is followed before
    /// its outcome is recorded as unknown.
    pub max_follow: Duration,
}

/// Read the follower settings. An interval of zero turns following off.
pub(super) fn settings(
    get: &impl Fn(&str) -> Option<String>,
) -> Result<Option<FollowSettings>, SettingsError> {
    let number =
        |key: &'static str, default: u64, range: std::ops::RangeInclusive<u64>| match get(key)
            .filter(|value| !value.trim().is_empty())
        {
            None => Ok(default),
            Some(raw) => raw
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|value| range.contains(value))
                .ok_or(SettingsError::Printers(key)),
        };
    let interval = number(INTERVAL_KEY, DEFAULT_INTERVAL_SECONDS, 0..=3600)?;
    let hours = number(MAX_FOLLOW_KEY, DEFAULT_MAX_FOLLOW_HOURS, 1..=8760)?;
    Ok((interval > 0).then(|| FollowSettings {
        interval: Duration::from_secs(interval),
        max_follow: Duration::from_secs(hours * 3600),
    }))
}

/// Workspace directory that holds one project's print records.
pub fn project_records(project_id: &str) -> String {
    format!("{RECORDS}/{project_id}")
}

pub fn record_path(project_id: &str, print_id: u64) -> String {
    format!("{}/{print_id}.json", project_records(project_id))
}

/// A submitted print without a final record.
#[derive(Debug)]
struct Pending {
    print_id: u64,
    project_id: String,
    submissions: Vec<RecordRef>,
    submitted_unix_ms: u64,
    last_sent_unix_ms: u64,
    /// The queue item the backend returned when it accepted the submission.
    acknowledged: Option<QueueItem>,
}

/// What earlier passes learned about submitted prints.
#[derive(Debug, Default)]
pub struct Seen {
    /// Prints that already have a final record.
    recorded: HashSet<u64>,
    /// When to look again at prints not yet started when their follow time ended.
    set_aside: HashMap<u64, u64>,
}

fn unix_ms(modified_ns: i64) -> u64 {
    u64::try_from(modified_ns / 1_000_000).unwrap_or(0)
}

/// When the backend says the print started, if it gives a readable time.
fn started_unix_ms(item: &QueueItem) -> Option<u64> {
    let at = chrono::DateTime::parse_from_rfc3339(item.started_at.as_deref()?).ok()?;
    u64::try_from(at.timestamp_millis()).ok()
}

/// Read a retained submission directly. Submissions are small, immutable and
/// checked against their digest, so no snapshot is needed.
fn read_submission(workspace: &Workspace, reference: &RecordRef) -> Result<Value, ToolError> {
    let invalid = |message: &str| ToolError::Validation(format!("print submission {message}"));
    if !reference.path.starts_with(".printable/evidence/") {
        return Err(invalid("must be retained evidence"));
    }
    if workspace.stat_artifact(&reference.path)?.size_bytes > MAX_SUBMISSION_BYTES {
        return Err(invalid("is larger than a submission record can be"));
    }
    let (meta, bytes) = workspace.read_generated_bytes(&reference.path)?;
    if meta.path != reference.path || provenance::digest(&bytes) != reference.sha256 {
        return Err(invalid("does not match its digest"));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// Collect submitted prints that have no final record yet, skipping prints
/// already known to be recorded. Also returns prints found to be recorded.
/// A print whose link or submission cannot be read is logged and skipped, so
/// it never stops other prints from being followed.
fn pending(
    workspace: &Workspace,
    finished: &HashSet<u64>,
) -> Result<(Vec<Pending>, Vec<u64>), ToolError> {
    let links = match workspace.list_artifacts(LINKS, usize::MAX) {
        Ok(links) => links,
        Err(WsError::NotFound(_)) => return Ok((Vec::new(), Vec::new())),
        Err(error) => return Err(error.into()),
    };
    let mut grouped: BTreeMap<u64, Vec<(RecordRef, u64)>> = BTreeMap::new();
    // A link still being written has no `.json` suffix yet.
    for link in links.iter().filter(|link| link.path.ends_with(".json")) {
        let Some(print_id) = link
            .path
            .strip_prefix(&format!("{LINKS}/"))
            .and_then(|rest| rest.split_once('/'))
            .and_then(|(id, _)| id.parse::<u64>().ok())
        else {
            continue;
        };
        if finished.contains(&print_id) {
            continue;
        }
        let reference = match workspace
            .read_generated_bytes(&link.path)
            .map_err(ToolError::from)
            .and_then(|(_, bytes)| Ok(serde_json::from_slice::<RecordRef>(&bytes)?))
        {
            Ok(reference) => reference,
            Err(error) => {
                tracing::warn!(
                    print_id,
                    code = error.code(), error = %error,
                    "skipping an unreadable print submission link"
                );
                continue;
            }
        };
        grouped
            .entry(print_id)
            .or_default()
            .push((reference, unix_ms(link.modified_ns)));
    }
    let mut pending = Vec::new();
    let mut recorded = Vec::new();
    for (print_id, mut links) in grouped {
        // Oldest first: the earliest link is the submission time and the
        // latest acceptance describes the print as it was last sent.
        links.sort_by(|(a, a_ms), (b, b_ms)| a_ms.cmp(b_ms).then_with(|| a.path.cmp(&b.path)));
        let submitted_unix_ms = links.first().map_or(0, |(_, ms)| *ms);
        let last_sent_unix_ms = links.last().map_or(0, |(_, ms)| *ms);
        let submissions: Vec<RecordRef> = links.into_iter().map(|(link, _)| link).collect();
        let record = match read_submission(workspace, &submissions[submissions.len() - 1]) {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(
                    print_id,
                    code = error.code(), error = %error,
                    "skipping a print whose submission record cannot be read"
                );
                continue;
            }
        };
        let Some(project_id) = record["project_id"].as_str().map(str::to_owned) else {
            continue;
        };
        match workspace.stat_artifact(&record_path(&project_id, print_id)) {
            Ok(_) => {
                recorded.push(print_id);
                continue;
            }
            Err(WsError::NotFound(_)) => {}
            Err(error) => return Err(error.into()),
        }
        let acknowledged =
            serde_json::from_value(record["data"]["queue_acknowledgement"].clone()).ok();
        pending.push(Pending {
            print_id,
            project_id,
            submissions,
            submitted_unix_ms,
            last_sent_unix_ms,
            acknowledged,
        });
    }
    Ok((pending, recorded))
}

fn record(
    pending: &Pending,
    item: Option<&QueueItem>,
    outcome: &str,
    reason: Option<&str>,
    printers: &BTreeMap<u64, (String, Option<String>)>,
    now_unix_ms: u64,
) -> Value {
    // Each setup detail comes from the latest observation, else from the queue
    // item the backend returned on acceptance; status and times are only ever
    // observed values.
    let ack = pending.acknowledged.as_ref();
    let printer_id = item
        .and_then(|item| item.printer_id)
        .or_else(|| ack.and_then(|item| item.printer_id));
    let known = printer_id.and_then(|id| printers.get(&id));
    json!({
        "format_version": 1,
        "print_id": pending.print_id,
        "project_id": pending.project_id,
        "outcome": outcome,
        "reason": reason,
        "backend_status": item.map(|item| item.status.as_str()),
        "printer": {
            "id": printer_id,
            "name": item
                .and_then(|item| item.printer_name.clone())
                .or_else(|| known.map(|(name, _)| name.clone()))
                .or_else(|| {
                    ack.filter(|item| item.printer_id == printer_id)
                        .and_then(|item| item.printer_name.clone())
                }),
            "model": known.and_then(|(_, model)| model.clone()),
        },
        "plate_id": item.and_then(|item| item.plate_id).or_else(|| ack.and_then(|item| item.plate_id)),
        "ams_mapping": item.and_then(|item| item.ams_mapping.clone()).or_else(|| ack.and_then(|item| item.ams_mapping.clone())),
        "filament_type": item.and_then(|item| item.filament_type.clone()).or_else(|| ack.and_then(|item| item.filament_type.clone())),
        "filament_color": item.and_then(|item| item.filament_color.clone()).or_else(|| ack.and_then(|item| item.filament_color.clone())),
        "started_at": item.and_then(|item| item.started_at.clone()),
        "completed_at": item.and_then(|item| item.completed_at.clone()),
        "error_message": item.and_then(|item| item.error_message.clone()),
        "library_file_id": item.and_then(|item| item.library_file_id).or_else(|| ack.and_then(|item| item.library_file_id)),
        "submitted_unix_ms": pending.submitted_unix_ms,
        "recorded_unix_ms": now_unix_ms,
        "submissions": pending.submissions,
    })
}

fn write(workspace: &Workspace, pending: &Pending, value: &Value) -> Result<(), ToolError> {
    match workspace.write_reserved_artifact(
        &record_path(&pending.project_id, pending.print_id),
        &serde_json::to_vec(value)?,
        false,
    ) {
        Ok(_) | Err(WsError::AlreadyExists(_)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// What one pass over the submitted prints did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassReport {
    pub followed: usize,
    pub recorded: usize,
    /// Prints whose backend read failed transiently; they are retried later.
    pub deferred: usize,
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        ToolError::Validation(format!("print follower task did not complete: {error}"))
    })?
}

/// Read every unfinished print once and record those that have finished.
pub async fn pass(
    service: &PrinterService,
    workspace: &Arc<Workspace>,
    settings: FollowSettings,
    now_unix_ms: u64,
    seen: &mut Seen,
) -> Result<PassReport, ToolError> {
    let scan = Arc::clone(workspace);
    let known = seen.recorded.clone();
    let (mut pending, recorded) = blocking(move || pending(&scan, &known)).await?;
    seen.recorded.extend(recorded);
    let max_follow_ms = u64::try_from(settings.max_follow.as_millis()).unwrap_or(u64::MAX);
    let lapsed = |since: u64| now_unix_ms.saturating_sub(since) > max_follow_ms;
    pending.retain(|print| {
        let waiting = seen.set_aside.get(&print.print_id);
        !lapsed(print.last_sent_unix_ms) || waiting.is_none_or(|again| now_unix_ms >= *again)
    });
    let mut report = PassReport {
        followed: pending.len(),
        ..PassReport::default()
    };
    if pending.is_empty() {
        return Ok(report);
    }
    // Records are written once, so a print waits for a pass that can also read
    // the printer list.
    let listed = match service.read.printers().await {
        Ok(printers) => Some(
            printers
                .into_iter()
                .map(|printer| (printer.id, (printer.name, printer.model)))
                .collect::<BTreeMap<u64, (String, Option<String>)>>(),
        ),
        // Retries continue past the follow time, but their warnings do not.
        Err(_) if pending.iter().all(|print| lapsed(print.last_sent_unix_ms)) => None,
        Err(error) => {
            tracing::warn!(error = %error, "could not read the printer list; deferring unfinished prints");
            None
        }
    };
    let Some(printers) = listed else {
        report.deferred = pending.len();
        return Ok(report);
    };
    for print in pending {
        let read = service.read.print_job(print.print_id).await;
        // The print may have been started in Bambuddy itself.
        let started = read.as_ref().ok().and_then(started_unix_ms).unwrap_or(0);
        let expired = lapsed(print.last_sent_unix_ms.max(started));
        // A print nobody started has no outcome to record yet.
        if expired && matches!(&read, Ok(item) if item.status == "pending") {
            seen.set_aside
                .insert(print.print_id, now_unix_ms + max_follow_ms);
            continue;
        }
        let value = match read {
            Ok(item) if FINAL_STATES.contains(&item.status.as_str()) => {
                let outcome = item.status.clone();
                record(&print, Some(&item), &outcome, None, &printers, now_unix_ms)
            }
            Ok(item) if expired => record(
                &print,
                Some(&item),
                "unknown",
                Some("the print did not reach a final state within the follow time"),
                &printers,
                now_unix_ms,
            ),
            Ok(_) => continue,
            Err(ApiError::NotFound(_)) => record(
                &print,
                None,
                "unknown",
                Some("the printer backend no longer has this print"),
                &printers,
                now_unix_ms,
            ),
            Err(_) if expired => {
                report.deferred += 1;
                continue;
            }
            Err(error) => {
                tracing::warn!(
                    print_id = print.print_id,
                    error = %error,
                    "could not read print state; retrying on the next pass"
                );
                report.deferred += 1;
                continue;
            }
        };
        let target = Arc::clone(workspace);
        let print_id = print.print_id;
        blocking(move || write(&target, &print, &value)).await?;
        seen.recorded.insert(print_id);
        report.recorded += 1;
    }
    Ok(report)
}

/// Follow submitted prints until the server shuts down.
pub fn spawn(service: Arc<PrinterService>, workspace: Arc<Workspace>, cancel: CancellationToken) {
    let Some(settings) = service.follow else {
        return;
    };
    tokio::spawn(async move {
        let mut seen = Seen::default();
        let mut interval = tokio::time::interval(settings.interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = interval.tick() => {}
            }
            match pass(
                &service,
                &workspace,
                settings,
                crate::printers::observations::now_ms(),
                &mut seen,
            )
            .await
            {
                Ok(report) if report.recorded > 0 => {
                    tracing::info!(recorded = report.recorded, "recorded print outcomes");
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(code = error.code(), error = %error, "print follower pass failed");
                }
            }
        }
    });
}

/// The recorded outcomes of one project's prints, ordered by print id.
pub fn project_prints(workspace: &Workspace, project_id: &str) -> Result<Vec<Value>, ToolError> {
    crate::projects::get(workspace, project_id)?;
    let files = match workspace.list_artifacts(&project_records(project_id), usize::MAX) {
        Ok(files) => files,
        Err(WsError::NotFound(_)) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut prints = files
        .iter()
        // A record still being written has no `.json` suffix yet.
        .filter(|file| file.path.ends_with(".json"))
        .map(|file| {
            let (_, bytes) = workspace.read_generated_bytes(&file.path)?;
            Ok(serde_json::from_slice::<Value>(&bytes)?)
        })
        .collect::<Result<Vec<_>, ToolError>>()?;
    prints.sort_by_key(|print| print["print_id"].as_u64());
    Ok(prints)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::Kind;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    const HOUR_MS: u64 = 3_600_000;

    fn service(server: &MockServer) -> Arc<PrinterService> {
        super::super::configure(&|key| match key {
            "PRINTABLE_BAMBUDDY_URL" => Some(server.uri()),
            "PRINTABLE_BAMBUDDY_READ_KEY" | "PRINTABLE_BAMBUDDY_CONTROL_KEY" => {
                Some("fixture".into())
            }
            _ => None,
        })
        .unwrap()
        .unwrap()
    }

    fn settings() -> FollowSettings {
        FollowSettings {
            interval: Duration::from_secs(60),
            max_follow: Duration::from_secs(48 * 3600),
        }
    }

    fn workspace() -> (tempfile::TempDir, Arc<Workspace>) {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(Some(root.path()), None).unwrap();
        crate::projects::dispatch(
            &workspace,
            crate::projects::ProjectRequest::Create(crate::projects::CreateParams {
                project_id: "desk".into(),
                name: "Desk".into(),
                description: String::new(),
                adopt_existing: false,
                collection_id: None,
            }),
        )
        .unwrap();
        (root, Arc::new(workspace))
    }

    /// Store an accepted submission and its link, as staging a print does.
    fn submit(workspace: &Workspace, print_id: u64) -> RecordRef {
        let reference = provenance::store(
            workspace,
            Kind::Submission,
            "desk",
            json!({"action":"stage","outcome":"accepted","print_id":print_id,
                "queue_acknowledgement":{"id":print_id,"printer_id":1,"manual_start":true,
                    "status":"pending","plate_id":3,"ams_mapping":[1]}}),
        )
        .unwrap();
        workspace
            .write_reserved_artifact(
                &format!("{LINKS}/{print_id}/{}.json", reference.sha256),
                &serde_json::to_vec(&reference).unwrap(),
                false,
            )
            .unwrap();
        reference
    }

    /// Store an accepted submission as if it was made at `at_unix_ms`.
    fn submit_at(
        root: &std::path::Path,
        workspace: &Workspace,
        print_id: u64,
        action: &str,
        at_unix_ms: u64,
    ) {
        let reference = provenance::store(
            workspace,
            Kind::Submission,
            "desk",
            json!({"action":action,"outcome":"accepted","print_id":print_id,
                "queue_acknowledgement":{"id":print_id,"printer_id":1,"manual_start":action == "stage",
                    "status":"pending"}}),
        )
        .unwrap();
        let link = format!("{LINKS}/{print_id}/{}.json", reference.sha256);
        workspace
            .write_reserved_artifact(&link, &serde_json::to_vec(&reference).unwrap(), false)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(root.join(link))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(at_unix_ms))
            .unwrap();
    }

    /// A backend whose answer for print 7 the test changes over time.
    async fn changing_job(server: &MockServer) -> Arc<std::sync::Mutex<(u16, Value)>> {
        let state = Arc::new(std::sync::Mutex::new((200, Value::Null)));
        let answer = Arc::clone(&state);
        Mock::given(method("GET"))
            .and(path("/api/v1/queue/7"))
            .respond_with(move |_: &wiremock::Request| {
                let (status, body) = answer.lock().unwrap().clone();
                ResponseTemplate::new(status).set_body_json(body)
            })
            .mount(server)
            .await;
        state
    }

    fn queued(status: &str, manual_start: bool, started_at: Option<&str>) -> (u16, Value) {
        (
            200,
            json!({"id":7,"printer_id":1,"manual_start":manual_start,"status":status,
                "started_at":started_at}),
        )
    }

    /// 2026-11-01T00:00:00Z, when print 7 is staged.
    const STAGED_MS: u64 = 1_793_491_200_000;
    /// Eight days later, well past the 48 hour limit the tests use.
    const STARTED_MS: u64 = STAGED_MS + 192 * HOUR_MS;
    const STARTED_AT: &str = "2026-11-09T00:00:00.123456Z";

    async fn job(server: &MockServer, id: u64, status: u16, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/queue/{id}")))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn printers(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/api/v1/printers/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id":1,"name":"Workshop X1C","model":"X1 Carbon","is_active":true}
            ])))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn finished_prints_are_recorded_once_with_printer_and_plate_details() {
        let backend = MockServer::start().await;
        printers(&backend).await;
        job(&backend, 7, 200, json!({"id":7,"printer_id":1,"manual_start":false,"status":"completed","plate_id":2,
            "ams_mapping":[0,-1],"filament_type":"PLA","filament_color":"#FF8800",
            "started_at":"2026-11-01T10:00:00Z","completed_at":"2026-11-01T12:30:00Z","library_file_id":91})).await;
        job(
            &backend,
            8,
            200,
            json!({"id":8,"printer_id":1,"manual_start":false,"status":"failed","error_message":"Spaghetti detected"}),
        )
        .await;
        let (_root, workspace) = workspace();
        let submission = submit(&workspace, 7);
        submit(&workspace, 8);
        let service = service(&backend);
        let now = crate::printers::observations::now_ms();
        let report = pass(&service, &workspace, settings(), now, &mut Seen::default())
            .await
            .unwrap();
        assert_eq!(
            report,
            PassReport {
                followed: 2,
                recorded: 2,
                deferred: 0
            }
        );
        let prints = project_prints(&workspace, "desk").unwrap();
        assert_eq!(prints.len(), 2);
        assert_eq!(prints[0]["outcome"], "completed");
        assert_eq!(
            prints[0]["printer"],
            json!({"id":1,"name":"Workshop X1C","model":"X1 Carbon"})
        );
        assert_eq!(prints[0]["plate_id"], 2);
        assert_eq!(prints[0]["ams_mapping"], json!([0, -1]));
        assert_eq!(prints[0]["submissions"], json!([submission]));
        assert_eq!(prints[1]["outcome"], "failed");
        assert_eq!(prints[1]["error_message"], "Spaghetti detected");
        let again = pass(&service, &workspace, settings(), now, &mut Seen::default())
            .await
            .unwrap();
        assert_eq!(again, PassReport::default());
    }

    #[tokio::test]
    async fn an_unreadable_submission_does_not_stop_other_prints() {
        let backend = MockServer::start().await;
        printers(&backend).await;
        job(
            &backend,
            7,
            200,
            json!({"id":7,"printer_id":1,"manual_start":false,"status":"completed"}),
        )
        .await;
        let (_root, workspace) = workspace();
        submit(&workspace, 7);
        // A link whose submission does not match the digest it names.
        let stored = provenance::store(
            &workspace,
            Kind::Submission,
            "desk",
            json!({"action":"stage","outcome":"accepted","print_id":9}),
        )
        .unwrap();
        let mut tampered = serde_json::to_value(stored).unwrap();
        tampered["sha256"] = json!("0".repeat(64));
        workspace
            .write_reserved_artifact(
                &format!("{LINKS}/9/{}.json", "0".repeat(64)),
                &serde_json::to_vec(&tampered).unwrap(),
                false,
            )
            .unwrap();
        // A link that is not a record reference.
        workspace
            .write_reserved_artifact(&format!("{LINKS}/10/broken.json"), b"not json", false)
            .unwrap();
        let service = service(&backend);
        let now = crate::printers::observations::now_ms();
        let report = pass(&service, &workspace, settings(), now, &mut Seen::default())
            .await
            .unwrap();
        assert_eq!(report.recorded, 1);
        let prints = project_prints(&workspace, "desk").unwrap();
        assert_eq!(prints.len(), 1);
        assert_eq!(prints[0]["print_id"], 7);
    }

    #[tokio::test]
    async fn unfinished_prints_wait_and_become_unknown_only_after_the_follow_time() {
        let backend = MockServer::start().await;
        printers(&backend).await;
        job(
            &backend,
            9,
            200,
            json!({"id":9,"printer_id":1,"manual_start":false,"status":"printing"}),
        )
        .await;
        let (_root, workspace) = workspace();
        submit(&workspace, 9);
        let service = service(&backend);
        let now = crate::printers::observations::now_ms();
        let waiting = pass(&service, &workspace, settings(), now, &mut Seen::default())
            .await
            .unwrap();
        assert_eq!((waiting.followed, waiting.recorded), (1, 0));
        assert!(project_prints(&workspace, "desk").unwrap().is_empty());
        let later = now + 49 * HOUR_MS;
        let expired = pass(
            &service,
            &workspace,
            settings(),
            later,
            &mut Seen::default(),
        )
        .await
        .unwrap();
        assert_eq!(expired.recorded, 1);
        let print = &project_prints(&workspace, "desk").unwrap()[0];
        assert_eq!(print["outcome"], "unknown");
        assert_eq!(print["backend_status"], "printing");
    }

    /// Pass at one point in time and return the outcome recorded so far.
    async fn outcome_at(
        service: &PrinterService,
        workspace: &Arc<Workspace>,
        seen: &mut Seen,
        now: u64,
    ) -> Option<String> {
        pass(service, workspace, settings(), now, seen)
            .await
            .unwrap();
        project_prints(workspace, "desk")
            .unwrap()
            .first()
            .map(|print| print["outcome"].as_str().unwrap().to_owned())
    }

    #[tokio::test]
    async fn a_print_started_long_after_staging_keeps_its_real_result() {
        for started_through_printable in [true, false] {
            for follower_ran_while_pending in [true, false] {
                let case = (started_through_printable, follower_ran_while_pending);
                let backend = MockServer::start().await;
                printers(&backend).await;
                let state = changing_job(&backend).await;
                let (root, workspace) = workspace();
                let service = service(&backend);
                let mut seen = Seen::default();
                submit_at(root.path(), &workspace, 7, "stage", STAGED_MS);
                if follower_ran_while_pending {
                    *state.lock().unwrap() = queued("pending", true, None);
                    for hour in 0..192 {
                        let now = STAGED_MS + hour * HOUR_MS;
                        let outcome = outcome_at(&service, &workspace, &mut seen, now).await;
                        assert_eq!(outcome, None, "{case:?} hour {hour}");
                    }
                }
                if started_through_printable {
                    submit_at(root.path(), &workspace, 7, "start", STARTED_MS);
                }
                *state.lock().unwrap() = queued("printing", false, Some(STARTED_AT));
                let printing = STARTED_MS + HOUR_MS;
                let outcome = outcome_at(&service, &workspace, &mut seen, printing).await;
                assert_eq!(outcome, None, "{case:?} printing");
                *state.lock().unwrap() = queued("completed", false, Some(STARTED_AT));
                // A start made in Bambuddy is noticed within one follow time.
                let later = STARTED_MS + 49 * HOUR_MS;
                let outcome = outcome_at(&service, &workspace, &mut seen, later).await;
                assert_eq!(outcome.as_deref(), Some("completed"), "{case:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_started_print_that_never_finishes_is_unknown_after_the_follow_time() {
        for (through_printable, answer) in [
            (true, queued("printing", false, Some(STARTED_AT))),
            (false, queued("printing", false, Some(STARTED_AT))),
        ] {
            let backend = MockServer::start().await;
            printers(&backend).await;
            *changing_job(&backend).await.lock().unwrap() = answer;
            let (root, workspace) = workspace();
            let service = service(&backend);
            let mut seen = Seen::default();
            submit_at(root.path(), &workspace, 7, "stage", STAGED_MS);
            if through_printable {
                submit_at(root.path(), &workspace, 7, "start", STARTED_MS);
            }
            for (hours, expected) in [(1, None), (47, None), (49, Some("unknown"))] {
                let now = STARTED_MS + hours * HOUR_MS;
                let outcome = outcome_at(&service, &workspace, &mut seen, now).await;
                assert_eq!(outcome.as_deref(), expected, "{through_printable} {hours}");
            }
        }
    }

    #[tokio::test]
    async fn a_brief_outage_does_not_settle_a_print_that_was_only_staged() {
        let backend = MockServer::start().await;
        printers(&backend).await;
        let state = changing_job(&backend).await;
        let (root, workspace) = workspace();
        let service = service(&backend);
        let mut seen = Seen::default();
        submit_at(root.path(), &workspace, 7, "stage", STAGED_MS);
        *state.lock().unwrap() = (503, json!({"detail":"Unavailable"}));
        let report = pass(&service, &workspace, settings(), STARTED_MS, &mut seen)
            .await
            .unwrap();
        assert_eq!((report.recorded, report.deferred), (0, 1));
        // The next pass reads it again and sees the start made in Bambuddy.
        *state.lock().unwrap() = queued("completed", false, Some(STARTED_AT));
        let outcome = outcome_at(&service, &workspace, &mut seen, STARTED_MS + HOUR_MS).await;
        assert_eq!(outcome.as_deref(), Some("completed"));
    }

    #[tokio::test]
    async fn failed_reads_past_the_limit_never_replace_the_real_result() {
        let queued_at_limit = queued("pending", false, None);
        let printing = queued("printing", false, Some(STARTED_AT));
        // Released through Printable 40 hours before it starts printing.
        for (first_answer, restart, outage_hours) in [
            (queued_at_limit.clone(), false, 1),
            (queued_at_limit, true, 1),
            (printing.clone(), false, 1),
            (printing.clone(), true, 1),
            (printing, false, 500),
        ] {
            let case = format!("{first_answer:?} {restart} {outage_hours}");
            let backend = MockServer::start().await;
            printers(&backend).await;
            let state = changing_job(&backend).await;
            let (root, workspace) = workspace();
            let service = service(&backend);
            let mut seen = Seen::default();
            submit_at(
                root.path(),
                &workspace,
                7,
                "start",
                STARTED_MS - 40 * HOUR_MS,
            );
            *state.lock().unwrap() = first_answer;
            let mut now = STARTED_MS + 9 * HOUR_MS;
            assert_eq!(
                outcome_at(&service, &workspace, &mut seen, now).await,
                None,
                "{case}"
            );
            if restart {
                seen = Seen::default();
            }
            *state.lock().unwrap() = (503, json!({"detail":"Unavailable"}));
            // Far enough on that a print set aside is read during the outage.
            now += 48 * HOUR_MS;
            for _ in 0..outage_hours {
                assert_eq!(
                    outcome_at(&service, &workspace, &mut seen, now).await,
                    None,
                    "{case}"
                );
                now += HOUR_MS;
            }
            *state.lock().unwrap() = queued("completed", false, Some(STARTED_AT));
            let outcome = outcome_at(&service, &workspace, &mut seen, now).await;
            assert_eq!(outcome.as_deref(), Some("completed"), "{case}");
        }
    }

    #[tokio::test]
    async fn a_late_start_waits_for_the_printer_list() {
        let backend = MockServer::start().await;
        *changing_job(&backend).await.lock().unwrap() =
            queued("completed", false, Some(STARTED_AT));
        let (root, workspace) = workspace();
        let service = service(&backend);
        let mut seen = Seen::default();
        submit_at(root.path(), &workspace, 7, "stage", STAGED_MS);
        let now = STARTED_MS + HOUR_MS;
        assert_eq!(outcome_at(&service, &workspace, &mut seen, now).await, None);
        printers(&backend).await;
        outcome_at(&service, &workspace, &mut seen, now).await;
        let print = &project_prints(&workspace, "desk").unwrap()[0];
        assert_eq!(print["outcome"], "completed");
        assert_eq!(print["printer"]["name"], "Workshop X1C");
    }

    #[tokio::test]
    async fn a_print_never_started_is_not_read_on_every_pass_forever() {
        let backend = MockServer::start().await;
        printers(&backend).await;
        *changing_job(&backend).await.lock().unwrap() = queued("pending", true, None);
        let (root, workspace) = workspace();
        let service = service(&backend);
        let mut seen = Seen::default();
        submit_at(root.path(), &workspace, 7, "stage", STAGED_MS);
        // Passes from hour 49 to hour 480: nine follow times past the limit.
        for hour in 49..481 {
            let now = STAGED_MS + hour * HOUR_MS;
            assert_eq!(outcome_at(&service, &workspace, &mut seen, now).await, None);
        }
        let requests = backend.received_requests().await.unwrap().len();
        assert_eq!(
            requests, 18,
            "one print and one printer list read each time"
        );
    }

    #[tokio::test]
    async fn missing_prints_are_unknown_and_unreachable_backends_are_retried() {
        let backend = MockServer::start().await;
        printers(&backend).await;
        job(&backend, 10, 404, json!({"detail":"Not found"})).await;
        job(&backend, 11, 503, json!({"detail":"Unavailable"})).await;
        let (_root, workspace) = workspace();
        submit(&workspace, 10);
        submit(&workspace, 11);
        let service = service(&backend);
        let now = crate::printers::observations::now_ms();
        let report = pass(&service, &workspace, settings(), now, &mut Seen::default())
            .await
            .unwrap();
        assert_eq!(
            report,
            PassReport {
                followed: 2,
                recorded: 1,
                deferred: 1
            }
        );
        let prints = project_prints(&workspace, "desk").unwrap();
        assert_eq!(prints.len(), 1);
        assert_eq!(
            (
                prints[0]["print_id"].as_u64(),
                prints[0]["outcome"].as_str()
            ),
            (Some(10), Some("unknown"))
        );
        assert_eq!(prints[0]["backend_status"], Value::Null);
        assert_eq!(prints[0]["plate_id"], 3);
        assert_eq!(prints[0]["ams_mapping"], json!([1]));
        assert_eq!(prints[0]["printer"]["name"], "Workshop X1C");
        // A failed read says nothing about the print, however late it is.
        let expired = now + 49 * HOUR_MS;
        let report = pass(
            &service,
            &workspace,
            settings(),
            expired,
            &mut Seen::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            report,
            PassReport {
                followed: 1,
                recorded: 0,
                deferred: 1
            }
        );
        assert_eq!(project_prints(&workspace, "desk").unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_latest_acceptance_supplies_details_when_the_backend_lost_the_print() {
        let backend = MockServer::start().await;
        printers(&backend).await;
        job(&backend, 12, 404, json!({"detail":"Not found"})).await;
        let (_root, workspace) = workspace();
        for (printer_id, plate_id) in [(1, 1), (2, 4)] {
            let reference = provenance::store(
                &workspace,
                Kind::Submission,
                "desk",
                json!({"outcome":"accepted","print_id":12,"queue_acknowledgement":{"id":12,
                    "printer_id":printer_id,"manual_start":true,"status":"pending","plate_id":plate_id}}),
            )
            .unwrap();
            workspace
                .write_reserved_artifact(
                    &format!("{LINKS}/12/{}.json", reference.sha256),
                    &serde_json::to_vec(&reference).unwrap(),
                    false,
                )
                .unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let service = service(&backend);
        let now = crate::printers::observations::now_ms();
        pass(&service, &workspace, settings(), now, &mut Seen::default())
            .await
            .unwrap();
        let print = &project_prints(&workspace, "desk").unwrap()[0];
        assert_eq!(print["outcome"], "unknown");
        assert_eq!(
            (print["printer"]["id"].as_u64(), print["plate_id"].as_u64()),
            (Some(2), Some(4))
        );
        assert_eq!(print["submissions"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_unreadable_printer_list_defers_unfinished_prints() {
        let backend = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/printers/"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&backend)
            .await;
        job(
            &backend,
            13,
            200,
            json!({"id":13,"printer_id":1,"manual_start":false,"status":"completed"}),
        )
        .await;
        let (_root, workspace) = workspace();
        submit(&workspace, 13);
        let service = service(&backend);
        let now = crate::printers::observations::now_ms();
        let report = pass(&service, &workspace, settings(), now, &mut Seen::default())
            .await
            .unwrap();
        assert_eq!(
            report,
            PassReport {
                followed: 1,
                recorded: 0,
                deferred: 1
            }
        );
        assert!(project_prints(&workspace, "desk").unwrap().is_empty());
    }

    #[test]
    fn settings_default_disable_and_reject_out_of_range_values() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(
            settings_from(&lookup(&[])).unwrap(),
            Some(FollowSettings {
                interval: Duration::from_secs(60),
                max_follow: Duration::from_secs(168 * 3600)
            })
        );
        assert_eq!(
            settings_from(&lookup(&[(INTERVAL_KEY, "0")])).unwrap(),
            None
        );
        for (key, value) in [
            (INTERVAL_KEY, "3601"),
            (INTERVAL_KEY, "soon"),
            (MAX_FOLLOW_KEY, "0"),
        ] {
            let pairs: &'static [(&'static str, &'static str)] =
                Box::leak(vec![(key, value)].into_boxed_slice());
            assert!(settings_from(&lookup(pairs)).is_err());
        }
    }

    fn settings_from(
        get: &impl Fn(&str) -> Option<String>,
    ) -> Result<Option<FollowSettings>, SettingsError> {
        super::settings(get)
    }
}
