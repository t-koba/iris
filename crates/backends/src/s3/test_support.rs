//! Synthetic S3 HTTP fixture shared by S3 unit tests and the transfer
//! integrated Move-cancellation test.
//!
//! Compiled only for tests or with `s3-test-support`; never in normal
//! product builds. The mock transport avoids network access while the real
//! `S3Adapter` and its default-endpoint Move policy stay in the path.

use super::adapter::{S3Adapter, S3Config};
use aws_sdk_s3::config::http::{HttpRequest, HttpResponse};
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::primitives::SdkBody;
use aws_smithy_runtime_api::client::http::{
    HttpClient, HttpConnector, HttpConnectorFuture, HttpConnectorSettings, SharedHttpConnector,
};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_runtime_api::http::Headers;
use iris_core_domain::types::object::BackendId;
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, Notify};

pub(crate) type ResponseGate = (usize, oneshot::Sender<()>, oneshot::Receiver<()>);

#[derive(Clone, Debug)]
pub(crate) struct MockHttp {
    pub(crate) responses: Arc<Mutex<VecDeque<Result<HttpResponse, ConnectorError>>>>,
    pub(crate) requests: Arc<Mutex<Vec<(String, String)>>>,
    pub(crate) conditions: Arc<Mutex<Vec<Option<String>>>>,
    pub(crate) bodies: Arc<Mutex<Vec<(usize, u64)>>>,
    pub(crate) copy_sources: Arc<Mutex<Vec<String>>>,
    pub(crate) ranges: Arc<Mutex<Vec<String>>>,
    pub(crate) copy_ranges: Arc<Mutex<Vec<String>>>,
    pub(crate) create_headers: Arc<Mutex<Vec<Headers>>>,
    pub(crate) completion_bodies: Arc<Mutex<Vec<String>>>,
    pub(crate) gate: Arc<Mutex<Option<ResponseGate>>>,
    pub(crate) request_sent: Arc<Notify>,
}

impl HttpClient for MockHttp {
    fn http_connector(
        &self,
        _: &HttpConnectorSettings,
        _: &RuntimeComponents,
    ) -> SharedHttpConnector {
        SharedHttpConnector::new(self.clone())
    }
}

impl HttpConnector for MockHttp {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        self.conditions
            .lock()
            .unwrap()
            .push(request.headers().get("if-none-match").map(str::to_owned));
        if let Some(source) = request.headers().get("x-amz-copy-source") {
            self.copy_sources.lock().unwrap().push(source.to_owned());
        }
        if let Some(range) = request.headers().get("range") {
            self.ranges.lock().unwrap().push(range.to_owned());
        }
        if let Some(range) = request.headers().get("x-amz-copy-source-range") {
            self.copy_ranges.lock().unwrap().push(range.to_owned());
        }
        let uri = request.uri().to_string();
        if uri.contains("?uploads") {
            self.create_headers
                .lock()
                .unwrap()
                .push(request.headers().clone());
        }
        let completion = request.method() == "POST" && uri.contains("uploadId=");
        let index = {
            let mut requests = self.requests.lock().unwrap();
            let index = requests.len();
            requests.push((request.method().to_string(), uri));
            index
        };
        let gate = self.gate.lock().unwrap().take_if(|gate| gate.0 == index);
        self.request_sent.notify_one();
        let response = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected S3 request (possibly a write after a failed HEAD)");
        let bodies = self.bodies.clone();
        let aws_chunked = request
            .headers()
            .get("x-amz-decoded-content-length")
            .is_some();
        let completion_bodies = self.completion_bodies.clone();
        HttpConnectorFuture::new(async move {
            let body = aws_sdk_s3::primitives::ByteStream::new(request.into_body())
                .collect()
                .await
                .map_err(|err| ConnectorError::io(Box::new(err)))?
                .into_bytes();
            let signature = if aws_chunked {
                body_signature(&decode_aws_chunks(&body))
            } else {
                body_signature(&body)
            };
            bodies.lock().unwrap().push(signature);
            if completion {
                completion_bodies
                    .lock()
                    .unwrap()
                    .push(std::str::from_utf8(&body).unwrap().to_owned());
            }
            if let Some((_, started, resume)) = gate {
                let _ = started.send(());
                let _ = resume.await;
            }
            response
        })
    }
}

// UploadPart can use an SDK-generated checksum trailer for streaming request bodies.
pub(crate) fn decode_aws_chunks(mut body: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    loop {
        let newline = body.windows(2).position(|w| w == b"\r\n").unwrap();
        let size =
            usize::from_str_radix(std::str::from_utf8(&body[..newline]).unwrap(), 16).unwrap();
        if size == 0 {
            return data;
        }
        body = &body[newline + 2..];
        data.extend_from_slice(&body[..size]);
        assert_eq!(&body[size..size + 2], b"\r\n");
        body = &body[size + 2..];
    }
}

pub(crate) fn body_signature(body: &[u8]) -> (usize, u64) {
    let mut hash = DefaultHasher::new();
    body.hash(&mut hash);
    (body.len(), hash.finish())
}

pub(crate) fn response(
    status: u16,
    body: impl Into<SdkBody>,
) -> Result<HttpResponse, ConnectorError> {
    Ok(HttpResponse::new(status.try_into().unwrap(), body.into()))
}

pub(crate) fn mock_http(responses: Vec<Result<HttpResponse, ConnectorError>>) -> MockHttp {
    MockHttp {
        responses: Arc::new(Mutex::new(responses.into())),
        requests: Default::default(),
        conditions: Default::default(),
        bodies: Default::default(),
        copy_sources: Default::default(),
        ranges: Default::default(),
        copy_ranges: Default::default(),
        create_headers: Default::default(),
        completion_bodies: Default::default(),
        gate: Default::default(),
        request_sent: Default::default(),
    }
}

pub(crate) fn synthetic_client(http: MockHttp) -> aws_sdk_s3::Client {
    let config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new(
            "synthetic-key",
            "synthetic-secret",
            None,
            None,
            "test",
        ))
        .endpoint_url("https://s3.test")
        .force_path_style(true)
        .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled())
        .http_client(http)
        .build();
    aws_sdk_s3::Client::from_conf(config)
}

// Index of the first UploadPartCopy in the canned Move-cancellation sequence.
const MOVE_CANCEL_PART_ONE_INDEX: usize = 6;

/// Observation handle for the canned pinned-Move cancellation sequence.
/// Exposes only request summaries and counts; Smithy/AWS HTTP types stay inside.
#[doc(hidden)]
pub struct MoveCancelHandle {
    inner: MockHttp,
}

impl MoveCancelHandle {
    /// Snapshot of `(method, uri)` for every S3 request issued so far.
    #[doc(hidden)]
    pub fn requests(&self) -> Vec<(String, String)> {
        self.inner.requests.lock().unwrap().clone()
    }

    /// Number of canned responses not yet consumed.
    #[doc(hidden)]
    pub fn pending_responses(&self) -> usize {
        self.inner.responses.lock().unwrap().len()
    }

    /// Snapshot of server-side copy sources, including any version query.
    #[doc(hidden)]
    pub fn copy_sources(&self) -> Vec<String> {
        self.inner.copy_sources.lock().unwrap().clone()
    }

    /// Hold the first UploadPartCopy response until resumed.
    /// Returns `(started, resume)`: `started` resolves once the part is issued,
    /// `resume` unblocks its synthetic response.
    #[doc(hidden)]
    pub fn hold_part_one(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started_tx, started_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        *self.inner.gate.lock().unwrap() =
            Some((MOVE_CANCEL_PART_ONE_INDEX, started_tx, resume_rx));
        (started_rx, resume_tx)
    }
}

/// Real `S3Adapter` on synthetic transport with the canned two-part pinned-Move
/// cancellation sequence queued.
///
/// The adapter uses the default-endpoint policy (`endpoint_url: None`) so exact
/// version Moves stay enabled; only the SDK transport endpoint is synthetic.
/// Queue: pin HEAD, executor stat, destination preflight 404, copy-probe HEAD,
/// tagging, CreateMultipartUpload, UploadPartCopy part 1 (gated), abort.
#[doc(hidden)]
pub fn pinned_move_cancel(version: &str, size: u64) -> (S3Adapter, MoveCancelHandle) {
    fn headed(
        status: u16,
        body: &str,
        headers: &[(&'static str, String)],
    ) -> Result<HttpResponse, ConnectorError> {
        let mut response = response(status, SdkBody::from(body.as_bytes().to_vec()))?;
        for (name, value) in headers {
            response.headers_mut().insert(*name, value.clone());
        }
        Ok(response)
    }

    fn sized_head(version: &str, size: u64) -> Result<HttpResponse, ConnectorError> {
        headed(
            200,
            "",
            &[
                ("etag", "\"same-etag\"".to_owned()),
                ("x-amz-version-id", version.to_owned()),
                ("content-length", size.to_string()),
            ],
        )
    }

    let tagging = headed(
        200,
        "<Tagging><TagSet></TagSet></Tagging>",
        &[("x-amz-version-id", version.to_owned())],
    )
    .unwrap();
    let create = headed(
        200,
        "<InitiateMultipartUploadResult><UploadId>first</UploadId></InitiateMultipartUploadResult>",
        &[],
    )
    .unwrap();
    let part_one = headed(
        200,
        "<CopyPartResult><ETag>\"opaque-one\"</ETag></CopyPartResult>",
        &[("x-amz-copy-source-version-id", version.to_owned())],
    )
    .unwrap();
    let abort = headed(204, "", &[]).unwrap();
    let responses = vec![
        sized_head(version, size),
        sized_head(version, size),
        headed(404, "", &[]),
        sized_head(version, size),
        Ok(tagging),
        Ok(create),
        Ok(part_one),
        Ok(abort),
    ];
    let http = mock_http(responses);
    let client = synthetic_client(http.clone());
    let adapter = S3Adapter::with_test_client(
        S3Config {
            bucket: "archive".into(),
            prefix: None,
            // Default-endpoint policy enables exact-version Moves; the SDK
            // endpoint above is synthetic mock transport only.
            endpoint_url: None,
            custom_endpoint_conditional_writes_confirmed: false,
            region: "us-east-1".into(),
        },
        BackendId("s3:test".into()),
        client,
    );
    let handle = MoveCancelHandle { inner: http };
    (adapter, handle)
}
