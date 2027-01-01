//! Admission follows retained work and response streams rather than HTTP headers.

use std::sync::Arc;

use axum::{body::Body, response::Response};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct WorkPermit(Arc<OwnedSemaphorePermit>);

#[derive(Clone)]
pub(crate) struct Admission {
    cancel: CancellationToken,
    capacity: usize,
    work: Arc<Semaphore>,
}

impl Admission {
    /// `capacity` is the number of tool calls running or waiting at once.
    pub(crate) fn new(cancel: CancellationToken, capacity: usize) -> Self {
        Self {
            cancel,
            capacity,
            work: Arc::new(Semaphore::new(capacity)),
        }
    }

    pub(crate) fn work(&self) -> Option<WorkPermit> {
        if self.cancel.is_cancelled() {
            return None;
        }
        let permit = self.work.clone().try_acquire_owned().ok()?;
        Some(WorkPermit(Arc::new(permit)))
    }

    /// Why [`Self::work`] refused.
    pub(crate) fn refusal(&self) -> String {
        if self.cancel.is_cancelled() {
            return "the server is shutting down".into();
        }
        format!(
            "{} tool calls are already running or waiting; retry when one finishes, or raise PRINTABLE_MAX_CONCURRENT_CALLS",
            self.capacity
        )
    }
}

/// Whether a request is tool work, rather than an observation, a stop control
/// or protocol traffic.
pub(crate) fn is_work(request: &Value) -> bool {
    request["method"] == "tools/call" && !is_control_tool(&request["params"])
}

fn is_control_tool(params: &Value) -> bool {
    let action = params["arguments"]["action"].as_str();
    match params["name"].as_str() {
        Some("status") => true,
        Some("job_read") => matches!(action, Some("get" | "list")),
        Some("cad_build_read" | "slice_read") => action == Some("status"),
        Some("job" | "cad_build" | "slice") => action == Some("cancel"),
        Some("printer") => action == Some("status"),
        Some("print") => matches!(action, Some("record_status" | "cancel" | "pause" | "stop")),
        Some("artifact_read") => action == Some("transfer_status"),
        _ => false,
    }
}

/// Keep a second owner until response data finishes or the client disconnects.
/// The tool task retains its owner through effects after a disconnected stream.
pub(crate) fn retain_response(response: Response, permit: WorkPermit) -> Response {
    let (parts, body) = response.into_parts();
    let stream = futures_util::stream::unfold(
        (body.into_data_stream(), permit),
        |(mut stream, permit)| async move { stream.next().await.map(|frame| (frame, (stream, permit))) },
    );
    Response::from_parts(parts, Body::from_stream(stream))
}

impl WorkPermit {
    pub(crate) fn retained(&self) -> Self {
        Self(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, action: &str) -> Value {
        json!({"method": "tools/call", "params": {"name": name, "arguments": {"action": action}}})
    }

    #[test]
    fn only_tool_work_is_counted_and_a_refusal_says_why() {
        let cancel = CancellationToken::new();
        let admission = Admission::new(cancel.clone(), 1);
        let held = admission.work().unwrap();
        assert!(admission.work().is_none());
        assert!(
            admission
                .refusal()
                .contains("PRINTABLE_MAX_CONCURRENT_CALLS")
        );
        drop(held);
        cancel.cancel();
        assert!(admission.work().is_none());
        assert!(admission.refusal().contains("shutting down"));
        for (name, action, work) in [
            ("status", "", false),
            ("job_read", "get", false),
            ("job_read", "list", false),
            ("job", "cancel", false),
            ("cad_build_read", "status", false),
            ("cad_build", "cancel", false),
            ("slice_read", "status", false),
            ("slice", "cancel", false),
            ("print", "record_status", false),
            ("print", "cancel", false),
            ("print", "pause", false),
            ("print", "stop", false),
            ("printer", "status", false),
            ("artifact_read", "transfer_status", false),
            ("cad_build", "model", true),
            ("slice", "prepare", true),
            ("print", "start", true),
            ("print", "clear_plate", true),
            ("print", "resume", true),
            ("blender_execute", "", true),
            ("artifact", "upload_begin", true),
            ("artifact", "upload_chunk", true),
            ("artifact", "upload_commit", true),
        ] {
            assert_eq!(is_work(&call(name, action)), work, "{name}.{action}");
        }
        assert!(!is_work(&json!({"method": "subscriptions/listen"})));
    }
}
