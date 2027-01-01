//! Admission follows retained work and response streams rather than HTTP headers.

use std::sync::Arc;

use axum::{
    body::{Body, Bytes},
    http::StatusCode,
    response::Response,
};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// Request memory is counted in these units. A body that fits in one is not
/// counted, so stop and status calls never wait for memory.
const MEMORY_UNIT: usize = 64 * 1024;

#[derive(Clone)]
pub(crate) struct WorkPermit(Arc<OwnedSemaphorePermit>);

#[derive(Clone)]
pub(crate) struct Admission {
    cancel: CancellationToken,
    capacity: usize,
    work: Arc<Semaphore>,
    memory_units: usize,
    memory: Arc<Semaphore>,
}

impl Admission {
    /// `capacity` is the number of tool calls running or waiting at once, and
    /// `memory_mib` the memory all larger request bodies may use together.
    pub(crate) fn new(cancel: CancellationToken, capacity: usize, memory_mib: usize) -> Self {
        let memory_units = memory_mib
            .saturating_mul(1024 * 1024 / MEMORY_UNIT)
            .min(Semaphore::MAX_PERMITS);
        Self {
            cancel,
            capacity,
            work: Arc::new(Semaphore::new(capacity)),
            memory_units,
            memory: Arc::new(Semaphore::new(memory_units)),
        }
    }

    pub(crate) fn work(&self) -> Option<WorkPermit> {
        if self.cancel.is_cancelled() {
            return None;
        }
        let permit = self.work.clone().try_acquire_owned().ok()?;
        Some(WorkPermit(Arc::new(permit)))
    }

    /// Read a request body of at most `max` bytes. A larger than small body
    /// waits for free request memory, which it uses until the permit drops.
    pub(crate) async fn read_body(
        &self,
        body: Body,
        declared: Option<usize>,
        max: usize,
    ) -> Result<(Bytes, Option<OwnedSemaphorePermit>), (StatusCode, String)> {
        let mut stream = body.into_data_stream();
        let mut bytes = Vec::new();
        let mut room = MEMORY_UNIT;
        let mut permit = None;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                let reason = format!("the request body could not be read: {error}");
                (StatusCode::BAD_REQUEST, reason)
            })?;
            let size = bytes.len().saturating_add(chunk.len());
            if size > max {
                let reason = format!("request body exceeds the MCP limit of {max} bytes");
                return Err((StatusCode::PAYLOAD_TOO_LARGE, reason));
            }
            if size > room && permit.is_none() {
                let units = declared
                    .map_or(max, |declared| declared.clamp(size, max))
                    .div_ceil(MEMORY_UNIT)
                    .min(self.memory_units);
                room = units * MEMORY_UNIT;
                let units = u32::try_from(units).unwrap_or(u32::MAX);
                // The semaphore is never closed.
                permit = self.memory.clone().acquire_many_owned(units).await.ok();
            }
            if size > room {
                let reason = format!(
                    "this request body alone is larger than all request memory ({room} bytes); raise PRINTABLE_REQUEST_MEMORY_MIB"
                );
                return Err((StatusCode::PAYLOAD_TOO_LARGE, reason));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((bytes.into(), permit))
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

    #[tokio::test]
    async fn large_bodies_wait_for_request_memory_and_small_ones_do_not() {
        const MIB: usize = 1024 * 1024;
        let admission = Admission::new(CancellationToken::new(), 1, 1);
        let read = |size: usize, declared| {
            admission.read_body(Body::from(vec![b'x'; size]), declared, 2 * MIB)
        };
        let (_, held) = read(MIB, Some(MIB)).await.unwrap();
        assert!(held.is_some());
        let (small, none) = read(MEMORY_UNIT, None).await.unwrap();
        assert_eq!(small.len(), MEMORY_UNIT);
        assert!(none.is_none());
        let mut waiting = Box::pin(read(MIB / 2, None));
        let wait = std::time::Duration::from_millis(50);
        assert!(tokio::time::timeout(wait, &mut waiting).await.is_err());
        drop(held);
        assert_eq!(waiting.await.unwrap().0.len(), MIB / 2);
        for declared in [None, Some(MIB + 1)] {
            let (status, reason) = read(MIB + 1, declared).await.unwrap_err();
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
            assert!(reason.contains("PRINTABLE_REQUEST_MEMORY_MIB"), "{reason}");
        }
        let (_, reason) = read(2 * MIB + 1, None).await.unwrap_err();
        assert!(reason.contains("the MCP limit"), "{reason}");
        // Refused bodies give their memory back.
        assert!(read(MIB, None).await.is_ok());
    }

    #[test]
    fn only_tool_work_is_counted_and_a_refusal_says_why() {
        let cancel = CancellationToken::new();
        let admission = Admission::new(cancel.clone(), 1, 1);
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
