use super::super::multipart::{COPY_PART_MAX_BYTES, MULTIPART_MAX_OBJECT_BYTES};
use super::super::*;
use super::common::*;
use crate::s3::test_support::{body_signature, response};
use aws_sdk_s3::primitives::SdkBody;
use aws_smithy_runtime_api::client::result::ConnectorError;

fn list_copy_source(size: u64) -> MockResponse {
    response(
        200,
        format!("<ListBucketResult><Contents><Key>source.txt</Key><Size>{size}</Size></Contents></ListBucketResult>"),
    )
}

async fn copy_source(adapter: &S3Adapter, listed_size: Option<u64>) -> ObjectRef {
    let Some(size) = listed_size else {
        return object("source.txt"); // A restored job has no listing context.
    };
    let page = adapter.list_names(&object(""), None).await.unwrap();
    let [ListedEntry::WithMeta(entry)] = page.entries.as_slice() else {
        panic!("expected one source entry with metadata");
    };
    assert_eq!(entry.size, Some(size));
    entry.name.object_ref.clone()
}

#[tokio::test]
async fn ordinary_multipart_copy_uses_the_50_tb_object_ceiling_not_part_arithmetic() {
    const {
        assert!(MULTIPART_MAX_OBJECT_BYTES == 50_000_000_000_000);
        assert!(MULTIPART_MAX_OBJECT_BYTES < 10_000 * COPY_PART_MAX_BYTES);
    };

    let (mut at_limit_adapter, http) = adapter(vec![
        response(404, ""),
        sized_head(Some(COPY_VERSION), MULTIPART_MAX_OBJECT_BYTES),
        tagging(Some(COPY_VERSION), ""),
        start_upload(1),
        copied_part(Some(COPY_VERSION), "<ETag>first</ETag>"),
        copied_part(Some("different"), "<ETag>second</ETag>"),
        response(204, ""),
    ]);
    at_limit_adapter.config.endpoint_url = None;
    assert!(copy_to_target(
        &at_limit_adapter,
        &object("source.txt"),
        ConflictResolution::Fail
    )
    .await
    .is_err());
    {
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 7);
        assert_eq!(requests[3].0, "POST");
        assert_eq!(requests[6].0, "DELETE");
        assert!(http.completion_bodies.lock().unwrap().is_empty());
    }

    let (mut adapter, http) = adapter(vec![
        response(404, ""),
        sized_head(Some(COPY_VERSION), MULTIPART_MAX_OBJECT_BYTES + 1),
    ]);
    adapter.config.endpoint_url = None;
    assert!(matches!(
        copy_to_target(&adapter, &object("source.txt"), ConflictResolution::Fail).await,
        Err(BackendError::Unsupported {
            operation: "S3 copy exceeds the multipart object size limit"
        })
    ));
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(http.create_headers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ordinary_large_copy_pins_all_parts_to_the_current_version() {
    for listed_size in [Some(COPY_OBJECT_MAX_BYTES + 1), None] {
        let mut responses: Vec<_> = listed_size.into_iter().map(list_copy_source).collect();
        responses.extend([
            response(404, ""), // Destination preflight.
            sized_head(Some(COPY_VERSION), COPY_PART_MAX_BYTES + 1),
            tagging(Some(COPY_VERSION), ""),
            start_upload(1),
        ]);
        responses.extend(pinned_parts());
        responses.push(completed_upload());
        let (mut s3, http) = adapter(responses);
        s3.config.endpoint_url = None;
        let source = copy_source(&s3, listed_size).await;
        copy_to_target(&s3, &source, ConflictResolution::Fail)
            .await
            .unwrap();

        let offset = usize::from(listed_size.is_some());
        let requests = http.requests.lock().unwrap();
        let [dst_head, src_head, tags, create, part_one, part_two, complete] = &requests[offset..]
        else {
            panic!("unexpected copy requests: {requests:?}");
        };
        assert_eq!(dst_head.0, "HEAD");
        assert!(dst_head.1.ends_with("/target.txt"));
        assert_eq!(src_head.0, "HEAD");
        assert!(src_head.1.ends_with("/source.txt")); // HEAD reads the current version.
        assert_eq!(tags.0, "GET");
        assert!(tags.1.contains("/source.txt?tagging"));
        assert!(tags.1.contains("versionId=old%2B%2F%3D%26%3F"));
        assert_eq!(create.0, "POST");
        assert!(create.1.contains("?uploads"));
        for part in [part_one, part_two] {
            assert_eq!(part.0, "PUT");
            assert!(part.1.contains("uploadId=first"));
        }
        assert_eq!(complete.0, "POST");
        assert!(complete.1.contains("uploadId=first"));
        assert_eq!(
            *http.copy_sources.lock().unwrap(),
            ["archive/source.txt?versionId=old%2B%2F%3D%26%3F"; 2]
        );
        assert_eq!(
            *http.copy_ranges.lock().unwrap(),
            ["bytes=0-5368709119", "bytes=5368709120-5368709120"]
        );
        assert_eq!(
            http.conditions.lock().unwrap()[offset + 6].as_deref(),
            Some("*")
        );
    }
}

#[tokio::test]
async fn ordinary_large_versionless_copy_streams_one_whole_get_with_metadata_and_tags() {
    use futures_util::StreamExt;
    const FRAME: usize = 64 * 1024;
    let metadata = [
        ("x-amz-meta-caption", "from GET"),
        ("content-type", "image/tiff"),
        ("content-disposition", "inline; filename=a.tiff"),
        ("content-encoding", "gzip"),
        ("content-language", "ja"),
        ("cache-control", "max-age=30"),
        ("expires", "Wed, 21 Oct 2015 07:28:00 GMT"),
        ("x-amz-website-redirect-location", "/new-location"),
    ];
    for version in [None, Some(""), Some("null")] {
        // HEAD selects the route but the key has shrunk before GET. Generate
        // multiple stream frames and cross a part boundary within a frame.
        let large = COPY_OBJECT_MAX_BYTES + 1;
        let frame = bytes::Bytes::from(vec![42; FRAME]);
        let stream = futures_util::stream::repeat(Ok::<_, std::convert::Infallible>(frame))
            .take(MULTIPART_CHUNK_BYTES / FRAME - 1)
            .chain(futures_util::stream::iter([Ok(bytes::Bytes::from(
                vec![7; FRAME + 1],
            ))]));
        let mut get = copy_get(
            SdkBody::from_body_1_x(reqwest::Body::wrap_stream(stream)),
            Some(&(MULTIPART_CHUNK_BYTES + 1).to_string()),
        );
        get.headers_mut().insert("x-amz-tagging-count", "2");
        for (name, value) in metadata {
            get.headers_mut().insert(name, value);
        }
        let mut head = sized_head(version, large).unwrap();
        head.headers_mut().insert("x-amz-meta-caption", "from HEAD");
        head.headers_mut().insert("etag", "not-a-version");
        let (mut s3, http) = adapter(vec![
            list_copy_source(large), response(404, ""), Ok(head), Ok(get),
            tagging(None, "<Tag><Key>sp ace</Key><Value>+&amp;=/日</Value></Tag><Tag><Key>empty</Key><Value></Value></Tag>"),
            start_upload(1), uploaded_part("opaque-one"), uploaded_part("opaque-two"), completed_upload(),
        ]);
        s3.config.endpoint_url = None;
        let source = copy_source(&s3, Some(large)).await;
        copy_to_target(&s3, &source, ConflictResolution::Fail)
            .await
            .unwrap();

        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 9);
        assert_eq!(
            requests[3],
            (
                "GET".into(),
                "https://s3.test/archive/source.txt?x-id=GetObject".into()
            )
        );
        assert_eq!(
            requests[4],
            (
                "GET".into(),
                "https://s3.test/archive/source.txt?tagging".into()
            )
        );
        assert!(http.ranges.lock().unwrap().is_empty());
        assert!(http.copy_sources.lock().unwrap().is_empty());
        for (idx, number) in [(6, 1), (7, 2)] {
            assert_eq!(requests[idx].0, "PUT");
            assert!(requests[idx].1.contains("x-id=UploadPart&"));
            assert!(requests[idx].1.contains(&format!("partNumber={number}")));
        }
        let headers = http.create_headers.lock().unwrap();
        for (name, value) in metadata {
            assert_eq!(headers[0].get(name), Some(value), "{name}");
        }
        assert_eq!(
            headers[0].get("x-amz-tagging"),
            Some("sp%20ace=%2B%26%3D%2F%E6%97%A5&empty=")
        );
        let conditions = http.conditions.lock().unwrap();
        assert!(conditions[..8].iter().all(Option::is_none));
        assert_eq!(conditions[8].as_deref(), Some("*"));
        let mut expected = vec![42; MULTIPART_CHUNK_BYTES - FRAME];
        expected.resize(MULTIPART_CHUNK_BYTES, 7);
        assert_eq!(
            http.bodies.lock().unwrap()[6..8],
            [body_signature(&expected), body_signature(&[7])]
        );
        let completion = &http.completion_bodies.lock().unwrap()[0];
        assert!(completion.contains(concat!(
            "<Part><ETag>opaque-one</ETag><PartNumber>1</PartNumber></Part>",
            "<Part><ETag>opaque-two</ETag><PartNumber>2</PartNumber></Part>"
        )));
    }
}

#[tokio::test]
async fn streamed_copy_rejects_invalid_get_or_tags_before_creating_upload() {
    let (s3, http, source) =
        streamed_copy_adapter(vec![sized_head(None, SINGLE_GET_MAX_BYTES + 1)]);
    assert!(matches!(
        copy_to_target(&s3, &source, ConflictResolution::Overwrite).await,
        Err(BackendError::Unsupported { operation }) if operation.contains("5 TB")
    ));
    assert_eq!(http.requests.lock().unwrap().len(), 1);

    let get = || copy_get("abc", Some("3"));
    let with_header = |name: &'static str, value: &'static str| {
        let mut get = get();
        get.headers_mut().insert(name, value);
        get
    };
    let mut partial = response(206, "abc").unwrap();
    partial.headers_mut().insert("content-length", "3");
    for (get, tags, oversize) in [
        (copy_get("", None), None, false),
        (copy_get("", Some("-1")), None, false),
        (copy_get("", Some("NaN")), None, false),
        (
            copy_get("", Some(&(SINGLE_GET_MAX_BYTES + 1).to_string())),
            None,
            true,
        ),
        (partial, None, false),
        (with_header("content-range", "bytes 0-2/4"), None, false),
        (with_header("x-amz-missing-meta", "1"), None, false),
        (with_header("expires", "not a date"), None, false),
        (
            get(),
            Some(response(403, "<Error><Code>AccessDenied</Code></Error>")),
            false,
        ),
        (get(), Some(response(200, "<Tagging/>")), false),
        (
            get(),
            Some(tagging(None, "<Tag><Key>missing-value</Key></Tag>")),
            false,
        ),
        (
            with_header("x-amz-tagging-count", "1"),
            Some(tagging(None, "")),
            false,
        ),
        (get(), Some(tagging(Some("other-version"), "")), false),
    ] {
        let mut responses = vec![sized_head(None, COPY_OBJECT_MAX_BYTES + 1), Ok(get)];
        let count = 2 + usize::from(tags.is_some());
        responses.extend(tags);
        let (s3, http, source) = streamed_copy_adapter(responses);
        let result = copy_to_target(&s3, &source, ConflictResolution::Overwrite).await;
        if oversize {
            assert!(
                matches!(result, Err(BackendError::Unsupported { operation }) if operation.contains("5 TB"))
            );
        } else {
            assert!(
                matches!(result, Err(BackendError::Network(_))),
                "{result:?}"
            );
        }
        assert!(http.create_headers.lock().unwrap().is_empty());
        assert_eq!(http.requests.lock().unwrap().len(), count);
    }
}

#[tokio::test]
async fn streamed_copy_aborts_on_length_mismatch_or_nonretryable_conflict() {
    for (length, policy, status) in [
        (2, ConflictResolution::Overwrite, None), // longer than declared
        (4, ConflictResolution::Overwrite, None), // shorter than declared
        (3, ConflictResolution::Fail, Some(412)),
    ] {
        let conditional = !matches!(policy, ConflictResolution::Overwrite);
        let mut responses = conditional
            .then(|| response(404, ""))
            .into_iter()
            .collect::<Vec<_>>();
        responses.extend([
            sized_head(Some("null"), COPY_OBJECT_MAX_BYTES + 1),
            Ok(copy_get("abc", Some(&length.to_string()))),
            tagging(None, ""),
            start_upload(1),
            uploaded_part("token"),
        ]);
        responses.extend(
            status.map(|status| response(status, "<Error><Code>PreconditionFailed</Code></Error>")),
        );
        responses.push(response(204, ""));
        let count = responses.len();
        let (s3, http, source) = streamed_copy_adapter(responses);
        let result = copy_to_target(&s3, &source, policy).await;
        if status == Some(412) {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
        } else {
            assert!(result.is_err());
        }
        assert_eq!(
            http.completion_bodies.lock().unwrap().len(),
            usize::from(status.is_some())
        );
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), count);
        assert_eq!(requests[count - 1].0, "DELETE");
        assert!(requests[count - 1]
            .1
            .contains("target.txt?x-id=AbortMultipartUpload&uploadId=first"));
        if conditional {
            assert_eq!(
                http.conditions.lock().unwrap()[count - 2].as_deref(),
                Some("*")
            );
        }
    }
}

#[tokio::test]
async fn streamed_copy_retries_completion_conflicts_with_a_fresh_get() {
    for (policy, status, second_key) in [
        (ConflictResolution::Fail, 409, "target.txt?uploads"),
        (
            ConflictResolution::Rename,
            412,
            "target%20%281%29.txt?uploads",
        ),
    ] {
        let responses = vec![
            response(404, ""), // Initial destination check.
            sized_head(Some("null"), COPY_OBJECT_MAX_BYTES + 1),
            Ok(copy_get("old", Some("3"))),
            tagging(None, ""),
            start_upload(1),
            uploaded_part("old-token"),
            response(
                status,
                if status == 409 {
                    "<Error><Code>ConditionalRequestConflict</Code></Error>"
                } else {
                    "<Error><Code>PreconditionFailed</Code></Error>"
                },
            ),
            response(204, ""), // Abort the first upload before resolving again.
            response(404, ""), // Destination check for the retry.
            Ok(copy_get("new", Some("3"))),
            tagging(None, ""),
            start_upload(2),
            uploaded_part("new-token"),
            completed_upload(),
        ];
        let (s3, http, source) = streamed_copy_adapter(responses);
        copy_to_target(&s3, &source, policy).await.unwrap();

        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 14);
        assert_eq!(
            requests
                .iter()
                .filter(|(method, uri)| { method == "GET" && uri.contains("x-id=GetObject") })
                .count(),
            2
        );
        assert!(requests[11].1.contains(second_key));
        assert_eq!(requests[7].0, "DELETE");
        assert_eq!(requests[13].0, "POST");
        assert!(http.ranges.lock().unwrap().is_empty());
        let bodies = http.bodies.lock().unwrap();
        assert_eq!(bodies[5], body_signature(b"old"));
        assert_eq!(bodies[12], body_signature(b"new"));
        let conditions = http.conditions.lock().unwrap();
        assert_eq!(conditions[6].as_deref(), Some("*"));
        assert_eq!(conditions[13].as_deref(), Some("*"));
    }
}

#[tokio::test]
async fn ordinary_copyobject_encodes_current_source_key_without_pinning() {
    let (mut s3, http) = adapter_with_prefix(
        vec![sized_head(None, 1), Write::Copy.success()],
        Some("prefix"),
    );
    s3.config.endpoint_url = None;
    s3.copy(
        &object("dir/literal%2F +?#é.txt"),
        &object(COPY_DST),
        CopyOptions {
            on_conflict: ConflictResolution::Overwrite,
        },
    )
    .await
    .unwrap();

    assert_eq!(
        *http.copy_sources.lock().unwrap(),
        ["archive/prefix/dir/literal%252F%20%2B%3F%23%C3%A9.txt"]
    );
    assert!(!http.copy_sources.lock().unwrap()[0].contains("versionId="));
    assert_eq!(http.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn ordinary_known_small_copy_does_not_head_or_fall_back() {
    for (copy_response, succeeds) in [
        (Write::Copy.success(), true),
        (
            response(400, "<Error><Code>EntityTooLarge</Code></Error>"),
            false,
        ),
    ] {
        let (s3, http) = adapter(vec![list_copy_source(COPY_OBJECT_MAX_BYTES), copy_response]);
        let source = copy_source(&s3, Some(COPY_OBJECT_MAX_BYTES)).await;
        assert_eq!(
            copy_to_target(&s3, &source, ConflictResolution::Overwrite)
                .await
                .is_ok(),
            succeeds
        );
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].0, "PUT");
        assert!(requests[1].1.contains("x-id=CopyObject"));
        assert_eq!(*http.copy_sources.lock().unwrap(), ["archive/source.txt"]);
    }
}

#[tokio::test]
async fn ordinary_stale_small_hint_gives_refresh_guidance_only_for_definitive_rejection() {
    let error = "<Error><Code>InvalidRequest</Code><Message>CopyObject request made on objects larger than 5GB in size.</Message></Error>";
    for (status, expects_refresh_guidance) in [(400, true), (200, false)] {
        let (mut s3, http) = adapter(vec![
            list_copy_source(COPY_OBJECT_MAX_BYTES),
            response(status, error),
        ]);
        s3.config.endpoint_url = None;
        let source = copy_source(&s3, Some(COPY_OBJECT_MAX_BYTES)).await;
        let result = copy_to_target(&s3, &source, ConflictResolution::Overwrite).await;

        if expects_refresh_guidance {
            assert!(matches!(
                result,
                Err(BackendError::SourceListingMayBeStale { .. })
            ));
        } else {
            assert!(matches!(result, Err(BackendError::Network(_))));
        }
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].0, "PUT");
        assert!(requests[1].1.contains("x-id=CopyObject"));
        assert!(http.copy_ranges.lock().unwrap().is_empty());
    }

    // An endpoint-specific 400 is not reclassified by AWS's default-endpoint policy.
    let (s3, http) = adapter(vec![
        list_copy_source(COPY_OBJECT_MAX_BYTES),
        response(400, error),
    ]);
    let source = copy_source(&s3, Some(COPY_OBJECT_MAX_BYTES)).await;
    assert!(matches!(
        copy_to_target(&s3, &source, ConflictResolution::Overwrite).await,
        Err(BackendError::Network(_))
    ));
    {
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(http.copy_ranges.lock().unwrap().is_empty());
    }

    let (mut s3, http) = adapter(vec![
        list_copy_source(COPY_OBJECT_MAX_BYTES),
        Err(ConnectorError::timeout(
            "synthetic CopyObject timeout".into(),
        )),
    ]);
    s3.config.endpoint_url = None;
    let source = copy_source(&s3, Some(COPY_OBJECT_MAX_BYTES)).await;
    assert!(matches!(
        copy_to_target(&s3, &source, ConflictResolution::Overwrite).await,
        Err(BackendError::Network(_))
    ));
    assert_eq!(http.requests.lock().unwrap().len(), 2);
    assert!(http.copy_ranges.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ordinary_large_copy_preserves_custom_endpoint_copyobject_route() {
    let (s3, http) = adapter(vec![
        list_copy_source(COPY_OBJECT_MAX_BYTES + 1),
        Write::Copy.success(),
    ]);
    let source = copy_source(&s3, Some(COPY_OBJECT_MAX_BYTES + 1)).await;
    copy_to_target(&s3, &source, ConflictResolution::Overwrite)
        .await
        .unwrap();
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].0, "PUT");
    assert!(requests[1].1.contains("x-id=CopyObject"));
    assert!(http.copy_ranges.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ordinary_small_copy_keeps_current_object_permissions_after_size_head() {
    for (listed_size, head_version, response_version) in [
        (
            Some(COPY_OBJECT_MAX_BYTES + 1),
            Some(COPY_VERSION),
            Some("another-version"),
        ),
        (None, Some("null"), Some("null")),
        (None, None, None),
    ] {
        let mut responses: Vec<_> = listed_size.into_iter().map(list_copy_source).collect();
        responses.extend([
            sized_head(head_version, COPY_OBJECT_MAX_BYTES),
            copy_with_source_version(response_version),
        ]);
        let (mut s3, http) = adapter(responses);
        s3.config.endpoint_url = None;
        let source = copy_source(&s3, listed_size).await;
        copy_to_target(&s3, &source, ConflictResolution::Overwrite)
            .await
            .unwrap();
        let requests = http.requests.lock().unwrap();
        let [head, copy] = &requests[usize::from(listed_size.is_some())..] else {
            panic!("unexpected copy requests: {requests:?}");
        };
        assert_eq!(head.0, "HEAD");
        assert!(head.1.ends_with("/source.txt"));
        assert_eq!(copy.0, "PUT");
        assert!(copy.1.contains("x-id=CopyObject"));
        assert_eq!(*http.copy_sources.lock().unwrap(), ["archive/source.txt"]);
    }
}

#[tokio::test]
async fn pinned_copy_uses_multipart_immediately_above_copyobject_limit() {
    let (adapter, http, source) = pinned_copy_adapter(vec![
        response(404, ""),
        sized_head(Some(COPY_VERSION), COPY_OBJECT_MAX_BYTES + 1),
        tagging(Some(COPY_VERSION), ""),
        start_upload(1),
        copied_part(Some(COPY_VERSION), "<ETag>opaque-token</ETag>"),
        completed_upload(),
    ])
    .await;
    copy_to_target(&adapter, &source, ConflictResolution::Fail)
        .await
        .unwrap();
    assert_eq!(*http.copy_ranges.lock().unwrap(), ["bytes=0-5000000000"]);
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    assert!(requests.iter().any(|(method, uri)| {
        method == "PUT" && uri.contains("partNumber=1") && uri.contains("uploadId=first")
    }));
    assert!(requests
        .iter()
        .all(|(_, uri)| !uri.contains("x-id=CopyObject")));
}

#[tokio::test]
async fn pinned_copy_above_boundary_preserves_metadata_tags_and_opaque_part_tokens() {
    let metadata = [
        ("x-amz-meta-caption", "a caption"),
        ("content-type", "image/tiff"),
        ("content-disposition", "inline; filename=a.tiff"),
        ("content-encoding", "gzip"),
        ("content-language", "ja"),
        ("cache-control", "max-age=30"),
        ("expires", "Wed, 21 Oct 2015 07:28:00 GMT"),
        ("x-amz-website-redirect-location", "/new-location"),
    ];
    let mut head = sized_head(Some(COPY_VERSION), COPY_PART_MAX_BYTES + 1).unwrap();
    for (name, value) in metadata {
        head.headers_mut().insert(name, value);
    }
    let mut responses = vec![
        response(404, ""), Ok(head),
        tagging(Some(COPY_VERSION), "<Tag><Key>sp ace</Key><Value>+&amp;=/日</Value></Tag><Tag><Key>empty</Key><Value></Value></Tag>"),
        start_upload(1),
    ];
    responses.extend(pinned_parts());
    responses.push(completed_upload());
    let (adapter, http, source) = pinned_copy_adapter(responses).await;
    copy_to_target(&adapter, &source, ConflictResolution::Fail)
        .await
        .unwrap();
    let requests = http.requests.lock().unwrap();
    let source_path = "https://s3.test/archive/prefix/dir/a%20%3F%2B%23%25%C3%A9.txt";
    let version_query = "versionId=old%2B%2F%3D%26%3F";
    assert_eq!(
        requests[2],
        ("HEAD".into(), format!("{source_path}?{version_query}"))
    );
    assert_eq!(requests[3].0, "GET");
    assert!(requests[3].1.starts_with(source_path));
    assert!(requests[3].1.contains("?tagging"));
    assert!(requests[3].1.contains(version_query));
    let part_source = format!("archive/prefix/dir/a%20%3F%2B%23%25%C3%A9.txt?{version_query}");
    assert_eq!(
        *http.copy_sources.lock().unwrap(),
        [part_source.clone(), part_source]
    );
    assert_eq!(
        *http.copy_ranges.lock().unwrap(),
        ["bytes=0-5368709119", "bytes=5368709120-5368709120"]
    );
    let headers = http.create_headers.lock().unwrap();
    for (name, value) in metadata {
        assert_eq!(headers[0].get(name), Some(value), "{name}");
    }
    assert_eq!(
        headers[0].get("x-amz-tagging"),
        Some("sp%20ace=%2B%26%3D%2F%E6%97%A5&empty=")
    );
    let bodies = http.completion_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0].replace("&quot;", "\"").contains(concat!(
            "<Part><ETag>\"opaque&amp;one\"</ETag><PartNumber>1</PartNumber></Part>",
            "<Part><ETag>opaque-two</ETag><PartNumber>2</PartNumber></Part>"
        )),
        "{}",
        bodies[0]
    );
    let conditions = http.conditions.lock().unwrap();
    assert_eq!(conditions[7].as_deref(), Some("*"));
    assert!(conditions[..7].iter().all(Option::is_none));
    assert_eq!(requests.len(), 8); // No download, source deletion, or abort after success.
}

#[tokio::test]
async fn pinned_copy_requires_exact_metadata_and_tags_and_rejects_oversize_objects() {
    let big = COPY_OBJECT_MAX_BYTES + 1;
    let mut incomplete = sized_head(Some(COPY_VERSION), big).unwrap();
    incomplete.headers_mut().insert("x-amz-missing-meta", "1");
    for responses in [
        vec![sized_head(Some("different"), big)],
        vec![version_response(response(200, ""), Some(COPY_VERSION))], // Missing length.
        vec![Ok(incomplete)],
        vec![sized_head(Some(COPY_VERSION), SINGLE_GET_MAX_BYTES + 1)],
        vec![
            sized_head(Some(COPY_VERSION), big),
            tagging(Some("different"), ""),
        ],
        vec![
            sized_head(Some(COPY_VERSION), big),
            response(403, "<Error><Code>AccessDenied</Code></Error>"),
        ],
    ] {
        let expected_requests = responses.len() + 1;
        let (adapter, http, source) = pinned_copy_adapter(responses).await;
        assert!(
            copy_to_target(&adapter, &source, ConflictResolution::Overwrite)
                .await
                .is_err()
        );
        assert_eq!(http.requests.lock().unwrap().len(), expected_requests);
        assert!(http.create_headers.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn pinned_copy_at_single_get_limit_aborts_on_bad_parts() {
    const {
        assert!(MULTIPART_MAX_OBJECT_BYTES == 50_000_000_000_000);
        assert!(MULTIPART_MAX_OBJECT_BYTES < 10_000 * COPY_PART_MAX_BYTES);
    };
    for bad_part in [
        copied_part(None, "<ETag>token</ETag>"),
        copied_part(Some("different"), "<ETag>token</ETag>"),
        copied_part(Some(COPY_VERSION), ""),
        // Neither a part-level conflict nor an embedded HTTP 200 error is success.
        response(
            409,
            "<Error><Code>ConditionalRequestConflict</Code></Error>",
        ),
        response(200, "<Error><Code>InternalError</Code></Error>"),
    ] {
        let (adapter, http, source) = pinned_copy_adapter(vec![
            response(404, ""),
            sized_head(Some(COPY_VERSION), SINGLE_GET_MAX_BYTES), // Largest strongly verifiable Move.
            tagging(Some(COPY_VERSION), ""),
            start_upload(1),
            copied_part(Some(COPY_VERSION), "<ETag>first</ETag>"),
            bad_part,
            response(204, ""),
        ])
        .await;
        assert!(copy_to_target(&adapter, &source, ConflictResolution::Fail)
            .await
            .is_err());
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        assert_eq!(requests[7].0, "DELETE");
        assert!(requests[7]
            .1
            .contains("target.txt?x-id=AbortMultipartUpload&uploadId=first"));
        assert!(http.completion_bodies.lock().unwrap().is_empty());
        assert_eq!(
            *http.copy_ranges.lock().unwrap(),
            ["bytes=0-5368709119", "bytes=5368709120-10737418239"]
        );
    }
}

#[tokio::test]
async fn pinned_copy_retries_a_failed_abort_when_the_upload_guard_drops() {
    let (adapter, http, source) = pinned_copy_adapter(vec![
        sized_head(Some(COPY_VERSION), COPY_OBJECT_MAX_BYTES + 1),
        tagging(Some(COPY_VERSION), ""),
        start_upload(1),
        response(500, "<Error><Code>InternalError</Code></Error>"), // Failed part copy.
        response(500, "<Error><Code>InternalError</Code></Error>"), // First abort fails.
        response(204, ""),                                          // Drop guard retries cleanup.
    ])
    .await;
    assert!(
        copy_to_target(&adapter, &source, ConflictResolution::Overwrite)
            .await
            .is_err()
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while http.requests.lock().unwrap().len() < 7 {
            http.request_sent.notified().await;
        }
    })
    .await
    .unwrap();
    let requests = http.requests.lock().unwrap();
    let aborts = requests
        .iter()
        .filter(|(method, uri)| method == "DELETE" && uri.contains("x-id=AbortMultipartUpload"))
        .count();
    assert_eq!(aborts, 2);
}

#[tokio::test]
async fn pinned_copy_completion_conflicts_abort_and_retry_with_fresh_parts() {
    for (status, policy, retries) in [
        (412, ConflictResolution::Rename, 1),
        (409, ConflictResolution::Fail, 3),
        (412, ConflictResolution::Fail, 0),
        (412, ConflictResolution::Skip, 0),
        (409, ConflictResolution::Overwrite, 0),
    ] {
        let rename = matches!(policy, ConflictResolution::Rename);
        let conditional = !matches!(policy, ConflictResolution::Overwrite);
        let mut responses = vec![];
        if conditional {
            responses.push(response(404, ""));
        }
        responses.extend([
            sized_head(Some(COPY_VERSION), COPY_PART_MAX_BYTES + 1),
            tagging(Some(COPY_VERSION), ""),
        ]);
        for retry in 0..=retries {
            if retry > 0 {
                responses.push(response(404, ""));
            }
            responses.push(response(200, format!("<InitiateMultipartUploadResult><UploadId>upload-{retry}</UploadId></InitiateMultipartUploadResult>")));
            responses.extend(pinned_parts());
            if rename && retry > 0 {
                responses.push(completed_upload());
            } else {
                responses.push(response(
                    status,
                    if status == 409 {
                        "<Error><Code>ConditionalRequestConflict</Code></Error>"
                    } else {
                        "<Error><Code>PreconditionFailed</Code></Error>"
                    },
                ));
                responses.push(response(204, ""));
            }
        }
        let (adapter, http, source) = pinned_copy_adapter(responses).await;
        let result = copy_to_target(&adapter, &source, policy).await;
        if rename {
            result.unwrap();
        } else if status == 412 {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
        } else {
            assert!(matches!(result, Err(BackendError::Network(_))));
        }
        let requests = http.requests.lock().unwrap();
        let conditions = http.conditions.lock().unwrap();
        let mut uploads = 0;
        for (index, (method, uri)) in requests.iter().enumerate() {
            if method != "POST" || !uri.contains("uploadId=") {
                continue;
            }
            assert_eq!(conditions[index].as_deref(), conditional.then_some("*"));
            let key = if rename && uploads > 0 {
                "target%20%281%29.txt"
            } else {
                COPY_DST
            };
            assert!(
                uri.contains(&format!("{key}?uploadId=upload-{uploads}")),
                "{uri}"
            );
            for (part, (verb, uri)) in requests[index - 2..index].iter().enumerate() {
                assert_eq!(verb, "PUT");
                assert!(uri.contains(key));
                assert!(uri.contains(&format!("uploadId=upload-{uploads}")));
                assert!(uri.contains(&format!("partNumber={}", part + 1)));
            }
            if !rename || uploads == 0 {
                assert_eq!(requests[index + 1].0, "DELETE");
                assert!(requests[index + 1].1.contains(&format!(
                    "{key}?x-id=AbortMultipartUpload&uploadId=upload-{uploads}"
                )));
            }
            uploads += 1;
        }
        assert_eq!(uploads, retries + 1);
        assert!(http.responses.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn pinned_move_multipart_rename_returns_committed_destination_key() {
    let mut responses = vec![
        response(404, ""), // Initial destination preflight.
        sized_head(Some(COPY_VERSION), COPY_PART_MAX_BYTES + 1),
        tagging(Some(COPY_VERSION), ""),
        start_upload(1),
    ];
    responses.extend(pinned_parts());
    responses.extend([
        response(412, "<Error><Code>PreconditionFailed</Code></Error>"),
        response(204, ""), // Abort the conflicting upload.
        response(404, ""), // The next conflict-free key is target (1).txt.
        start_upload(2),
    ]);
    responses.extend(pinned_parts());
    let mut completion = completed_upload().unwrap();
    completion
        .headers_mut()
        .insert("x-amz-version-id", FAST_DST_VERSION.to_owned());
    responses.push(Ok(completion));
    responses.push(sized_head(Some(FAST_DST_VERSION), COPY_PART_MAX_BYTES + 1));

    let (adapter, http, source) = pinned_copy_adapter(responses).await;
    let destination = adapter
        .copy_pinned_move(
            &source,
            &object(COPY_DST),
            CopyOptions {
                on_conflict: ConflictResolution::Rename,
            },
            None,
        )
        .await
        .unwrap()
        .unwrap();

    assert_eq!(destination.display_path, "target (1).txt");
    assert_eq!(destination.key.stable_id.0, "prefix/target (1).txt");
    assert!(adapter.stat(&destination).await.unwrap().size.is_some());
    let requests = http.requests.lock().unwrap();
    assert!(requests.iter().any(|(method, uri)| {
        method == "POST" && uri.contains("target%20%281%29.txt?uploadId=second")
    }));
    assert!(requests
        .last()
        .unwrap()
        .1
        .contains("target%20%281%29.txt?versionId=dst-version-1"));
    assert!(http.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn guarded_copy_deletes_only_its_version_after_a_same_key_replacement() {
    let mut copied = Write::Copy.success().unwrap();
    copied
        .headers_mut()
        .insert("x-amz-version-id", COPY_VERSION);
    let (adapter, http) = adapter(vec![
        response(404, ""),
        Ok(copied),
        response(200, ""), // Another client replaces the same current key.
        response(204, ""),
    ]);
    let source = ObjectRef {
        context: Some(ObjectContext::new(ObjectSizeHint(1))),
        ..object("source.txt")
    };
    let outcome = adapter
        .copy_with_undo_guard(
            &source,
            &object(COPY_DST),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap();
    let guard = outcome
        .undo_guard
        .expect("versioned copy has an exact guard");
    assert_eq!(guard.object.backend_id, BackendId("s3:test".into()));
    assert_eq!(guard.object.stable_id, StableId(COPY_DST.into()));
    assert_eq!(guard.revision, COPY_VERSION);

    adapter
        .write_object(
            &object(COPY_DST),
            b"replacement".to_vec(),
            ConflictResolution::Overwrite,
        )
        .await
        .unwrap();
    adapter.delete_copy_revision(&guard).await.unwrap();
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2].0, "PUT");
    assert_eq!(requests[3].0, "DELETE");
    assert!(requests[3].1.contains("versionId=old%2B%2F%3D%26%3F"));
}

#[tokio::test]
async fn unversioned_same_key_replacement_has_no_copy_undo_guard() {
    for version in [None, Some("null")] {
        let mut copied = Write::Copy.success().unwrap();
        if let Some(version) = version {
            copied.headers_mut().insert("x-amz-version-id", version);
        }
        let (adapter, http) = adapter(vec![
            response(404, ""),
            Ok(copied),
            response(200, ""), // Another client replaces the same current key.
        ]);
        let source = ObjectRef {
            context: Some(ObjectContext::new(ObjectSizeHint(1))),
            ..object("source.txt")
        };
        let outcome = adapter
            .copy_with_undo_guard(
                &source,
                &object(COPY_DST),
                CopyOptions {
                    on_conflict: ConflictResolution::Fail,
                },
                None,
            )
            .await
            .unwrap();
        assert!(outcome.undo_guard.is_none());
        adapter
            .write_object(
                &object(COPY_DST),
                b"replacement".to_vec(),
                ConflictResolution::Overwrite,
            )
            .await
            .unwrap();
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|(method, _)| method != "DELETE"));
    }
}
