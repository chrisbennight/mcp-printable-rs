//! Native-worker readiness, separate from process liveness.

use std::{os::unix::process::CommandExt, process::Stdio, time::Duration};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncReadExt, process::Command};

/// Most output read from a native command's check.
const MAX_PROBE_OUTPUT: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    NotConfigured,
    Ready,
    Busy,
    Unavailable,
    Incompatible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum NativeEngine {
    CadQuery,
    OrcaSlicer,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct ProfileCounts {
    pub printer: usize,
    pub process: usize,
    pub filament: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkerReadiness {
    pub protocol_version: u32,
    pub configured: bool,
    pub state: CapabilityState,
    pub engine: NativeEngine,
    pub version: Option<String>,
    pub profile_counts: Option<ProfileCounts>,
    /// Why the engine cannot be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_capture: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_toolpath_capture: Option<bool>,
}

impl WorkerReadiness {
    /// The state for the engine's version, or for why it gave none.
    pub fn new(engine: NativeEngine, version: Result<String, String>) -> Self {
        let (state, version, error) = match version {
            Ok(value) if valid_version(&value) => (CapabilityState::Ready, Some(value), None),
            Ok(value) => (
                CapabilityState::Incompatible,
                None,
                Some(format!(
                    "the engine's version answer is not a version: {value}"
                )),
            ),
            Err(error) => (CapabilityState::Unavailable, None, Some(error)),
        };
        Self {
            protocol_version: 1,
            configured: true,
            state,
            engine,
            version,
            profile_counts: None,
            error,
            native_capture: None,
            native_toolpath_capture: None,
        }
    }

    pub fn available(&self) -> bool {
        matches!(self.state, CapabilityState::Ready | CapabilityState::Busy)
    }

    pub fn runtime(mut self, files: Result<(), String>, busy: bool) -> Self {
        if let Err(error) = files {
            self.state = CapabilityState::Unavailable;
            self.error = Some(error);
        } else if self.available() {
            self.state = if busy {
                CapabilityState::Busy
            } else {
                CapabilityState::Ready
            };
        }
        self
    }

    fn valid_for(&self, engine: NativeEngine) -> bool {
        self.protocol_version == 1
            && self.configured
            && self.engine == engine
            && self.state != CapabilityState::NotConfigured
            && self
                .version
                .as_ref()
                .is_none_or(|version| valid_version(version))
            && (!self.available()
                || (self.version.is_some()
                    && (engine != NativeEngine::OrcaSlicer
                        || self.profile_counts.is_some_and(|counts| {
                            counts.printer > 0 && counts.process > 0 && counts.filament > 0
                        }))))
    }
}

fn valid_version(version: &str) -> bool {
    version.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && version.len() <= 64
        && version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-+_".contains(&c))
}

/// Ask a worker for its readiness. A worker that gives no usable answer is
/// reported with the reason.
pub async fn probe(endpoint: Option<&str>, engine: NativeEngine) -> WorkerReadiness {
    let Some(endpoint) = endpoint else {
        let mut absent = WorkerReadiness::new(engine, Err(String::new()));
        absent.configured = false;
        absent.state = CapabilityState::NotConfigured;
        absent.error = None;
        return absent;
    };
    let failed = |state, error: String| {
        let mut readiness = WorkerReadiness::new(engine, Err(error));
        readiness.state = state;
        readiness
    };
    let answer = async {
        let response = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()?
            .get(format!("{}/readyz", endpoint.trim_end_matches('/')))
            .send()
            .await?;
        anyhow::Ok((response.status(), response.text().await?))
    };
    let (status, body) = match answer.await {
        Ok(answer) => answer,
        Err(error) => return failed(CapabilityState::Unavailable, format!("{error:#}")),
    };
    if !status.is_success()
        && !matches!(
            status,
            reqwest::StatusCode::SERVICE_UNAVAILABLE | reqwest::StatusCode::NOT_FOUND
        )
    {
        return failed(
            CapabilityState::Unavailable,
            format!("the worker answered HTTP {status}: {body}"),
        );
    }
    match serde_json::from_str::<WorkerReadiness>(&body) {
        Ok(value) if value.valid_for(engine) && (status.is_success() || !value.available()) => {
            value
        }
        Ok(_) => failed(
            CapabilityState::Incompatible,
            format!("the worker's HTTP {status} answer does not fit this server: {body}"),
        ),
        Err(error) => failed(
            CapabilityState::Incompatible,
            format!("the worker's HTTP {status} answer cannot be read: {error}: {body}"),
        ),
    }
}

/// Check the installed native command once during worker startup, without
/// touching the shared workspace, and return its output or why it gave none.
/// Its error output is logged. The process group and its private runtime
/// files are cleaned up even if the bounded probe is cancelled.
pub async fn probe_native(mut command: Command) -> Result<String, String> {
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    command
        .current_dir(directory.path())
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", directory.path())
        .env("OMP_NUM_THREADS", "2")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command.as_std_mut().process_group(0);
    let program = command
        .as_std()
        .get_program()
        .to_string_lossy()
        .into_owned();
    let mut child = command
        .spawn()
        .map_err(|error| format!("{program} could not start: {error}"))?;
    let _group = child.id().map(ProbeProcessGroup);
    let mut stdout = child
        .stdout
        .take()
        .expect("piped stdout")
        .take(MAX_PROBE_OUTPUT + 1);
    let mut stderr = child
        .stderr
        .take()
        .expect("piped stderr")
        .take(MAX_PROBE_OUTPUT + 1);
    let run = async {
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        tokio::try_join!(
            stdout.read_to_end(&mut output),
            stderr.read_to_end(&mut errors)
        )?;
        if (output.len().max(errors.len())) as u64 > MAX_PROBE_OUTPUT {
            return Err(std::io::Error::other(format!(
                "its output is larger than {MAX_PROBE_OUTPUT} bytes"
            )));
        }
        Ok((child.wait().await?, output, errors))
    };
    let (status, output, errors) = tokio::time::timeout(Duration::from_secs(15), run)
        .await
        .map_err(|_| format!("{program} did not finish within 15 seconds"))?
        .map_err(|error| format!("{program} could not be checked: {error}"))?;
    let errors = String::from_utf8_lossy(&errors);
    if !errors.trim().is_empty() {
        tracing::warn!(program, error_output = %errors, "native engine check error output");
    }
    if !status.success() {
        return Err(format!("{program} stopped with {status}: {errors}"));
    }
    String::from_utf8(output).map_err(|error| format!("{program} printed unreadable text: {error}"))
}

struct ProbeProcessGroup(u32);

impl Drop for ProbeProcessGroup {
    fn drop(&mut self) {
        // The native probe owns the process group created before exec.
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, routing::get};
    use serde_json::{Value, json};

    async fn server(status: StatusCode, body: String) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/readyz",
            get(move || {
                let body = body.clone();
                async move { (status, body) }
            }),
        );
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (endpoint, task)
    }

    fn ready(engine: &str) -> Value {
        json!({"protocol_version":1,"configured":true,"state":"ready", "engine":engine,
            "version":"2.8.0", "profile_counts":null})
    }

    #[tokio::test]
    async fn reports_native_capabilities_without_running_a_job() {
        let absent = probe(None, NativeEngine::CadQuery).await;
        assert!(!absent.configured);
        assert_eq!(absent.state, CapabilityState::NotConfigured);
        let (endpoint, task) = server(StatusCode::OK, ready("CadQuery").to_string()).await;
        let cad = probe(Some(&endpoint), NativeEngine::CadQuery).await;
        assert_eq!(cad.state, CapabilityState::Ready);
        assert_eq!(cad.version.as_deref(), Some("2.8.0"));
        task.abort();

        let mut value = ready("OrcaSlicer");
        value["state"] = json!("busy");
        value["version"] = json!("2.4.2");
        value["profile_counts"] = json!({"printer":3,"process":4,"filament":5});
        let (endpoint, task) = server(StatusCode::OK, value.to_string()).await;
        let slicer = probe(Some(&endpoint), NativeEngine::OrcaSlicer).await;
        assert_eq!(slicer.state, CapabilityState::Busy);
        assert_eq!(slicer.profile_counts.unwrap().filament, 5);
        task.abort();
    }

    #[tokio::test]
    async fn rejects_stale_incomplete_or_wrong_worker_contracts() {
        let mut old = ready("CadQuery");
        old["protocol_version"] = json!(0);
        let mut diagnostic = ready("CadQuery");
        diagnostic["version"] = json!("not a version");
        let cases = [
            (
                StatusCode::NOT_FOUND,
                "old worker".to_owned(),
                NativeEngine::CadQuery,
            ),
            (StatusCode::OK, old.to_string(), NativeEngine::CadQuery),
            (
                StatusCode::OK,
                diagnostic.to_string(),
                NativeEngine::CadQuery,
            ),
            (
                StatusCode::OK,
                ready("CadQuery").to_string(),
                NativeEngine::OrcaSlicer,
            ),
            (
                StatusCode::OK,
                ready("OrcaSlicer").to_string(),
                NativeEngine::OrcaSlicer,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                ready("CadQuery").to_string(),
                NativeEngine::CadQuery,
            ),
        ];
        for (status, body, engine) in cases {
            let (endpoint, task) = server(status, body.clone()).await;
            let result = probe(Some(&endpoint), engine).await;
            assert_eq!(result.state, CapabilityState::Incompatible);
            let error = result.error.unwrap();
            assert!(error.contains(&body), "{error}");
            task.abort();
        }
    }

    #[tokio::test]
    async fn unavailable_and_failed_transport_are_not_configuration_success() {
        let mut value = ready("CadQuery");
        value["state"] = json!("unavailable");
        value["version"] = Value::Null;
        let (endpoint, task) = server(StatusCode::SERVICE_UNAVAILABLE, value.to_string()).await;
        let result = probe(Some(&endpoint), NativeEngine::CadQuery).await;
        assert!(result.configured);
        assert_eq!(result.state, CapabilityState::Unavailable);
        task.abort();
        task.await.unwrap_err();
        let result = probe(Some(&endpoint), NativeEngine::CadQuery).await;
        assert_eq!(result.state, CapabilityState::Unavailable);
        let error = result.error.unwrap();
        assert!(error.contains(&endpoint), "{error}");
    }

    #[tokio::test]
    async fn stalled_worker_probe_has_a_deadline() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/readyz",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                "never ready"
            }),
        );
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            probe(Some(&endpoint), NativeEngine::CadQuery),
        )
        .await
        .unwrap();
        assert_eq!(result.state, CapabilityState::Unavailable);
        task.abort();
    }

    #[tokio::test]
    async fn native_probe_checks_execution_and_bounds_its_output() {
        let mut working = Command::new("/bin/sh");
        working.args(["-c", "printf '2.8.0\\n'"]);
        assert_eq!(probe_native(working).await.as_deref(), Ok("2.8.0\n"));
        let mut failed = Command::new("/bin/sh");
        failed.args(["-c", "printf '2.8.0'; echo no library >&2; exit 1"]);
        let error = probe_native(failed).await.unwrap_err();
        assert!(error.contains("exit status: 1"), "{error}");
        assert!(error.contains("no library"), "{error}");
        let mut oversized = Command::new("/usr/bin/python3");
        oversized.args(["-c", "print('x' * (1024 * 1024 + 1))"]);
        assert!(
            probe_native(oversized)
                .await
                .unwrap_err()
                .contains("larger")
        );
    }
}
