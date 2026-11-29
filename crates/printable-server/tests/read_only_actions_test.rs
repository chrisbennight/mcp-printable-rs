//! Every action of a tool that `tools/list` marks read-only leaves the
//! workspace exactly as it found it, both in a fresh workspace and in one
//! that already holds projects, collections and files.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::Engine as _;
use printable_blender::{BlenderClient, ClientOptions};
use printable_server::{config::Settings, mcp::PrintableServer};
use printable_workspace::Workspace;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};

fn server(root: &Path) -> PrintableServer {
    let settings = Settings::from_lookup(|name| match name {
        "PRINTABLE_MCP_BEARER" => Some("0".repeat(64)),
        "PRINTABLE_WORKSPACE_ROOT" => Some(root.to_str().unwrap().to_owned()),
        _ => None,
    })
    .unwrap();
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

/// Parameters that reach each workspace-backed handler. Other actions get
/// none, which their backends or validation refuse; a refusal must not
/// write either.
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
        _ => json!({}),
    }
}

async fn call_every_read_action(server: &PrintableServer, root: &Path) -> usize {
    let mut calls = 0;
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
            .unwrap_or_default();
        let calls_for_tool: Vec<Value> = if actions.is_empty() {
            vec![params(&tool.name, "")]
        } else {
            actions
                .iter()
                .map(|action| json!({"action": action, "params": params(&tool.name, action)}))
                .collect()
        };
        for arguments in calls_for_tool {
            let before = snapshot(root);
            let _ = server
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
            calls += 1;
        }
    }
    calls
}

#[tokio::test]
async fn read_only_tools_change_nothing_in_fresh_or_used_workspaces() {
    let root = tempfile::tempdir().unwrap();
    let server = server(root.path());

    let fresh = call_every_read_action(&server, root.path()).await;
    assert!(fresh > 20, "only {fresh} read calls were made");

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

    let used = call_every_read_action(&server, root.path()).await;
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
