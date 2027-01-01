//! Optional S3 transfers for the shared, authenticated workspace.
use std::{sync::Arc, time::Duration};

use printable_workspace::{ALLOWED_ARTIFACT_SUFFIXES, Workspace};
use reqwest::{Client, Url};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    config::{SettingsError, download_base_url},
    error::ToolError,
    file_ingest::IncomingFiles,
    file_transfer::PublishedFiles,
    upload::random_hex_id,
};

const LIFETIME: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Upload {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mime_type: Option<String>,
    size: u64,
    /// Lowercase hexadecimal SHA-256 of the original.
    sha256: String,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct File {
    bucket: String,
    key: String,
    #[serde(flatten)]
    metadata: Upload,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ingest {
    pub file: File,
    pub path: String,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Download {
    file: File,
}

#[derive(Clone)]
pub struct Storage {
    bucket: Bucket,
    signer: Bucket,
    credentials: Credentials,
    prefix: String,
    client: Client,
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Storage").finish_non_exhaustive()
    }
}

fn invalid(reason: &str) -> ToolError {
    ToolError::Validation(reason.into())
}

fn unavailable(cause: impl std::fmt::Display) -> ToolError {
    ToolError::FileUpload {
        code: "s3_unavailable",
        message: format!("S3 transfer failed: {cause}"),
    }
}

/// A connection failure with its causes, without the signed address.
fn connection(error: reqwest::Error) -> ToolError {
    unavailable(format!("{:#}", anyhow::Error::from(error.without_url())))
}

/// The storage provider's own status and answer.
async fn refused(operation: &str, response: reqwest::Response) -> ToolError {
    let status = response.status();
    let answer = response.text().await.unwrap_or_else(|error| {
        let cause = anyhow::Error::from(error.without_url());
        format!("the answer could not be read: {cause:#}")
    });
    tracing::warn!(%status, answer, "S3 {operation} failed");
    unavailable(format!("{operation} returned HTTP {status}: {answer}"))
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn grant(method: &str, url: Url, headers: Value) -> Value {
    json!({"method":method, "url":url.as_str(), "headers":headers, "expires_in_seconds":LIFETIME.as_secs()})
}

impl Storage {
    pub(crate) fn for_subject(&self, subject: &str) -> Self {
        let owner = crate::tools::sha256_hex(subject.as_bytes());
        Self {
            prefix: format!("{}/agw/{owner}", self.prefix),
            ..self.clone()
        }
    }

    pub(crate) fn configure(
        get: &impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Arc<Self>>, SettingsError> {
        let value = |key| get(key).filter(|s| !s.is_empty());
        let Some(endpoint) = value("PRINTABLE_S3_ENDPOINT") else {
            return Ok(None);
        };
        let required = |key| value(key).ok_or(SettingsError::InvalidS3);
        let bucket = required("PRINTABLE_S3_BUCKET")?;
        let region = required("PRINTABLE_S3_REGION")?;
        let prefix = required("PRINTABLE_S3_PREFIX")?;
        let component = |s: &str| {
            !matches!(s, "" | "." | "..")
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        };
        if !component(&bucket) || !component(&region) || !prefix.split('/').all(component) {
            return Err(SettingsError::InvalidS3);
        }
        let build = |raw| {
            let url = download_base_url(Some(raw))
                .ok()
                .flatten()
                .filter(|u| u.path() == "/")
                .ok_or(SettingsError::InvalidS3)?;
            Bucket::new(url, UrlStyle::Path, bucket.clone(), region.clone())
                .map_err(|_| SettingsError::InvalidS3)
        };
        Ok(Some(Arc::new(Self {
            signer: build(
                value("PRINTABLE_S3_SIGNING_ENDPOINT").unwrap_or_else(|| endpoint.clone()),
            )?,
            bucket: build(endpoint)?,
            credentials: Credentials::new(
                required("PRINTABLE_S3_ACCESS_KEY_ID")?,
                required("PRINTABLE_S3_SECRET_ACCESS_KEY")?,
            ),
            prefix,
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(3600))
                .build()
                .map_err(|_| SettingsError::InvalidS3)?,
        })))
    }

    // A grant only targets a fresh random key. Encode the expected bytes in the
    // key so a changed reference cannot reuse that object for different bytes.
    fn key(&self, direction: &str, meta: &Upload, id: &str) -> String {
        format!(
            "{}/{direction}/{id}/{}-{}",
            self.prefix, meta.size, meta.sha256
        )
    }

    fn reference(&self, direction: &str, metadata: Upload) -> Result<File, ToolError> {
        Ok(File {
            bucket: self.bucket.name().to_owned(),
            key: self.key(direction, &metadata, &random_hex_id()?),
            metadata,
        })
    }

    fn check(&self, direction: &str, file: &File) -> Result<(), ToolError> {
        let id = file.key.rsplit('/').nth(1).unwrap_or_default();
        if file.bucket != self.bucket.name()
            || !lower_hex(id, 32)
            || !lower_hex(&file.metadata.sha256, 64)
            || file.key != self.key(direction, &file.metadata, id)
        {
            return Err(invalid(if direction == "outputs" {
                "unknown file reference: it was changed, or belongs to another user ID or an earlier sign-in method; call publish_s3 with the workspace path for a new one"
            } else {
                "unknown file reference: it was changed, or belongs to another user ID or an earlier sign-in method; call prepare_upload and upload the file again"
            }));
        }
        Ok(())
    }

    fn prepare_upload(&self, metadata: Upload, limit: u64) -> Result<Value, ToolError> {
        let name = metadata.name.to_ascii_lowercase();
        let too_large =
            format!("size exceeds the limit of {limit} bytes set by PRINTABLE_FILE_UPLOAD_MAX_MIB");
        for (refused, reason) in [
            (metadata.size > limit, too_large.as_str()),
            (
                !lower_hex(&metadata.sha256, 64),
                "sha256 must be 64 lowercase hexadecimal characters",
            ),
            (
                name.contains(['/', '\\']) || name.chars().any(char::is_control),
                "name must be a file name without a path or control characters",
            ),
            (
                metadata
                    .mime_type
                    .as_ref()
                    .is_some_and(|m| m.parse::<reqwest::header::HeaderValue>().is_err()),
                "mimeType is not a valid header value",
            ),
        ] {
            if refused {
                return Err(invalid(reason));
            }
        }
        if !ALLOWED_ARTIFACT_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
        {
            return Err(printable_workspace::WsError::UnsupportedArtifactType.into());
        }
        let file = self.reference("inputs", metadata)?;
        let size = file.metadata.size.to_string();
        let mut put = self.signer.put_object(Some(&self.credentials), &file.key);
        put.headers_mut().insert("content-length", size.as_str());
        // Some HTTP clients otherwise mark raw bytes as form data.
        let content_type = "application/octet-stream";
        put.headers_mut().insert("content-type", content_type);
        Ok(
            json!({"file":file,"upload":grant("PUT",put.sign(LIFETIME),json!({"content-length":size,"content-type":content_type}))}),
        )
    }

    async fn publish(&self, workspace: Arc<Workspace>, args: Value) -> Result<Value, ToolError> {
        let (snapshot, digest) =
            PublishedFiles::snapshot(workspace, serde_json::from_value(args)?).await?;
        let meta = snapshot.meta();
        let file = self.reference(
            "outputs",
            Upload {
                name: meta.path.rsplit('/').next().unwrap_or_default().to_owned(),
                mime_type: Some(meta.media_type.to_owned()),
                size: meta.size_bytes,
                sha256: digest.iter().map(|b| format!("{b:02x}")).collect(),
            },
        )?;
        let url = self
            .bucket
            .put_object(Some(&self.credentials), &file.key)
            .sign(LIFETIME);
        let reader = tokio::fs::File::open(snapshot.path()).await?;
        let result = self
            .client
            .put(url)
            .header("content-length", file.metadata.size)
            .body(reqwest::Body::wrap_stream(
                tokio_util::io::ReaderStream::new(reader),
            ))
            .send()
            .await;
        tokio::task::spawn_blocking(move || drop(snapshot))
            .await
            .map_err(unavailable)?;
        let response = result.map_err(connection)?;
        if !response.status().is_success() {
            return Err(refused("PUT", response).await);
        }
        Ok(json!({"file":file}))
    }

    pub(crate) async fn confirm(&self, reference: &Value) -> Result<(), ToolError> {
        use futures_util::StreamExt;
        use sha2::{Digest, Sha256};
        let file: File = serde_json::from_value(reference.clone())?;
        self.check("inputs", &file)?;
        let mut stream = self.read(&file).await?.into_data_stream();
        let mut remaining = file.metadata.size;
        let mut hash = Sha256::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(unavailable)?;
            remaining = remaining
                .checked_sub(chunk.len() as u64)
                .ok_or_else(|| invalid("the uploaded file is larger than its declared size"))?;
            hash.update(&chunk);
        }
        if remaining != 0 {
            return Err(invalid(&format!(
                "the file is incomplete: {remaining} of {} declared bytes are missing",
                file.metadata.size
            )));
        }
        let digest: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if digest != file.metadata.sha256 {
            return Err(invalid(
                "the file has its declared size but not its declared SHA-256",
            ));
        }
        Ok(())
    }

    pub(crate) async fn read(&self, file: &File) -> Result<axum::body::Body, ToolError> {
        let url = self
            .bucket
            .get_object(Some(&self.credentials), &file.key)
            .sign(LIFETIME);
        let response = self.client.get(url).send().await.map_err(connection)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(refused("GET", response).await);
        }
        Ok(axum::body::Body::from_stream(response.bytes_stream()))
    }

    pub(crate) async fn dispatch(
        &self,
        operation: &str,
        args: Value,
        workspace: &Arc<Workspace>,
        incoming: &IncomingFiles,
        limit: u64,
    ) -> Result<Value, ToolError> {
        if !workspace.confined() {
            return Err(printable_workspace::WsError::Unconfined.into());
        }
        match operation {
            "s3_prepare_upload" => self.prepare_upload(serde_json::from_value(args)?, limit),
            "s3_ingest" => {
                let request: Ingest = serde_json::from_value(args)?;
                self.check("inputs", &request.file)?;
                let size = request.file.metadata.size;
                if size > limit {
                    return Err(invalid(&format!(
                        "size exceeds the limit of {limit} bytes set by PRINTABLE_FILE_UPLOAD_MAX_MIB"
                    )));
                }
                let hash = &request.file.metadata.sha256;
                let mut expected = [0; 32];
                for (index, byte) in expected.iter_mut().enumerate() {
                    *byte = u8::from_str_radix(&hash[index * 2..index * 2 + 2], 16)
                        .map_err(|_| invalid("sha256 is not hexadecimal"))?;
                }
                let result = incoming
                    .ingest_stream(
                        self.read(&request.file),
                        request.path,
                        request.overwrite,
                        size,
                        expected,
                    )
                    .await?;
                let mut value = serde_json::to_value(result)?;
                value["sha256"] = json!(hash);
                Ok(value)
            }
            "s3_publish" => self.publish(Arc::clone(workspace), args).await,
            "s3_prepare_download" => {
                let Download { file } = serde_json::from_value(args)?;
                self.check("outputs", &file)?;
                let get = self.signer.get_object(Some(&self.credentials), &file.key);
                Ok(json!({"file":file,"download":grant("GET",get.sign(LIFETIME),json!({}))}))
            }
            _ => unreachable!("unknown S3 action"),
        }
    }
}
