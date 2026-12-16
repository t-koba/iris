use super::super::*;
use crate::s3::test_support::{mock_http, response, synthetic_client, MockHttp};
use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::primitives::SdkBody;
use aws_smithy_runtime_api::client::result::ConnectorError;

pub(super) fn adapter(
    responses: Vec<Result<HttpResponse, ConnectorError>>,
) -> (S3Adapter, MockHttp) {
    adapter_with_prefix(responses, None)
}

pub(super) fn adapter_with_prefix(
    responses: Vec<Result<HttpResponse, ConnectorError>>,
    prefix: Option<&str>,
) -> (S3Adapter, MockHttp) {
    let http = mock_http(responses);
    let client = synthetic_client(http.clone());
    let adapter = S3Adapter::with_test_client(
        S3Config {
            bucket: "archive".into(),
            prefix: prefix.map(str::to_owned),
            endpoint_url: Some("https://s3.test".into()),
            custom_endpoint_conditional_writes_confirmed: true,
            region: "us-east-1".into(),
        },
        BackendId("s3:test".into()),
        client,
    );
    (adapter, http)
}

pub(super) fn object(path: &str) -> ObjectRef {
    ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: BackendId("s3:test".into()),
            stable_id: StableId(path.into()),
        },
        parent_stable_id: None,
        display_path: path.into(),
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Write {
    Bytes,
    Reader,
    Copy,
    Multipart,
}

impl Write {
    pub(super) async fn run(
        self,
        adapter: &S3Adapter,
        policy: ConflictResolution,
    ) -> Result<(), BackendError> {
        let dst = object("file.txt");
        match self {
            Self::Bytes => adapter.write_object(&dst, vec![], policy).await.map(|_| ()),
            Self::Reader => adapter
                .write_from_reader(&dst, Box::pin(tokio::io::empty()), Some(0), policy)
                .await
                .map(|_| ()),
            Self::Copy => adapter
                .copy(
                    &ObjectRef {
                        context: Some(ObjectContext::new(ObjectSizeHint(1))),
                        ..object("source.txt")
                    },
                    &dst,
                    CopyOptions {
                        on_conflict: policy,
                    },
                )
                .await
                .map(|_| ()),
            Self::Multipart => adapter
                .create_multipart_upload(&dst, policy)
                .await
                .map(|_| ()),
        }
    }

    pub(super) fn success(self) -> Result<HttpResponse, ConnectorError> {
        response(
            200,
            match self {
                Self::Bytes | Self::Reader => "",
                Self::Copy => "<CopyObjectResult><ETag>test</ETag></CopyObjectResult>",
                Self::Multipart => "<InitiateMultipartUploadResult><UploadId>test</UploadId></InitiateMultipartUploadResult>",
            },
        )
    }
}

pub(super) const COPY_VERSION: &str = "old+/=&?";
pub(super) const COPY_DST: &str = "target.txt";
pub(super) type MockResponse = Result<HttpResponse, ConnectorError>;
pub(super) const FAST_SRC_VERSION: &str = "src-version-1";
pub(super) const FAST_DST_VERSION: &str = "dst-version-1";

pub(super) fn version_response(
    mut response: Result<HttpResponse, ConnectorError>,
    version: Option<&str>,
) -> Result<HttpResponse, ConnectorError> {
    let headers = response.as_mut().unwrap().headers_mut();
    headers.insert("etag", "\"same-etag\"");
    if let Some(version) = version {
        headers.insert("x-amz-version-id", version.to_owned());
    }
    response
}

pub(super) fn sized_head(version: Option<&str>, size: u64) -> MockResponse {
    let mut head = version_response(response(200, ""), version)?;
    head.headers_mut()
        .insert("content-length", size.to_string());
    Ok(head)
}

pub(super) fn tagging(version: Option<&str>, tag_xml: &str) -> MockResponse {
    version_response(
        response(
            200,
            format!("<Tagging><TagSet>{tag_xml}</TagSet></Tagging>"),
        ),
        version,
    )
}

pub(super) fn copied_part(version: Option<&str>, e_tag_xml: &str) -> MockResponse {
    let mut part = response(200, format!("<CopyPartResult>{e_tag_xml}</CopyPartResult>"))?;
    if let Some(version) = version {
        part.headers_mut()
            .insert("x-amz-copy-source-version-id", version.to_owned());
    }
    Ok(part)
}

pub(super) fn pinned_parts() -> [MockResponse; 2] {
    [
        copied_part(Some(COPY_VERSION), "<ETag>\"opaque&amp;one\"</ETag>"),
        copied_part(Some(COPY_VERSION), "<ETag>opaque-two</ETag>"),
    ]
}

pub(super) fn start_upload(id: u8) -> Result<HttpResponse, ConnectorError> {
    response(
        200,
        if id == 1 {
            "<InitiateMultipartUploadResult><UploadId>first</UploadId></InitiateMultipartUploadResult>"
        } else {
            "<InitiateMultipartUploadResult><UploadId>second</UploadId></InitiateMultipartUploadResult>"
        },
    )
}

pub(super) fn completed_upload() -> Result<HttpResponse, ConnectorError> {
    response(
        200,
        "<CompleteMultipartUploadResult><ETag>test</ETag></CompleteMultipartUploadResult>",
    )
}

pub(super) async fn pinned_copy_adapter(
    responses: Vec<MockResponse>,
) -> (S3Adapter, MockHttp, ObjectRef) {
    let (mut adapter, http) = adapter_with_prefix(
        [sized_head(Some(COPY_VERSION), 1)]
            .into_iter()
            .chain(responses)
            .collect(),
        Some("prefix"),
    );
    adapter.config.endpoint_url = None;
    let source = adapter
        .pin_move_source(&object("dir/a ?+#%é.txt"))
        .await
        .unwrap();
    (adapter, http, source)
}

pub(super) async fn copy_to_target(
    adapter: &S3Adapter,
    source: &ObjectRef,
    on_conflict: ConflictResolution,
) -> Result<OperationTicket, BackendError> {
    adapter
        .copy(source, &object(COPY_DST), CopyOptions { on_conflict })
        .await
}

pub(super) fn copy_with_source_version(version: Option<&str>) -> MockResponse {
    let mut copy = Write::Copy.success()?;
    if let Some(version) = version {
        copy.headers_mut()
            .insert("x-amz-copy-source-version-id", version.to_owned());
    }
    Ok(copy)
}

pub(super) fn copy_get(body: impl Into<SdkBody>, length: Option<&str>) -> HttpResponse {
    let mut get = response(200, body).unwrap();
    if let Some(length) = length {
        get.headers_mut()
            .insert("content-length", length.to_owned());
    }
    get.headers_mut().insert("etag", "opaque-not-a-revision");
    get
}

pub(super) fn uploaded_part(token: &str) -> MockResponse {
    let mut part = response(200, "")?;
    part.headers_mut().insert("etag", token.to_owned());
    Ok(part)
}

pub(super) fn streamed_copy_adapter(
    responses: Vec<MockResponse>,
) -> (S3Adapter, MockHttp, ObjectRef) {
    let (mut s3, http) = adapter(responses);
    s3.config.endpoint_url = None;
    (s3, http, object("source.txt"))
}
