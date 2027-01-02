//! The Printable MCP request handler (house `ServerHandler` style).
//!
//! Tool dispatch is table-driven ([`crate::tools`]); the
//! `list_tools_payload`/`invoke_tool` shims are public and `RequestContext`-free
//! so tests can drive them directly. Resources are served from
//! [`crate::resources`].

mod draft;
use std::borrow::Cow;
use std::sync::Arc;

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, CustomRequest,
        CustomResult, Implementation, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
        ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
        Resource, ResourceContents, ServerCapabilities, ServerConfig, SubscriptionFilter, Tool,
    },
    service::{RequestContext, SubscriptionContext},
};
use serde_json::{Map, Value};

use printable_blender::BlenderClient;
use printable_scad::ScadRunner;
use printable_workspace::Workspace;

use crate::{
    config::Settings,
    error::ToolError,
    file_ingest::{
        AuthorizeUploadParams, INGEST_TOOL, IncomingFiles, IngestParams, TransferStatusParams,
    },
    file_transfer::{
        AuthorizeDownloadParams, PUBLISH_TOOL, PublishParams, PublishedFiles,
        client_supports_http_transfer,
    },
    health::{ReadinessChecks, ReadinessResponse, ReadinessWork, SERVER_NAME},
    jobs::JobRegistry,
    resources, tools,
    upload::UploadRegistry,
};

const SERVER_INSTRUCTIONS: &str = "Printable provides workflow tools for Blender, OpenSCAD, and CadQuery modeling, native observation, manufacturing evidence, rendering, and confined artifacts. Combined tools select an action and typed params. Use inspect for bounded state, blender_execute for general Python, and view for visual feedback. Checkpoint before risky edits; use expected_scene to reject stale state. Never retry a mutation after an uncertain timeout: wait for healthy status, then inspect or restore. Use immutable checkpoints and job for long rendering; poll compact progress and request detail only for full evidence. Uploads and file publication belong to artifact. Paths are workspace-relative; large data belongs in artifacts. Images do not certify dimensions, wall thickness, or motion clearance. Report conclusions as measured, partly supported, or inferred; unmeasured is not passed; say not done when an agreed target is unmet. Read printable://modeling/blender-v1, printable://design/product-v1, and printable://render/product-v1 for task-specific guidance. Use skill.list and skill.get for bundled client-run skills; prepare-fdm-print guides uploaded-model slicing, profile selection, orientation, strength, fit, finish and actual toolpath review; inspect-printer-camera delegates snapshot assessment and keeps control with the parent; image-to-mold guides calibrated relief maps, mold geometry and validation. Load prepare-fdm-print before choosing slicing settings. Preparing files does not start a printer.";

const SUPPORTED_PROTOCOL_VERSIONS: &[ProtocolVersion] = &[
    ProtocolVersion::V_2024_11_05,
    ProtocolVersion::V_2025_03_26,
    ProtocolVersion::V_2025_06_18,
    ProtocolVersion::V_2025_11_25,
    ProtocolVersion::V_2026_07_28,
];

/// The MCP request handler. The backend handles are `Arc`-shared so the server
/// stays `Clone` (the transport builds one per session); the underlying
/// `Workspace` and `BlenderClient` are not themselves `Clone`.
#[derive(Clone)]
pub struct PrintableServer {
    agw: bool,
    workspace: Arc<Workspace>,
    /// Chunked-upload registry, shared across sessions so its concurrency and
    /// size bounds protect the whole process (see [`crate::upload`]).
    uploads: Arc<UploadRegistry>,
    blender: Arc<BlenderClient>,
    settings: Arc<Settings>,
    scad: Arc<ScadRunner>,
    jobs: Arc<JobRegistry>,
    published_files: Arc<PublishedFiles>,
    incoming_files: Arc<IncomingFiles>,
}

impl PrintableServer {
    pub fn new(
        workspace: Arc<Workspace>,
        blender: Arc<BlenderClient>,
        settings: Arc<Settings>,
    ) -> Self {
        let scad = Arc::new(
            ScadRunner::discover(settings.openscad_bin.clone(), settings.scad_concurrency)
                .with_log_bytes(crate::limits::limits().tool_log_bytes),
        );
        let worker = settings.render_worker_host.as_ref().map(|host| {
            Arc::new(BlenderClient::new(
                host.clone(),
                settings.render_worker_port,
                crate::limits::blender_options(),
            ))
        });
        let jobs = Arc::new(JobRegistry::new_with_render_worker(
            Arc::clone(&workspace),
            Arc::clone(&blender),
            settings.ffmpeg_bin.clone(),
            settings.render_job_queue_depth,
            settings.geometry_worker_bin.clone(),
            settings.geometry_worker_memory_bytes,
            worker,
        ));
        settings.project_index.set_renderer(&jobs);
        Self {
            agw: false,
            published_files: Arc::new(PublishedFiles::new(Arc::clone(&workspace))),
            incoming_files: Arc::new(IncomingFiles::with_capacity(
                Arc::clone(&workspace),
                settings.file_upload_max_bytes,
                settings.file_upload_max_staged,
            )),
            workspace,
            uploads: Arc::new(UploadRegistry::new()),
            blender,
            settings,
            scad,
            jobs,
        }
    }

    pub(crate) fn with_gateway(mut self, agw: bool) -> Self {
        self.agw = agw;
        self
    }

    pub(crate) fn incoming_files(&self) -> Arc<IncomingFiles> {
        Arc::clone(&self.incoming_files)
    }

    pub(crate) fn published_files(&self) -> Arc<PublishedFiles> {
        Arc::clone(&self.published_files)
    }

    /// A tool for `tools/list`. Only a tool with a single operation carries
    /// an output schema there: a union over every action of a combined tool
    /// is large and says little about any one call. Each action's output
    /// contract is in `printable://contracts/{tool}/{action}`.
    fn to_rmcp_tool(meta: &tools::ToolDef) -> Tool {
        let schema = (meta.schema)();
        let single_operation = resources::contracts::actions(&schema).is_empty();
        let tool = Tool::new(
            Cow::Borrowed(meta.name),
            Cow::Borrowed(meta.description),
            schema,
        )
        .annotate((meta.annotations)());
        if single_operation && tools::workflows::lookup(meta.name).is_some() {
            tool.with_raw_output_schema(tools::output::schema(meta.name))
        } else {
            tool
        }
    }

    /// Build the `ListToolsResult`. Kept out of the `ServerHandler` impl so tests
    /// can drive it without a `RequestContext`.
    pub fn list_tools_payload(&self) -> ListToolsResult {
        self.workflow_tools_payload()
    }

    pub fn workflow_tools_payload(&self) -> ListToolsResult {
        ListToolsResult::with_all_items(
            tools::workflows::advertised(self.availability())
                .map(Self::to_rmcp_tool)
                .collect(),
        )
    }

    fn availability(&self) -> tools::workflows::Availability {
        let flame = self
            .settings
            .flame
            .as_ref()
            .filter(|library| library.is_available());
        tools::workflows::Availability {
            head: flame.is_some(),
            reconstruct: flame.is_some_and(|library| library.reconstruction_variant().is_some())
                && self
                    .settings
                    .recon
                    .as_ref()
                    .is_some_and(|recon| recon.can_reconstruct()),
            depth: self
                .settings
                .recon
                .as_ref()
                .is_some_and(|recon| recon.can_estimate_depth()),
            object: self
                .settings
                .recon
                .as_ref()
                .is_some_and(|recon| recon.can_generate_objects()),
            analyze: self
                .settings
                .recon
                .as_ref()
                .is_some_and(|recon| recon.can_analyze()),
            image_to_3d: self
                .settings
                .recon
                .as_ref()
                .is_some_and(|client| client.can_plan_image()),
            photo_jobs: self
                .settings
                .recon
                .as_ref()
                .map_or(crate::recon::PhotoJobHistory::NotConfigured, |recon| {
                    recon.photo_job_history()
                }),
            library: self.settings.library.is_some(),
        }
    }

    /// Resolve a tool name and dispatch. An unknown name is a JSON-RPC
    /// method-not-found; a tool-level failure is a successful result flagged
    /// `is_error` carrying a machine code + message.
    pub async fn invoke_tool(
        &self,
        params: CallToolRequestParams,
    ) -> Result<CallToolResult, McpError> {
        self.invoke_with_subject(params, None).await
    }

    async fn invoke_with_subject(
        &self,
        params: CallToolRequestParams,
        subject: Option<&str>,
    ) -> Result<CallToolResult, McpError> {
        let Some(advertised) =
            tools::workflows::advertised(self.availability()).find(|tool| tool.name == params.name)
        else {
            return Err(McpError::method_not_found::<
                rmcp::model::CallToolRequestMethod,
            >());
        };
        let args = params
            .arguments
            .map(Value::Object)
            .unwrap_or(Value::Object(Map::new()));
        if let Err(error) =
            tools::workflows::refuse_unserved(advertised.name, self.availability(), &args)
        {
            return Ok(error_result(&params.name, &error));
        }

        let ingest_requested = params.name == "artifact"
            && args.get("action").and_then(Value::as_str) == Some("ingest");
        let (operation, args, projection) = match tools::workflows::resolve(&params.name, args) {
            Ok(call) => (call.name, call.arguments, call.response),
            Err(error) if ingest_requested => {
                return Ok(error_result(
                    &params.name,
                    &crate::file_ingest::ingest_error(error, Some(false)),
                ));
            }
            Err(error) => return Ok(error_result(&params.name, &error)),
        };

        if self.agw
            && matches!(
                operation,
                INGEST_TOOL
                    | PUBLISH_TOOL
                    | "printable_workspace_transfer_status"
                    | "printable_workspace_write_begin"
                    | "printable_workspace_write_chunk"
                    | "printable_workspace_write_commit"
            )
        {
            return Ok(error_result(
                &params.name,
                &ToolError::Validation("use the S3 artifact actions on this route".into()),
            ));
        }

        if operation == "printable_skill" {
            let result = serde_json::from_value(args)
                .map_err(|error| ToolError::Validation(error.to_string()))
                .and_then(resources::skills::dispatch);
            return Ok(match result {
                Ok(value) => {
                    let mut result =
                        CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                    result.structured_content = Some(value);
                    result
                }
                Err(error) => error_result(&params.name, &error),
            });
        }

        if operation.starts_with("s3_")
            || operation == INGEST_TOOL
            || operation == "printable_workspace_transfer_status"
        {
            let result: Result<Value, ToolError> = async {
                if operation.starts_with("s3_") {
                    let storage = self.settings.s3.as_ref().ok_or_else(|| {
                        ToolError::Validation("S3 transfers are not configured".into())
                    })?;
                    let scoped;
                    let storage = if self.agw {
                        scoped = storage.for_subject(subject.ok_or_else(|| {
                            ToolError::Validation("missing gateway subject".into())
                        })?);
                        &scoped
                    } else {
                        storage.as_ref()
                    };
                    return storage
                        .dispatch(
                            operation,
                            args,
                            &self.workspace,
                            &self.incoming_files,
                            self.settings.file_upload_max_bytes,
                        )
                        .await;
                }
                if operation == INGEST_TOOL {
                    let request: IngestParams = serde_json::from_value(args).map_err(|e| {
                        crate::file_ingest::ingest_error(
                            ToolError::Validation(e.to_string()),
                            Some(false),
                        )
                    })?;
                    Ok(
                        serde_json::to_value(self.incoming_files.ingest(request).await?)
                            .expect("artifact serializes"),
                    )
                } else {
                    let request: TransferStatusParams = serde_json::from_value(args)
                        .map_err(|e| ToolError::Validation(e.to_string()))?;
                    self.incoming_files.status(&request.uri).await
                }
            }
            .await;
            return Ok(match result {
                Ok(value) => {
                    if self.agw && matches!(operation, "s3_prepare_upload" | "s3_prepare_download")
                    {
                        let key = if operation == "s3_prepare_upload" {
                            "upload"
                        } else {
                            "download"
                        };
                        let mut result =
                            CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                        result.meta = Some(rmcp::model::MetaObject(Map::from_iter([(
                            "transfer".into(),
                            value[key].clone(),
                        )])));
                        result.structured_content = Some(value);
                        return Ok(result);
                    }
                    let text = match operation {
                        "s3_prepare_upload" | "s3_prepare_download" => {
                            "Temporary S3 transfer details are in structuredContent.".to_owned()
                        }
                        _ => value.to_string(),
                    };
                    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
                    result.structured_content = Some(value);
                    result
                }
                Err(error) => error_result(&params.name, &error),
            });
        }

        if operation == "printable_slice" {
            let result: Result<Value, ToolError> = async {
                let mut request = serde_json::from_value(args)
                    .map_err(|error| ToolError::Validation(error.to_string()))?;
                crate::printers::fill_loaded_nozzles(
                    self.settings.printers.as_deref(),
                    &mut request,
                )
                .await?;
                crate::slicing::forward(self.settings.slicer_endpoint.as_deref(), request).await
            }
            .await;
            return Ok(match result {
                Ok(value) => {
                    let mut result =
                        CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                    result.structured_content = Some(value);
                    result
                }
                Err(error) => error_result(&params.name, &error),
            });
        }

        if operation == "printable_printer" || operation == "printable_print" {
            let result: Result<Value, ToolError> = async {
                let service = self.settings.printers.as_ref().ok_or_else(|| {
                    ToolError::Validation("printer integration is not configured".into())
                })?;
                if operation == "printable_printer" {
                    service
                        .observe(
                            serde_json::from_value(args)
                                .map_err(|error| ToolError::Validation(error.to_string()))?,
                            &self.workspace,
                        )
                        .await
                } else {
                    service
                        .control(
                            serde_json::from_value(args)
                                .map_err(|error| ToolError::Validation(error.to_string()))?,
                            &self.workspace,
                        )
                        .await
                }
            }
            .await;
            return Ok(match result {
                Ok(value) => {
                    let mut result =
                        CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                    result.structured_content = Some(value);
                    result
                }
                Err(error) => error_result(&params.name, &error),
            });
        }

        if operation == "printable_library" {
            let result = match (self.settings.library.as_ref(), serde_json::from_value(args)) {
                (Some(library), Ok(request)) => {
                    library
                        .dispatch(
                            request,
                            &self.workspace,
                            self.settings.file_upload_max_bytes,
                        )
                        .await
                }
                (None, _) => Err(ToolError::Validation(
                    "the model library is not configured".into(),
                )),
                (_, Err(error)) => Err(ToolError::Validation(error.to_string())),
            };
            return Ok(match result {
                Ok(value) => {
                    let mut result =
                        CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                    result.structured_content = Some(value);
                    result
                }
                Err(error) => error_result(&params.name, &error),
            });
        }

        if operation == "printable_collection" {
            let workspace = Arc::clone(&self.workspace);
            let result = tokio::task::spawn_blocking(move || {
                let request = serde_json::from_value(args)
                    .map_err(|error| ToolError::Validation(error.to_string()))?;
                crate::projects::collections::dispatch(&workspace, request)
            })
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
            return Ok(match result {
                Ok(value) => {
                    let mut result =
                        CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                    result.structured_content = Some(value);
                    result
                }
                Err(error) => error_result(&params.name, &error),
            });
        }

        if operation == "printable_project" {
            let workspace = Arc::clone(&self.workspace);
            let result = tokio::task::spawn_blocking(move || {
                let request = serde_json::from_value(args)
                    .map_err(|error| ToolError::Validation(error.to_string()))?;
                crate::projects::dispatch(&workspace, request)
            })
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
            return Ok(match result {
                Ok(value) => {
                    let mut result =
                        CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                    result.structured_content = Some(value);
                    result
                }
                Err(error) => error_result(&params.name, &error),
            });
        }

        if operation == "printable_cad_build" {
            let result = match serde_json::from_value(args) {
                Ok(request) => {
                    crate::cad::forward(
                        &self.workspace,
                        self.settings.cad_endpoint.as_deref(),
                        request,
                    )
                    .await
                }
                Err(error) => Err(ToolError::Validation(error.to_string())),
            };
            return Ok(match result {
                Ok(value) => {
                    let mut result =
                        CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                    result.structured_content = Some(value);
                    result
                }
                Err(error) => error_result(&params.name, &error),
            });
        }

        if operation == PUBLISH_TOOL {
            let publish: PublishParams = match serde_json::from_value(args) {
                Ok(params) => params,
                Err(error) => {
                    return Ok(error_result(
                        &params.name,
                        &ToolError::Validation(error.to_string()),
                    ));
                }
            };
            return match self.published_files.publish(publish).await {
                Ok(file) => {
                    let value = serde_json::json!({ "file": file });
                    let mut result =
                        CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                    result.structured_content = Some(value);
                    Ok(result)
                }
                Err(error) => Ok(error_result(&params.name, &error)),
            };
        }

        match tools::dispatch_with_content(
            &self.workspace,
            &self.uploads,
            &self.blender,
            &self.settings,
            (&self.scad, Some(&self.jobs)),
            operation,
            args,
        )
        .await
        {
            Ok(output) => {
                let (value, image) = if operation == "printable_render_preview" {
                    match tools::prepare_inline_png_content(
                        Arc::clone(&self.workspace),
                        output.value,
                    )
                    .await
                    {
                        Ok(prepared) => prepared,
                        Err(err) => return Ok(error_result(&params.name, &err)),
                    }
                } else {
                    (output.value, output.inline_png_base64)
                };
                let mut value = value;
                if operation == "printable_status" {
                    value["workspace"]["file_upload"] = self.incoming_files.capabilities();
                }
                let value = projection.apply(value);
                let mut content = vec![ContentBlock::text(value.to_string())];
                if let Some(data_base64) = image {
                    content.push(ContentBlock::image(data_base64, "image/png"));
                }
                let mut result = CallToolResult::success(content);
                result.structured_content = Some(value);
                Ok(result)
            }
            Err(err) => Ok(error_result(&params.name, &err)),
        }
    }

    pub(crate) async fn readiness(&self) -> ReadinessResponse {
        let blender_probe = self.blender.try_send_value(
            "bridge_status",
            printable_blender::Params::new(),
            printable_blender::Deadline::new(std::time::Duration::from_secs(5)),
        );
        let jobs = self.jobs.health();
        let openscad = self.scad.ready();
        let (blender_probe, jobs, openscad, cad, slicer) = tokio::join!(
            blender_probe,
            jobs,
            openscad,
            crate::worker_health::probe(
                self.settings.cad_endpoint.as_deref(),
                crate::worker_health::NativeEngine::CadQuery
            ),
            crate::worker_health::probe(
                self.settings.slicer_endpoint.as_deref(),
                crate::worker_health::NativeEngine::OrcaSlicer
            ),
        );
        let readiness = aggregate_readiness(
            blender_probe
                .map(|answer| answer.is_none())
                .map_err(|error| error.to_string()),
            self.workspace.ready().map_err(|error| error.to_string()),
            openscad,
            &jobs,
            [cad, slicer],
        );
        for (dependency, cause) in &readiness.causes {
            tracing::warn!(dependency, cause, "a dependency is not ready");
        }
        readiness
    }
}

/// `blender` says whether Blender is busy. A dependency that cannot be used
/// is given by its cause.
fn aggregate_readiness(
    blender: Result<bool, String>,
    workspace: Result<(), String>,
    openscad: Result<(), String>,
    jobs: &Value,
    [cad, slicer]: [crate::worker_health::WorkerReadiness; 2],
) -> ReadinessResponse {
    let ffmpeg = jobs["encoder"]["available"].as_bool().unwrap_or(false);
    let render_worker = jobs["worker"]["available"].as_bool().unwrap_or(false);
    let durable_recovery = jobs["recovery_integrity"]["status"].as_str() == Some("ok");
    let queued = jobs["queued"].as_u64().unwrap_or(0) > 0;
    let running = jobs["running"].as_u64().unwrap_or(0) > 0;
    let checks = ReadinessChecks {
        blender: blender.is_ok(),
        render_worker,
        workspace: workspace.is_ok(),
        openscad: openscad.is_ok(),
        ffmpeg,
        durable_recovery,
        cad: cad.state,
        slicer: slicer.state,
    };
    let work = ReadinessWork {
        queued,
        running: running || blender == Ok(true),
    };
    let causes = [
        ("blender", blender.err()),
        (
            "render_worker",
            (!render_worker).then(|| jobs["worker"].to_string()),
        ),
        ("workspace", workspace.err()),
        ("openscad", openscad.err()),
        ("ffmpeg", (!ffmpeg).then(|| jobs["encoder"].to_string())),
        (
            "durable_recovery",
            (!durable_recovery).then(|| jobs["recovery_integrity"].to_string()),
        ),
        ("cad", cad.error),
        ("slicer", slicer.error),
    ]
    .into_iter()
    .filter_map(|(dependency, cause)| Some((dependency, cause?)))
    .collect();
    ReadinessResponse::new(checks, work, causes)
}

impl ServerHandler for PrintableServer {
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_PROTOCOL_VERSIONS)
    }

    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        let capabilities = ServerCapabilities::builder().enable_tools();
        let capabilities = if resources::RESOURCES.is_empty() {
            capabilities.build()
        } else {
            capabilities.enable_resources().build()
        };
        info.capabilities = capabilities;
        // `from_build_env` captures rmcp's own package identity (name and
        // version), so override both: the client must see `printable_blender` at
        // this server's crate version, not the transport dependency's.
        info.server_info = Implementation::from_build_env();
        info.server_info.name = SERVER_NAME.to_string();
        info.server_info.version = env!("CARGO_PKG_VERSION").to_string();
        info.instructions = Some(SERVER_INSTRUCTIONS.to_string());
        info
    }

    /// The advertised tools never change while the server runs, so no
    /// notification types are supported; a subscription is acknowledged with
    /// an empty filter and stays open until the client ends it.
    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(requested.intersection(&SubscriptionFilter::new()))
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), McpError> {
        context.cancelled().await;
        Ok(())
    }

    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::DiscoverResult, McpError> {
        let mut info = self.get_info();
        if self.agw {
            info.capabilities
                .extensions
                .get_or_insert_with(Default::default)
                .insert(
                    draft::FILES.to_string(),
                    [("upload".to_string(), serde_json::json!({}))]
                        .into_iter()
                        .collect(),
                );
        }
        Ok(rmcp::model::DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            info,
        ))
    }
    async fn list_tools(
        &self,
        _params: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut tools = self.list_tools_payload().tools;
        if self.agw
            && draft::supports(&context.meta, "upload")
            && let Some(tool) = tools.iter_mut().find(|t| t.name == "artifact")
        {
            draft::adapt(Arc::make_mut(&mut tool.input_schema));
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        params: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let permit = ctx
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<crate::admission::WorkPermit>())
            .map(crate::admission::WorkPermit::retained);
        let server = self.clone();
        let subject = if self.agw {
            let value = ctx
                .extensions
                .get::<axum::http::request::Parts>()
                .and_then(|parts| crate::server::subject(&parts.headers))
                .ok_or_else(|| McpError::invalid_request("missing gateway subject", None))?;
            Some(value.to_owned())
        } else {
            None
        };
        let cancellation = ctx.ct.clone();
        // Disconnecting does not undo a delivered effect. This owned task keeps
        // admission and arguments until dispatch reaches its completion boundary.
        // Work that checks for cancellation, such as geometry analysis, stops
        // before its effect once the client cancels the call.
        tokio::spawn(tools::REQUEST_CANCELLATION.scope(cancellation, async move {
            let _permit = permit;
            let mut params = params;
            let mut upload = None;
            let mut download = false;
            if let Some(owner) = subject.as_deref()
                && params.name == "artifact"
                && let Some(args) = params.arguments.as_mut()
            {
                let action = args.get("action").and_then(Value::as_str);
                download =
                    action == Some("prepare_download") && draft::supports(&ctx.meta, "download");
                if action == Some("prepare_upload") && draft::supports(&ctx.meta, "upload") {
                    if args.len() != 2 {
                        return Err(draft::invalid("only `action` and `params` are accepted"));
                    }
                    let body = args
                        .get_mut("params")
                        .ok_or_else(|| draft::invalid("`params` is missing"))?;
                    let file = draft::Upload::parse(owner, body)?;
                    if let Some(state) = params.request_state.take() {
                        let reference = file.resume(&state)?;
                        let storage = server
                            .settings
                            .s3
                            .as_ref()
                            .ok_or_else(|| draft::invalid("file storage is not configured"))?
                            .for_subject(owner);
                        if let Err(error) = storage.confirm(&reference).await {
                            return Ok(error_result(&params.name, &error).into());
                        }
                        return Ok(CallToolResult::structured(
                            serde_json::json!({"file":reference}),
                        )
                        .into());
                    }
                    *body = file.args.clone();
                    upload = Some(file);
                }
            }
            if params.request_state.is_some() {
                return Err(draft::invalid(
                    "a request state is only accepted when a file upload continues",
                ));
            }
            // Estimate expiry conservatively from before signing.
            let started = std::time::SystemTime::now();
            let result = server
                .invoke_with_subject(params, subject.as_deref())
                .await?;
            if result.is_error != Some(true)
                && let Some(value) = &result.structured_content
            {
                if let Some(file) = upload {
                    return file.begin(value, started);
                }
                if download {
                    return Ok(draft::download(value, started).into());
                }
            }
            Ok(result.into())
        }))
        .await
        .map_err(|error| {
            McpError::internal_error(format!("tool task did not complete: {error}"), None)
        })?
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, McpError> {
        if self.agw {
            return Err(McpError::new(
                rmcp::model::ErrorCode::METHOD_NOT_FOUND,
                request.method,
                None,
            ));
        }
        if request.method == "files/authorizeUpload" {
            let params = request
                .params_as::<AuthorizeUploadParams>()
                .map_err(|e| McpError::invalid_params(e.to_string(), None))?
                .ok_or_else(|| McpError::invalid_params("missing upload parameters", None))?;
            let base_url =
                transfer_base_url(&context, self.settings.download_base_url.as_ref(), "upload")?;
            return self
                .incoming_files
                .authorize(params, &base_url)
                .map(CustomResult::new)
                .map_err(|e| self.incoming_files.protocol_error(e, "authorize_upload"));
        }
        if request.method == "files/transferStatus" || request.method == "files/cancelUpload" {
            let params = request
                .params_as::<crate::file_ingest::LifecycleParams>()
                .map_err(|e| McpError::invalid_params(e.to_string(), None))?
                .ok_or_else(|| {
                    McpError::invalid_params("missing file lifecycle parameters", None)
                })?;
            let (result, stage) = if request.method == "files/cancelUpload" {
                (self.incoming_files.cancel(&params.uri).await, "cancel")
            } else {
                (self.incoming_files.status(&params.uri).await, "status")
            };
            return result
                .map(CustomResult::new)
                .map_err(|error| self.incoming_files.protocol_error(error, stage));
        }
        if request.method != "files/authorizeDownload" {
            return Err(McpError::new(
                rmcp::model::ErrorCode::METHOD_NOT_FOUND,
                request.method,
                None,
            ));
        }
        let params = request
            .params_as::<AuthorizeDownloadParams>()
            .map_err(|error| McpError::invalid_params(error.to_string(), None))?
            .ok_or_else(|| {
                McpError::invalid_params("missing file authorization parameters", None)
            })?;
        let base_url = transfer_base_url(
            &context,
            self.settings.download_base_url.as_ref(),
            "download",
        )?;
        let result = self
            .published_files
            .authorize_download(params, &base_url)
            .map_err(|message| McpError::invalid_params(message, None))?;
        Ok(CustomResult::new(result))
    }

    async fn list_resources(
        &self,
        _params: Option<PaginatedRequestParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let mut resources: Vec<Resource> = resources::RESOURCES
            .iter()
            .map(|r| {
                Resource::new(r.uri, r.name)
                    .with_description(r.description)
                    .with_mime_type(r.mime_type)
            })
            .collect();
        resources.push(Resource::new(resources::contracts::ROOT, "Printable operation contracts")
            .with_description("Compact tool/action index; read printable://contracts/{tool}/{action} for a selected schema, without loading every engine's contract.")
            .with_mime_type("application/json"));
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        if let Some(mut contract) = resources::contracts::read(&params.uri, self.availability()) {
            if self.agw
                && draft::supports(&ctx.meta, "upload")
                && contract["tool"] == "artifact"
                && let Some(schema) = contract["inputSchema"].as_object_mut()
            {
                draft::adapt(schema);
            }
            return Ok(ReadResourceResponse::from(ReadResourceResult::new(vec![
                ResourceContents::text(contract.to_string(), params.uri)
                    .with_mime_type("application/json"),
            ])));
        }
        match resources::RESOURCES.iter().find(|r| r.uri == params.uri) {
            Some(resource) => Ok(ReadResourceResponse::from(ReadResourceResult::new(vec![
                ResourceContents::text(resource.body, params.uri)
                    .with_mime_type(resource.mime_type),
            ]))),
            None => Err(McpError::method_not_found::<
                rmcp::model::ReadResourceRequestMethod,
            >()),
        }
    }
}

fn transfer_base_url(
    context: &RequestContext<RoleServer>,
    configured: Option<&reqwest::Url>,
    direction: &str,
) -> Result<reqwest::Url, McpError> {
    let authority = context
        .extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.headers.get(axum::http::header::HOST))
        .and_then(|host| host.to_str().ok())
        .filter(|host| !host.contains('@'))
        .ok_or_else(|| McpError::invalid_params("missing HTTP host authority", None))?;
    let base = match configured {
        Some(base) => base.clone(),
        None => reqwest::Url::parse(&format!("http://{authority}/")).map_err(|error| {
            McpError::invalid_params(format!("invalid HTTP host authority: {error}"), None)
        })?,
    };
    if !client_supports_http_transfer(&context.meta, direction, base.scheme()) {
        return Err(McpError::invalid_params(
            format!(
                "file authorization requires declared {} {direction} support",
                base.scheme().to_ascii_uppercase()
            ),
            None,
        ));
    }
    Ok(base)
}

/// Render a [`ToolError`] into the MCP error envelope: a successful result
/// flagged `is_error`, carrying a machine code + message the agent can act on.
fn error_result(tool: &str, err: &ToolError) -> CallToolResult {
    let mut payload = serde_json::json!({
        "tool": tool,
        "error": { "code": err.code(), "message": err.to_string() },
    });
    if let ToolError::FileIngest {
        publication_attempted,
        ..
    } = err
    {
        payload["error"]["stage"] = "ingest".into();
        if let Some(attempted) = publication_attempted {
            payload["error"]["publication_attempted"] = (*attempted).into();
        }
    }
    if let ToolError::Blender(error) = err
        && let Some(state) = error.scene_state()
    {
        payload["error"]["scene_state"] = serde_json::json!(state);
    }
    if let ToolError::Printer(bambuddy_api::ApiError::Rejected(details)) = err {
        payload = crate::printers::rejection_payload(tool, err.to_string(), (**details).clone());
    }
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(payload);
    result.is_error = Some(true);
    result
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::aggregate_readiness;

    #[test]
    fn ingest_errors_preserve_known_publication_facts_and_omit_unknowns() {
        for attempted in [Some(false), Some(true), None] {
            let error = crate::file_ingest::ingest_error(
                crate::error::ToolError::Validation("rejected".into()),
                attempted,
            );
            let result = super::error_result("artifact", &error);
            let payload = result.structured_content.unwrap();
            assert_eq!(payload["error"]["stage"], "ingest");
            assert_eq!(
                payload["error"]["publication_attempted"].as_bool(),
                attempted
            );
            if attempted.is_none() {
                assert!(payload["error"].get("publication_attempted").is_none());
            }
        }
    }

    #[test]
    fn structured_failures_match_every_advertised_and_selected_contract() {
        use crate::error::ToolError;

        let observed = serde_json::from_value(json!({
            "generation": "12345678-1234-4234-8234-123456789abc",
            "revision": 7
        }))
        .unwrap();
        let errors = [
            ToolError::Validation("choose a supported action and typed parameters".into()),
            ToolError::Job("render job not found".into()),
            ToolError::UploadNotFound,
            ToolError::Blender(printable_blender::BlenderError::StaleSceneState { observed }),
            ToolError::Blender(printable_blender::BlenderError::Timeout {
                phase: printable_blender::Phase::Recv,
            }),
            ToolError::GeometryWorker {
                code: "geometry_worker_failed",
                message: "the isolated worker could not complete the analysis".into(),
            },
            ToolError::Printer(bambuddy_api::ApiError::AmbiguousOutcome("HTTP 500".into())),
        ];
        let available = crate::tools::workflows::Availability {
            head: true,
            reconstruct: true,
            depth: true,
            object: true,
            analyze: true,
            image_to_3d: true,
            photo_jobs: crate::recon::PhotoJobHistory::Retained,
            library: true,
        };
        let index = crate::resources::contracts::read(crate::resources::contracts::ROOT, available)
            .unwrap();
        for entry in index["tools"].as_array().unwrap() {
            let tool = entry["tool"].as_str().unwrap();
            let uri = entry["uri"].as_str().unwrap();
            let mut schemas = vec![serde_json::Value::Object(
                crate::tools::output::schema(tool).as_ref().clone(),
            )];
            for action in entry["actions"].as_array().unwrap() {
                schemas.push(
                    crate::resources::contracts::read(
                        &format!("{uri}/{}", action.as_str().unwrap()),
                        available,
                    )
                    .unwrap()["outputSchema"]
                        .clone(),
                );
            }
            for schema in schemas {
                let validator = jsonschema::validator_for(&schema).unwrap();
                for error in &errors {
                    let result = super::error_result(tool, error);
                    assert_eq!(result.is_error, Some(true));
                    let payload = result.structured_content.unwrap();
                    assert_eq!(payload["error"]["code"], error.code());
                    assert!(validator.is_valid(&payload), "{tool}: {payload}");
                    for invalid in [
                        json!({"tool": tool, "error": {"code": error.code()}}),
                        json!({"tool": tool, "error": {"code": 1, "message": "failure"}}),
                        json!({"tool": tool, "error": {"code": error.code(), "message": "failure", "scene_state": {"revision": -1}}}),
                    ] {
                        assert!(!validator.is_valid(&invalid), "{tool}: accepted {invalid}");
                    }
                }
            }
        }
    }

    #[test]
    fn printer_rejection_envelope_matches_published_output_contracts() {
        let details = bambuddy_api::rejection::Rejection {
            status: 409,
            code: "insufficient_filament".into(),
            message: "Assigned filament is insufficient for the print".into(),
            deficit: vec![bambuddy_api::rejection::FilamentDeficit {
                slot_id: 1,
                ams_id: Some(0),
                tray_id: Some(2),
                filament_type: "PLA".into(),
                required_grams: 25.0,
                remaining_grams: Some(10.0),
            }],
            missing: vec![],
            fields: vec![],
        };
        let result = super::error_result(
            "print",
            &crate::error::ToolError::Printer(bambuddy_api::ApiError::Rejected(Box::new(details))),
        );
        assert_eq!(result.is_error, Some(true));
        let payload = result.structured_content.unwrap();
        for schema in [
            crate::printers::output_schema("print"),
            crate::resources::contracts::read(
                "printable://contracts/print/start",
                Default::default(),
            )
            .unwrap()["outputSchema"]
                .clone(),
        ] {
            let validator = jsonschema::validator_for(&schema).unwrap();
            assert!(validator.is_valid(&payload));
            assert!(schema["$defs"].get("FilamentDeficit").is_some());
            let mut invalid = payload.clone();
            invalid["error"]["details"]["deficit"][0]["required_grams"] = json!("not a number");
            assert!(!validator.is_valid(&invalid));
        }
    }

    /// Bytes of compact JSON that `tools/list` advertises for each tool, with
    /// every optional capability available: (tool, input schema, output
    /// schema). A zero output budget means the tool advertises none. Budgets
    /// equal the measured sizes, so any change in size fails this test until
    /// the budget is updated, and the pull request that raises one states why.
    const CONTRACT_BUDGETS: &[(&str, usize, usize)] = &[
        ("skill", 613, 0),
        ("slice", 15_193, 0),
        ("slice_read", 2_455, 0),
        ("printer", 7_551, 0),
        ("print", 9_863, 0),
        ("status", 208, 2_875),
        ("inspect", 4_493, 0),
        ("edit", 4_634, 0),
        ("blender_execute", 1_975, 1_116),
        ("scene", 6_682, 0),
        ("scad_build", 5_270, 0),
        ("cad_build", 8_832, 0),
        ("cad_build_read", 391, 0),
        ("view", 8_480, 0),
        ("render", 9_571, 0),
        ("compare_renders", 768, 1_148),
        ("validate_mesh", 6_807, 14_424),
        ("analyze_assembly", 2_165, 1_449),
        ("bake_texture", 1_191, 2_084),
        ("job", 7_380, 0),
        ("job_read", 1_642, 0),
        ("project", 11_469, 0),
        ("collection", 3_277, 0),
        ("catalog", 8_572, 0),
        ("head", 18_785, 0),
        ("head_read", 285, 0),
        ("photo", 14_085, 0),
        ("photo_read", 847, 0),
        ("library", 1_583, 0),
        ("library_read", 1_335, 0),
        ("artifact", 5_435, 0),
        ("artifact_read", 2_263, 0),
    ];
    /// Characters in one tool's description.
    const DESCRIPTION_BUDGET: usize = 600;
    /// Bytes of every advertised tool entry together: names, descriptions,
    /// annotations and schemas.
    const CATALOG_BUDGET: usize = 212_664;

    #[test]
    fn advertised_contracts_stay_within_their_size_budgets() {
        let available = crate::tools::workflows::Availability {
            head: true,
            reconstruct: true,
            depth: true,
            object: true,
            analyze: true,
            image_to_3d: true,
            photo_jobs: crate::recon::PhotoJobHistory::Retained,
            library: true,
        };
        let compact = |value: &serde_json::Value| serde_json::to_string(value).unwrap().len();
        let mut catalog = 0;
        let mut names = Vec::new();
        let mut violations = Vec::new();
        for meta in crate::tools::workflows::advertised(available) {
            let tool = super::PrintableServer::to_rmcp_tool(meta);
            let &(_, input_budget, output_budget) = CONTRACT_BUDGETS
                .iter()
                .find(|(name, ..)| *name == meta.name)
                .unwrap_or_else(|| panic!("{} has no size budget", meta.name));
            let input = compact(&serde_json::Value::Object((*tool.input_schema).clone()));
            let output = tool.output_schema.as_ref().map_or(0, |schema| {
                compact(&serde_json::Value::Object((**schema).clone()))
            });
            if input != input_budget {
                violations.push(format!(
                    "{}: input schema is {input} bytes (budget {input_budget})",
                    meta.name
                ));
            }
            if output != output_budget {
                violations.push(format!(
                    "{}: output schema is {output} bytes (budget {output_budget})",
                    meta.name
                ));
            }
            assert!(
                meta.description.chars().count() <= DESCRIPTION_BUDGET,
                "{}: description is {} characters",
                meta.name,
                meta.description.chars().count()
            );
            catalog += compact(&serde_json::to_value(&tool).unwrap());
            names.push(meta.name);
        }
        assert_eq!(names.len(), CONTRACT_BUDGETS.len(), "{names:?}");
        if catalog != CATALOG_BUDGET {
            violations.push(format!(
                "tools/list entries are {catalog} bytes (budget {CATALOG_BUDGET})"
            ));
        }
        assert!(
            violations.is_empty(),
            "{}\nBudgets equal the measured sizes. Lower a budget when its schema shrinks. \
             Before raising one, move reference material into descriptions or contract \
             resources where it fits; otherwise raise it and state the reason in the pull \
             request.",
            violations.join("\n")
        );
    }

    #[tokio::test]
    async fn active_job_checkpoint_guard_is_healthy_busy_work() {
        let absent = async || {
            crate::worker_health::probe(None, crate::worker_health::NativeEngine::CadQuery).await
        };
        let busy = aggregate_readiness(
            Ok(true),
            Ok(()),
            Ok(()),
            &json!({
                "queued": 0,
                "running": 1,
                "recovery_fenced": true,
                "recovery_integrity": {"status": "ok", "issues": []},
                "encoder": {"available": true},
                "worker": {"available": true}
            }),
            [absent().await, absent().await],
        );

        assert_eq!(busy.status, "busy");
        assert_eq!(busy.codes, ["work_in_progress"]);
        assert!(busy.checks.durable_recovery);
        assert!(busy.work.running);

        let blocked = aggregate_readiness(
            Ok(false),
            Ok(()),
            Ok(()),
            &json!({
                "queued": 0,
                "running": 1,
                "recovery_fenced": true,
                "recovery_integrity": {
                    "status": "blocked",
                    "issues": ["job metadata index is invalid"]
                },
                "encoder": {"available": true},
                "worker": {"available": true}
            }),
            [absent().await, absent().await],
        );

        assert_eq!(blocked.status, "blocked");
        assert_eq!(blocked.codes, ["durable_recovery_fenced"]);
        assert!(!blocked.checks.durable_recovery);
        assert!(blocked.causes["durable_recovery"].contains("job metadata index is invalid"));
        assert!(blocked.work.running);
    }
}
