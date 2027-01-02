//! Tool-layer errors.
//!
//! One `thiserror` enum with a machine-readable `.code()` (house style),
//! delegating to the sibling crates' own codes. A tool error is rendered into a
//! recoverable MCP result (`is_error`), not a JSON-RPC error, so the agent can
//! read the code and message and adjust.

/// An error from a tool invocation.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("CAD build failed: {0}")]
    Cad(String),
    /// The arguments failed to deserialize into the tool's typed parameters.
    #[error("invalid arguments: {0}")]
    Validation(String),
    /// Native slice preparation, lifecycle or toolpath review failed.
    #[error("{0}")]
    Slice(String),
    /// The worker explicitly declined a request, so its outcome is known.
    #[error("{0}")]
    SliceRejected(String),
    #[error("native Orca capture is unavailable: {0}")]
    NativeCaptureUnavailable(String),
    /// A typed printer service failure; mutation uncertainty must not be retried blindly.
    #[error(transparent)]
    Printer(#[from] bambuddy_api::ApiError),
    /// `data_base64` was not valid base64.
    #[error("data_base64 is not valid base64: {0}")]
    InvalidBase64(base64::DecodeError),
    /// A single request's decoded payload exceeds the per-request limit. Large
    /// artifacts must use the chunked upload tools instead of one buffered body.
    #[error(
        "request payload exceeds {0} bytes; upload larger artifacts with write_begin/write_chunk/write_commit"
    )]
    PayloadTooLarge(usize),
    /// The `upload_id` names no open upload (never begun, already committed, or
    /// reclaimed after its idle timeout).
    #[error("no such upload: unknown or expired upload_id")]
    UploadNotFound,
    /// Every staging slot is in use.
    #[error(
        "{0} uploads are already staged, the limit set by PRINTABLE_FILE_UPLOAD_MAX_STAGED; finish or cancel one"
    )]
    TooManyUploads(usize),
    #[error("{message}")]
    FileUpload { code: &'static str, message: String },
    #[error("{source}")]
    FileIngest {
        source: Box<ToolError>,
        publication_attempted: Option<bool>,
    },
    /// A filesystem error staging or committing an upload.
    #[error("upload io error: {0}")]
    Io(#[from] std::io::Error),
    /// Serializing a tool response failed (effectively unreachable for our
    /// types; carried rather than panicked).
    #[error("serialization failed: {0}")]
    Serde(#[from] serde_json::Error),
    /// A confined-workspace error (surfaces the workspace's own message/code).
    #[error(transparent)]
    Workspace(#[from] printable_workspace::WsError),
    /// A Blender bridge error (surfaces the client's own message/code).
    #[error(transparent)]
    Blender(#[from] printable_blender::BlenderError),
    /// A mesh decoding or geometry-analysis error.
    #[error(transparent)]
    Geometry(#[from] printable_geom::GeometryError),
    /// Confined OpenSCAD source validation or import snapshotting failed.
    #[error(transparent)]
    ScadGate(#[from] printable_scad::GateError),
    /// OpenSCAD process execution failed.
    #[error(transparent)]
    Scad(#[from] printable_scad::ScadError),
    /// The isolated exact-geometry worker failed or returned a domain error.
    #[error("geometry worker failed: {message}")]
    GeometryWorker { code: &'static str, message: String },
    /// Durable render-job admission, lookup, persistence, or worker failure.
    #[error("{0}")]
    Job(String),
    /// Photo reconstruction was refused or failed in the reconstruction worker.
    #[error("reconstruction failed: {message}")]
    Reconstruction { code: &'static str, message: String },
    /// A public model site refused or failed a request.
    #[error(transparent)]
    Library(#[from] model_library::LibraryError),
    /// A library download failed; any files it already saved are named.
    #[error("library download incomplete: {0}")]
    LibraryIncomplete(String),
    /// MakerWorld needs a code from the user to finish signing in; the
    /// message says which code and how to submit it.
    #[error("{0}")]
    LibrarySignInRequired(String),
    /// The derived project search index could not be opened, read or written.
    #[error("project search index: {0}")]
    ProjectIndex(String),
}

impl From<rusqlite::Error> for ToolError {
    fn from(error: rusqlite::Error) -> Self {
        ToolError::ProjectIndex(error.to_string())
    }
}

impl ToolError {
    /// A stable machine-readable code for the error envelope.
    pub fn code(&self) -> &'static str {
        match self {
            ToolError::Cad(_) => "cad_build",
            ToolError::Validation(_) => "validation",
            ToolError::Slice(_) | ToolError::SliceRejected(_) => "slice",
            ToolError::NativeCaptureUnavailable(_) => "native_capture_unavailable",
            ToolError::Printer(bambuddy_api::ApiError::AmbiguousOutcome(_)) => {
                "printer_outcome_unknown"
            }
            ToolError::Printer(bambuddy_api::ApiError::Rejected(_)) => "printer_rejected",
            ToolError::Printer(_) => "printer",
            ToolError::InvalidBase64(_) => "invalid_base64",
            ToolError::PayloadTooLarge(_) => "payload_too_large",
            ToolError::UploadNotFound => "upload_not_found",
            ToolError::TooManyUploads(_) => "too_many_uploads",
            ToolError::FileUpload { code, .. } => code,
            ToolError::FileIngest { source, .. } => source.code(),
            ToolError::Io(_) => "io",
            ToolError::Serde(_) => "serde",
            ToolError::Workspace(e) => e.code(),
            ToolError::Blender(e) => e.code(),
            ToolError::Geometry(e) => e.code(),
            ToolError::ScadGate(e) => e.code(),
            ToolError::Scad(e) => e.code(),
            ToolError::GeometryWorker { code, .. } => code,
            ToolError::Job(message) if message == "render job not found" => "job_not_found",
            ToolError::Job(message) if message.starts_with("render job queue is full") => {
                "job_queue_full"
            }
            ToolError::Job(_) => "job",
            ToolError::Reconstruction { code, .. } => code,
            ToolError::Library(error) => library_code(error),
            ToolError::LibraryIncomplete(_) => "library_incomplete",
            ToolError::LibrarySignInRequired(_) => "library_sign_in_required",
            ToolError::ProjectIndex(_) => "project_index",
        }
    }
}

fn library_code(error: &model_library::LibraryError) -> &'static str {
    use model_library::LibraryError;
    match error {
        LibraryError::InvalidConfiguration(_) => "library_configuration",
        LibraryError::InvalidRequest(_) => "validation",
        LibraryError::CredentialsRequired { .. } => "library_credentials_required",
        LibraryError::Authentication { .. } => "library_authentication",
        LibraryError::Forbidden { .. } => "library_forbidden",
        LibraryError::NotFound { .. } => "library_not_found",
        LibraryError::Challenged { .. } => "library_challenged",
        LibraryError::RateLimited { .. } => "library_rate_limited",
        LibraryError::Unavailable { .. } | LibraryError::Interrupted { .. } => {
            "library_unavailable"
        }
        LibraryError::IncompatibleResponse { .. }
        | LibraryError::UnexpectedReply { .. }
        | LibraryError::RequestRejected { .. }
        | LibraryError::ResponseTooLarge { .. } => "library_incompatible",
        LibraryError::FileTooLarge { .. } => "library_file_too_large",
        LibraryError::DisallowedHost { .. } => "library_disallowed_host",
        LibraryError::SignInRejected { .. } | LibraryError::SignInCodeExpired { .. } => {
            "library_sign_in_rejected"
        }
    }
}
