//! Per-request MCP file extension. Undeclared directions use the ordinary tool result.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat, Utc};
use rmcp::model::{
    CallToolResponse, CallToolResult, ErrorData, InputRequiredResult, MetaObject, ProtocolVersion,
    RequestMetaObject, RequestStateCodec, SealOptions,
};
use serde_json::{Value, json};
use std::{
    sync::LazyLock,
    time::{Duration, SystemTime},
};

pub const FILES: &str = "io.modelcontextprotocol/files";
static CODEC: LazyLock<RequestStateCodec> = LazyLock::new(|| {
    let mut key = [0; 32];
    getrandom::fill(&mut key).expect("OS randomness for request state");
    RequestStateCodec::try_new(key).expect("valid request state key")
});

pub fn supports(meta: &RequestMetaObject, direction: &str) -> bool {
    meta.protocol_version() == Some(ProtocolVersion::V_2026_07_28)
        && meta
            .get("io.modelcontextprotocol/clientCapabilities")
            .is_some_and(|caps| {
                let files = &caps["extensions"][FILES];
                files.get("revision").is_none() && files[direction].is_object()
            })
}

pub fn adapt(schema: &mut serde_json::Map<String, Value>) {
    if let Some(properties) = schema.get_mut("properties") {
        let action = &properties["action"];
        if action["const"] == "prepare_upload" || action["enum"][0] == "prepare_upload" {
            properties["params"] = upload_schema();
        }
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(variants) = schema.get_mut(key).and_then(Value::as_array_mut) {
            for variant in variants.iter_mut().filter_map(Value::as_object_mut) {
                adapt(variant);
            }
        }
    }
}

fn upload_schema() -> Value {
    json!({"type":"object","required":["file"],"additionalProperties":false,"properties":{
        "file":{"type":"object","x-mcp-file":{},"required":["id","name","mimeType","size","digest"],"additionalProperties":false,
            "properties":{"id":{"type":"string","minLength":1,"maxLength":128},"name":{"type":"string"},
            "mimeType":{"type":"string"},"size":{"type":"integer","minimum":0},
            "digest":{"type":"object","required":["algorithm","value"],"properties":{"algorithm":{"const":"sha-256"},"value":{"type":"string"}}}}}}})
}

pub fn invalid(cause: impl std::fmt::Display) -> ErrorData {
    ErrorData::invalid_params(format!("Invalid file or upload state: {cause}"), None)
}

fn metadata(data: Value) -> MetaObject {
    MetaObject([(FILES.to_owned(), data)].into_iter().collect())
}

fn target(grant: &Value, started: SystemTime) -> Value {
    let expiry = started
        + Duration::from_secs(
            grant["expires_in_seconds"]
                .as_u64()
                .expect("signed grant lifetime"),
        );
    let mut headers = grant["headers"].clone();
    // Fetch computes Content-Length from the bytes and forbids setting it explicitly.
    headers
        .as_object_mut()
        .expect("grant headers")
        .remove("content-length");
    json!({"url":grant["url"],"headers":headers,"credentials":"omit","expiresAt":DateTime::<Utc>::from(expiry).to_rfc3339_opts(SecondsFormat::Secs,true)})
}

pub fn download(value: &Value, started: SystemTime) -> CallToolResult {
    let mut get = target(&value["download"], started);
    let file = &value["file"];
    get["size"] = file["size"].clone();
    get["mimeType"] = json!(
        file["mimeType"]
            .as_str()
            .unwrap_or("application/octet-stream")
    );
    get["name"] = file["name"].clone();
    CallToolResult::structured(json!({"file":file}))
        .with_meta(Some(metadata(json!({"downloads":[get]}))))
}

pub struct Upload {
    id: String,
    binding: Vec<u8>,
    pub args: Value,
}

impl Upload {
    pub fn parse(owner: &str, args: &Value) -> Result<Self, ErrorData> {
        let file = &args["file"];
        let id = file["id"]
            .as_str()
            .filter(|s| (1..=128).contains(&s.chars().count()))
            .ok_or_else(|| invalid("`file.id` must be text of 1 to 128 characters"))?;
        let size = file["size"]
            .as_f64()
            .filter(|n| n.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(n))
            .ok_or_else(|| {
                invalid("`file.size` must be a whole number of bytes from 0 to 9007199254740991")
            })? as u64;
        let digest = &file["digest"];
        let hash = URL_SAFE_NO_PAD
            .decode(
                digest["value"]
                    .as_str()
                    .ok_or_else(|| invalid("`file.digest.value` must be text"))?,
            )
            .map_err(|error| invalid(format!("`file.digest.value` is not base64url: {error}")))?;
        if hash.len() != 32 || digest["algorithm"] != "sha-256" {
            return Err(invalid(
                "`file.digest` must be a sha-256 digest of 32 bytes",
            ));
        }
        if args.as_object().map(|o| o.len()) != Some(1)
            || file.as_object().map(|o| o.len()) != Some(5)
        {
            return Err(invalid(
                "only `file` with `id`, `name`, `mimeType`, `size` and `digest` is accepted",
            ));
        }
        let mut normalized = args.clone();
        normalized["file"]["size"] = json!(size);
        normalized.sort_all_objects();
        let binding =
            serde_json::to_vec(&(owner, "prepare_upload", normalized)).map_err(invalid)?;
        let sha256: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        let mime = file["mimeType"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("`file.mimeType` must be text that is not empty"))?;
        Ok(Self {
            id: id.into(),
            binding,
            args: json!({"name":file["name"],"mimeType":mime,"size":size,"sha256":sha256}),
        })
    }

    pub fn resume(&self, state: &str) -> Result<Value, ErrorData> {
        CODEC.open_json_with(state, &self.binding).map_err(invalid)
    }

    pub fn begin(&self, value: &Value, started: SystemTime) -> Result<CallToolResponse, ErrorData> {
        let mut put = target(&value["upload"], started);
        put["fileId"] = json!(self.id);
        let options = SealOptions::new()
            .associated_data(&self.binding)
            .ttl(Duration::from_secs(3900));
        let state = CODEC
            .seal_json_with(&value["file"], &options)
            .map_err(invalid)?;
        Ok(InputRequiredResult::from_request_state(state)
            .with_meta(metadata(json!({"uploads":[put]})))
            .into())
    }
}
