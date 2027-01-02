use super::*;
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

async fn get(server: &MockServer, url: &str, value: Value) {
    Mock::given(method("GET"))
        .and(path(url))
        .respond_with(ResponseTemplate::new(200).set_body_json(value))
        .mount(server)
        .await;
}
fn service(server: &MockServer) -> Arc<PrinterService> {
    configure(&|key| match key {
        "PRINTABLE_BAMBUDDY_URL" => Some(server.uri()),
        "PRINTABLE_BAMBUDDY_READ_KEY" | "PRINTABLE_BAMBUDDY_CONTROL_KEY" => Some("fixture".into()),
        _ => None,
    })
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn mcp_printer_pages_honor_large_counts_defaults_and_native_database_limits() {
    use crate::{config::Settings, mcp::PrintableServer};
    use rmcp::model::CallToolRequestParams;

    let backend = MockServer::start().await;
    let rows = |kind: &str| -> Vec<Value> {
        (1..=301)
            .map(|id| match kind {
                "printer" => json!({"id":id,"name":format!("Printer {id:03}"),"is_active":true}),
                "queue" => json!({"id":id,"status":"pending","manual_start":true}),
                "library" => json!({"id":id,"filename":format!("part-{id}.3mf"),"file_type":"3mf"}),
                "batch" => json!({"id":id,"name":"batch","status":"pending"}),
                "run" => json!({"id":id,"status":"completed"}),
                "archive" => {
                    json!({"id":id,"filename":format!("part-{id}.3mf"),"status":"completed"})
                }
                "catalog" => json!({"filament_id":id.to_string(),"name":"PLA"}),
                "preset" => json!({"id":id.to_string(),"name":"PLA","source":"local"}),
                _ => json!({"id":id}),
            })
            .collect()
    };
    for (url, kind) in [
        ("/api/v1/printers/", "printer"),
        ("/api/v1/queue/", "queue"),
        ("/api/v1/library/files", "library"),
        ("/api/v1/queue/batches", "batch"),
        ("/api/v1/inventory/spools", "spool"),
        ("/api/v1/cloud/builtin-filaments", "catalog"),
    ] {
        get(&backend, url, json!(rows(kind))).await;
    }
    get(
        &backend,
        "/api/v1/archives/1/runs",
        json!({"items":rows("run")}),
    )
    .await;
    get(
        &backend,
        "/api/v1/slicer/presets",
        json!({"local":{"filament":rows("preset")}}),
    )
    .await;
    for (url, kind, has_offset) in [
        ("/api/v1/archives/", "archive", true),
        ("/api/v1/inventory/usage", "usage", false),
        ("/api/v1/inventory/spools/1/usage", "usage", false),
    ] {
        let items = rows(kind);
        Mock::given(method("GET"))
            .and(path(url))
            .respond_with(move |request: &wiremock::Request| {
                let query: std::collections::BTreeMap<_, _> = request.url.query_pairs().collect();
                let limit: usize = query["limit"].parse().unwrap();
                let offset: usize = if has_offset {
                    query["offset"].parse().unwrap()
                } else {
                    0
                };
                ResponseTemplate::new(200).set_body_json(
                    items
                        .iter()
                        .skip(offset)
                        .take(limit)
                        .cloned()
                        .collect::<Vec<_>>(),
                )
            })
            .mount(&backend)
            .await;
    }
    let settings = Settings::from_lookup(|key| match key {
        "PRINTABLE_MCP_BEARER" => Some("ab".repeat(32)),
        "PRINTABLE_BAMBUDDY_URL" => Some(backend.uri()),
        "PRINTABLE_BAMBUDDY_READ_KEY" | "PRINTABLE_BAMBUDDY_CONTROL_KEY" => Some("fixture".into()),
        _ => None,
    })
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let workspace = printable_workspace::Workspace::open(Some(directory.path()), None).unwrap();
    let server = PrintableServer::new(
        Arc::new(workspace),
        Arc::new(printable_blender::BlenderClient::new(
            "127.0.0.1",
            9,
            Default::default(),
        )),
        Arc::new(settings),
    );
    for (tool, action, base, field, native) in [
        ("printer", "list", json!({}), "printers", false),
        (
            "printer",
            "materials",
            json!({"scope":"inventory"}),
            "items",
            false,
        ),
        (
            "printer",
            "materials",
            json!({"scope":"catalog"}),
            "items",
            false,
        ),
        (
            "printer",
            "materials",
            json!({"scope":"presets"}),
            "items",
            false,
        ),
        (
            "printer",
            "record_list",
            json!({"collection":"queue"}),
            "prints",
            false,
        ),
        (
            "printer",
            "record_list",
            json!({"collection":"library"}),
            "items",
            false,
        ),
        (
            "printer",
            "record_list",
            json!({"collection":"batches"}),
            "items",
            false,
        ),
        (
            "printer",
            "archive_list",
            json!({"archive_id":1}),
            "items",
            false,
        ),
        ("printer", "archive_list", json!({}), "archives", true),
        (
            "printer",
            "history",
            json!({"target":{"subject":"material_usage"}}),
            "items",
            true,
        ),
        (
            "printer",
            "history",
            json!({"target":{"subject":"material_usage","spool_id":1}}),
            "items",
            true,
        ),
    ] {
        for (limit, offset, returned, next) in [
            (None, 0usize, 25usize, Some(25usize)),
            (Some(200usize), 0, 200, Some(200)),
            (Some(usize::MAX), 0, 301, None),
            (Some(200), 200, 101, None),
        ] {
            let mut input = base.clone();
            input["offset"] = json!(offset);
            if let Some(limit) = limit {
                input["limit"] = json!(limit);
            }
            let request = |input: Value| {
                CallToolRequestParams::new(tool.to_owned()).with_arguments(
                    json!({"action":action,"params":input})
                        .as_object()
                        .unwrap()
                        .clone(),
                )
            };
            let before = backend.received_requests().await.unwrap().len();
            let result = server.invoke_tool(request(input.clone())).await.unwrap();
            assert_eq!(result.is_error, Some(false), "{tool}/{action}: {result:?}");
            let result = result.structured_content.unwrap();
            let schema = action_output_schema(tool, action).unwrap();
            assert!(
                jsonschema::validator_for(&schema)
                    .unwrap()
                    .is_valid(&result),
                "{result}"
            );
            assert_eq!(result[field].as_array().unwrap().len(), returned);
            assert_eq!(result["requested_limit"], limit.unwrap_or(25));
            assert_eq!(result["returned"], returned);
            assert_eq!(result["next_offset"], json!(next));
            let requests = backend.received_requests().await.unwrap();
            assert_eq!(requests.len(), before + 1);
            if native {
                let maximum = usize::try_from(i64::MAX).unwrap_or(usize::MAX);
                let effective = limit
                    .unwrap_or(25)
                    .min(maximum - if field == "items" { offset } else { 0 });
                assert_eq!(result["effective_limit"], effective);
                let submitted = effective
                    .saturating_add(if field == "items" { offset } else { 0 })
                    .saturating_add(1)
                    .min(maximum);
                let query: std::collections::BTreeMap<_, _> =
                    requests[before].url.query_pairs().collect();
                assert_eq!(query["limit"], submitted.to_string());
            }
            input["limit"] = json!(0);
            let result = server.invoke_tool(request(input)).await.unwrap();
            assert_eq!(result.is_error, Some(true));
            assert_eq!(backend.received_requests().await.unwrap().len(), before + 1);
        }
    }
}

#[tokio::test]
async fn mcp_dispatch_preserves_typed_results_and_uncertain_control_without_replay() {
    use crate::{config::Settings, mcp::PrintableServer};
    use rmcp::model::CallToolRequestParams;

    let backend = MockServer::start().await;
    get(
        &backend,
        "/api/v1/printers/",
        json!([{
            "id": 1, "name": "Fixture", "is_active": true,
            "serial_number": "01P00A000000000", "ip_address": "192.0.2.7"
        }]),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/api/v1/printers/1/print/pause"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&backend)
        .await;
    let settings = Settings::from_lookup(|key| match key {
        "PRINTABLE_MCP_BEARER" => Some("ab".repeat(32)),
        "PRINTABLE_BAMBUDDY_URL" => Some(backend.uri()),
        "PRINTABLE_BAMBUDDY_READ_KEY" | "PRINTABLE_BAMBUDDY_CONTROL_KEY" => Some("fixture".into()),
        _ => None,
    })
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let workspace = printable_workspace::Workspace::open(Some(directory.path()), None).unwrap();
    let server = PrintableServer::new(
        Arc::new(workspace),
        Arc::new(printable_blender::BlenderClient::new(
            "127.0.0.1",
            9,
            Default::default(),
        )),
        Arc::new(settings),
    );
    let request = |name: &str, value: Value| {
        CallToolRequestParams::new(name.to_owned())
            .with_arguments(value.as_object().unwrap().clone())
    };
    let result = server
        .invoke_tool(request("printer", json!({"action":"list","params":{}})))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false));
    let result = result.structured_content.unwrap();
    validate("printer", &result);
    assert_eq!(result["printers"][0]["id"], 1);
    assert_eq!(result["printers"][0]["enabled"], true);
    assert_eq!(result["printers"][0]["serial_number"], "01P00A000000000");
    assert_eq!(result["printers"][0]["ip_address"], "192.0.2.7");
    let result = server
        .invoke_tool(request(
            "print",
            json!({"action":"pause","params":{"printer_id":1}}),
        ))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result.structured_content.unwrap()["error"]["code"],
        "printer_outcome_unknown"
    );
    let before = backend.received_requests().await.unwrap().len();
    let result = server
        .invoke_tool(request(
            "print",
            json!({"action":"pause","params":{"printer_id":0}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.structured_content.unwrap()["error"]["code"],
        "validation"
    );
    assert_eq!(backend.received_requests().await.unwrap().len(), before);
    backend.verify().await;
}

#[test]
fn optional_configuration_does_not_require_a_printer_for_modeling() {
    assert!(configure(&|_| None).unwrap().is_none());
    let error =
        configure(&|key| (key == "PRINTABLE_BAMBUDDY_URL").then(|| "http://localhost:8000".into()))
            .err()
            .unwrap();
    assert_eq!(
        error,
        SettingsError::Printers("PRINTABLE_BAMBUDDY_READ_KEY")
    );
}

#[tokio::test]
async fn import_snapshots_project_bytes_and_uploads_once_on_a_current_thread_runtime() {
    let backend = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/library/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 91, "filename": "part.gcode.3mf", "file_type": "gcode.3mf"
        })))
        .expect(1)
        .mount(&backend)
        .await;
    let directory = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(directory.path()), None).unwrap());
    crate::projects::dispatch(
        &ws,
        serde_json::from_value(json!({
            "action":"create", "params":{"project_id":"import-fixture","name":"Import fixture"}
        }))
        .unwrap(),
    )
    .unwrap();
    ws.write_artifact(
        "projects/import-fixture/part.gcode.3mf",
        b"fixture-print-bytes",
        false,
    )
    .unwrap();
    let result = service(&backend)
        .control(
            serde_json::from_value(json!({
                "action":"import", "params":{"project_id":"import-fixture","path":"part.gcode.3mf"}
            }))
            .unwrap(),
            &ws,
        )
        .await
        .unwrap();
    assert_eq!(result["starts_printing"], false);
    assert_eq!(result["library_file"]["id"], 91);
    assert_eq!(result["backend_digest_verification"], "unverified");
    assert_eq!(
        result["local_sha256"],
        crate::provenance::digest(b"fixture-print-bytes")
    );
    let reference = serde_json::from_value(result["provenance"].clone()).unwrap();
    let receipt = crate::provenance::read(
        &ws,
        &reference,
        crate::provenance::Kind::ImportReceipt,
        "import-fixture",
    )
    .unwrap();
    let intent_ref = serde_json::from_value(receipt.data["intent"].clone()).unwrap();
    let intent = crate::provenance::read(
        &ws,
        &intent_ref,
        crate::provenance::Kind::ImportIntent,
        "import-fixture",
    )
    .unwrap();
    assert_eq!(intent.data["applicability"]["slice"], "unverified");
    assert_eq!(result["slice_check"], json!({"status":"unverified"}));
    ws.write_artifact(
        "projects/import-fixture/part.gcode.3mf",
        b"replacement",
        true,
    )
    .unwrap();
    assert_eq!(
        ws.read_artifact(intent.data["retained_source"].as_str().unwrap())
            .unwrap()
            .1,
        b"fixture-print-bytes"
    );
    let schema = super::action_output_schema("print", "import").unwrap();
    assert!(
        jsonschema::validator_for(&schema)
            .unwrap()
            .is_valid(&result)
    );
    let requests = backend.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .body
            .windows(b"fixture-print-bytes".len())
            .any(|bytes| bytes == b"fixture-print-bytes")
    );
    let (_, association) = ws
        .read_artifact(".printable/bambuddy-library/91.json")
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&association).unwrap()["project_id"],
        "import-fixture"
    );
    backend.verify().await;
}

/// Every file under `root` with its bytes.
fn workspace_files(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

fn validate(name: &str, value: &Value) {
    let schema = output_schema(name);
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors = validator
        .iter_errors(value)
        .map(|e| e.to_string())
        .collect::<Vec<_>>();
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn delivery_links_reviewed_bytes_to_acceptance_and_later_observations() {
    use crate::provenance::{self, Kind};
    let backend = MockServer::start().await;
    let mut job = json!({"id":7,"printer_id":1,"library_file_id":91,"status":"pending",
        "manual_start":true,"plate_id":1,"ams_mapping":[0],"use_ams":true});
    let observed = Arc::new(std::sync::Mutex::new(job.clone()));
    let responder = Arc::clone(&observed);
    Mock::given(method("GET"))
        .and(path("/api/v1/queue/7"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(responder.lock().unwrap().clone())
        })
        .mount(&backend)
        .await;
    for (endpoint, value) in [
        (
            "/api/v1/printers/",
            json!([{"id":1,"name":"Fixture","model":"P1S","is_active":true}]),
        ),
        ("/api/v1/printers/1/status", status()),
        (
            "/api/v1/library/files/91",
            json!({"id":91,"filename":"part.gcode.3mf","file_type":"gcode.3mf","sliced_for_model":"P1S"}),
        ),
    ] {
        get(&backend, endpoint, value).await;
    }
    for (endpoint, response) in [
        (
            "/api/v1/library/files",
            json!({"id":91,"filename":"part.gcode.3mf","file_type":"gcode.3mf"}),
        ),
        ("/api/v1/queue/", job.clone()),
        ("/api/v1/queue/7/start", {
            let mut v = job.clone();
            v["manual_start"] = json!(false);
            v
        }),
    ] {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(1)
            .mount(&backend)
            .await;
    }
    let root = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(root.path()), None).unwrap());
    crate::projects::dispatch(
        &ws,
        serde_json::from_value(
            json!({"action":"create","params":{"project_id":"p","name":"Part"}}),
        )
        .unwrap(),
    )
    .unwrap();
    ws.write_artifact("projects/p/part.gcode.3mf", b"fixture", false)
        .unwrap();
    let warnings = json!({"state":"reported","truncated":false,
        "items":[{"kind":"large_overhangs","plate":1,"message":"fixture"}]});
    let slice = provenance::store(&ws,Kind::Slice,"p",json!({
        "source_sha256":provenance::digest(b"model"),"settings":{"layer_height":0.2},
        "design_evidence":{"status":"unverified"},"preflight":{"status":"blocked"},"native_warnings":warnings,
        "artifacts":{"model.gcode.3mf":{"sha256":provenance::digest(b"fixture"),"artifact":{"path":"projects/p/part.gcode.3mf","size_bytes":7}},
        "plate_1.gcode":{"sha256":provenance::digest(b"gcode"),"artifact":{"path":"projects/p/plate_1.gcode","size_bytes":5}}}})).unwrap();
    let review = provenance::store(
        &ws,
        Kind::ToolpathReview,
        "p",
        json!({"slice_provenance":slice,
        "source_sha256":provenance::digest(b"gcode"),"toolpath":"projects/p/plate_1.gcode"}),
    )
    .unwrap();
    let service = service(&backend);
    let imported = service.control(serde_json::from_value(json!({"action":"import","params":{
        "project_id":"p","path":"part.gcode.3mf","evidence":{"slice":slice,"toolpath_review":review}}})).unwrap(),&ws).await.unwrap();
    validate("print", &imported);
    let staged = service
        .control(
            serde_json::from_value(json!({"action":"stage","params":{
        "library_file_id":91,"printer_id":1,"plate":1,"ams_mapping":[0],"use_ams":true}}))
            .unwrap(),
            &ws,
        )
        .await
        .unwrap();
    validate("print", &staged);
    assert_eq!(staged["delivery_evidence"]["execution"], "not_observed");
    // A blocked slice is reported, not refused.
    let check = json!({"status":"blocked","native_warnings":warnings});
    assert_eq!(imported["slice_check"], check);
    assert_eq!(staged["print"]["project_source"]["slice_check"], check);
    let started = service
        .control(
            serde_json::from_value(json!({"action":"start","params":{"print_id":7}})).unwrap(),
            &ws,
        )
        .await
        .unwrap();
    validate("print", &started);
    assert_eq!(started["delivery_evidence"]["execution"], "not_observed");
    assert_eq!(
        started["delivery_evidence"]["import_receipt"],
        imported["provenance"]
    );
    let mut last = Value::Null;
    for (state, execution) in [
        ("printing", "printing_observed"),
        ("completed", "completion_observed"),
        ("completed", "completion_observed"),
    ] {
        job["status"] = json!(state);
        job["manual_start"] = json!(false);
        *observed.lock().unwrap() = job.clone();
        let result = service
            .control(
                serde_json::from_value(json!({"action":"status","params":{"print_id":7}})).unwrap(),
                &ws,
            )
            .await
            .unwrap();
        // Reading one record retains the observation, so `print` offers it.
        validate("print", &result);
        assert_eq!(result["delivery_evidence"]["execution"], execution);
        assert_eq!(
            result["delivery_evidence"]["backend_digest_verification"],
            "unverified"
        );
        let reference =
            serde_json::from_value(result["delivery_evidence"]["record"].clone()).unwrap();
        let record = provenance::read(&ws, &reference, Kind::Observation, "p").unwrap();
        assert_eq!(record.data["submissions"].as_array().unwrap().len(), 2);
        assert_eq!(record.data["import_receipt"], imported["provenance"]);
        assert_eq!(record.data["physical_qualification"], "unverified");
        if state == "completed" {
            if !last.is_null() {
                assert_eq!(last, result["delivery_evidence"]["record"]);
            }
            last = result["delivery_evidence"]["record"].clone();
        }
    }
    // The record reads `printer` offers leave retained evidence untouched.
    get(&backend, "/api/v1/queue/", json!([job.clone()])).await;
    let before = workspace_files(root.path());
    for request in [
        json!({"action":"list","params":{"collection":"queue"}}),
        json!({"action":"review","params":{"source":{"kind":"queue","id":7}}}),
    ] {
        let _ = service
            .control(serde_json::from_value(request).unwrap(), &ws)
            .await;
        assert_eq!(workspace_files(root.path()), before);
    }
    ws.write_artifact("projects/p/part.gcode.3mf", b"different", true)
        .unwrap();
    let changed=service.control(serde_json::from_value(json!({"action":"import","params":{
        "project_id":"p","path":"part.gcode.3mf","evidence":{"slice":slice,"toolpath_review":review}}})).unwrap(),&ws).await;
    assert!(
        changed
            .unwrap_err()
            .to_string()
            .contains("upload bytes do not match")
    );
    backend.verify().await;
}

/// Every import intent with the digest it names and the bytes it points at.
fn import_intents(ws: &printable_workspace::Workspace) -> Vec<(String, String, Vec<u8>)> {
    ws.list_artifacts(".printable/evidence/import_intent", 100)
        .unwrap()
        .iter()
        .map(|file| {
            let (_, bytes) = ws.read_artifact(&file.path).unwrap();
            let intent: Value = serde_json::from_slice(&bytes).unwrap();
            let retained = intent["data"]["retained_source"].as_str().unwrap();
            (
                retained.to_owned(),
                intent["data"]["sha256"].as_str().unwrap().to_owned(),
                ws.read_artifact(retained).unwrap().1,
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_imports_share_one_retained_copy_with_their_own_records() {
    let backend = MockServer::start().await;
    let ids = std::sync::atomic::AtomicU64::new(100);
    Mock::given(method("POST"))
        .and(path("/api/v1/library/files"))
        .respond_with(move |_: &wiremock::Request| {
            let id = ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            ResponseTemplate::new(200).set_body_json(
                json!({"id": id, "filename": "part.gcode.3mf", "file_type": "gcode.3mf"}),
            )
        })
        .mount(&backend)
        .await;
    let root = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(root.path()), None).unwrap());
    for project in ["p", "q"] {
        crate::projects::dispatch(
            &ws,
            serde_json::from_value(
                json!({"action":"create","params":{"project_id":project,"name":"Part"}}),
            )
            .unwrap(),
        )
        .unwrap();
    }
    let same = vec![7u8; 300_000];
    ws.write_artifact("projects/p/part.gcode.3mf", &same, false)
        .unwrap();
    ws.write_artifact("projects/q/copy.gcode.3mf", &same, false)
        .unwrap();
    ws.write_artifact("projects/p/other.gcode.3mf", b"other", false)
        .unwrap();
    let service = service(&backend);
    let import = |project: &'static str, path: &'static str| {
        let (service, ws) = (Arc::clone(&service), Arc::clone(&ws));
        tokio::spawn(async move {
            let request = json!({"action":"import","params":{"project_id":project,"path":path}});
            service
                .control(serde_json::from_value(request).unwrap(), &ws)
                .await
        })
    };
    let copies = || {
        ws.list_artifacts(".printable/evidence/import_files", 100)
            .unwrap()
            .iter()
            .map(|file| file.size_bytes)
            .collect::<Vec<_>>()
    };
    let concurrent = (0..8)
        .map(|n| {
            import(
                ["p", "q"][n % 2],
                ["part.gcode.3mf", "copy.gcode.3mf"][n % 2],
            )
        })
        .collect::<Vec<_>>();
    let mut receipts = std::collections::HashSet::new();
    for result in concurrent {
        let result = result.await.unwrap().unwrap();
        receipts.insert(result["provenance"]["sha256"].to_string());
    }
    assert_eq!(receipts.len(), 8, "each import keeps its own receipt");
    assert_eq!(import_intents(&ws).len(), 8);
    assert_eq!(copies(), [300_000]);
    import("p", "other.gcode.3mf").await.unwrap().unwrap();
    assert_eq!(copies().len(), 2);

    // A damaged stored copy is neither trusted nor allowed to stop an import.
    let shared = import_intents(&ws)
        .into_iter()
        .find(|(_, sha256, _)| *sha256 == crate::provenance::digest(&same))
        .unwrap()
        .0;
    std::fs::write(root.path().join(&shared), b"damaged").unwrap();
    import("p", "part.gcode.3mf").await.unwrap().unwrap();
    assert!(
        import_intents(&ws)
            .iter()
            .any(|(path, _, bytes)| *path != shared && *bytes == same)
    );

    // An import whose bytes cannot be stored fails before it uploads them.
    let uploads = backend.received_requests().await.unwrap().len();
    let store = root.path().join(".printable/evidence/import_files");
    std::fs::remove_dir_all(&store).unwrap();
    std::fs::write(&store, b"not a directory").unwrap();
    import("p", "part.gcode.3mf").await.unwrap().unwrap_err();
    assert_eq!(backend.received_requests().await.unwrap().len(), uploads);
}

#[tokio::test]
async fn uncertain_import_keeps_exact_bytes_and_unknown_intent_without_replay() {
    let backend = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/library/files"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&backend)
        .await;
    let root = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(root.path()), None).unwrap());
    crate::projects::dispatch(
        &ws,
        serde_json::from_value(
            json!({"action":"create","params":{"project_id":"p","name":"Part"}}),
        )
        .unwrap(),
    )
    .unwrap();
    ws.write_artifact("projects/p/file.gcode.3mf", b"uncertain-upload", false)
        .unwrap();
    let result = service(&backend)
        .control(
            serde_json::from_value(
                json!({"action":"import","params":{"project_id":"p","path":"file.gcode.3mf"}}),
            )
            .unwrap(),
            &ws,
        )
        .await;
    assert_eq!(result.unwrap_err().code(), "printer_outcome_unknown");
    let intents = ws
        .list_artifacts(".printable/evidence/import_intent", 10)
        .unwrap();
    assert_eq!(intents.len(), 1);
    let (_, bytes) = ws.read_artifact(&intents[0].path).unwrap();
    let intent: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(intent["data"]["outcome"], "unknown");
    assert_eq!(
        intent["data"]["sha256"],
        crate::provenance::digest(b"uncertain-upload")
    );
    assert_eq!(
        ws.read_artifact(intent["data"]["retained_source"].as_str().unwrap())
            .unwrap()
            .1,
        b"uncertain-upload"
    );
    backend.verify().await;
}

#[test]
fn unavailable_model_aliases_do_not_certify_incompatibility() {
    use super::review::{MatchResult, model_finding};
    let aliases = std::collections::BTreeMap::from([("Bambu Lab P1S".into(), "P1S".into())]);
    for (source, target, models, expected) in [
        (
            Some("Bambu Lab P1S"),
            Some("P1S"),
            None,
            MatchResult::Unknown,
        ),
        (Some(" P1S "), Some("p1s"), None, MatchResult::Match),
        (None, Some("P1S"), None, MatchResult::Unknown),
        (
            Some("Bambu Lab P1S"),
            Some("P1S"),
            Some(&aliases),
            MatchResult::Match,
        ),
        (
            Some("Bambu Lab P1S"),
            Some("A1"),
            Some(&aliases),
            MatchResult::Mismatch,
        ),
    ] {
        assert_eq!(model_finding(source, target, models).result, expected);
    }
}
fn status() -> Value {
    json!({"id":1,"name":"Workshop","connected":true,"state":"IDLE","tray_now":0,
    "ams":[{"id":0,"humidity":3,"temp":29.1,"tray":[{"id":0,"tray_type":"PLA","tray_sub_brands":"PLA Basic","tray_info_idx":"GFA00","tray_color":"FFFFFFFF","remain":-1,"state":11}]},
    {"id":128,"is_ams_ht":true,"tray":[{"id":0,"tray_type":"PETG","tray_sub_brands":"Transparent PETG","tray_info_idx":"custom-clear","tray_color":"FFFFFFFF","remain":50,"state":11}]}],
    "vt_tray":[{"id":254,"tray_type":"PC","remain":-1}],
    "hms_errors":[{"code":"0x200a0","severity":6,"attr":123,"module":2,"full_code":"0000007B000200A0","actions":[]}],
    "nozzles":[{"nozzle_diameter":"0.4","nozzle_type":"hardened_steel"}],"firmware_version":"fixture-1"})
}
#[tokio::test]
async fn printer_preserves_material_locations_faults_and_selectable_detail() {
    let server = MockServer::start().await;
    get(&server, "/api/v1/printers/1/status", status()).await;
    get(
        &server,
        "/api/v1/cloud/builtin-filaments",
        json!([{"filament_id":"GFA00","name":"Bambu PLA Basic"}]),
    )
    .await;
    let service = service(&server);
    let temp = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(temp.path()), None).unwrap());
    let summary = service
        .observe(
            serde_json::from_value(json!({"action":"status","params":{"printer_id":1}})).unwrap(),
            &ws,
        )
        .await
        .unwrap();
    validate("printer", &summary);
    assert!(summary.get("details").is_none());
    assert_eq!(summary["nozzles"][0]["diameter"], "0.4");
    assert_eq!(summary["nozzles"][0]["type"], "hardened_steel");
    assert_eq!(summary["materials"][0]["product_name"], "PLA Basic");
    assert_eq!(summary["materials"][0]["product_source"], "device");
    assert!(summary["materials"][0]["remaining_percent"].is_null());
    assert_eq!(summary["materials"][1]["mapping_id"], 128);
    assert_eq!(summary["materials"][2]["mapping_id"], 254);
    assert_eq!(summary["faults"][0]["attr"], 123);
    assert!(summary["faults"][0]["severity_name"].is_null());
    assert_eq!(summary["faults"][0]["meaning_available"], false);
    let detailed=service.observe(serde_json::from_value(json!({"action":"status","params":{"printer_id":1,"sections":["materials","hardware"]}})).unwrap(),&ws).await.unwrap();
    validate("printer", &detailed);
    assert_eq!(detailed["details"]["firmware_version"], "fixture-1");
    assert_eq!(detailed["materials"][0]["detail"]["reported"]["remain"], -1);
    assert_eq!(
        detailed["materials"][0]["detail"]["catalog_name"],
        "Bambu PLA Basic"
    );
    assert!(detailed["details"].get("temperatures").is_none());
}
#[tokio::test]
async fn review_distinguishes_exact_variants_and_explicit_transparency_without_mutation() {
    let server = MockServer::start().await;
    let mut hardware = status();
    hardware["state"] = json!("RUNNING");
    hardware["current_print"] = json!("existing-job");
    hardware["nozzles"] = json!([{"nozzle_diameter":"0.6"},{"nozzle_diameter":null}]);
    get(&server, "/api/v1/printers/1/status", hardware).await;
    get(
        &server,
        "/api/v1/printers/",
        json!([{"id":1,"name":"Workshop","model":"P1S","is_active":true}]),
    )
    .await;
    get(
        &server,
        "/api/v1/slicer/printer-models",
        json!({"Bambu Lab P1S":"P1S"}),
    )
    .await;
    get(&server,"/api/v1/library/files/9",json!({"id":9,"filename":"test.gcode.3mf","file_type":"gcode.3mf","metadata":{"sliced_for_model":"Bambu Lab P1S","nozzle_diameter":0.4}})).await;
    get(&server,"/api/v1/library/files/9/filament-requirements",json!({"plate_id":1,"filaments":[{"slot_id":1,"type":"PLA","color":"000000FF","used_grams":10},{"slot_id":2,"type":"PETG","color":"ffffffff","used_grams":20}]})).await;
    get(&server,"/api/v1/inventory/assignments",json!([{"id":1,"ams_id":128,"tray_id":0,"spool_id":8,"fingerprint_type":"PETG","fingerprint_color":"FFFFFFFF","spool":{"id":8,"material":"PETG","subtype":"transparent","brand":"Example"}}])).await;
    get(
        &server,
        "/api/v1/printers/1/inventory-remain",
        json!({"inventory_remain_g":{"128":100}}),
    )
    .await;
    get(
        &server,
        "/api/v1/printers/1/slot-presets",
        json!({"0":{"ams_id":0,"tray_id":0,"preset_id":"basic","preset_name":"Bambu PLA Basic"}}),
    )
    .await;
    get(
        &server,
        "/api/v1/library/files/9/plates",
        json!({"plates":[{"index":1,"bed_type":"textured_plate"}]}),
    )
    .await;
    let service = service(&server);
    let temp = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(temp.path()), None).unwrap());
    let review=service.control(serde_json::from_value(json!({"action":"review","params":{"source":{"kind":"library","id":9},"printer_id":1,"plate":1,"ams_mapping":[0,128],"flow_calibration":false,"options":{"preheat_override":"off"},"requirements":[{"slot_id":1,"product_name":"PLA Matte"},{"slot_id":1,"product_name":"Bambu PLA Basic"},{"slot_id":2,"subtype":"transparent","brand":"Example"}]}})).unwrap(),&ws).await.unwrap();
    validate("printer", &review);
    let contract = crate::resources::contracts::read(
        "printable://contracts/printer/file_review",
        Default::default(),
    )
    .unwrap();
    assert_eq!(contract["output_schema_scope"], "action");
    let selected = &contract["outputSchema"];
    assert!(
        jsonschema::validator_for(selected)
            .unwrap()
            .is_valid(&review)
    );
    assert!(selected["$defs"].get("Control").is_none());
    assert!(selected["$defs"].get("QueueItem").is_none());
    for (index, expected) in [(0, "mismatch"), (1, "match")] {
        let finding = review["materials"][index]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["check"] == "slice_color")
            .unwrap();
        assert_eq!(finding["result"], expected);
    }
    assert!(
        review["materials"][0]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"] == "product_name" && f["result"] == "match")
    );
    let schema = super::schema::output("print");
    assert!(
        schema["$defs"]["PrintStatus"]["properties"]
            .get("compatibility")
            .is_some()
    );
    assert!(
        schema["$defs"]["Control"]["properties"]
            .get("operation")
            .is_some()
    );
    assert!(
        schema["$defs"]["Control"]["properties"]
            .get("outcome")
            .is_some()
    );
    assert_eq!(review["findings"][0]["result"], "match");
    assert_eq!(review["materials"][0]["findings"][0]["result"], "mismatch");
    assert!(
        review["materials"][1]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"] == "subtype" && f["result"] == "match")
    );
    assert_eq!(review["starts_printing"], false);
    assert_eq!(review["reservation"], false);
    assert!(
        review["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"] == "printer_state"
                && f["result"] == "mismatch"
                && f["observed"]["current_print"] == "existing-job")
    );
    assert!(
        review["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"] == "bed_type" && f["observed"] == "textured_plate")
    );
    assert_eq!(review["effective_options"]["flow_calibration"], "off");
    for option in ["bed_levelling", "nozzle_offset_calibration"] {
        assert_eq!(review["effective_options"][option], "on");
    }
    assert_eq!(review["effective_options"]["preheat_override"], "off");
    let nozzle = review["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == "nozzle_diameter")
        .unwrap();
    assert_eq!(nozzle["result"], "unknown");
    assert_eq!(nozzle["observed"]["installed"], json!([0.6, null]));
    let missing = service.control(serde_json::from_value(json!({"action":"review","params":{"source":{"kind":"library","id":9},"printer_id":1,"plate":2}})).unwrap(), &ws).await.unwrap();
    assert!(
        missing["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"] == "selected_plate" && f["result"] == "mismatch")
    );
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method == "GET")
    );
}
#[tokio::test]
async fn enrichment_is_not_attached_to_a_changed_spool() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let count = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/api/v1/printers/1/status"))
        .respond_with(move |_: &wiremock::Request| {
            let mut value = status();
            if count.fetch_add(1, Ordering::SeqCst) > 0 {
                value["ams"][0]["tray"][0]["tray_info_idx"] = json!("GFA01");
                value["ams"][0]["tray"][0]["tray_sub_brands"] = json!("PLA Matte");
            }
            ResponseTemplate::new(200).set_body_json(value)
        })
        .mount(&server)
        .await;
    get(
        &server,
        "/api/v1/printers/1/slot-presets",
        json!({"0":{"ams_id":0,"tray_id":0,"preset_id":"preset-basic","preset_name":"PLA Basic"}}),
    )
    .await;
    let loaded = service(&server).loaded_materials(1, true).await.unwrap();
    assert_eq!(
        loaded.materials[0].product_name.as_deref(),
        Some("PLA Matte")
    );
    assert!(
        loaded.materials[0]
            .detail
            .as_ref()
            .unwrap()
            .preset
            .is_none()
    );
    assert!(loaded.sources["enrichment"].is_some());
    let labels = loaded.sources["labels"].as_ref().unwrap();
    assert!(
        labels.reason.as_ref().unwrap().contains("404"),
        "{labels:?}"
    );
}
#[tokio::test]
async fn pending_edits_remain_staged_and_return_partial_counts() {
    for value in [
        json!({}),
        json!({"scheduled_time":null}),
        json!({"scheduled_time":"2026-09-20T12:00:00Z"}),
    ] {
        let options: bambuddy_api::job_options::JobOptions =
            serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(options).unwrap(), value);
    }
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/api/v1/queue/bulk"))
        .and(wiremock::matchers::body_partial_json(
            json!({"item_ids":[8,9],"manual_start":true,"scheduled_time":null}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"updated_count":1,"skipped_count":1,"message":"one job no longer pending"}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let service = service(&server);
    let temp = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(temp.path()), None).unwrap());
    let result=service.control(serde_json::from_value(json!({"action":"update","params":{"target":{"kind":"queue","print_ids":[8,9]},"patch":{"scheduled_time":null}}})).unwrap(),&ws).await.unwrap();
    validate("print", &result);
    assert_eq!(result["update"]["skipped_count"], 1);
    assert_eq!(result["may_start_printing"], false);
    server.verify().await;
    let update = &server.received_requests().await.unwrap()[0];
    let body: Value = serde_json::from_slice(&update.body).unwrap();
    assert!(body.get("nozzle_offset_cali").is_none());
}

#[tokio::test]
async fn start_refuses_a_job_changed_during_inspection() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let count = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/api/v1/queue/7"))
        .respond_with(move |_: &wiremock::Request| {
            let mapping = if count.fetch_add(1, Ordering::SeqCst) == 0 { 0 } else { 1 };
            ResponseTemplate::new(200).set_body_json(json!({"id":7,"printer_id":1,"library_file_id":9,"status":"pending","manual_start":true,"ams_mapping":[mapping]}))
        })
        .mount(&server)
        .await;
    get(&server, "/api/v1/printers/1/status", status()).await;
    get(
        &server,
        "/api/v1/printers/",
        json!([{"id":1,"name":"Workshop","model":"P1S","is_active":true}]),
    )
    .await;
    get(&server, "/api/v1/library/files/9", json!({"id":9,"filename":"test.gcode.3mf","file_type":"gcode.3mf","sliced_for_model":"P1S"})).await;
    let temp = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(temp.path()), None).unwrap());
    let result = service(&server)
        .control(
            serde_json::from_value(json!({"action":"start","params":{"print_id":7}})).unwrap(),
            &ws,
        )
        .await;
    assert!(
        matches!(result, Err(crate::error::ToolError::Validation(message)) if message.contains("changed during inspection"))
    );
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method == "GET")
    );
}

#[tokio::test]
async fn start_reports_filament_the_printer_has_not_loaded() {
    let server = MockServer::start().await;
    for (endpoint, value) in [
        (
            "/api/v1/queue/7",
            json!({"id":7,"printer_id":1,"library_file_id":9,"status":"pending","manual_start":true,"ams_mapping":[0]}),
        ),
        ("/api/v1/printers/1/status", status()),
        (
            "/api/v1/printers/",
            json!([{"id":1,"name":"Workshop","model":"P1S","is_active":true}]),
        ),
        (
            "/api/v1/library/files/9",
            json!({"id":9,"filename":"test.gcode.3mf","file_type":"gcode.3mf","sliced_for_model":"P1S"}),
        ),
    ] {
        get(&server, endpoint, value).await;
    }
    Mock::given(method("POST"))
        .and(path("/api/v1/queue/7/start"))
        .respond_with(ResponseTemplate::new(409).set_body_json(
            json!({"detail":{"code":"unmatched_filament","missing":["PETG #000000"]}}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let temp = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(temp.path()), None).unwrap());
    let result = service(&server)
        .control(
            serde_json::from_value(json!({"action":"start","params":{"print_id":7}})).unwrap(),
            &ws,
        )
        .await;
    let Err(crate::error::ToolError::Printer(bambuddy_api::ApiError::Rejected(rejection))) = result
    else {
        panic!("expected a typed rejection, got {result:?}");
    };
    assert_eq!(rejection.code, "unmatched_filament");
    assert_eq!(rejection.missing, vec!["PETG #000000"]);
    server.verify().await;
}

#[tokio::test]
async fn staged_prints_with_auto_calibration_can_be_read_reviewed_and_started() {
    let server = MockServer::start().await;
    // Shaped like a current Bambuddy queue record: these calibrations are off, on
    // or auto, and the record carries fields the connector does not declare.
    let record = json!({"id":7,"printer_id":1,"library_file_id":9,"archive_id":null,"position":1,
        "scheduled_time":null,"require_previous_success":false,"auto_off_after":false,
        "manual_start":true,"filament_short":false,"skip_filament_check":false,"ams_mapping":[0],
        "plate_id":1,"bed_levelling":"on","flow_cali":"on","vibration_cali":true,
        "layer_inspect":false,"timelapse":false,"use_ams":true,"nozzle_offset_cali":"auto",
        "confirm_outcome":false,"preheat_override":"inherit","status":"pending","started_at":null,
        "completed_at":null,"error_message":null,"cost_center_id":null,"estimated_cost":null,
        "archive_has_slicer_ams_mapping":false,"variants":[],"nozzle_rack_choice":null});
    for (endpoint, value) in [
        ("/api/v1/queue/7", record.clone()),
        ("/api/v1/queue/", json!([record.clone()])),
        (
            "/api/v1/printers/",
            json!([{"id":1,"name":"Workshop","model":"P1S","is_active":true}]),
        ),
        ("/api/v1/printers/1/status", status()),
        (
            "/api/v1/library/files/9",
            json!({"id":9,"filename":"test.gcode.3mf","file_type":"gcode.3mf","sliced_for_model":"P1S"}),
        ),
        (
            "/api/v1/library/files/9/filament-requirements",
            json!({"plate_id":1,"filaments":[{"slot_id":1,"type":"PLA","used_grams":10}]}),
        ),
        ("/api/v1/inventory/assignments", json!([])),
        (
            "/api/v1/printers/1/inventory-remain",
            json!({"inventory_remain_g":{}}),
        ),
        ("/api/v1/printers/1/slot-presets", json!({})),
    ] {
        get(&server, endpoint, value).await;
    }
    for nozzle_offset in [true, false] {
        Mock::given(method("POST"))
            .and(path("/api/v1/queue/"))
            .and(wiremock::matchers::body_partial_json(json!({
                "bed_levelling":true,"flow_cali":true,"nozzle_offset_cali":nozzle_offset})))
            .respond_with(ResponseTemplate::new(200).set_body_json(record.clone()))
            .expect(1)
            .mount(&server)
            .await;
    }
    let mut started = record.clone();
    started["manual_start"] = json!(false);
    Mock::given(method("POST"))
        .and(path("/api/v1/queue/7/start"))
        .respond_with(ResponseTemplate::new(200).set_body_json(started))
        .expect(1)
        .mount(&server)
        .await;
    let service = service(&server);
    let temp = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(temp.path()), None).unwrap());
    let call = async |request: Value| {
        // Record reads are offered by `printer`; `status` retains an observation, so `print` offers it.
        let tool = match request["action"].as_str() {
            Some("list" | "history" | "review") => "printer",
            _ => "print",
        };
        let result = service
            .control(serde_json::from_value(request).unwrap(), &ws)
            .await
            .unwrap();
        validate(tool, &result);
        result
    };
    for (options, nozzle_offset) in [
        (json!({}), true),
        (json!({"nozzle_offset_cali":false}), false),
    ] {
        let staged = call(
            json!({"action":"stage","params":{"library_file_id":9,"printer_id":1,
            "plate":1,"ams_mapping":[0],"use_ams":true,"options":options}}),
        )
        .await;
        assert_eq!(
            staged["setup"]["options"]["nozzle_offset_cali"],
            nozzle_offset
        );
        assert_eq!(staged["print"]["nozzle_offset_cali"], "auto");
    }
    let listed = call(json!({"action":"list","params":{"status":"pending","detail":true}})).await;
    assert_eq!(listed["prints"][0]["bed_levelling"], "on");
    let inspected =
        call(json!({"action":"status","params":{"target":{"kind":"queue","id":7},"detail":true}}))
            .await;
    assert_eq!(inspected["print"]["nozzle_offset_cali"], "auto");
    let review = call(json!({"action":"review","params":{"source":{"kind":"queue","id":7}}})).await;
    assert_eq!(review["effective_options"]["bed_levelling"], "on");
    assert_eq!(
        review["effective_options"]["nozzle_offset_calibration"],
        "auto"
    );
    let result = call(json!({"action":"start","params":{"print_id":7}})).await;
    assert_eq!(result["print"]["manual_start"], false);
    server.verify().await;
}

#[tokio::test]
async fn print_records_preserve_options_requirements_and_run_identity() {
    let server = MockServer::start().await;
    let file = json!({"id":9,"filename":"test.gcode.3mf","file_type":"gcode.3mf","tags":[],"metadata":{"bed_type":"Textured PEI","nozzle_diameter":0.4}});
    get(&server, "/api/v1/library/files", json!([file.clone()])).await;
    get(&server, "/api/v1/library/files/9", file).await;
    get(&server,"/api/v1/queue/7",json!({"id":7,"library_file_id":9,"status":"pending","manual_start":true,"flow_cali":false,"layer_inspect":true,"preheat_override":"off","plate_id":1,"ams_mapping":[0]})).await;
    get(
        &server,
        "/api/v1/library/files/9/plates",
        json!({"plates":[{"index":1,"name":"Plate 1","filament_used_grams":25}]}),
    )
    .await;
    get(
        &server,
        "/api/v1/library/files/9/filament-requirements",
        json!({"plate_id":1,"filaments":[{"slot_id":1,"type":"PLA","used_grams":25}]}),
    )
    .await;
    get(
        &server,
        "/api/v1/archives/8",
        json!({"id":8,"filename":"test.gcode.3mf","status":"completed","run_count":2}),
    )
    .await;
    get(&server,"/api/v1/archives/8/runs",json!({"items":[{"id":10,"archive_id":8,"printer_id":1,"status":"completed"},{"id":11,"archive_id":8,"printer_id":2,"status":"failed","failure_reason":"user stopped"}],"total":2})).await;
    let service = service(&server);
    let temp = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(temp.path()), None).unwrap());
    for detail in [false, true] {
        let list = service.control(serde_json::from_value(json!({"action":"list","params":{"collection":"library","detail":detail,"limit":1}})).unwrap(),&ws).await.unwrap();
        validate("printer", &list);
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
    }
    let queue = service
        .control(
            serde_json::from_value(
                json!({"action":"status","params":{"print_id":7,"detail":true,"plate":1}}),
            )
            .unwrap(),
            &ws,
        )
        .await
        .unwrap();
    validate("print", &queue);
    // Bambuddy releases without the auto state report booleans.
    assert_eq!(queue["print"]["flow_cali"], "off");
    assert_eq!(queue["print"]["layer_inspect"], true);
    assert_eq!(
        queue["requirements"]["data"]["filaments"][0]["used_grams"],
        25.0
    );
    let archive = service
        .control(
            serde_json::from_value(
                json!({"action":"status","params":{"target":{"kind":"archive","id":8}}}),
            )
            .unwrap(),
            &ws,
        )
        .await
        .unwrap();
    validate("print", &archive);
    let runs = service
        .control(
            serde_json::from_value(json!({"action":"history","params":{"archive_id":8,"limit":1}}))
                .unwrap(),
            &ws,
        )
        .await
        .unwrap();
    validate("printer", &runs);
    assert_eq!(runs["items"][0]["id"], 10);
    assert_eq!(runs["items"][0]["archive_id"], 8);
    assert_eq!(runs["next_offset"], 1);
    let filtered = service
        .control(
            serde_json::from_value(
                json!({"action":"history","params":{"archive_id":8,"printer_id":2,"limit":1}}),
            )
            .unwrap(),
            &ws,
        )
        .await
        .unwrap();
    assert_eq!(filtered["items"][0]["id"], 11);
    assert_eq!(filtered["total"], 1);
    assert!(filtered["next_offset"].is_null());
}

#[tokio::test]
async fn review_never_certifies_conflicting_identity_or_incomplete_shared_spool_demand() {
    for case in [
        "product_conflict",
        "variant_suffix",
        "assignment_conflict",
        "spool_material_conflict",
        "unknown_demand",
        "catalog_conflict",
        "ams_disabled",
        "unsupported_format",
    ] {
        let server = MockServer::start().await;
        let mut observation = status();
        if case == "catalog_conflict" {
            observation["connected"] = json!(false);
            observation["last_ams_update"] = json!(123.0);
            observation["ams"][0]["tray"][0]["tray_sub_brands"] = Value::Null;
        }
        get(&server, "/api/v1/printers/1/status", observation).await;
        get(
            &server,
            "/api/v1/cloud/builtin-filaments",
            json!([{"filament_id":"GFA00","name":"Bambu PLA Basic"}]),
        )
        .await;
        get(
            &server,
            "/api/v1/printers/",
            json!([{"id":1,"name":"Workshop","model":"P1S","is_active":true}]),
        )
        .await;
        get(
            &server,
            "/api/v1/library/files/9",
            json!({"id":9,"filename":"test.gcode.3mf","file_type":if case == "unsupported_format" {"stl"} else {"gcode.3mf"}}),
        )
        .await;
        let estimate = if case == "unknown_demand" {
            Value::Null
        } else {
            json!(1)
        };
        get(&server,"/api/v1/library/files/9/filament-requirements",json!({"filaments":[{"slot_id":1,"type":"PLA","used_grams":10},{"slot_id":2,"type":"PLA","used_grams":estimate},{"slot_id":3,"type":"PETG","used_in_plate":false}]})).await;
        let product = if matches!(
            case,
            "product_conflict" | "catalog_conflict" | "variant_suffix"
        ) {
            if case == "variant_suffix" {
                "PLA Basic-CF"
            } else {
                "PLA Matte"
            }
        } else {
            "PLA Basic"
        };
        let fingerprint = if case == "assignment_conflict" {
            "PETG"
        } else {
            "PLA"
        };
        get(&server,"/api/v1/inventory/assignments",json!([{"id":1,"ams_id":0,"tray_id":0,"spool_id":8,"fingerprint_type":fingerprint,"spool":{"id":8,"slicer_filament_name":product,"subtype":"matte","material":if case == "spool_material_conflict" {"PETG"} else {"PLA"}}}])).await;
        get(
            &server,
            "/api/v1/printers/1/inventory-remain",
            json!({"inventory_remain_g":{"0":15}}),
        )
        .await;
        let service = service(&server);
        let temp = tempfile::tempdir().unwrap();
        let ws = Arc::new(printable_workspace::Workspace::open(Some(temp.path()), None).unwrap());
        let review = service.control(serde_json::from_value(json!({"action":"review","params":{"source":{"kind":"library","id":9},"printer_id":1,"ams_mapping":[0,0],"use_ams":(case != "ams_disabled"),"requirements":[{"slot_id":1,"product_name":product,"subtype":"matte"}]}})).unwrap(),&ws).await.unwrap();
        assert_eq!(review["materials"].as_array().unwrap().len(), 2);
        assert!(
            review["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["check"] == "nozzle_diameter"
                    && f["result"] == "unknown"
                    && f["observed"]["required"].is_null())
        );
        for material in review["materials"].as_array().unwrap() {
            let quantity = material["findings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["check"] == "material_quantity")
                .unwrap();
            assert_eq!(
                quantity["result"],
                if case == "unsupported_format" {
                    "match"
                } else {
                    "unknown"
                },
                "{case}"
            );
        }
        if matches!(
            case,
            "product_conflict" | "catalog_conflict" | "variant_suffix"
        ) {
            assert!(
                review["materials"][0]["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|f| f["check"] == "subtype" || f["check"] == "product_name")
                    .all(|f| f["result"] == "unknown")
            );
            let summary = service
                .observe(
                    serde_json::from_value(json!({"action":"status","params":{"printer_id":1}}))
                        .unwrap(),
                    &ws,
                )
                .await
                .unwrap();
            assert!(
                !summary["materials"][0]["conflicts"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            assert!(summary["materials"][0].get("detail").is_none());
            if case == "catalog_conflict" {
                let materials = service.observe(serde_json::from_value(json!({"action":"materials","params":{"scope":"loaded","printer_id":1}})).unwrap(), &ws).await.unwrap();
                validate("printer", &materials);
                assert_eq!(materials["connected"], false);
                assert_eq!(materials["last_ams_update"], 123.0);
            }
        }
        if case == "unsupported_format" {
            assert!(
                review["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f["check"] == "source_format" && f["result"] == "mismatch")
            );
        }
        if matches!(case, "assignment_conflict" | "spool_material_conflict") {
            assert!(review["materials"][0]["loaded"]["detail"]["inventory"].is_null());
            assert_eq!(
                review["materials"][0]["loaded"]["detail"]["conflicting_inventory"]["spool_id"],
                8
            );
            assert!(review["materials"][0]["loaded"]["detail"]["remaining_grams"].is_null());
        }
    }
}

#[tokio::test]
async fn review_compares_each_required_nozzle_and_colour_with_the_mapped_spool() {
    let server = MockServer::start().await;
    let tray = |id: u32, colour: &str| json!({"id":id,"tray_type":"PLA","tray_color":colour});
    // Unit 0 feeds the right nozzle and unit 1 the left, in Bambuddy's numbering.
    get(
        &server,
        "/api/v1/printers/1/status",
        json!({"id":1,"name":"Twin","connected":true,"state":"IDLE",
            "ams":[{"id":0,"tray":[tray(0,"C12E1FFF"),tray(1,"FFFFFFFF")]},{"id":1,"tray":[tray(0,"000000FF")]}],
            "ams_extruder_map":{"0":0,"1":1}}),
    )
    .await;
    get(
        &server,
        "/api/v1/printers/",
        json!([{"id":1,"name":"Twin","model":"H2D","is_active":true}]),
    )
    .await;
    get(
        &server,
        "/api/v1/library/files/9",
        json!({"id":9,"filename":"test.gcode.3mf","file_type":"gcode.3mf"}),
    )
    .await;
    // Red needs the left nozzle; black and white need the right one.
    get(
        &server,
        "/api/v1/library/files/9/filament-requirements",
        json!({"filaments":[{"slot_id":1,"color":"#C12E1F","nozzle_id":1},
            {"slot_id":2,"color":"#00000000","nozzle_id":0},
            {"slot_id":3,"color":"#FFFFFF","nozzle_id":0},
            {"slot_id":4,"nozzle_id":0}]}),
    )
    .await;
    let temp = tempfile::tempdir().unwrap();
    let ws = Arc::new(printable_workspace::Workspace::open(Some(temp.path()), None).unwrap());
    let review = service(&server)
        .control(
            serde_json::from_value(
                json!({"action":"review","params":{"source":{"kind":"library","id":9},
                "printer_id":1,"ams_mapping":[0,4,1,-1],
                "requirements":[{"slot_id":1,"color":"c12e1fff"}]}}),
            )
            .unwrap(),
            &ws,
        )
        .await
        .unwrap();
    validate("printer", &review);
    let results = |check: &str| {
        review["materials"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|material| {
                material["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|finding| finding["check"] == check)
            })
            .map(|finding| finding["result"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        results("slice_nozzle"),
        ["mismatch", "mismatch", "match", "unknown"]
    );
    // A transparent black does not match an opaque black spool.
    assert_eq!(
        results("slice_color"),
        ["match", "mismatch", "match", "unknown"]
    );
    assert_eq!(results("color"), ["match"]);
}

#[tokio::test]
async fn slicing_takes_nozzles_from_loaded_trays_or_refuses() {
    let server = MockServer::start().await;
    let tray = |id: u32| json!({"id":id,"tray_type":"PLA"});
    let status = |id: u64, connected: bool, switch: bool| {
        json!({"id":id,"name":"Twin","connected":connected,
            "ams":[{"id":0,"tray":[tray(0),{"id":1}]},{"id":1,"tray":[tray(0)]}],
            "vt_tray":[tray(254)],
            "fila_switch":{"installed":switch},
            "ams_extruder_map":{"0":0,"1":1}})
    };
    for (id, connected, switch) in [(1, true, false), (2, false, false), (3, true, true)] {
        get(
            &server,
            &format!("/api/v1/printers/{id}/status"),
            status(id, connected, switch),
        )
        .await;
    }
    let service = service(&server);
    let prepare = |printer_id: u64, trays: &[i32], nozzles: [Option<&str>; 2]| {
        serde_json::from_value::<crate::slicing::SliceRequest>(json!({"action":"prepare","params":{
            "project_id":"part","source":"part.stl","output_dir":"slice",
            "build_plate":"Textured PEI Plate","printer":{"name":"printer"},"process":{"name":"process"},
            "filaments":nozzles.map(|nozzle| json!({"name":"filament","nozzle":nozzle})),
            "loaded_on":{"printer_id":printer_id,"ams_mapping":trays}}}))
        .unwrap()
    };

    // Unit 1 feeds the left nozzle and unit 0 the right.
    let mut request = prepare(1, &[4, 0], [None, Some("right")]);
    fill_loaded_nozzles(Some(&service), &mut request)
        .await
        .unwrap();
    let filled = serde_json::to_value(&request).unwrap();
    assert_eq!(filled["params"]["filaments"][0]["nozzle"], "left");
    assert_eq!(filled["params"]["filaments"][1]["nozzle"], "right");
    assert!(filled["params"]["loaded_on"]["read_at_unix_ms"].is_u64());

    for (printers, printer_id, trays, nozzles, reason) in [
        (None, 1, &[4, 0][..], [None, None], "not configured"),
        (
            Some(&service),
            1,
            &[4],
            [None, None],
            "one tray ID per filament",
        ),
        (Some(&service), 2, &[4, 0], [None, None], "disconnected"),
        (Some(&service), 3, &[4, 0], [None, None], "track switch"),
        (
            Some(&service),
            1,
            &[4, 1],
            [None, None],
            "no spool is reported in tray 1",
        ),
        (
            Some(&service),
            1,
            &[4, 254],
            [None, None],
            "which nozzle tray 254 feeds",
        ),
        (
            Some(&service),
            1,
            &[4, 0],
            [Some("right"), None],
            "feeds the left nozzle",
        ),
    ] {
        let mut request = prepare(printer_id, trays, nozzles);
        let error = fill_loaded_nozzles(printers.map(|service| &**service), &mut request)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(reason), "{error}");
    }
    // An unreadable printer keeps the printer service's own error.
    let mut request = prepare(9, &[4, 0], [None, None]);
    assert!(matches!(
        fill_loaded_nozzles(Some(&service), &mut request).await,
        Err(ToolError::Printer(_))
    ));
}
