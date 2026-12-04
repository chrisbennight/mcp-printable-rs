//! Every action of a tool that `tools/list` marks read-only leaves the
//! workspace exactly as it found it, both in a fresh workspace and in one
//! that already holds projects, collections and files.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::Engine as _;
use printable_blender::{BlenderClient, ClientOptions};
use printable_server::{config::Settings, mcp::PrintableServer};
use printable_workspace::Workspace;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{body_partial_json, method, path},
};

/// Local fakes for every backend a read-only tool can reach. Each records
/// every request it receives, including ones no route answers.
struct Backends {
    printer: MockServer,
    photo: MockServer,
    slicer: MockServer,
    cad: MockServer,
    sites: MockServer,
    _flame: tempfile::TempDir,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Printer,
    Photo,
    Slicer,
    Cad,
    Sites,
}

impl Backends {
    async fn start() -> Self {
        let printer = MockServer::start().await;
        for (route, body) in [
            (
                "/api/v1/printers/",
                json!([{"id": 1, "name": "Workshop", "model": "P1S", "is_active": true}]),
            ),
            ("/api/v1/printers/1/status", printer_status()),
            (
                "/api/v1/cloud/builtin-filaments",
                json!([{"filament_id": "GFA00", "name": "Bambu PLA Basic"}]),
            ),
            ("/api/v1/inventory/spools", json!([])),
            ("/api/v1/inventory/usage", json!([])),
            ("/api/v1/inventory/assignments", json!([])),
            ("/api/v1/queue/", json!([])),
            ("/api/v1/archives/", json!([])),
            (
                "/api/v1/slicer/printer-models",
                json!({"Bambu Lab P1S": "P1S"}),
            ),
            (
                "/api/v1/library/files/9",
                json!({"id": 9, "filename": "bracket.gcode.3mf", "file_type": "gcode.3mf",
                       "metadata": {"sliced_for_model": "Bambu Lab P1S", "nozzle_diameter": 0.4}}),
            ),
            (
                "/api/v1/library/files/9/filament-requirements",
                json!({"plate_id": 1, "filaments": [
                    {"slot_id": 1, "type": "PLA", "color": "FFFFFFFF", "used_grams": 10}
                ]}),
            ),
            (
                "/api/v1/library/files/9/plates",
                json!({"plates": [{"index": 1, "bed_type": "textured_plate"}]}),
            ),
            (
                "/api/v1/printers/1/inventory-remain",
                json!({"inventory_remain_g": {}}),
            ),
            ("/api/v1/printers/1/slot-presets", json!({})),
            ("/api/v1/printers/1/ams-labels", json!({})),
        ] {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&printer)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/api/v1/printers/1/refresh-status"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"status": "refresh_requested"})),
            )
            .mount(&printer)
            .await;

        let photo = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/readyz"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ready": true,
                "capabilities": {"reconstruct": false, "depth": false, "photo_jobs": "retained"}
            })))
            .mount(&photo)
            .await;
        for (route, body) in [
            (
                "/photo/jobs/status",
                json!({"job_id": "0123456789abcdef0123456789abcdef", "state": "succeeded"}),
            ),
            ("/photo/jobs/list", json!({"jobs": [], "total": 0})),
        ] {
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&photo)
                .await;
        }

        // Both workers answer every action through one route; the server
        // passes the answer on unchanged.
        let slicer = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/slice"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "completed"})))
            .mount(&slicer)
            .await;
        let cad = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/build"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "completed"})))
            .mount(&cad)
            .await;

        let sites = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/printables/graphql/"))
            .and(body_partial_json(json!({"operationName": "SearchModels"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": {"result": {
                    "totalCount": 1,
                    "items": [{"id": "553277", "name": "Bracket", "slug": "bracket",
                               "user": {"handle": "maker", "publicUsername": "Maker"},
                               "image": null, "license": {"name": "CC BY"}}]
                }}})),
            )
            .mount(&sites)
            .await;
        Mock::given(method("POST"))
            .and(path("/printables/graphql/"))
            .and(body_partial_json(json!({"operationName": "ModelFiles"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {"print": {
                "id": "553277", "name": "Bracket", "slug": "bracket",
                "user": {"publicUsername": "Maker"},
                "license": {"name": "Creative Commons — Attribution", "disallowRemixing": false},
                "stls": [{"id": "1", "name": "Bracket.stl", "fileSize": 11}],
                "otherFiles": []
            }}})))
            .mount(&sites)
            .await;

        // The synthetic FLAME fixture stands in for licensed model files,
        // which are never committed.
        let flame = tempfile::tempdir().unwrap();
        let mut model = printable_flame::fixture::Fixture::default();
        model.metadata.insert("variant".into(), "test".into());
        std::fs::write(flame.path().join("test.safetensors"), model.bytes()).unwrap();

        Self {
            printer,
            photo,
            slicer,
            cad,
            sites,
            _flame: flame,
        }
    }

    fn all(&self) -> [(Backend, &MockServer); 5] {
        [
            (Backend::Printer, &self.printer),
            (Backend::Photo, &self.photo),
            (Backend::Slicer, &self.slicer),
            (Backend::Cad, &self.cad),
            (Backend::Sites, &self.sites),
        ]
    }

    /// How many requests each fake has received so far.
    async fn counts(&self) -> Vec<usize> {
        let mut counts = Vec::new();
        for (_, server) in self.all() {
            counts.push(server.received_requests().await.unwrap().len());
        }
        counts
    }

    /// The requests each fake has received since `counts` were taken.
    async fn since(&self, counts: &[usize]) -> Vec<(Backend, Request)> {
        let mut received = Vec::new();
        for ((backend, server), count) in self.all().into_iter().zip(counts) {
            for request in server.received_requests().await.unwrap().split_off(*count) {
                received.push((backend, request));
            }
        }
        received
    }
}

/// The printer status the printer fake reports.
fn printer_status() -> Value {
    json!({"id": 1, "name": "Workshop", "connected": true, "state": "IDLE", "tray_now": 0,
        "ams": [{"id": 0, "humidity": 3, "temp": 29.1, "tray": [
            {"id": 0, "tray_type": "PLA", "tray_sub_brands": "PLA Basic", "tray_info_idx": "GFA00",
             "tray_color": "FFFFFFFF", "remain": 50, "state": 11}
        ]}],
        "vt_tray": [], "hms_errors": [],
        "nozzles": [{"nozzle_diameter": "0.4", "nozzle_type": "hardened_steel"}],
        "firmware_version": "fixture-1"})
}

async fn server(root: &Path, backends: &Backends) -> PrintableServer {
    let mut settings = Settings::from_lookup(|name| match name {
        "PRINTABLE_MCP_BEARER" => Some("0".repeat(64)),
        "PRINTABLE_WORKSPACE_ROOT" => Some(root.to_str().unwrap().to_owned()),
        "PRINTABLE_BAMBUDDY_URL" => Some(backends.printer.uri()),
        "PRINTABLE_BAMBUDDY_READ_KEY" | "PRINTABLE_BAMBUDDY_CONTROL_KEY" => {
            Some("fixture".to_owned())
        }
        "PRINTABLE_RECON_ENDPOINT" => Some(backends.photo.uri()),
        "PRINTABLE_SLICER_ENDPOINT" => Some(backends.slicer.uri()),
        "PRINTABLE_CAD_ENDPOINT" => Some(backends.cad.uri()),
        _ => None,
    })
    .unwrap();
    settings.library = printable_server::library::configure_loopback(
        &|name| (name == "PRINTABLE_LIBRARY_SITES").then(|| "printables".to_owned()),
        &url::Url::parse(&format!("{}/", backends.sites.uri())).unwrap(),
    )
    .unwrap();
    settings.flame = Some(Arc::new(printable_server::flame::FlameLibrary::load(
        backends._flame.path(),
    )));
    // The running server keeps photograph worker readiness current in the
    // background; here it is read once, before any tool runs.
    settings.recon.as_ref().unwrap().refresh().await;
    let workspace = Arc::new(Workspace::open(Some(root), None).unwrap());
    // Server startup records the storage budget, which also creates the
    // storage controller lock, before any tool runs.
    workspace.configure_storage_budget(None).unwrap();
    PrintableServer::new(
        workspace,
        // Nothing listens on the discard port, so Blender calls fail fast.
        Arc::new(BlenderClient::new("127.0.0.1", 9, ClientOptions::default())),
        Arc::new(settings),
    )
}

fn request(tool: &str, arguments: Value) -> CallToolRequestParams {
    CallToolRequestParams::new(tool.to_owned())
        .with_arguments(arguments.as_object().unwrap().clone())
}

/// Every file under `root` with its bytes, and every directory.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if path.is_dir() {
                entries.insert(relative, None);
                pending.push(path);
            } else {
                entries.insert(relative, Some(std::fs::read(&path).unwrap()));
            }
        }
    }
    entries
}

/// A closed tetrahedron, small enough to validate quickly.
const TETRAHEDRON: &str = "solid t
facet normal 0 0 -1
outer loop
vertex 0 0 0
vertex 0 10 0
vertex 10 0 0
endloop
endfacet
facet normal 0 -1 0
outer loop
vertex 0 0 0
vertex 10 0 0
vertex 0 0 10
endloop
endfacet
facet normal -1 0 0
outer loop
vertex 0 0 0
vertex 0 0 10
vertex 0 10 0
endloop
endfacet
facet normal 1 1 1
outer loop
vertex 10 0 0
vertex 0 10 0
vertex 0 0 10
endloop
endfacet
endsolid t
";

/// Parameters that reach each handler. Actions not listed take none.
fn params(tool: &str, action: &str) -> Value {
    match (tool, action) {
        ("catalog", "get" | "card" | "families") => json!({"project_id": "parts"}),
        ("catalog", "files") => json!({"project_id": "parts", "limit": 10}),
        ("catalog", "resolve") => json!({"project_id": "parts", "path": "bracket.stl"}),
        ("catalog", "collection_get") => json!({"collection_id": "shelf"}),
        ("artifact_read", "stat" | "read") => json!({"path": "projects/parts/bracket.stl"}),
        ("artifact_read", "list") => json!({"path": "projects"}),
        ("skill", "get") => json!({"name": "prepare-fdm-print"}),
        // Taking the temporary snapshot is what could leave a trace.
        ("validate_mesh", "") => json!({"path": "projects/parts/bracket.stl"}),
        ("catalog", "family" | "family_select") => {
            json!({"project_id": "parts", "family_id": "brackets"})
        }
        ("catalog", "revision") => json!({"project_id": "parts"}),
        ("inspect", "dependencies") => json!({
            "project_id": "parts",
            "expected_scene": {"generation": "00000000-0000-0000-0000-000000000000", "revision": 0}
        }),
        ("inspect", "object" | "node_tree") => json!({"name": "Bracket"}),
        ("analyze_assembly", "") => json!({
            "fixed_path": "projects/parts/bracket.stl",
            "moving_path": "projects/parts/bracket.stl"
        }),
        ("job_read", "get" | "artifacts") => json!({"job_id": "job-1"}),
        ("artifact_read", "transfer_status") => {
            json!({"uri": "mcp-file://printable/upload/missing"})
        }
        ("printer", "status" | "refresh_status") => json!({"printer_id": 1}),
        ("printer", "materials") => json!({"scope": "inventory"}),
        ("printer", "history") => json!({"target": {"subject": "material_usage"}}),
        ("printer", "file_review") => {
            json!({"source": {"kind": "library", "id": 9}, "printer_id": 1, "plate": 1})
        }
        ("photo_read", "status") => json!({"job_id": "0123456789abcdef0123456789abcdef"}),
        ("slice_read", "profiles") => json!({"category": "printer"}),
        ("slice_read", "settings") => {
            json!({"category": "process", "profile": {"name": "0.20mm Standard"}})
        }
        ("slice_read" | "cad_build_read", "status") => {
            json!({"project_id": "parts", "output_dir": "build"})
        }
        ("slice_read", "inspect_paint") => json!({"project_id": "parts", "source": "bracket.3mf"}),
        ("library_read", "search") => json!({"site": "printables", "query": "bracket"}),
        ("library_read", "get") => json!({"site": "printables", "model": "553277"}),
        _ => json!({}),
    }
}

/// Every read-only tool and action. A read-only action that is hidden,
/// skipped or newly added fails the test until this list matches.
const READ_ACTIONS: &[(&str, &str)] = &[
    ("analyze_assembly", ""),
    ("artifact_read", "cleanup_preview"),
    ("artifact_read", "list"),
    ("artifact_read", "read"),
    ("artifact_read", "stat"),
    ("artifact_read", "transfer_status"),
    ("artifact_read", "usage"),
    ("cad_build_read", "status"),
    ("catalog", "card"),
    ("catalog", "collection_get"),
    ("catalog", "collection_list"),
    ("catalog", "families"),
    ("catalog", "family"),
    ("catalog", "family_select"),
    ("catalog", "files"),
    ("catalog", "get"),
    ("catalog", "list"),
    ("catalog", "resolve"),
    ("catalog", "revision"),
    ("catalog", "search"),
    ("catalog", "status"),
    ("head_read", "models"),
    ("inspect", "dependencies"),
    ("inspect", "editing_state"),
    ("inspect", "node_tree"),
    ("inspect", "object"),
    ("inspect", "scene"),
    ("job_read", "artifacts"),
    ("job_read", "get"),
    ("job_read", "list"),
    ("library_read", "get"),
    ("library_read", "search"),
    ("photo_read", "list"),
    ("photo_read", "status"),
    ("printer", "archive_list"),
    ("printer", "file_review"),
    ("printer", "history"),
    ("printer", "list"),
    ("printer", "materials"),
    ("printer", "record_list"),
    ("printer", "refresh_status"),
    ("printer", "status"),
    ("skill", "get"),
    ("skill", "list"),
    ("slice_read", "inspect_paint"),
    ("slice_read", "profiles"),
    ("slice_read", "settings"),
    ("slice_read", "status"),
    ("status", ""),
    ("validate_mesh", ""),
];

/// Reads that cannot succeed even in the used workspace, with the refusal
/// each gives: the error code and the start of its message. The test runs
/// no Blender, no render jobs, no uploads and no geometry worker, and the
/// project has no part family or design revision.
const EXPECTED_REFUSALS: &[(&str, &str, &str, &str)] = &[
    ("inspect", "scene", "connect", "Cannot connect to Blender"),
    (
        "inspect",
        "dependencies",
        "connect",
        "Cannot connect to Blender",
    ),
    ("inspect", "object", "connect", "Cannot connect to Blender"),
    (
        "inspect",
        "node_tree",
        "connect",
        "Cannot connect to Blender",
    ),
    (
        "inspect",
        "editing_state",
        "connect",
        "Cannot connect to Blender",
    ),
    (
        "analyze_assembly",
        "",
        "geometry_worker_unavailable",
        "geometry worker failed",
    ),
    ("job_read", "get", "job_not_found", "render job not found"),
    (
        "job_read",
        "artifacts",
        "job_not_found",
        "render job not found",
    ),
    (
        "artifact_read",
        "transfer_status",
        "upload_not_found",
        "no such upload",
    ),
    (
        "catalog",
        "family",
        "validation",
        "invalid arguments: part family does not exist",
    ),
    (
        "catalog",
        "family_select",
        "validation",
        "invalid arguments: part family does not exist",
    ),
    (
        "catalog",
        "revision",
        "validation",
        "invalid arguments: project has no design revision",
    ),
];

/// The backend every action of a read-only tool must reach. The actions of
/// other tools send nothing to any backend.
fn backend(tool: &str) -> Option<Backend> {
    match tool {
        "printer" => Some(Backend::Printer),
        "photo_read" => Some(Backend::Photo),
        "slice_read" => Some(Backend::Slicer),
        "cad_build_read" => Some(Backend::Cad),
        "library_read" => Some(Backend::Sites),
        _ => None,
    }
}

const STATUS_READS: &[(&str, &str)] = &[
    ("GET", "/api/v1/printers/1/status"),
    ("GET", "/api/v1/cloud/builtin-filaments"),
    ("GET", "/api/v1/inventory/assignments"),
    ("GET", "/api/v1/printers/1/ams-labels"),
    ("GET", "/api/v1/printers/1/inventory-remain"),
    ("GET", "/api/v1/printers/1/slot-presets"),
];

/// The requests each `printer` action may send to Bambuddy.
const PRINTER_READS: &[(&str, &[(&str, &str)])] = &[
    ("list", &[("GET", "/api/v1/printers/")]),
    ("status", STATUS_READS),
    // Asks the printer to send its full status again (an MQTT pushall);
    // nothing on the printer or in Bambuddy changes.
    (
        "refresh_status",
        &[("POST", "/api/v1/printers/1/refresh-status")],
    ),
    ("materials", &[("GET", "/api/v1/inventory/spools")]),
    ("history", &[("GET", "/api/v1/inventory/usage")]),
    ("record_list", &[("GET", "/api/v1/queue/")]),
    ("archive_list", &[("GET", "/api/v1/archives/")]),
    (
        "file_review",
        &[
            ("GET", "/api/v1/printers/"),
            ("GET", "/api/v1/printers/1/status"),
            ("GET", "/api/v1/cloud/builtin-filaments"),
            ("GET", "/api/v1/inventory/assignments"),
            ("GET", "/api/v1/printers/1/ams-labels"),
            ("GET", "/api/v1/printers/1/inventory-remain"),
            ("GET", "/api/v1/printers/1/slot-presets"),
            ("GET", "/api/v1/slicer/printer-models"),
            ("GET", "/api/v1/library/files/9"),
            ("GET", "/api/v1/library/files/9/filament-requirements"),
            ("GET", "/api/v1/library/files/9/plates"),
        ],
    ),
];

/// Whether a read may send `request`. The HTTP method alone cannot tell:
/// the workers take every action as a POST that names it in the body, and
/// photograph job and Printables queries are POSTs that only read.
fn allowed(tool: &str, action: &str, to: Backend, request: &Request) -> bool {
    let route = (request.method.as_str(), request.url.path());
    // Any read may ask a worker whether it is ready.
    if route == ("GET", "/readyz") && matches!(to, Backend::Photo | Backend::Slicer | Backend::Cad)
    {
        return true;
    }
    if backend(tool) != Some(to) {
        return false;
    }
    let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
    match tool {
        "printer" => PRINTER_READS
            .iter()
            .any(|(listed, routes)| *listed == action && routes.contains(&route)),
        "photo_read" => route == ("POST", format!("/photo/jobs/{action}").as_str()),
        "slice_read" => route == ("POST", "/slice") && body["action"] == action,
        "cad_build_read" => route == ("POST", "/build") && body["action"] == action,
        "library_read" => {
            // The operation name travels beside the GraphQL document, so the
            // document itself must be the named query, not a mutation.
            let operation = match action {
                "search" => "SearchModels",
                _ => "ModelFiles",
            };
            route == ("POST", "/printables/graphql/")
                && body["operationName"] == operation
                && body["query"].as_str().is_some_and(|query| {
                    query.starts_with(&format!("query {operation}(")) && !query.contains("mutation")
                })
        }
        _ => false,
    }
}

/// Call every action of every read-only tool. Each call must leave the
/// workspace unchanged and send only the requests its action allows; each
/// action with a backend must reach it once its input refers to something
/// that exists. Returns the actions called.
async fn call_every_read_action(
    server: &PrintableServer,
    root: &Path,
    backends: &Backends,
    used: bool,
) -> Vec<(String, String)> {
    let mut called = Vec::new();
    for tool in server.list_tools_payload().tools {
        let read_only = tool
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.read_only_hint);
        if read_only != Some(true) {
            continue;
        }
        let schema = Value::Object(tool.input_schema.as_ref().clone());
        let actions: Vec<String> = schema["oneOf"]
            .as_array()
            .or_else(|| schema["anyOf"].as_array())
            .map(|variants| {
                variants
                    .iter()
                    .filter_map(|variant| {
                        let action = &variant["properties"]["action"];
                        action["const"]
                            .as_str()
                            .or_else(|| action["enum"][0].as_str())
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_else(|| vec![String::new()]);
        for action in actions {
            let arguments = if action.is_empty() {
                params(&tool.name, "")
            } else {
                json!({"action": action, "params": params(&tool.name, &action)})
            };
            let counts = backends.counts().await;
            let before = snapshot(root);
            let result = server
                .invoke_tool(request(&tool.name, arguments.clone()))
                .await
                .unwrap();
            let after = snapshot(root);
            let changed: Vec<_> = before
                .keys()
                .chain(after.keys())
                .filter(|path| before.get(*path) != after.get(*path))
                .collect();
            assert!(
                changed.is_empty(),
                "{} {arguments} changed the workspace: {changed:?}",
                tool.name
            );

            // In the used workspace every read's input refers to something
            // that exists, so a read either succeeds or gives its one listed
            // refusal. Input that fails to decode is refused before any
            // handler runs, with a message no listed refusal has.
            if used && result.is_error == Some(true) {
                let error = result
                    .structured_content
                    .as_ref()
                    .map(|content| content["error"].clone())
                    .unwrap_or_default();
                let (code, message) = (
                    error["code"].as_str().unwrap_or_default(),
                    error["message"].as_str().unwrap_or_default(),
                );
                assert!(
                    EXPECTED_REFUSALS.iter().any(|(t, a, c, m)| {
                        *t == tool.name && *a == action && *c == code && message.starts_with(m)
                    }),
                    "{} {arguments} was refused unexpectedly: {code}: {message}",
                    tool.name
                );
            }

            let sent = backends.since(&counts).await;
            let expected = backend(&tool.name);
            for (to, request) in &sent {
                assert!(
                    allowed(&tool.name, &action, *to, request),
                    "{} {arguments} sent a request it may not send to {to:?}: {} {} {}",
                    tool.name,
                    request.method,
                    request.url,
                    String::from_utf8_lossy(&request.body)
                );
            }
            // A build handle names a project directory, which a fresh
            // workspace does not have, so the request is refused before it
            // reaches the worker.
            let needs_project = tool.name == "cad_build_read";
            if let Some(expected) = expected
                && (used || !needs_project)
            {
                assert!(
                    sent.iter()
                        .any(|(to, request)| *to == expected && request.url.path() != "/readyz"),
                    "{} {arguments} never reached {expected:?}: {result:?}",
                    tool.name
                );
                assert_ne!(
                    result.is_error,
                    Some(true),
                    "{} {arguments}: {result:?}",
                    tool.name
                );
            }
            // Head models are read from the mounted FLAME fixture, not a
            // backend, so the answer itself shows the handler ran.
            if tool.name == "head_read" {
                assert_ne!(
                    result.is_error,
                    Some(true),
                    "head_read {arguments}: {result:?}"
                );
                let variants: Vec<&str> = result
                    .structured_content
                    .as_ref()
                    .and_then(|content| content["models"].as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|model| model["variant"].as_str())
                    .collect();
                assert_eq!(
                    variants,
                    ["test"],
                    "head_read {arguments} did not list the fixture model: {result:?}"
                );
            }
            called.push((tool.name.to_string(), action));
        }
    }
    called
}

#[tokio::test]
async fn read_only_tools_change_nothing_in_fresh_or_used_workspaces() {
    let root = tempfile::tempdir().unwrap();
    let backends = Backends::start().await;
    let server = server(root.path(), &backends).await;

    let fresh = call_every_read_action(&server, root.path(), &backends, false).await;
    let called: BTreeSet<(&str, &str)> = fresh
        .iter()
        .map(|(tool, action)| (tool.as_str(), action.as_str()))
        .collect();
    let listed: BTreeSet<(&str, &str)> = READ_ACTIONS.iter().copied().collect();
    assert_eq!(
        called, listed,
        "the read-only actions differ from READ_ACTIONS"
    );
    assert_eq!(
        fresh.len(),
        READ_ACTIONS.len(),
        "an action was called twice"
    );

    for (tool, arguments) in [
        (
            "project",
            json!({"action": "create", "params": {"project_id": "parts", "name": "Parts"}}),
        ),
        (
            "collection",
            json!({"action": "create", "params": {
                "collection_id": "shelf", "name": "Shelf", "project_ids": ["parts"]
            }}),
        ),
        (
            "artifact",
            json!({"action": "write", "params": {
                "path": "projects/parts/bracket.stl",
                "data_base64": base64::engine::general_purpose::STANDARD.encode(TETRAHEDRON)
            }}),
        ),
    ] {
        let result = server
            .invoke_tool(request(tool, arguments.clone()))
            .await
            .unwrap();
        assert_ne!(
            result.is_error,
            Some(true),
            "{tool} {arguments}: {result:?}"
        );
    }

    let used = call_every_read_action(&server, root.path(), &backends, true).await;
    assert_eq!(used, fresh);
    // With a mesh present, validation runs to completion, so the check above
    // covered its temporary snapshot rather than an early refusal.
    let validated = server
        .invoke_tool(request(
            "validate_mesh",
            json!({"path": "projects/parts/bracket.stl"}),
        ))
        .await
        .unwrap();
    assert_eq!(validated.is_error, Some(false), "{validated:?}");
}
