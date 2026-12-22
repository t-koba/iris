use super::{PCloudApiClient, PCloudMetadata, PCloudResponse};
use futures_util::StreamExt;
use iris_core_domain::types::error::{BackendError, NetworkErrorDetail};
use reqwest::{multipart, RequestBuilder};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::io::Cursor;
use std::pin::Pin;
use std::time::Duration;
use tokio::io::AsyncRead;
use tokio::sync::watch;
use tokio_util::io::ReaderStream;

impl PCloudApiClient {
    pub async fn list_folder(&self, folder_id: u64) -> Result<PCloudMetadata, BackendError> {
        self.call_metadata_with_limit(
            "listfolder",
            &[("folderid", folder_id.to_string())],
            self.max_list_folder_json_bytes,
        )
        .await
    }

    pub async fn stat_file(&self, file_id: u64) -> Result<PCloudMetadata, BackendError> {
        self.call_metadata("stat", &[("fileid", file_id.to_string())])
            .await
    }

    pub async fn get_file_link(&self, file_id: u64) -> Result<String, BackendError> {
        let data: PCloudFileLinkResponse = self
            .call("getfilelink", &[("fileid", file_id.to_string())])
            .await?
            .ok_or_else(|| internal_error("missing file link data"))?;
        let host = data
            .hosts
            .first()
            .ok_or_else(|| internal_error("no download host available"))?;
        Ok(format!("https://{}{}", host, data.path))
    }

    pub async fn copy_file(
        &self,
        file_id: u64,
        to_folder_id: u64,
        new_name: &str,
    ) -> Result<PCloudMetadata, BackendError> {
        self.call_metadata(
            "copyfile",
            &[
                ("fileid", file_id.to_string()),
                ("tofolderid", to_folder_id.to_string()),
                ("toname", new_name.to_string()),
            ],
        )
        .await
    }

    pub async fn copy_folder(
        &self,
        folder_id: u64,
        to_folder_id: u64,
    ) -> Result<PCloudMetadata, BackendError> {
        self.call_metadata(
            "copyfolder",
            &[
                ("folderid", folder_id.to_string()),
                ("tofolderid", to_folder_id.to_string()),
            ],
        )
        .await
    }

    /// pCloud documents renamefile replacement as atomic (unlike folder replacement).
    pub async fn rename_file(
        &self,
        file_id: u64,
        to_folder_id: u64,
        new_name: &str,
    ) -> Result<PCloudMetadata, BackendError> {
        self.call_metadata(
            "renamefile",
            &[
                ("fileid", file_id.to_string()),
                ("tofolderid", to_folder_id.to_string()),
                ("toname", new_name.to_string()),
            ],
        )
        .await
    }

    pub async fn rename_folder(
        &self,
        folder_id: u64,
        to_folder_id: u64,
        new_name: &str,
    ) -> Result<PCloudMetadata, BackendError> {
        self.call_metadata(
            "renamefolder",
            &[
                ("folderid", folder_id.to_string()),
                ("tofolderid", to_folder_id.to_string()),
                ("toname", new_name.to_string()),
            ],
        )
        .await
    }

    pub async fn delete_file(&self, file_id: u64) -> Result<(), BackendError> {
        self.call::<serde_json::Value>("deletefile", &[("fileid", file_id.to_string())])
            .await
            .map(drop)
    }

    pub async fn delete_folder_recursive(&self, folder_id: u64) -> Result<(), BackendError> {
        self.call::<serde_json::Value>(
            "deletefolderrecursive",
            &[("folderid", folder_id.to_string())],
        )
        .await
        .map(drop)
    }

    pub async fn create_folder(
        &self,
        parent_folder_id: u64,
        name: &str,
    ) -> Result<PCloudMetadata, BackendError> {
        self.call_metadata(
            "createfolder",
            &[
                ("folderid", parent_folder_id.to_string()),
                ("name", name.to_string()),
            ],
        )
        .await
    }

    pub async fn get_thumb(
        &self,
        file_id: u64,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, BackendError> {
        let response = self
            .request("getthumb")
            .query(&[
                ("fileid", file_id.to_string()),
                ("size", format!("{width}x{height}")),
            ])
            .send()
            .await
            .map_err(|e| network_error("getthumb", e))?;
        if !response.status().is_success() {
            return Err(BackendError::Unsupported {
                operation: "get_thumbnail for this file type",
            });
        }
        self.read_bounded_body("getthumb", response, None, self.max_json_bytes)
            .await
    }

    pub async fn upload_file_to_folder(
        &self,
        folder_id: u64,
        file_name: &str,
        data: Vec<u8>,
    ) -> Result<PCloudMetadata, BackendError> {
        let content_length =
            u64::try_from(data.len()).map_err(|error| BackendError::Internal(Box::new(error)))?;
        self.upload_stream_to_folder(
            folder_id,
            file_name,
            Box::pin(Cursor::new(data)),
            Some(content_length),
        )
        .await
    }

    pub async fn upload_stream_to_folder(
        &self,
        folder_id: u64,
        file_name: &str,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
    ) -> Result<PCloudMetadata, BackendError> {
        let (progress_tx, progress_rx) = watch::channel(tokio::time::Instant::now());
        let body_progress = progress_tx.clone();
        let progress = ReaderStream::new(reader).inspect(move |result| {
            if let Ok(bytes) = result {
                if !bytes.is_empty() {
                    body_progress.send_replace(tokio::time::Instant::now());
                }
            }
        });
        let body = reqwest::Body::wrap_stream(progress);
        let part = match content_length {
            Some(length) => multipart::Part::stream_with_length(body, length),
            None => multipart::Part::stream(body),
        };
        self.upload(
            folder_id,
            part.file_name(file_name.to_string()),
            progress_tx,
            progress_rx,
        )
        .await
    }

    async fn upload(
        &self,
        folder_id: u64,
        part: multipart::Part,
        progress_tx: watch::Sender<tokio::time::Instant>,
        progress: watch::Receiver<tokio::time::Instant>,
    ) -> Result<PCloudMetadata, BackendError> {
        // uploadfile overwrites an existing file, retaining its old contents as a
        // revision. nopartial prevents incomplete uploads from replacing that file.
        let upload = async {
            let response = self
                .transfer_http
                .post(format!("{}/uploadfile", self.api_base))
                .query(&[
                    ("access_token", self.access_token.clone()),
                    ("folderid", folder_id.to_string()),
                    ("nopartial", "1".to_string()),
                ])
                .multipart(multipart::Form::new().part("file", part))
                .send()
                .await
                .map_err(|e| network_error("uploadfile", e))?;
            // Keep the sender alive after request EOF: response bytes are transfer
            // progress too, even when the entire request body was buffered.
            let body = self
                .parse_response::<serde_json::Value>(
                    "uploadfile",
                    response,
                    Some(&progress_tx),
                    self.max_json_bytes,
                )
                .await?;
            extract_uploaded_metadata(&body.unwrap_or_default())
        };
        tokio::select! {
            result = upload => result,
            () = wait_for_upload_progress(progress, self.transfer_idle_timeout) => Err(upload_stalled_error()),
        }
    }

    fn request(&self, method: &str) -> RequestBuilder {
        self.http
            .get(format!("{}/{method}", self.api_base))
            .query(&[("access_token", self.access_token.as_str())])
            .timeout(self.api_timeout)
    }

    /// Calls `method` and returns the body of a successful response.
    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &[(&str, String)],
    ) -> Result<Option<T>, BackendError> {
        self.call_with_limit(method, params, self.max_json_bytes)
            .await
    }

    async fn call_with_limit<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &[(&str, String)],
        max_json_bytes: usize,
    ) -> Result<Option<T>, BackendError> {
        let response = self
            .request(method)
            .query(params)
            .send()
            .await
            .map_err(|e| network_error(method, e))?;
        self.parse_response(method, response, None, max_json_bytes)
            .await
    }

    async fn call_metadata(
        &self,
        method: &str,
        params: &[(&str, String)],
    ) -> Result<PCloudMetadata, BackendError> {
        self.call_metadata_with_limit(method, params, self.max_json_bytes)
            .await
    }

    async fn call_metadata_with_limit(
        &self,
        method: &str,
        params: &[(&str, String)],
        max_json_bytes: usize,
    ) -> Result<PCloudMetadata, BackendError> {
        self.call_with_limit::<PCloudMetadataResponse>(method, params, max_json_bytes)
            .await?
            .map(|data| data.metadata)
            .ok_or_else(|| internal_error(&format!("missing metadata in pCloud {method} response")))
    }
}

impl PCloudApiClient {
    async fn parse_response<T: DeserializeOwned>(
        &self,
        method: &str,
        response: reqwest::Response,
        progress: Option<&watch::Sender<tokio::time::Instant>>,
        max_json_bytes: usize,
    ) -> Result<Option<T>, BackendError> {
        let bytes = self
            .read_bounded_body(method, response, progress, max_json_bytes)
            .await?;
        let body: PCloudResponse<T> =
            serde_json::from_slice(&bytes).map_err(|e| internal_response_error(method, e))?;
        PCloudApiClient::ensure_success(method, &body)?;
        Ok(body.data)
    }

    async fn read_bounded_body(
        &self,
        method: &str,
        mut response: reqwest::Response,
        progress: Option<&watch::Sender<tokio::time::Instant>>,
        limit: usize,
    ) -> Result<Vec<u8>, BackendError> {
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(body_too_large_error(method, limit));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| body_read_error(method, e))?
        {
            if !chunk.is_empty() {
                if let Some(progress) = progress {
                    progress.send_replace(tokio::time::Instant::now());
                }
                if chunk.len() > limit - body.len() {
                    return Err(body_too_large_error(method, limit));
                }
                body.extend_from_slice(&chunk);
            }
        }
        Ok(body)
    }
}

fn body_too_large_error(method: &str, limit: usize) -> BackendError {
    internal_response_error(
        method,
        std::io::Error::other(format!("body exceeds limit of {limit} bytes")),
    )
}

async fn wait_for_upload_progress(
    mut progress: watch::Receiver<tokio::time::Instant>,
    idle_timeout: Duration,
) {
    let mut last_progress = *progress.borrow_and_update();
    loop {
        let elapsed = tokio::time::Instant::now().saturating_duration_since(last_progress);
        let remaining = idle_timeout.saturating_sub(elapsed);
        if remaining.is_zero() {
            return;
        }
        match tokio::time::timeout(remaining, progress.changed()).await {
            Ok(Ok(())) => last_progress = *progress.borrow_and_update(),
            Ok(Err(_)) => {
                // The body has ended; keep the response wait bounded by the same idle policy.
                tokio::time::sleep(remaining).await;
                return;
            }
            Err(_) => return,
        }
    }
}

fn upload_stalled_error() -> BackendError {
    BackendError::Network(NetworkErrorDetail {
        message: "pCloud uploadfile stalled without transfer progress".to_owned(),
        is_timeout: true,
    })
}

/// A failure while reading a response body is a network condition when it is a
/// timeout; anything else is a malformed or unexpected response.
fn body_read_error(method: &str, error: reqwest::Error) -> BackendError {
    if error.is_timeout() {
        network_error(method, error)
    } else {
        internal_reqwest_error(method, error)
    }
}

fn network_error(method: &str, error: reqwest::Error) -> BackendError {
    let is_timeout = error.is_timeout();
    let error = error.without_url();
    BackendError::Network(NetworkErrorDetail {
        message: format!("pCloud {method} failed: {error}"),
        is_timeout,
    })
}

fn internal_reqwest_error(method: &str, error: reqwest::Error) -> BackendError {
    internal_response_error(method, error.without_url())
}

fn internal_response_error(
    method: &str,
    error: impl std::error::Error + Send + Sync + 'static,
) -> BackendError {
    BackendError::Internal(Box::new(PCloudResponseError {
        method: method.to_owned(),
        source: error,
    }))
}

#[derive(Debug)]
struct PCloudResponseError<E> {
    method: String,
    source: E,
}

impl<E: std::fmt::Display> std::fmt::Display for PCloudResponseError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pCloud {} response failed: {}", self.method, self.source)
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PCloudResponseError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn internal_error(message: &str) -> BackendError {
    BackendError::Internal(Box::new(std::io::Error::other(message.to_string())))
}

#[derive(Debug, Deserialize)]
struct PCloudMetadataResponse {
    metadata: PCloudMetadata,
}

#[derive(Debug, Deserialize)]
struct PCloudFileLinkResponse {
    hosts: Vec<String>,
    path: String,
}

fn extract_uploaded_metadata(body: &serde_json::Value) -> Result<PCloudMetadata, BackendError> {
    let metadata = match body.get("metadata") {
        Some(serde_json::Value::Array(items)) => items.first(),
        other => other,
    }
    .ok_or_else(|| internal_error("missing uploaded metadata in pCloud upload response"))?;
    serde_json::from_value(metadata.clone()).map_err(|e| BackendError::Internal(Box::new(e)))
}

#[cfg(test)]
mod tests;
