use super::{expect_status, preauthenticated_url, DriveItem, GraphClient, GraphError};
use iris_core_domain::memory_budget::MemoryBudget;
use reqwest::{header, Response, StatusCode, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{io, pin::Pin};
use tokio::io::{AsyncRead, AsyncReadExt};

pub(super) const FRAGMENT_ALIGNMENT: usize = 320 * 1024;
pub(super) const FRAGMENT_LIMIT: usize = 60 * 1024 * 1024;
// The simple-upload path never buffers above the configured fragment limit, which is
// already below Graph's 250 MiB simple-content limit.

pub(super) enum UploadKind<'a> {
    Create {
        rename: bool,
        occupied_id: Option<&'a str>,
    },
    Replace {
        id: &'a str,
        if_match: header::HeaderValue,
    },
}

pub(super) struct UploadTarget<'a> {
    pub parent: &'a str,
    pub name: &'a str,
    pub kind: UploadKind<'a>,
}

impl UploadTarget<'_> {
    fn behavior(&self) -> &'static str {
        match self.kind {
            UploadKind::Create { rename: true, .. } => "rename",
            UploadKind::Create { rename: false, .. } => "fail",
            UploadKind::Replace { .. } => "replace",
        }
    }

    fn validate(&self, item: &DriveItem, length: u64) -> Result<(), GraphError> {
        let name = (self.behavior() != "rename").then_some(self.name);
        item.validate_child(self.parent, name)?;
        let matches_id = match self.kind {
            UploadKind::Create { occupied_id, .. } => occupied_id != Some(&item.id),
            UploadKind::Replace { id, .. } => item.id == id,
        };
        if !matches_id || item.file.is_none() || item.size != Some(length) {
            return Err(GraphError::InvalidItem);
        }
        Ok(())
    }
}

impl GraphClient {
    pub(super) async fn upload(
        &self,
        target: UploadTarget<'_>,
        mut source: Pin<Box<dyn AsyncRead + Send>>,
        length: u64,
    ) -> Result<DriveItem, GraphError> {
        if length > i64::MAX as u64 {
            return Err(GraphError::UploadLength);
        }
        let budget = MemoryBudget::global();
        let capacity = self.limits.upload_chunk_bytes.min(budget.cap_bytes());
        let chunk = if length > capacity as u64 {
            capacity / FRAGMENT_ALIGNMENT * FRAGMENT_ALIGNMENT
        } else {
            length as usize
        };
        if length != 0 && chunk == 0 {
            return Err(GraphError::UploadMemory);
        }
        let _permit = budget
            .acquire(chunk)
            .await
            .ok_or(GraphError::UploadMemory)?;
        if length == 0
            || (length <= chunk as u64 && matches!(target.kind, UploadKind::Create { .. }))
        {
            let data = read_fragment(&mut source, chunk, true).await?;
            return self.upload_content(&target, length, data).await;
        }

        // Nonempty replacements always use the ID-addressed session API, whose
        // creation explicitly supports If-Match. No bearer goes to the session URL.
        let mut session = self.start_upload(&target).await?;
        let result = async {
            if let Some(ranges) = session.initial_ranges.take() {
                let ranges = serde_json::from_value::<Vec<String>>(ranges)
                    .map_err(|_| GraphError::InvalidUploadResponse)?;
                validate_ack(&ranges, 0, length)?;
            }
            let mut start = 0;
            loop {
                let size = (length - start).min(chunk as u64) as usize;
                let end = start + size as u64;
                let final_fragment = end == length;
                let data = read_fragment(&mut source, size, final_fragment).await?;
                let request = self
                    .http
                    .put(session.location().clone())
                    .header(header::CONTENT_LENGTH, size)
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{}/{length}", end - 1),
                    )
                    .body(data);
                let response = self.send(request).await?;
                if final_fragment {
                    break self.upload_result(response, &target, length).await;
                }
                let ack: UploadAck = self
                    .decode_json(expect_status(response, StatusCode::ACCEPTED)?)
                    .await?;
                validate_ack(&ack.next_expected_ranges, end, length)?;
                start = end;
            }
        }
        .await;
        if result.is_err() {
            session.cancel().await;
        }
        session.url = None;
        result
    }

    async fn upload_content(
        &self,
        target: &UploadTarget<'_>,
        length: u64,
        data: Vec<u8>,
    ) -> Result<DriveItem, GraphError> {
        let request = match &target.kind {
            UploadKind::Replace { id, if_match } => self
                .http
                .put(self.item_url(id, Some("content"))?)
                .header(header::IF_MATCH, if_match.clone()),
            UploadKind::Create { .. } => {
                let mut url = self.named_item_action(target.parent, target.name, "content")?;
                url.query_pairs_mut()
                    .append_pair("@microsoft.graph.conflictBehavior", target.behavior());
                self.http.put(url)
            }
        };
        let request = request
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, length)
            .body(data);
        let response = self.graph_send(request).await?;
        self.upload_result(response, target, length).await
    }

    async fn start_upload(&self, target: &UploadTarget<'_>) -> Result<UploadSession, GraphError> {
        let request = match &target.kind {
            UploadKind::Replace { id, if_match } => self
                .http
                .post(self.item_url(id, Some("createUploadSession"))?)
                .header(header::IF_MATCH, if_match.clone()),
            UploadKind::Create { .. } => self.http.post(self.named_item_action(
                target.parent,
                target.name,
                "createUploadSession",
            )?),
        };
        // Graph requires the new file name in `item.name` when the session URL
        // addresses the item path. Replacement sessions stay ID-addressed and
        // keep the previous body.
        let body = match &target.kind {
            UploadKind::Replace { .. } => {
                json!({"item": {"@microsoft.graph.conflictBehavior": target.behavior()}})
            }
            UploadKind::Create { .. } => json!({"item": {
                "@microsoft.graph.conflictBehavior": target.behavior(),
                "name": target.name,
            }}),
        };
        let request = request.json(&body);
        let response = expect_status(self.graph_send(request).await?, StatusCode::OK)?;
        let session: SessionResponse = self.decode_json(response).await?;
        let url = preauthenticated_url(&self.base, &session.upload_url)
            .filter(|url| url.as_str() == session.upload_url)
            .ok_or(GraphError::InvalidUploadLocation)?;
        Ok(UploadSession {
            client: self.clone(),
            url: Some(url),
            initial_ranges: session.next_expected_ranges,
        })
    }

    async fn upload_result(
        &self,
        response: Response,
        target: &UploadTarget<'_>,
        length: u64,
    ) -> Result<DriveItem, GraphError> {
        if !matches!(response.status(), StatusCode::OK | StatusCode::CREATED) {
            return Err(GraphError::Status(response.status()));
        }
        let item = self.decode_json(response).await?;
        target.validate(&item, length)?;
        Ok(item)
    }
}

async fn read_fragment(
    source: &mut Pin<Box<dyn AsyncRead + Send>>,
    size: usize,
    final_fragment: bool,
) -> Result<Vec<u8>, GraphError> {
    let mut data = Vec::new();
    data.try_reserve_exact(size)
        .map_err(|_| GraphError::UploadMemory)?;
    data.resize(size, 0);
    source
        .read_exact(&mut data)
        .await
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => GraphError::UploadLength,
            _ => GraphError::UploadSource,
        })?;
    if final_fragment
        && source
            .read(&mut [0])
            .await
            .map_err(|_| GraphError::UploadSource)?
            != 0
    {
        return Err(GraphError::UploadLength);
    }
    Ok(data)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionResponse {
    upload_url: String,
    next_expected_ranges: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadAck {
    next_expected_ranges: Vec<String>,
}

fn validate_ack(ranges: &[String], next: u64, length: u64) -> Result<(), GraphError> {
    // Sequential uploads leave only the trailing span missing. Graph can express it
    // with or without the inclusive end. Do not use the server's range as a chunk size.
    if let [range] = ranges {
        if let Some((start, end)) = range.split_once('-') {
            if start == next.to_string() && (end.is_empty() || end == (length - 1).to_string()) {
                return Ok(());
            }
        }
    }
    Err(GraphError::InvalidUploadResponse)
}

struct UploadSession {
    client: GraphClient,
    url: Option<Url>,
    initial_ranges: Option<Value>,
}

impl UploadSession {
    fn location(&self) -> &Url {
        self.url.as_ref().expect("active upload session")
    }

    async fn cancel(&self) {
        Self::cancel_at(&self.client, self.location().clone()).await;
    }

    async fn cancel_at(client: &GraphClient, url: Url) {
        let request = client
            .http
            .delete(url)
            .timeout(client.limits.read_idle_timeout);
        // A failed cancellation must not hide the original error.
        let _ = client
            .send(request)
            .await
            .and_then(|response| expect_status(response, StatusCode::NO_CONTENT));
    }
}

impl Drop for UploadSession {
    fn drop(&mut self) {
        // A dropped/aborted transfer future cannot await cleanup. The runtime may
        // already be shutting down, in which case Graph expires the session itself.
        if let (Some(url), Ok(runtime)) = (self.url.take(), tokio::runtime::Handle::try_current()) {
            let client = self.client.clone();
            runtime.spawn(async move { Self::cancel_at(&client, url).await });
        }
    }
}
