//! End-to-end coverage for the streamable-HTTP `/mcp` endpoint, `/healthz`
//! liveness, and `/readyz`, served by `server::build_router`.
//!
//! This binds the real router on a loopback ephemeral port and speaks the
//! stateful streamable-HTTP handshake a client must perform:
//!
//!   initialize → notifications/initialized → tools/list → tools/call → resources/list
//!
//! It asserts the MCP *contract*, not rmcp internals: the server identifies as
//! `printable_blender`, the full release catalog is listed, `printable_status` runs
//! end-to-end (with Blender down), an unknown tool is a JSON-RPC error,
//! delivered product guidance is readable, unpublished guidance stays
//! unavailable, and an oversized request
//! body is rejected by the transport limit. This is what would break if a
//! future rmcp bump silently changed the JSON wire shape or session handshake.
//!
//! Tests use disposable workspaces and loopback fakes. They do not contact
//! external services or use production credentials.

use std::collections::BTreeSet;

use rmcp::model::ProtocolVersion;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use printable_server::config::{BearerSecret, Settings};
use printable_server::server::build_router;
use printable_server::upload::CHUNK_MAX_DECODED;

const TEST_MCP_BEARER: &str = concat!(
    "0123456789abcdef",
    "0123456789abcdef",
    "0123456789abcdef",
    "0123456789abcdef"
);

/// The newest MCP revision that opens a session with `initialize`. Read from
/// rmcp so the test tracks the dependency's supported set rather than pinning a
/// literal.
fn protocol_version() -> &'static str {
    ProtocolVersion::LATEST_WITH_INITIALIZE.as_str()
}

/// Settings for the test router — built directly (not from the environment), so
/// the test never touches process-global state. Port 0 is unused (the listener
/// binds its own ephemeral port); the `Host` allowlist admits the loopback
/// address the client dials.
fn test_settings(blender_port: u16) -> Settings {
    Settings {
        http_host: "127.0.0.1".to_string(),
        http_port: 0,
        blender_host: "127.0.0.1".to_string(),
        blender_port,
        render_worker_host: None,
        render_worker_port: 9876,
        workspace_root: None,
        workspace_budget_bytes: None,
        blender_workspace_root: None,
        openscad_bin: Some(std::path::PathBuf::from("/bin/false")),
        cad_endpoint: None,
        slicer_endpoint: None,
        printers: None,
        library: None,
        flame: None,
        recon: None,
        project_index: Default::default(),
        scad_concurrency: 2,
        ffmpeg_bin: std::path::PathBuf::from("ffmpeg"),
        render_job_queue_depth: 16,
        geometry_worker_bin: None,
        geometry_worker_memory_bytes: 1024 * 1024 * 1024,
        file_upload_max_bytes: 1024 * 1024 * 1024,
        s3: None,
        agw_bearer: None,
        agw_signed_token: None,
        max_concurrent_calls: 32,
        request_memory_mib: 128,
        limits: Default::default(),
        file_upload_max_staged: 20,
        mcp_bearer: BearerSecret::parse(TEST_MCP_BEARER.to_string()).expect("test bearer is valid"),
        allowed_hosts: vec!["127.0.0.1".to_string(), "localhost".to_string()],
        allowed_origins: Vec::new(),
        download_base_url: None,
        web: None,
    }
}

/// Reserve then release a loopback port so a connection to it is refused
/// immediately — makes the `printable_status` Blender probe fail fast instead of
/// waiting out its 5-second deadline.
async fn closed_blender_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("reserve a port");
    listener.local_addr().expect("local addr").port()
    // listener dropped here → the port is now closed (connection refused).
}

/// A running server bound on a loopback ephemeral port. Holding it keeps the
/// serve task alive; dropping (via `shutdown`) tears it down.
struct TestServer {
    base: String,
    cancel: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn shutdown(self) {
        self.cancel.cancel();
        self.handle.abort();
    }
}

async fn start() -> TestServer {
    let settings = test_settings(closed_blender_port().await);
    start_with_settings(settings).await
}

async fn start_with_settings(settings: Settings) -> TestServer {
    let cancel = CancellationToken::new();
    let router = build_router(&settings, cancel.clone()).expect("router builds");

    // Bind synchronously before spawning so the client can connect immediately
    // with no readiness race.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    TestServer {
        base: format!("http://{addr}"),
        cancel,
        handle,
    }
}

/// POST one JSON-RPC message to `/mcp` with the MCP content-negotiation headers,
/// forwarding the session id once the handshake has assigned one.
async fn post(
    http: &reqwest::Client,
    url: &str,
    session: Option<&str>,
    body: &Value,
) -> reqwest::Response {
    post_with_protocol(http, url, session, body, protocol_version()).await
}

async fn post_with_protocol(
    http: &reqwest::Client,
    url: &str,
    session: Option<&str>,
    body: &Value,
    version: &str,
) -> reqwest::Response {
    let mut req = http
        .post(url)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {TEST_MCP_BEARER}"),
        )
        .header("mcp-protocol-version", version)
        .json(body);
    if version == ProtocolVersion::V_2026_07_28.as_str() {
        req = req.header("mcp-method", body["method"].as_str().unwrap());
        if body["method"] == "tools/call" {
            req = req.header("mcp-name", body["params"]["name"].as_str().unwrap());
        }
    }
    if let Some(sid) = session {
        req = req.header("mcp-session-id", sid);
    }
    req.send().await.expect("request reaches the server")
}

/// Pull the JSON-RPC response object out of a `/mcp` response body, which the
/// stateful transport frames as SSE (`data: {…}`) or, when negotiated, bare
/// JSON. Returns the first framed object that is a JSON-RPC response.
fn extract_jsonrpc(content_type: &str, body: &str) -> Value {
    if content_type.contains("text/event-stream") {
        let mut data = String::new();
        for line in body.lines() {
            let line = line.trim_end_matches('\r');
            if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            } else if line.is_empty() && !data.is_empty() {
                if let Ok(v) = serde_json::from_str::<Value>(&data)
                    && (v.get("result").is_some() || v.get("error").is_some())
                {
                    return v;
                }
                data.clear();
            }
        }
        if let Ok(v) = serde_json::from_str::<Value>(&data)
            && (v.get("result").is_some() || v.get("error").is_some())
        {
            return v;
        }
        panic!("no JSON-RPC response found in SSE stream: {body}");
    }
    serde_json::from_str(body.trim()).expect("response body is JSON")
}

/// Read the full JSON-RPC envelope (`result` or `error`) from a response.
async fn rpc_envelope(resp: reqwest::Response) -> Value {
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let text = resp.text().await.expect("read response body");
    extract_jsonrpc(&ct, &text)
}

/// Unwrap a JSON-RPC envelope's `result`, panicking on a JSON-RPC `error`.
async fn rpc_result(resp: reqwest::Response) -> Value {
    let envelope = rpc_envelope(resp).await;
    assert!(
        envelope.get("error").is_none(),
        "unexpected JSON-RPC error: {envelope}"
    );
    envelope
        .get("result")
        .cloned()
        .unwrap_or_else(|| panic!("response has neither result nor error: {envelope}"))
}

#[tokio::test]
async fn origin_policy_rejects_browser_requests_by_default_on_every_mcp_method() {
    let server = start().await;
    let http = reqwest::Client::new();
    let unauthenticated = http
        .get(format!("{}/mcp", server.base))
        .header("Origin", "https://app.example.com")
        .send()
        .await
        .expect("origin rejection before authentication");
    assert_eq!(unauthenticated.status().as_u16(), 403);
    for method in [
        reqwest::Method::POST,
        reqwest::Method::GET,
        reqwest::Method::DELETE,
        reqwest::Method::OPTIONS,
    ] {
        for origin in ["https://app.example.com", "null", "", "not-an-origin"] {
            let response = http
                .request(method.clone(), format!("{}/mcp", server.base))
                .bearer_auth(TEST_MCP_BEARER)
                .header("Origin", origin)
                .send()
                .await
                .expect("origin request");
            assert_eq!(response.status().as_u16(), 403, "{method}: {origin:?}");
        }
    }
    server.shutdown().await;
}

#[tokio::test]
async fn allowed_origin_does_not_bypass_host_or_bearer_and_must_be_single_and_exact() {
    let mut settings = test_settings(closed_blender_port().await);
    settings.allowed_origins = vec!["https://app.example.com".to_string()];
    let server = start_with_settings(settings).await;
    let http = reqwest::Client::new();
    let request = || {
        http.post(format!("{}/mcp", server.base))
            .header("Accept", "application/json, text/event-stream")
            .json(
                &json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
                    "protocolVersion": protocol_version(), "capabilities":{},
                    "clientInfo":{"name":"origin-test","version":"1"}
                }}),
            )
    };
    for origin in [None, Some("https://app.example.com")] {
        let mut req = request().bearer_auth(TEST_MCP_BEARER);
        if let Some(origin) = origin {
            req = req.header("Origin", origin);
        }
        assert_eq!(req.send().await.expect("initialize").status().as_u16(), 200);
    }
    for origin in [
        "http://app.example.com",
        "https://app.example.com:444",
        "https://app.example.com.evil.test",
        "https://app.example.com/path",
        "https://app.example.com https://evil.test",
        "null",
    ] {
        assert_eq!(
            request()
                .bearer_auth(TEST_MCP_BEARER)
                .header("Origin", origin)
                .send()
                .await
                .expect("disallowed origin")
                .status()
                .as_u16(),
            403
        );
    }
    assert_eq!(
        request()
            .bearer_auth(TEST_MCP_BEARER)
            .header("Origin", "https://app.example.com")
            .header("Origin", "https://evil.test")
            .send()
            .await
            .expect("duplicate origins")
            .status()
            .as_u16(),
        403
    );
    assert_eq!(
        request()
            .header("Origin", "https://app.example.com")
            .send()
            .await
            .expect("missing bearer")
            .status()
            .as_u16(),
        401
    );
    assert_eq!(
        request()
            .bearer_auth(TEST_MCP_BEARER)
            .header("Origin", "https://app.example.com")
            .header("Host", "evil.test")
            .send()
            .await
            .expect("bad host")
            .status()
            .as_u16(),
        403
    );
    server.shutdown().await;
}

#[tokio::test]
async fn healthz_returns_the_exact_liveness_body() {
    let server = start().await;
    let http = reqwest::Client::new();

    let resp = http
        .get(format!("{}/healthz", server.base))
        .send()
        .await
        .expect("healthz request");
    assert_eq!(resp.status().as_u16(), 200);
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    assert!(ct.contains("application/json"), "content-type: {ct}");
    let body = resp.text().await.expect("healthz body");
    assert_eq!(body, r#"{"status":"ok","server":"printable_blender"}"#);

    server.shutdown().await;
}

#[tokio::test]
async fn incoming_files_cross_legacy_limit_and_commit_only_verified_bytes() {
    exercise_incoming_files(None).await;
}

#[tokio::test]
async fn configured_https_uploads_preserve_proxy_prefix_and_transfer_authority() {
    exercise_incoming_files(Some("https://uploads.example.test/printable/")).await;
}

async fn exercise_incoming_files(transfer_base: Option<&str>) {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};

    let workspace = tempfile::tempdir().unwrap();
    let mut settings = test_settings(closed_blender_port().await);
    settings.workspace_root = Some(workspace.path().into());
    settings.file_upload_max_bytes = 28 * 1024 * 1024;
    settings.download_base_url = transfer_base.map(|base| reqwest::Url::parse(base).unwrap());
    let server = start_with_settings(settings).await;
    let upstream_url = |advertised: &str| match transfer_base {
        Some(base) => {
            let path = advertised
                .strip_prefix(base)
                .expect("configured HTTPS prefix");
            assert!(path.starts_with("file-transfers/upload/"));
            format!("{}/{path}", server.base)
        }
        None => {
            assert!(advertised.starts_with(&format!("{}/file-transfers/upload/", server.base)));
            advertised.to_owned()
        }
    };
    let http = reqwest::Client::new();
    let mcp = format!("{}/mcp", server.base);
    let response = post(
        &http,
        &mcp,
        None,
        &json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
                "protocolVersion":protocol_version(), "capabilities":{},
                "clientInfo":{"name":"incoming-file-test","version":"1"}
            }
        }),
    )
    .await;
    let session = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    rpc_result(response).await;
    post(
        &http,
        &mcp,
        Some(&session),
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    let bytes = vec![b'X'; 26 * 1024 * 1024];
    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(&bytes));
    let transport = if transfer_base.is_some() {
        "https"
    } else {
        "http"
    };
    let capabilities = json!({"io.modelcontextprotocol/clientCapabilities":{"files":{"upload":true,"transports":[transport]}}});
    let authorization = rpc_result(
        post(
            &http,
            &mcp,
            Some(&session),
            &json!({
                "jsonrpc":"2.0","id":2,"method":"files/authorizeUpload","params":{
                    "_meta":capabilities,"name":"board.step","size":bytes.len(),
                    "digest":{"algorithm":"sha-256","value":digest}
                }
            }),
        )
        .await,
    )
    .await;
    let uri = authorization["file"]["uri"].as_str().unwrap();
    assert_eq!(
        authorization["lifecycle"]["statusMethod"],
        "files/transferStatus"
    );
    assert_eq!(
        authorization["lifecycle"]["cancelMethod"],
        "files/cancelUpload"
    );
    assert_eq!(authorization["upload"]["transport"], transport);
    let local_url = upstream_url(authorization["upload"]["url"].as_str().unwrap());
    let url = local_url.as_str();
    let token = authorization["upload"]["headers"]["Authorization"]
        .as_str()
        .unwrap();
    let ingest = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"artifact","arguments":{"action":"ingest","params":{"file":uri,"path":"board.step"}}
    }});
    let premature = rpc_result(post(&http, &mcp, Some(&session), &ingest).await).await;
    assert_eq!(premature["isError"], true);
    assert!(!workspace.path().join("board.step").exists());
    assert_eq!(
        http.put(url)
            .body("bad authority")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.put(url)
            .header("Authorization", token)
            .body(bytes.clone())
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    assert_eq!(
        http.put(url)
            .header("Authorization", token)
            .body("duplicate")
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    for (index, invalid_params) in [
        json!({"file": uri}),
        json!({"file": uri, "path": "board.step", "overwrite": "yes"}),
    ]
    .into_iter()
    .enumerate()
    {
        let rejected = rpc_result(
            post(
                &http,
                &mcp,
                Some(&session),
                &json!({
                    "jsonrpc":"2.0", "id":6+index, "method":"tools/call", "params":{
                        "name":"artifact", "arguments":{"action":"ingest","params":invalid_params}
                    }
                }),
            )
            .await,
        )
        .await;
        assert_eq!(rejected["isError"], true);
        assert_eq!(rejected["structuredContent"]["error"]["stage"], "ingest");
        assert_eq!(
            rejected["structuredContent"]["error"]["publication_attempted"],
            false
        );
    }
    let committed = rpc_result(post(&http, &mcp, Some(&session), &ingest).await).await;
    assert_ne!(committed["isError"], true, "{committed}");
    assert_eq!(committed["structuredContent"]["sha256"], digest);
    assert_eq!(
        std::fs::read(workspace.path().join("board.step")).unwrap(),
        bytes
    );
    let repeated = rpc_result(post(&http, &mcp, Some(&session), &ingest).await).await;
    assert_eq!(repeated["isError"], true);
    assert!(
        repeated["structuredContent"]["error"]
            .get("publication_attempted")
            .is_none()
    );
    for method in ["files/transferStatus", "files/cancelUpload"] {
        let response = post(
            &http,
            &mcp,
            Some(&session),
            &json!({
                "jsonrpc":"2.0", "id":4, "method":method, "params":{"uri":uri,"_meta":capabilities}
            }),
        )
        .await;
        let response = rpc_envelope(response).await;
        assert_eq!(response["error"]["data"]["reason"], "upload_not_found");
        assert!(
            response["error"]["data"]
                .get("publication_attempted")
                .is_none()
        );
    }
    // Recover a lost ingest response by querying the current known artifact.
    let current = rpc_result(
        post(
            &http,
            &mcp,
            Some(&session),
            &json!({
                "jsonrpc":"2.0", "id":5, "method":"tools/call", "params":{
                    "name":"artifact_read", "arguments":{"action":"stat","params":{"path":"board.step"}}
                }
            }),
        )
        .await,
    )
    .await;
    assert_eq!(current["structuredContent"]["size_bytes"], bytes.len());
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(
            std::fs::read(workspace.path().join("board.step")).unwrap()
        )),
        digest
    );

    // More than two completed transfers must release staging capacity.
    for index in 0..3 {
        let authorization = rpc_result(post(&http, &mcp, Some(&session), &json!({
            "jsonrpc":"2.0","id":10+index,"method":"files/authorizeUpload","params":{
                "_meta":capabilities,"size":3,"digest":{"algorithm":"sha-256","value":digest}
            }
        })).await).await;
        let local_url = upstream_url(authorization["upload"]["url"].as_str().unwrap());
        let url = local_url.as_str();
        let token = authorization["upload"]["headers"]["Authorization"]
            .as_str()
            .unwrap();
        assert_eq!(
            http.put(url)
                .header("Authorization", token)
                .body("bad")
                .send()
                .await
                .unwrap()
                .status(),
            422
        );
        let failed = rpc_result(
            post(
                &http,
                &mcp,
                Some(&session),
                &json!({
                    "jsonrpc":"2.0","id":20+index,"method":"tools/call","params":{
                        "name":"artifact","arguments":{"action":"ingest","params":{
                            "file":authorization["file"]["uri"],"path":"bad.step"}}
                    }
                }),
            )
            .await,
        )
        .await;
        assert_eq!(failed["isError"], true);
        assert!(!workspace.path().join("bad.step").exists());
    }
    assert!(
        http.get(format!("{}/healthz", server.base))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    server.shutdown().await;
}

#[tokio::test]
async fn readyz_states_each_unavailable_dependency_and_its_cause() {
    let server = start().await;
    let response = reqwest::get(format!("{}/readyz", server.base))
        .await
        .expect("readyz request");
    assert_eq!(response.status().as_u16(), 503);
    let body: Value = response.json().await.expect("readyz JSON");

    assert_eq!(body["status"], json!("blocked"));
    assert_eq!(body["checks"]["blender"], json!(false));
    assert_eq!(body["checks"]["workspace"], json!(false));
    assert_eq!(body["checks"]["openscad"], json!(false));
    assert_eq!(body["work"]["queued"], json!(false));
    assert_eq!(body["work"]["running"], json!(false));
    assert!(
        body["codes"]
            .as_array()
            .is_some_and(|codes| codes.contains(&json!("blender_unavailable")))
    );

    for (dependency, cause) in [
        ("blender", "Cannot connect to Blender on"),
        ("workspace", "PRINTABLE_WORKSPACE_ROOT"),
        ("openscad", "OpenSCAD CLI is unavailable"),
    ] {
        let stated = body["causes"][dependency].as_str().unwrap();
        assert!(stated.contains(cause), "{dependency}: {stated}");
    }

    server.shutdown().await;
}

#[tokio::test]
async fn readyz_reports_native_capabilities_independently() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route("/readyz", axum::routing::get(|| async {
        axum::Json(json!({"protocol_version":1,"configured":true,"state":"busy", "engine":"CadQuery", "version":"2.8.0", "profile_counts":null}))
    }));
    let worker = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut settings = test_settings(closed_blender_port().await);
    settings.cad_endpoint = Some(endpoint.clone());
    // The same URL deliberately identifies the wrong native engine for slicing.
    settings.slicer_endpoint = Some(endpoint.clone());
    let server = start_with_settings(settings).await;
    let response = reqwest::get(format!("{}/readyz", server.base))
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 503);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["checks"]["cad"], "busy");
    assert_eq!(body["checks"]["slicer"], "incompatible");
    assert!(
        body["codes"]
            .as_array()
            .unwrap()
            .contains(&json!("slicer_incompatible"))
    );
    let cause = body["causes"]["slicer"].as_str().unwrap();
    assert!(cause.contains("CadQuery"), "{cause}");
    server.shutdown().await;
    worker.abort();
}

#[tokio::test]
async fn gateway_artifacts_use_private_references_and_relay_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    type Store =
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, axum::body::Bytes>>>;
    use axum::extract::{Path as Key, State};
    let store =
        axum::Router::new()
            .route(
                "/{*key}",
                axum::routing::put(
                    |State(store): State<Store>,
                     Key(key): Key<String>,
                     bytes: axum::body::Bytes| async move {
                        store.lock().unwrap().insert(key, bytes);
                    },
                )
                .get(
                    |State(store): State<Store>, Key(key): Key<String>| async move {
                        store
                            .lock()
                            .unwrap()
                            .get(&key)
                            .cloned()
                            .ok_or(axum::http::StatusCode::NOT_FOUND)
                    },
                ),
            )
            .with_state(Store::default());
    let task = tokio::spawn(async move { axum::serve(listener, store).await.unwrap() });
    let token = "1".repeat(64);
    let config = |bearer: &str| {
        Settings::from_lookup(|key| match key {
            "PRINTABLE_MCP_BEARER" => Some(TEST_MCP_BEARER.into()),
            "PRINTABLE_AGW_BEARER" => Some(bearer.into()),
            "PRINTABLE_WORKSPACE_ROOT" => Some(tmp.path().display().to_string()),
            "PRINTABLE_S3_ENDPOINT" => Some(endpoint.clone()),
            "PRINTABLE_S3_BUCKET"
            | "PRINTABLE_S3_REGION"
            | "PRINTABLE_S3_PREFIX"
            | "PRINTABLE_S3_ACCESS_KEY_ID"
            | "PRINTABLE_S3_SECRET_ACCESS_KEY" => Some("fixture".into()),
            _ => None,
        })
    };
    assert!(config(TEST_MCP_BEARER).is_ok());
    let server = start_with_settings(config(&token).unwrap()).await;
    let url = format!("{}/agw/mcp", server.base);
    let http = reqwest::Client::new();
    let request = |bearer: &str| {
        http.post(&url)
            .bearer_auth(bearer)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", protocol_version())
    };
    for denied in [
        request(TEST_MCP_BEARER).header("x-forwarded-user", "a"),
        request(&token),
        request(&token)
            .header("x-forwarded-user", "a")
            .header("x-forwarded-user", "b"),
    ] {
        assert_eq!(denied.send().await.unwrap().status().as_u16(), 401);
    }
    let call = async |user: &str, action: &str, params: Value| {
        let response = request(&token)
            .header("x-forwarded-user", user)
            .json(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"artifact","arguments":{"action":action,"params":params}}}),
            )
            .send()
            .await
            .unwrap();
        let result = rpc_result(response).await;
        if let Some(grant) = result["_meta"].get("transfer") {
            let key = if action == "prepare_upload" {
                "upload"
            } else {
                "download"
            };
            assert_eq!(&result["structuredContent"][key], grant);
            assert_eq!(
                result["content"][0]["text"],
                result["structuredContent"].to_string()
            );
        }
        result
    };
    let upload = call(
        "a",
        "prepare_upload",
        json!({"name":"part.stl","size":5,"sha256":"4b3d4a0dd732f791ca897e95488b5d63caf128d8691b6f5bbc54f866b9b97054"}),
    )
    .await;
    assert_eq!(upload["_meta"]["transfer"]["method"], "PUT");
    let put = async |grant: &Value, body: &'static str| {
        http.put(grant["url"].as_str().unwrap())
            .header("content-type", "application/octet-stream")
            .body(body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    let ingest = json!({"path":"part.stl","file":upload["structuredContent"]["file"]});
    let mismatches = [
        ("sol", "is incomplete"),
        ("wrong", "not its declared SHA-256"),
    ];
    for (body, reason) in mismatches {
        put(&upload["structuredContent"]["upload"], body).await;
        let refused = call("a", "ingest_s3", ingest.clone()).await;
        assert_eq!(refused["isError"], true);
        assert!(refused.to_string().contains(reason), "{refused}");
    }
    put(&upload["structuredContent"]["upload"], "solid").await;
    assert_eq!(
        call("b", "ingest_s3", ingest.clone()).await["isError"],
        true
    );
    assert_eq!(call("a", "ingest_s3", ingest).await["isError"], false);
    let published = call("a", "publish_s3", json!({"path":"part.stl"})).await;
    let file = published["structuredContent"].clone();
    assert_eq!(
        call("b", "prepare_download", file.clone()).await["isError"],
        true
    );
    let other = call("b", "prepare_download", file.clone())
        .await
        .to_string();
    assert!(other.contains("unknown file reference") && other.contains("call publish_s3"));
    let download = call("a", "prepare_download", file).await;
    assert_eq!(download["_meta"]["transfer"]["method"], "GET");
    const FILES: &str = "io.modelcontextprotocol/files";
    let negotiated =
        async |user: &str, action: &str, args: Value, state: Value, direction: &str| {
            let name = "artifact";
            let args = json!({"action":action,"params":args});
            let mut params = json!({"name":name,"arguments":args,"_meta":{
"io.modelcontextprotocol/protocolVersion":"2026-07-28",
"io.modelcontextprotocol/clientInfo":{"name":"fixture","version":"1"},
"io.modelcontextprotocol/clientCapabilities":{"extensions":{(FILES):{(direction):{}}}}}});
            let id = if state.is_null() {
                1
            } else {
                params["requestState"] = state;
                2
            };
            let message = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params});
            http.post(&url)
                .bearer_auth(&token)
                .header("x-forwarded-user", user)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2026-07-28")
                .header("mcp-method", "tools/call")
                .header("mcp-name", name)
                .json(&message)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        };
    let args = json!({"file":{"id":"src","name":"part.stl","mimeType":"application/octet-stream","size":5,"digest":{"algorithm":"sha-256","value":"Sz1KDdcy95HKiX6VSItdY8rxKNhpG29bvFT4Zrm5cFQ"}}});
    let mut first = negotiated("a", "prepare_upload", args.clone(), Value::Null, "upload").await;
    let meta = first["result"]["_meta"].take();
    let target = &meta[FILES]["uploads"][0];
    assert!(!first.to_string().contains("X-Amz-"));
    assert_eq!(target["fileId"], "src");
    assert!(target["headers"].get("content-length").is_none());

    let state = first["result"]["requestState"].clone();
    assert!(
        negotiated("b", "prepare_upload", args.clone(), state.clone(), "upload")
            .await
            .get("error")
            .is_some()
    );
    let missing = negotiated("a", "prepare_upload", args.clone(), state.clone(), "upload").await;
    assert_eq!(missing["result"]["isError"], true);
    for (body, reason) in mismatches {
        put(target, body).await;
        let refused =
            negotiated("a", "prepare_upload", args.clone(), state.clone(), "upload").await;
        assert_eq!(refused["result"]["isError"], true);
        assert!(refused.to_string().contains(reason), "{refused}");
    }
    put(target, "solid").await;
    let mut reordered = args;
    reordered.sort_all_objects();
    let confirmed = negotiated("a", "prepare_upload", reordered, state, "upload").await;
    assert_eq!(confirmed["result"]["structuredContent"]["file"]["size"], 5);
    let request = published["structuredContent"].clone();
    let fallback = negotiated(
        "a",
        "prepare_download",
        request.clone(),
        Value::Null,
        "upload",
    )
    .await;
    assert!(fallback["result"]["structuredContent"]["download"]["url"].is_string());
    let mut get = negotiated(
        "a",
        "prepare_download",
        request.clone(),
        Value::Null,
        "download",
    )
    .await;
    assert_eq!(get["result"]["structuredContent"], request);
    assert_eq!(get["result"]["_meta"][FILES]["downloads"][0]["size"], 5);
    get["result"]["_meta"] = Value::Null;
    assert!(!get.to_string().contains("X-Amz-"));
    assert_eq!(
        call("b", "publish_s3", json!({"path":"part.stl"})).await["isError"],
        false
    );
    server.shutdown().await;
    task.abort();
}

#[tokio::test]
async fn mcp_requires_the_exact_shared_bearer() {
    let server = start().await;
    let mcp = format!("{}/mcp", server.base);
    let http = reqwest::Client::new();

    let missing = http
        .post(&mcp)
        .send()
        .await
        .expect("missing bearer request");
    assert_eq!(missing.status().as_u16(), 401);

    let wrong = http
        .post(&mcp)
        .header(reqwest::header::AUTHORIZATION, "Bearer wrong")
        .send()
        .await
        .expect("wrong bearer request");
    assert_eq!(wrong.status().as_u16(), 401);

    let wrong_case = http
        .post(&mcp)
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", TEST_MCP_BEARER.to_uppercase()),
        )
        .send()
        .await
        .expect("case-changed bearer request");
    assert_eq!(wrong_case.status().as_u16(), 401);

    server.shutdown().await;
}

#[tokio::test]
async fn mcp_handshake_lists_tools_calls_status_and_resources() {
    let server = start().await;
    let mcp = format!("{}/mcp", server.base);
    let http = reqwest::Client::new();

    // 1. initialize — the response header carries the session id the stateful
    //    transport binds every subsequent request to.
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": protocol_version(),
            "capabilities": {},
            "clientInfo": {"name": "mcp-endpoint-test", "version": env!("CARGO_PKG_VERSION")},
        },
    });
    let resp = post(&http, &mcp, None, &init).await;
    assert!(
        resp.status().is_success(),
        "initialize should succeed, got {}",
        resp.status()
    );
    let session = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .expect("stateful transport assigns a session id on initialize");
    let init_result = rpc_result(resp).await;
    assert_eq!(
        init_result["serverInfo"]["name"].as_str(),
        Some("printable_blender"),
        "serverInfo.name must identify Printable: {init_result}"
    );
    assert_eq!(
        init_result["serverInfo"]["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION")),
        "serverInfo.version must be the crate version: {init_result}"
    );
    assert!(
        init_result.get("protocolVersion").is_some(),
        "initialize result missing protocolVersion: {init_result}"
    );
    assert!(
        init_result.get("capabilities").is_some(),
        "initialize result missing capabilities: {init_result}"
    );
    assert!(
        init_result["capabilities"]["resources"].is_object(),
        "resources capability must be advertised with the product kit: {init_result}"
    );
    assert!(
        init_result["instructions"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "initialize result missing instructions: {init_result}"
    );
    let instructions = init_result["instructions"]
        .as_str()
        .expect("instructions checked above");
    assert!(
        instructions.len() <= 1600,
        "initial guidance exceeds its text budget"
    );
    for required in [
        "expected_scene",
        "Never retry",
        "checkpoint",
        "artifacts",
        "printable://modeling/blender-v1",
        "printable://design/product-v1",
        "printable://render/product-v1",
        "prepare-fdm-print",
        "measured, partly supported, or inferred",
        "unmeasured is not passed",
        "say not done when an agreed target is unmet",
    ] {
        assert!(
            instructions.contains(required),
            "missing recovery or guidance link: {required}"
        );
    }

    // 2. notifications/initialized — a notification (no id); the transport 2xxs
    //    it and the session becomes usable.
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let resp = post(&http, &mcp, Some(&session), &initialized).await;
    assert!(
        resp.status().is_success(),
        "initialized notification should be accepted, got {}",
        resp.status()
    );

    // 3. tools/list — the exact release catalog is advertised.
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let result = rpc_result(post(&http, &mcp, Some(&session), &list).await).await;
    let names: BTreeSet<&str> = result["tools"]
        .as_array()
        .expect("tools/list result carries a tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "status",
            "inspect",
            "edit",
            "blender_execute",
            "scene",
            "scad_build",
            "cad_build",
            "cad_build_read",
            "slice",
            "slice_read",
            "view",
            "render",
            "compare_renders",
            "validate_mesh",
            "analyze_assembly",
            "bake_texture",
            "job",
            "job_read",
            "project",
            "collection",
            "catalog",
            "photo",
            "photo_read",
            "artifact",
            "artifact_read",
            "printer",
            "print",
            "skill",
        ]),
        "tool catalog: {result}"
    );

    // 4. tools/call printable_status — runs end-to-end. Blender is down (its port
    //    was reserved then closed), so status reports it unavailable rather than
    //    erroring; the tool result is not a JSON-RPC error and not `isError`.
    let call = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "status", "arguments": {}},
    });
    let result = rpc_result(post(&http, &mcp, Some(&session), &call).await).await;
    assert_ne!(
        result["isError"],
        json!(true),
        "printable_status must not be a tool error: {result}"
    );
    let text = result["content"]
        .as_array()
        .and_then(|c| c.iter().find_map(|b| b.get("text").and_then(Value::as_str)))
        .expect("status result carries text content");
    let status: Value = serde_json::from_str(text).expect("status text content is JSON");
    assert_eq!(
        status["transport"],
        json!("streamable-http"),
        "status: {status}"
    );
    assert_eq!(
        status["blender"]["available"],
        json!(false),
        "blender is down: {status}"
    );
    assert_eq!(
        status["workspace"]["confined"],
        json!(false),
        "unconfined: {status}"
    );
    assert_eq!(
        status["photo_jobs"],
        json!({"configured": false, "available": null, "reason": "not_configured"}),
        "no photograph worker: {status}"
    );

    // 5. tools/call unknown name — a JSON-RPC method-not-found error.
    let bad = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {"name": "nonexistent", "arguments": {}},
    });
    let envelope = rpc_envelope(post(&http, &mcp, Some(&session), &bad).await).await;
    assert_eq!(
        envelope["error"]["code"].as_i64(),
        Some(-32601),
        "unknown tool must be JSON-RPC method-not-found (-32601): {envelope}"
    );

    // 6. Duplicate JSON members are rejected before rmcp can coalesce them.
    let duplicate_definition = r#"{
        "jsonrpc":"2.0",
        "id":5,
        "method":"tools/call",
        "params":{
            "name":"scad_build",
            "arguments":{
                "action":"mesh",
                "params":{
                "source":"cube(1);",
                "path":"duplicate.stl",
                "defines":{"width":70,"\u0077idth":71}
                }
            }
        }
    }"#;
    let resp = http
        .post(&mcp)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {TEST_MCP_BEARER}"),
        )
        .header("mcp-protocol-version", protocol_version())
        .header("mcp-session-id", &session)
        .body(duplicate_definition)
        .send()
        .await
        .expect("duplicate request reaches the server");
    assert_eq!(
        resp.status().as_u16(),
        400,
        "duplicate definitions must fail at the raw JSON boundary"
    );

    // 7. resources/list — only delivered guidance is advertised.
    let rlist = json!({"jsonrpc": "2.0", "id": 5, "method": "resources/list"});
    let result = rpc_result(post(&http, &mcp, Some(&session), &rlist).await).await;
    let resources = result["resources"]
        .as_array()
        .expect("resources/list carries a resources array");
    assert_eq!(resources.len(), 8, "resource catalog: {result}");
    assert_eq!(
        resources[0]["uri"],
        json!("printable://modeling/blender-v1")
    );
    assert_eq!(resources[1]["uri"], json!("printable://design/product-v1"));
    assert_eq!(resources[2]["uri"], json!("printable://render/product-v1"));

    assert_eq!(
        resources[3]["uri"],
        json!("printable://printing/workflow-v1")
    );
    assert_eq!(
        resources[4]["uri"],
        json!("printable://skills/inspect-printer-camera/SKILL.md")
    );
    assert_eq!(
        resources[5]["uri"],
        json!("printable://skills/image-to-mold/SKILL.md")
    );
    assert_eq!(
        resources[6]["uri"],
        json!("printable://skills/prepare-fdm-print/SKILL.md")
    );
    assert_eq!(resources[7]["uri"], json!("printable://contracts"));
    // Bundled skills remain available with the printer service unconfigured.
    let skill_list = json!({"jsonrpc":"2.0","id":81,"method":"tools/call",
        "params":{"name":"skill","arguments":{"action":"list","params":{}}}});
    let listed = rpc_result(post(&http, &mcp, Some(&session), &skill_list).await).await;
    assert_ne!(listed["isError"], true);
    let catalog = rpc_result(post(&http, &mcp, Some(&session), &list).await).await;
    let skill_tool = catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "skill")
        .unwrap();
    assert_eq!(skill_tool["annotations"]["readOnlyHint"], true);
    assert_eq!(skill_tool["annotations"]["idempotentHint"], true);
    let slice_tool = catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "slice")
        .unwrap();
    assert!(
        slice_tool["description"]
            .as_str()
            .unwrap()
            .contains("prepare-fdm-print"),
        "slicing discovery must route profile selection to its preparation skill"
    );
    assert!(skill_tool.get("outputSchema").is_none());
    let contract = printable_server::resources::contracts::read(
        "printable://contracts/skill/list",
        Default::default(),
    )
    .unwrap();
    let output = jsonschema::validator_for(&contract["outputSchema"]).unwrap();
    assert!(output.is_valid(&listed["structuredContent"]));
    let skills = listed["structuredContent"]["skills"].as_array().unwrap();
    assert_eq!(skills.len(), 3);
    for (metadata, (name, expected_body)) in skills.iter().zip([
        (
            "inspect-printer-camera",
            include_str!("../../../skills/inspect-printer-camera/SKILL.md"),
        ),
        (
            "image-to-mold",
            include_str!("../../../skills/image-to-mold/SKILL.md"),
        ),
        (
            "prepare-fdm-print",
            include_str!("../../../skills/prepare-fdm-print/SKILL.md"),
        ),
    ]) {
        assert_eq!(metadata["name"], name);
        assert!(
            resources
                .iter()
                .any(|resource| resource["uri"] == metadata["uri"])
        );
        let skill_get = json!({"jsonrpc":"2.0","id":82,"method":"tools/call",
            "params":{"name":"skill","arguments":{"action":"get","params":{"name":metadata["name"]}}}});
        let loaded = rpc_result(post(&http, &mcp, Some(&session), &skill_get).await).await;
        assert_ne!(loaded["isError"], true);
        assert_eq!(loaded["structuredContent"]["skill"], *metadata);
        let body = loaded["structuredContent"]["instructions"]
            .as_str()
            .unwrap();
        assert_eq!(body, expected_body);
        use sha2::{Digest, Sha256};
        assert_eq!(
            metadata["sha256"],
            Sha256::digest(body.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let skill_read = json!({"jsonrpc":"2.0","id":83,"method":"resources/read",
            "params":{"uri":metadata["uri"]}});
        let resource = rpc_result(post(&http, &mcp, Some(&session), &skill_read).await).await;
        assert_eq!(resource["contents"][0]["text"], body);
        assert_eq!(resource["contents"][0]["mimeType"], "text/markdown");
        assert!(output.is_valid(&loaded["structuredContent"]));
    }
    for arguments in [
        json!({"action":"get","params":{"name":"../SKILL.md"}}),
        json!({"action":"get","params":{"name":"missing"}}),
        json!({"action":"get","params":{}}),
        json!({"action":"list","params":{"printer_id":1}}),
        json!({"action":"execute","params":{"name":"inspect-printer-camera"}}),
    ] {
        let invalid = json!({"jsonrpc":"2.0","id":84,"method":"tools/call",
            "params":{"name":"skill","arguments":arguments}});
        let rejected = rpc_result(post(&http, &mcp, Some(&session), &invalid).await).await;
        assert_eq!(rejected["isError"], true, "accepted {arguments}");
        assert_eq!(rejected["structuredContent"]["tool"], "skill");
    }
    let contract_read = json!({"jsonrpc":"2.0","id":79,"method":"resources/read",
        "params":{"uri":"printable://contracts/view/section"}});
    let contract_result = rpc_result(post(&http, &mcp, Some(&session), &contract_read).await).await;
    let contract: serde_json::Value =
        serde_json::from_str(contract_result["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(contract["tool"], "view");
    assert_eq!(contract["action"], "section");
    jsonschema::validator_for(&contract["inputSchema"]).unwrap();

    let modeling_read = json!({"jsonrpc":"2.0","id":80,"method":"resources/read",
        "params":{"uri":"printable://modeling/blender-v1"}});
    let modeling = rpc_result(post(&http, &mcp, Some(&session), &modeling_read).await).await;
    assert_eq!(
        modeling["contents"][0]["text"],
        include_str!("../resources/blender-modeling-v1.md")
    );

    // 8. resources/read — delivered design guidance is complete and readable.
    let read = json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "resources/read",
        "params": {"uri": "printable://design/product-v1"},
    });
    let result = rpc_result(post(&http, &mcp, Some(&session), &read).await).await;
    let text = result["contents"][0]["text"]
        .as_str()
        .expect("product resource text");
    for required in [
        "pbl_shell",
        "pbl_horizontal_bore_cutter",
        "maximum_overhang_degrees",
        "global_minimum_wall",
        "analyze_assembly",
    ] {
        assert!(
            text.contains(required),
            "resource omitted {required}: {text}"
        );
    }

    // 9. Product presentation guidance is published with the renderer.
    let read = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "resources/read",
        "params": {"uri": "printable://render/product-v1"},
    });
    let result = rpc_result(post(&http, &mcp, Some(&session), &read).await).await;
    let text = result["contents"][0]["text"]
        .as_str()
        .expect("product render resource text");
    for required in [
        "engineering",
        "studio_neutral",
        "studio_dark",
        "15% margin",
        "source_state_verified",
        "bevel modifier",
    ] {
        assert!(
            text.contains(required),
            "render resource omitted {required}: {text}"
        );
    }

    server.shutdown().await;
}

#[tokio::test]
async fn strict_http_client_can_consume_actionable_tool_failures() {
    let workspace = tempfile::tempdir().unwrap();
    let mut settings = test_settings(closed_blender_port().await);
    settings.workspace_root = Some(workspace.path().to_path_buf());
    let server = start_with_settings(settings).await;
    let mcp = format!("{}/mcp", server.base);
    let http = reqwest::Client::new();
    let response = post(
        &http,
        &mcp,
        None,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": protocol_version(), "capabilities": {},
                "clientInfo": {"name": "strict-contract-client", "version": "1"}}
        }),
    )
    .await;
    let session = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    rpc_result(response).await;
    post(
        &http,
        &mcp,
        Some(&session),
        &json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        }),
    )
    .await;
    let catalog = rpc_result(
        post(
            &http,
            &mcp,
            Some(&session),
            &json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/list"
            }),
        )
        .await,
    )
    .await;
    for (name, arguments, code) in [
        (
            "job_read",
            json!({"action": "get", "params": {"job_id": "missing-job"}}),
            "job_not_found",
        ),
        (
            "job_read",
            json!({"action": "get", "params": {}}),
            "validation",
        ),
        (
            "artifact_read",
            json!({"action": "stat", "params": {"path": "missing.stl"}}),
            "not_found",
        ),
        (
            "print",
            json!({"action": "start", "params": {"print_id": 1}}),
            "validation",
        ),
    ] {
        // A combined tool advertises no tool-wide output union; its selected
        // action contract carries the output schema.
        let listed = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        assert!(listed.get("outputSchema").is_none(), "{name}: {listed}");
        let action = arguments["action"].as_str().unwrap();
        let contract = rpc_result(
            post(
                &http,
                &mcp,
                Some(&session),
                &json!({
                    "jsonrpc": "2.0", "id": 4, "method": "resources/read",
                    "params": {"uri": format!("printable://contracts/{name}/{action}")}
                }),
            )
            .await,
        )
        .await;
        let contract: Value =
            serde_json::from_str(contract["contents"][0]["text"].as_str().unwrap()).unwrap();
        let schema = contract["outputSchema"].clone();
        let result = rpc_result(
            post(
                &http,
                &mcp,
                Some(&session),
                &json!({
                    "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}
                }),
            )
            .await,
        )
        .await;
        assert_eq!(result["isError"], true, "{name}: {result}");
        let payload = &result["structuredContent"];
        assert!(
            jsonschema::validator_for(&schema)
                .unwrap()
                .is_valid(payload),
            "{name}: {payload}"
        );
        assert_eq!(payload["error"]["code"], code, "{name}: {payload}");
        assert!(
            payload["error"]["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty())
        );
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, *payload);
    }
    server.shutdown().await;
}

#[tokio::test]
async fn published_artifacts_stream_as_immutable_raw_bytes_with_one_use_authority() {
    exercise_file_handoff(None).await;
}

#[tokio::test]
async fn configured_https_downloads_preserve_proxy_prefix_and_one_use_authority() {
    exercise_file_handoff(Some("https://downloads.example.test/printable/")).await;
}

async fn exercise_file_handoff(download_base: Option<&str>) {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest as _, Sha256};

    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let mut settings = test_settings(closed_blender_port().await);
    settings.workspace_root = Some(workspace.path().to_path_buf());
    let (transport, other) = if download_base.is_some() {
        ("https", "http")
    } else {
        ("http", "https")
    };
    let required = format!(
        "declared {} download support",
        transport.to_ascii_uppercase()
    );
    settings.download_base_url = download_base.map(|base| reqwest::Url::parse(base).unwrap());
    let server = start_with_settings(settings).await;
    let http = reqwest::Client::new();
    let mcp = format!("{}/mcp", server.base);

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": protocol_version(),
            "capabilities": {},
            "clientInfo": {"name": "file-transfer-test", "version": "1"},
        },
    });
    let response = post(&http, &mcp, None, &init).await;
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .expect("initialize assigns a session");
    let _ = rpc_result(response).await;
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    assert!(
        post(&http, &mcp, Some(&session), &initialized)
            .await
            .status()
            .is_success()
    );

    for (index, (suffix, media_type)) in [
        ("stl", "model/stl"),
        ("png", "image/png"),
        ("blend", "application/octet-stream"),
        ("mp4", "video/mp4"),
    ]
    .into_iter()
    .enumerate()
    {
        let path = format!("handoff-{index}.{suffix}");
        let original = format!("raw-{suffix}-artifact-bytes").into_bytes();
        std::fs::write(workspace.path().join(&path), &original).expect("seed artifact");

        let publish = json!({
            "jsonrpc": "2.0",
            "id": 10 + index * 2,
            "method": "tools/call",
            "params": {
                "name": "artifact",
                "arguments": {"action": "publish", "params": {"path": path}},
            },
        });
        let result = rpc_result(post(&http, &mcp, Some(&session), &publish).await).await;
        assert_eq!(result["isError"], json!(false), "publish result: {result}");
        let text_value: Value = serde_json::from_str(
            result["content"][0]["text"]
                .as_str()
                .expect("publication JSON text"),
        )
        .expect("publication descriptor JSON");
        assert_eq!(text_value, result["structuredContent"]);
        let schema = Value::Object(
            printable_server::tools::output::schema("artifact")
                .as_ref()
                .clone(),
        );
        jsonschema::validator_for(&schema)
            .expect("artifact output schema")
            .validate(&text_value)
            .expect("published descriptor follows the output contract");
        let file = &result["structuredContent"]["file"];
        let uri = file["uri"].as_str().expect("private file URI");
        assert!(uri.starts_with("mcp-file://printable/"));
        assert_eq!(file["name"], json!(path));
        assert_eq!(file["mimeType"], json!(media_type));
        assert_eq!(file["size"], json!(original.len()));
        assert_eq!(file["digest"]["algorithm"], json!("sha-256"));
        let declared_digest = URL_SAFE_NO_PAD
            .decode(file["digest"]["value"].as_str().expect("digest value"))
            .expect("digest is base64url metadata");
        assert_eq!(declared_digest, Sha256::digest(&original).as_slice());
        assert!(
            !result["content"].to_string().contains("data_base64"),
            "artifact bytes must not enter MCP content: {result}"
        );

        std::fs::write(workspace.path().join(&path), b"replacement bytes")
            .expect("replace source after publication");

        if index == 0 {
            let missing_capability = json!({
                "jsonrpc": "2.0",
                "id": 100,
                "method": "files/authorizeDownload",
                "params": {"uri": uri},
            });
            let refusal =
                rpc_envelope(post(&http, &mcp, Some(&session), &missing_capability).await).await;
            assert!(
                refusal["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains(&required)),
                "authorization without the file capability must fail: {refusal}"
            );

            let unsupported_transport = json!({
                "jsonrpc": "2.0",
                "id": 101,
                "method": "files/authorizeDownload",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/clientCapabilities": {
                            "files": {"download": true, "transports": [other]}
                        }
                    },
                    "uri": uri,
                },
            });
            let refusal =
                rpc_envelope(post(&http, &mcp, Some(&session), &unsupported_transport).await).await;
            assert!(
                refusal["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains(&required)),
                "authorization without the matching transport must fail: {refusal}"
            );
        }

        let authorize = json!({
            "jsonrpc": "2.0",
            "id": 11 + index * 2,
            "method": "files/authorizeDownload",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/clientCapabilities": {
                        "files": {"download": true, "transports": [transport]}
                    }
                },
                "uri": uri,
            },
        });
        let authorization = rpc_result(post(&http, &mcp, Some(&session), &authorize).await).await;
        assert_eq!(authorization["file"], *file);
        assert_eq!(authorization["download"]["transport"], transport);
        assert_eq!(authorization["download"]["method"], json!("GET"));
        let download_url = authorization["download"]["url"]
            .as_str()
            .expect("download URL");
        let expected_base = download_base
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}/", server.base));
        let route = download_url
            .strip_prefix(&expected_base)
            .expect("configured URL base and prefix");
        assert!(route.starts_with("file-transfers/download/"));
        let upstream_url = format!("{}/{route}", server.base);
        let bearer = authorization["download"]["headers"]["Authorization"]
            .as_str()
            .expect("download bearer");

        let response = http
            .get(&upstream_url)
            .header(reqwest::header::AUTHORIZATION, bearer)
            .send()
            .await
            .expect("authorized raw-byte download");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some(media_type)
        );
        assert_eq!(
            response.bytes().await.expect("download body").as_ref(),
            original
        );

        let replay = http
            .get(&upstream_url)
            .header(reqwest::header::AUTHORIZATION, bearer)
            .send()
            .await
            .expect("replayed download request");
        assert_eq!(replay.status().as_u16(), 401);
    }

    server.shutdown().await;
}

#[tokio::test]
async fn workflow_artifact_upload_and_job_queries_have_separate_lifecycles() {
    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let mut settings = test_settings(closed_blender_port().await);
    settings.workspace_root = Some(workspace.path().to_path_buf());
    let server = start_with_settings(settings).await;
    let http = reqwest::Client::new();
    let mcp = format!("{}/mcp", server.base);
    let response = post(
        &http,
        &mcp,
        None,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": protocol_version(), "capabilities": {},
                "clientInfo": {"name": "workflow-test", "version": "1"}}
        }),
    )
    .await;
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .expect("session id")
        .to_owned();
    let _ = rpc_result(response).await;
    assert!(
        post(
            &http,
            &mcp,
            Some(&session),
            &json!({
                "jsonrpc": "2.0", "method": "notifications/initialized"
            })
        )
        .await
        .status()
        .is_success()
    );

    let call = |id: u64, name: &str, arguments: Value| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        })
    };
    let begun = rpc_result(
        post(
            &http,
            &mcp,
            Some(&session),
            &call(
                2,
                "artifact",
                json!({
                    "action": "upload_begin", "params": {"path": "model.stl"}
                }),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(begun["isError"], false);
    let upload_id = begun["structuredContent"]["upload_id"]
        .as_str()
        .expect("upload handle");
    assert!(!workspace.path().join("model.stl").exists());

    let rejected = rpc_result(post(&http, &mcp, Some(&session), &call(3, "job", json!({
        "action": "upload_chunk", "params": {"upload_id": upload_id, "data_base64": "YWJj"}
    }))).await).await;
    assert_eq!(rejected["isError"], true);
    assert_eq!(rejected["structuredContent"]["tool"], "job");
    assert_eq!(rejected["structuredContent"]["error"]["code"], "validation");

    let chunk = rpc_result(post(&http, &mcp, Some(&session), &call(4, "artifact", json!({
        "action": "upload_chunk", "params": {"upload_id": upload_id, "data_base64": "YWJj"}
    }))).await).await;
    assert_eq!(chunk["isError"], false);
    assert_eq!(chunk["structuredContent"]["bytes_written"], 3);
    let committed = rpc_result(
        post(
            &http,
            &mcp,
            Some(&session),
            &call(
                5,
                "artifact",
                json!({
                    "action": "upload_commit", "params": {"upload_id": upload_id}
                }),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(committed["isError"], false);
    assert_eq!(
        std::fs::read(workspace.path().join("model.stl")).expect("committed bytes"),
        b"abc"
    );

    let jobs = rpc_result(
        post(
            &http,
            &mcp,
            Some(&session),
            &call(
                6,
                "job_read",
                json!({
                    "action": "list", "params": {}
                }),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(jobs["isError"], false);
    let text: Value = serde_json::from_str(
        jobs["content"][0]["text"]
            .as_str()
            .expect("compatibility text"),
    )
    .expect("JSON compatibility content");
    assert_eq!(jobs["structuredContent"], text);
    assert_eq!(jobs["structuredContent"]["jobs"], json!([]));
    {
        let arguments = json!({"action": "list", "params": {"path": "."}});
        let listed = rpc_result(
            post(
                &http,
                &mcp,
                Some(&session),
                &call(7, "artifact_read", arguments),
            )
            .await,
        )
        .await;
        assert_eq!(listed["isError"], false);
        assert!(listed["structuredContent"].is_object());
        let text: Value =
            serde_json::from_str(listed["content"][0]["text"].as_str().expect("listing text"))
                .expect("listing JSON");
        assert_eq!(listed["structuredContent"], text);
        assert_eq!(text["requested_limit"], 1000);
        assert!(text["returned"].as_u64().expect("returned") >= 1);
        assert!(
            text["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .any(|entry| entry["path"] == "model.stl")
        );
    }
    let removed = rpc_envelope(
        post(
            &http,
            &mcp,
            Some(&session),
            &call(8, "printable_workspace_list", json!({"path": "."})),
        )
        .await,
    )
    .await;
    assert_eq!(removed["error"]["code"], -32601);
    server.shutdown().await;
}

#[tokio::test]
async fn oversized_request_body_is_rejected_by_the_transport_limit() {
    let server = start().await;
    let http = reqwest::Client::new();
    let mcp = format!("{}/mcp", server.base);

    // A body larger than the per-request cap (~4/3 * CHUNK_MAX_DECODED) must be
    // refused by the transport before it is buffered — regression-checking the
    // RequestBodyLimitLayer that motivates the chunked write surface. Twice the
    // chunk size always exceeds the cap regardless of its exact value, and the
    // limit fires before the session handshake, so no session id is needed.
    //
    // The layer rejects by Content-Length without draining the body, so early
    // rejection surfaces two ways depending on whether the client finishes
    // writing before the server resets: a 413 response, or a connection reset
    // mid-upload. Both are refusals; only an accepted body is a failure (without
    // the limit the server drains the body and answers with a non-413 status).
    let oversized = json!({ "filler": "A".repeat(2 * CHUNK_MAX_DECODED) });
    let result = http
        .post(&mcp)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {TEST_MCP_BEARER}"),
        )
        .header("mcp-protocol-version", protocol_version())
        .json(&oversized)
        .send()
        .await;
    match result {
        Ok(resp) => assert_eq!(
            resp.status().as_u16(),
            413,
            "an accepted oversized body must instead be rejected with 413"
        ),
        Err(err) => assert!(
            !err.is_timeout() && (err.is_request() || err.is_body()),
            "oversized body refused mid-upload; unexpected error: {err:?}"
        ),
    }

    server.shutdown().await;
}

#[tokio::test]
async fn retained_tool_work_stays_bounded_after_stream_headers_and_disconnects() {
    for modern in [false, true] {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            retained_work_saturation(modern),
        )
        .await
        .expect("bounded saturation lifecycle");
    }
}

async fn admission_post(
    http: &reqwest::Client,
    mcp: &str,
    session: Option<&str>,
    mut body: Value,
    modern: bool,
) -> reqwest::Response {
    if !modern {
        return post(http, mcp, session, &body).await;
    }
    body["params"]["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "admission-client", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let mut request = http
        .post(mcp)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {TEST_MCP_BEARER}"),
        )
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", body["method"].as_str().unwrap());
    if body["method"] == "tools/call" {
        request = request.header("mcp-name", body["params"]["name"].as_str().unwrap());
    }
    request.json(&body).send().await.unwrap()
}

async fn retained_work_saturation(modern: bool) {
    use printable_blender::fake_addon::{FakeAddon, ResponseSpec};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new(AtomicBool::new(false));
    let gate = released.clone();
    let fake = FakeAddon::spawn({
        let started = started.clone();
        let release = release.clone();
        move |command, _| {
            assert_eq!(command, "execute_code");
            let result = json!({"result": null, "stdout": "", "stderr": "", "elapsed_ms": 1});
            if gate.load(Ordering::SeqCst) {
                ResponseSpec::Success {
                    result,
                    addon_version: None,
                }
            } else {
                ResponseSpec::SuccessWhenReleased {
                    result,
                    addon_version: None,
                    started: started.clone(),
                    release: release.clone(),
                }
            }
        }
    })
    .await;
    let temporary = tempfile::tempdir().unwrap();
    let mut settings = test_settings(fake.port());
    settings.workspace_root = Some(temporary.path().to_path_buf());
    let server = start_with_settings(settings).await;
    let http = reqwest::Client::new();
    let mcp = format!("{}/mcp", server.base);
    let mut sessions = Vec::new();
    for id in if modern { vec![] } else { vec![1, 2] } {
        let response = post(
            &http,
            &mcp,
            None,
            &json!({
                "jsonrpc": "2.0", "id": id, "method": "initialize",
                "params": {"protocolVersion": protocol_version(), "capabilities": {},
                    "clientInfo": {"name": "admission-client", "version": "1"}}
            }),
        )
        .await;
        let session = response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        rpc_result(response).await;
        post(
            &http,
            &mcp,
            Some(&session),
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
        sessions.push(session);
    }
    let code = format!("#{}\nresult = None", "retained argument ".repeat(32 * 1024));
    let mut streams = Vec::new();
    let mut rejected = 0;
    let mut requests = tokio::task::JoinSet::new();
    let offered_at = std::time::Instant::now();
    for id in 0..40 {
        let http = http.clone();
        let mcp = mcp.clone();
        let session = (!modern).then(|| sessions[id % 2].clone());
        let body = json!({
            "jsonrpc": "2.0", "id": id + 10, "method": "tools/call",
            "params": {"name": "blender_execute", "arguments": {"code": code, "timeout_seconds": 1}}
        });
        requests.spawn(async move {
            admission_post(&http, &mcp, session.as_deref(), body, modern).await
        });
    }
    while rejected < 8 || (!modern && streams.len() < 32) {
        if requests.is_empty() {
            break;
        }
        let response =
            tokio::time::timeout(std::time::Duration::from_secs(5), requests.join_next())
                .await
                .expect("excess admission answers without waiting for backend work")
                .expect("request result")
                .unwrap();
        match response.status().as_u16() {
            200 => streams.push(response),
            429 => {
                assert_eq!(
                    response.json::<Value>().await.unwrap()["error"],
                    "server_busy"
                );
                rejected += 1;
            }
            status => panic!("unexpected admission status {status}"),
        }
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("an accepted request reaches the backend");
    println!(
        "ADMISSION_EVIDENCE={}",
        json!({
            "protocol": if modern { "2026-07-28" } else { protocol_version() },
            "offered_calls": 40, "argument_utf8_bytes": code.len(),
            "response_headers_received": streams.len(), "requests_waiting_for_headers": requests.len(),
            "refused_calls": rejected, "backend_deliveries_while_blocked": fake.commands().len(),
            "offer_and_refusal_ms": offered_at.elapsed().as_secs_f64() * 1000.0
        })
    );
    assert_eq!(
        streams.len() + requests.len(),
        32,
        "retained work remains counted"
    );
    assert_eq!(rejected, 8);
    assert_eq!(
        fake.commands(),
        ["execute_code"],
        "other admitted calls wait for the same backend"
    );
    // Close every response before the backend releases. Delivered effects and
    // queued arguments still own their capacity until actual dispatch finishes.
    drop(streams);
    requests.abort_all();
    while requests.join_next().await.is_some() {}
    for id in 0..8 {
        let response = admission_post(
            &http,
            &mcp,
            (!modern).then(|| sessions[id % 2].as_str()),
            json!({
                "jsonrpc": "2.0", "id": id + 100, "method": "tools/call",
                "params": {"name": "blender_execute", "arguments": {"code": "result = None"}}
            }),
            modern,
        )
        .await;
        assert_eq!(response.status().as_u16(), 429);
    }
    let observation_at = std::time::Instant::now();
    let observation = async {
        assert!(
            http.get(format!("{}/healthz", server.base))
                .send()
                .await
                .unwrap()
                .status()
                .is_success()
        );
        for (name, arguments) in [
            ("status", json!({})),
            ("job_read", json!({"action": "list", "params": {}})),
            (
                "job",
                json!({"action": "cancel", "params": {"job_id": "missing-job"}}),
            ),
            (
                "cad_build_read",
                json!({"action": "status", "params": {"project_id": "missing", "output_dir": "missing"}}),
            ),
            (
                "cad_build",
                json!({"action": "cancel", "params": {"project_id": "missing", "output_dir": "missing"}}),
            ),
            (
                "slice_read",
                json!({"action": "status", "params": {"project_id": "missing", "output_dir": "missing"}}),
            ),
            (
                "slice",
                json!({"action": "cancel", "params": {"project_id": "missing", "output_dir": "missing"}}),
            ),
            (
                "print",
                json!({"action": "stop", "params": {"printer_id": 1}}),
            ),
            (
                "print",
                json!({"action": "pause", "params": {"printer_id": 1}}),
            ),
            (
                "printer",
                json!({"action": "status", "params": {"printer_id": 1}}),
            ),
        ] {
            let result = rpc_result(admission_post(&http, &mcp, (!modern).then(|| sessions[0].as_str()), json!({
                "jsonrpc": "2.0", "id": 200, "method": "tools/call", "params": {"name": name, "arguments": arguments}
            }), modern).await).await;
            assert!(result["structuredContent"].is_object());
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), observation)
        .await
        .expect("health, status, and cancellation retain capacity");
    println!(
        "ADMISSION_CONTROL_EVIDENCE={}",
        json!({
            "protocol": if modern { "2026-07-28" } else { protocol_version() },
            "observation_and_control_ms": observation_at.elapsed().as_secs_f64() * 1000.0,
            "refused_calls_after_disconnect": 8
        })
    );
    released.store(true, Ordering::SeqCst);
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fake.commands().len() < 32 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("owned work drains after disconnect");
    let result = rpc_result(
        admission_post(
            &http,
            &mcp,
            (!modern).then(|| sessions[0].as_str()),
            json!({
                "jsonrpc": "2.0", "id": 300, "method": "tools/call",
                "params": {"name": "blender_execute", "arguments": {"code": "result = None"}}
            }),
            modern,
        )
        .await,
    )
    .await;
    assert_eq!(
        result["isError"], false,
        "capacity is reusable after completion"
    );
    assert_eq!(
        fake.commands().len(),
        33,
        "each accepted mutation is delivered once"
    );
    server.shutdown().await;
}

/// A photograph worker whose readiness for `capability`, `reconstruct` or
/// `depth`, the test switches.
async fn switchable_recon_worker(
    ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
    capability: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = axum::Router::new().route(
        "/readyz",
        axum::routing::get(move || {
            let ready = ready.load(std::sync::atomic::Ordering::SeqCst);
            async move {
                if ready {
                    let mut capabilities =
                        json!({"reconstruct": false, "depth": false, "photo_jobs": "empty"});
                    capabilities[capability] = json!(true);
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({"ready": true, "capabilities": capabilities})),
                    )
                } else {
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(json!({"ready": false})),
                    )
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind worker");
    let address = listener.local_addr().expect("worker address");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}"), task)
}

fn modern_request(id: Value, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": ProtocolVersion::V_2026_07_28,
        "io.modelcontextprotocol/clientInfo": {"name": "subscription-contract-client", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

async fn modern_post(http: &reqwest::Client, url: &str, body: &Value) -> reqwest::Response {
    post_with_protocol(
        http,
        url,
        None,
        body,
        ProtocolVersion::V_2026_07_28.as_str(),
    )
    .await
}

struct SubscriptionStream {
    response: reqwest::Response,
    pending: String,
}

impl SubscriptionStream {
    async fn next(&mut self) -> Value {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                while let Some(end) = self.pending.find("\n\n") {
                    let frame = self.pending[..end].to_owned();
                    self.pending.drain(..end + 2);
                    let data = frame
                        .lines()
                        .filter_map(|line| line.strip_prefix("data:"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !data.trim().is_empty() {
                        return serde_json::from_str(&data).expect("SSE message is JSON");
                    }
                }
                let chunk = self
                    .response
                    .chunk()
                    .await
                    .expect("SSE read")
                    .expect("subscription is still open");
                self.pending.push_str(
                    &String::from_utf8(chunk.to_vec())
                        .expect("UTF-8 SSE")
                        .replace("\r\n", "\n"),
                );
            }
        })
        .await
        .expect("subscription message arrives")
    }
}

fn reconstruction_library() -> (
    tempfile::TempDir,
    std::sync::Arc<printable_server::flame::FlameLibrary>,
) {
    let models = tempfile::tempdir().unwrap();
    let mut fixture = printable_flame::fixture::Fixture {
        shapedirs: vec![0.0; 4 * 3 * 400],
        ..Default::default()
    };
    for (key, value) in [
        ("variant", "flame2020_generic"),
        (
            "source_sha256",
            printable_server::flame::FLAME_2020_GENERIC_SHA256,
        ),
        ("identity_components", "300"),
        ("expression_components", "100"),
    ] {
        fixture.metadata.insert(key.into(), value.into());
    }
    std::fs::write(
        models.path().join("flame2020_generic.safetensors"),
        fixture.bytes(),
    )
    .unwrap();
    let library = std::sync::Arc::new(printable_server::flame::FlameLibrary::load(models.path()));
    assert!(library.reconstruction_variant().is_some());
    (models, library)
}

#[tokio::test]
async fn the_catalog_stays_fixed_while_worker_readiness_changes() {
    let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (endpoint, worker) = switchable_recon_worker(ready.clone(), "reconstruct").await;
    let recon = printable_server::recon::ReconClient::configure(&|name| {
        (name == "PRINTABLE_RECON_ENDPOINT").then(|| endpoint.clone())
    })
    .unwrap()
    .unwrap();
    let (_models, library) = reconstruction_library();
    let mut settings = test_settings(closed_blender_port().await);
    settings.recon = Some(recon.clone());
    settings.flame = Some(library);
    let server = start_with_settings(settings).await;
    let http = reqwest::Client::new();
    let mcp = format!("{}/mcp", server.base);
    recon.refresh().await;

    let discovery_response = modern_post(
        &http,
        &mcp,
        &modern_request(json!(1), "server/discover", json!({})),
    )
    .await;
    assert!(discovery_response.headers().get("mcp-session-id").is_none());
    let discovery = rpc_result(discovery_response).await;
    assert!(
        discovery["capabilities"]["tools"]
            .get("listChanged")
            .is_none(),
        "{discovery}"
    );
    assert_eq!(
        discovery["supportedVersions"],
        json!([
            "2024-11-05",
            "2025-03-26",
            "2025-06-18",
            "2025-11-25",
            "2026-07-28"
        ])
    );
    let list_request = modern_request(json!(2), "tools/list", json!({}));
    let before = rpc_result(modern_post(&http, &mcp, &list_request).await).await;
    let head = |catalog: &Value| {
        catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "head")
            .unwrap()
            .clone()
    };
    assert!(
        head(&before)["inputSchema"]
            .to_string()
            .contains("reconstruct")
    );

    // An advertised action the worker cannot serve yet is refused at call time.
    let call = modern_request(
        json!(3),
        "tools/call",
        json!({"name": "head", "arguments": {"action": "reconstruct", "params": {}}}),
    );
    let refused = rpc_result(modern_post(&http, &mcp, &call).await).await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert_eq!(
        refused["structuredContent"]["error"]["code"], "unavailable",
        "{refused}"
    );

    let request = modern_request(
        json!("listener"),
        "subscriptions/listen",
        json!({
            "notifications": {"toolsListChanged": true, "resourcesListChanged": true}
        }),
    );
    let response = modern_post(&http, &mcp, &request).await;
    assert!(response.status().is_success());
    let mut stream = SubscriptionStream {
        response,
        pending: String::new(),
    };
    let ack = stream.next().await;
    assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(ack["params"]["notifications"], json!({}));
    assert_eq!(
        ack["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
        "listener"
    );
    for available in [true, false] {
        ready.store(available, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(recon.refresh().await.reconstruct, available);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                stream.response.chunk()
            )
            .await
            .is_err()
        );
        let catalog = rpc_result(modern_post(&http, &mcp, &list_request).await).await;
        assert_eq!(catalog, before);
    }
    drop(stream);
    server.shutdown().await;
    worker.abort();
}

#[tokio::test]
async fn every_advertised_legacy_version_can_initialize_and_list_tools() {
    let server = start().await;
    let mcp = format!("{}/mcp", server.base);
    let http = reqwest::Client::new();
    for version in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
        let response = post_with_protocol(
            &http,
            &mcp,
            None,
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": version, "capabilities": {},
                    "clientInfo": {"name": "legacy-contract-client", "version": "1"}}
            }),
            version,
        )
        .await;
        let session = response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(rpc_result(response).await["protocolVersion"], version);
        assert!(
            post_with_protocol(
                &http,
                &mcp,
                Some(&session),
                &json!({
                    "jsonrpc": "2.0", "method": "notifications/initialized"
                }),
                version
            )
            .await
            .status()
            .is_success()
        );
        let catalog = rpc_result(
            post_with_protocol(
                &http,
                &mcp,
                Some(&session),
                &json!({
                    "jsonrpc": "2.0", "id": 2, "method": "tools/list"
                }),
                version,
            )
            .await,
        )
        .await;
        assert!(!catalog["tools"].as_array().unwrap().is_empty());
    }
    server.shutdown().await;
}

#[tokio::test]
async fn legacy_sessions_are_not_offered_tool_list_changes() {
    for version in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
        let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (endpoint, worker) =
            switchable_recon_worker(std::sync::Arc::clone(&ready), "reconstruct").await;
        let recon = printable_server::recon::ReconClient::configure(&|name| {
            (name == "PRINTABLE_RECON_ENDPOINT").then(|| endpoint.clone())
        })
        .expect("endpoint is valid")
        .expect("endpoint is set");
        let mut settings = test_settings(closed_blender_port().await);
        settings.recon = Some(std::sync::Arc::clone(&recon));
        let (_models, library) = reconstruction_library();
        settings.flame = Some(library);
        let server = start_with_settings(settings).await;
        let init = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": {"name": "mcp-endpoint-test", "version": env!("CARGO_PKG_VERSION")},
            },
        });
        let result = rpc_result(
            post_with_protocol(
                &reqwest::Client::new(),
                &format!("{}/mcp", server.base),
                None,
                &init,
                version,
            )
            .await,
        )
        .await;
        assert!(
            result["capabilities"]["tools"].get("listChanged").is_none(),
            "{version}: {result}"
        );
        server.shutdown().await;
        worker.abort();
    }
}

#[tokio::test]
async fn tools_are_fixed_without_a_reconstruction_worker() {
    let server = start().await;
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": protocol_version(),
            "capabilities": {},
            "clientInfo": {"name": "mcp-endpoint-test", "version": env!("CARGO_PKG_VERSION")},
        },
    });
    let result = rpc_result(
        post(
            &reqwest::Client::new(),
            &format!("{}/mcp", server.base),
            None,
            &init,
        )
        .await,
    )
    .await;
    assert!(
        result["capabilities"]["tools"].get("listChanged").is_none(),
        "{result}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn photo_advertises_depth_before_the_depth_model_is_ready() {
    let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (endpoint, worker) = switchable_recon_worker(ready.clone(), "depth").await;
    let recon = printable_server::recon::ReconClient::configure(&|name| {
        (name == "PRINTABLE_RECON_ENDPOINT").then(|| endpoint.clone())
    })
    .unwrap()
    .unwrap();
    let mut settings = test_settings(closed_blender_port().await);
    settings.recon = Some(recon.clone());
    let server = start_with_settings(settings).await;
    let http = reqwest::Client::new();
    let mcp = format!("{}/mcp", server.base);
    let list = |id| {
        let http = http.clone();
        let mcp = mcp.clone();
        async move {
            rpc_result(
                modern_post(
                    &http,
                    &mcp,
                    &modern_request(json!(id), "tools/list", json!({})),
                )
                .await,
            )
            .await
        }
    };
    let photo = |tools: &Value| {
        tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "photo")
            .unwrap()
            .clone()
    };
    let cold = list(1).await;
    assert!(
        photo(&cold)["inputSchema"]
            .to_string()
            .contains("depth_path")
    );
    ready.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(recon.refresh().await.depth);
    assert_eq!(photo(&list(2).await), photo(&cold));
    server.shutdown().await;
    worker.abort();
}

/// Public half of the test-only key in `tests/testdata/signed-token-rsa.der`.
const SIGNING_MODULUS: &str = "0q71o24tqXDeBnmqRUlVPp0gpZUmMHE28bV5v4T2xUl5fIGObcM_1dbNjd1u3IGFr1J5HV6hCjXyfJueL6Z5PO19ohNlux3ImlW4cK5IWbA-9bwEIBVP84VhCK7FSKkaKECLdSB5-hqa3MMfH96cvHedeoEIkLZb8Wgo59BYuCFP1UekgUKC4qhUSYF-YxG5BqIzlnZZUIq4iyzPNLbYh_FbAOBwnQOIib63HGNY8MwPyjCQdR0zKTNRmEmx8_lLUCjrO8y1Zt5W-9VxkGDeXLZmmRjGcYPTPxrVZwwAfk2kakk5QXw6dmzfsE0LNLoONUrkXxeb81KyEHnisciO7Q";

/// A gateway token for alice, with some claims replaced.
fn signed_token(changes: Value) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = json!({"iss":"https://gateway.test","aud":"agw-printable","sub":"alice",
        "exp":now + 240,"act":{"sub":"gateway","act":{"sub":"program"}}});
    claims
        .as_object_mut()
        .unwrap()
        .extend(changes.as_object().unwrap().clone());
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("test".into());
    let key =
        jsonwebtoken::EncodingKey::from_rsa_der(include_bytes!("testdata/signed-token-rsa.der"));
    jsonwebtoken::encode(&header, &claims, &key).unwrap()
}

#[tokio::test]
async fn gateway_endpoint_accepts_its_bearer_or_a_signed_token() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let issuer = MockServer::start().await;
    Mock::given(path("/jwks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keys":[{
            "kty":"RSA","alg":"RS256","use":"sig","kid":"test","n":SIGNING_MODULUS,"e":"AQAB"}]})))
        .mount(&issuer)
        .await;
    let workspace = tempfile::tempdir().unwrap();
    let bearer = "1".repeat(64);
    let config = |actor: Option<&str>| {
        Settings::from_lookup(|key| match key {
            "PRINTABLE_MCP_BEARER" => Some(TEST_MCP_BEARER.into()),
            "PRINTABLE_AGW_BEARER" => Some(bearer.clone()),
            "PRINTABLE_WORKSPACE_ROOT" => Some(workspace.path().display().to_string()),
            "PRINTABLE_S3_ENDPOINT" => Some("http://127.0.0.1:9/".into()),
            "PRINTABLE_S3_BUCKET"
            | "PRINTABLE_S3_REGION"
            | "PRINTABLE_S3_PREFIX"
            | "PRINTABLE_S3_ACCESS_KEY_ID"
            | "PRINTABLE_S3_SECRET_ACCESS_KEY" => Some("fixture".into()),
            "PRINTABLE_AUTHENTIK_ISSUER" => Some("https://gateway.test".into()),
            "PRINTABLE_AUTHENTIK_JWKS_URL" => Some(format!("{}/jwks", issuer.uri())),
            "PRINTABLE_AUTHENTIK_AUDIENCE" => Some("agw-printable".into()),
            "PRINTABLE_AUTHENTIK_ACTOR" => actor.map(str::to_owned),
            _ => None,
        })
    };
    assert!(config(None).is_err());
    let server = start_with_settings(config(Some("gateway")).unwrap()).await;
    let http = reqwest::Client::new();
    // The upload key starts with the caller's own folder, which shows who was
    // identified.
    let folder = async |token: &str, user: &str| {
        let reply = http
            .post(format!("{}/agw/mcp", server.base))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", protocol_version())
            .header("x-forwarded-user", user)
            .bearer_auth(token)
            .json(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"artifact","arguments":{"action":"prepare_upload","params":{
                    "name":"part.stl","size":5,"sha256":"0".repeat(64)}}}}),
            )
            .send()
            .await
            .unwrap();
        if reply.status().as_u16() != 200 {
            return Err((reply.status().as_u16(), reply.text().await.unwrap()));
        }
        let result = rpc_result(reply).await;
        let key = result["structuredContent"]["file"]["key"].as_str().unwrap();
        Ok(key.split_once("/inputs/").unwrap().0.to_owned())
    };
    let alice = folder(&bearer, "alice").await;
    assert!(alice.is_ok());
    assert_ne!(folder(&bearer, "bob").await, alice);
    assert_eq!(folder(&signed_token(json!({})), "bob").await, alice);
    for (changes, reason) in [
        (json!({"aud":"agw-other"}), "InvalidAudience"),
        (json!({"act":{"sub":"other"}}), "wrong actor"),
        (json!({"exp":1}), "ExpiredSignature"),
    ] {
        let refused = folder(&signed_token(changes), "alice").await;
        let body = format!("signed token refused: {reason}");
        assert_eq!(refused, Err((401, body)));
    }
    server.shutdown().await;

    // Without any fetched key, the caller sees why the fetch failed.
    let mut settings = config(Some("gateway")).unwrap();
    settings.agw_signed_token.as_mut().unwrap().jwks_url =
        format!("{}/gone", issuer.uri()).parse().unwrap();
    let server = start_with_settings(settings).await;
    let response = http
        .post(format!("{}/agw/mcp", server.base))
        .bearer_auth(signed_token(json!({})))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    assert!(response.text().await.unwrap().contains("404 Not Found"));
    server.shutdown().await;
}
