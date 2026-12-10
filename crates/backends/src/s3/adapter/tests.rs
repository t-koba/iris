use super::multipart::{COPY_PART_MAX_BYTES, MULTIPART_MAX_OBJECT_BYTES, SINGLE_GET_MAX_BYTES};
use super::*;
use crate::s3::test_support::{body_signature, mock_http, response, synthetic_client, MockHttp};
use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::primitives::SdkBody;
use aws_smithy_runtime_api::client::result::ConnectorError;
use std::sync::atomic::AtomicBool;
use tokio::sync::oneshot;

fn adapter(responses: Vec<Result<HttpResponse, ConnectorError>>) -> (S3Adapter, MockHttp) {
    adapter_with_prefix(responses, None)
}

fn adapter_with_prefix(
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

fn object(path: &str) -> ObjectRef {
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
enum Write {
    Bytes,
    Reader,
    Copy,
    Multipart,
}

impl Write {
    async fn run(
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

    fn success(self) -> Result<HttpResponse, ConnectorError> {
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

const WRITES: [Write; 4] = [Write::Bytes, Write::Reader, Write::Copy, Write::Multipart];
const POLICIES: [ConflictResolution; 3] = [
    ConflictResolution::Fail,
    ConflictResolution::Skip,
    ConflictResolution::Rename,
];

fn assert_heads_only(http: &MockHttp, count: usize) {
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), count);
    assert!(requests.iter().all(|(method, _)| method == "HEAD"));
    assert!(http.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn uncertain_head_stops_every_non_overwrite_write() {
    for policy in POLICIES {
        for write in WRITES {
            // Also check failures while searching for a renamed destination.
            for existing in [false, true] {
                if existing && !matches!(policy, ConflictResolution::Rename) {
                    continue;
                }
                for failure in [403, 500, 0] {
                    let mut responses = Vec::new();
                    if existing {
                        responses.push(response(200, ""));
                    }
                    responses.push(match failure {
                        0 => Err(ConnectorError::io(
                            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "test reset")
                                .into(),
                        )),
                        status => response(status, ""),
                    });
                    let (adapter, http) = adapter(responses);
                    let result = write.run(&adapter, policy.clone()).await;
                    match result {
                        Err(BackendError::Network(detail)) => {
                            assert!(detail.message.starts_with("S3 head_object failed:"));
                        }
                        result => panic!("{policy:?} {write:?} {failure}: {result:?}"),
                    }
                    assert_heads_only(&http, if existing { 2 } else { 1 });
                }
            }
        }
    }
}

#[tokio::test]
async fn definitive_404_allows_non_overwrite_writes() {
    for policy in POLICIES {
        for write in WRITES {
            let (adapter, http) = adapter(vec![response(404, ""), write.success()]);
            write.run(&adapter, policy.clone()).await.unwrap();
            let requests = http.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].0, "HEAD");
            assert_ne!(requests[1].0, "HEAD");
            assert!(requests[1].1.contains("/archive/file.txt"));
            assert!(http.responses.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn existing_objects_keep_conflict_and_rename_behavior() {
    for write in WRITES {
        for policy in [ConflictResolution::Fail, ConflictResolution::Skip] {
            let (adapter, http) = adapter(vec![response(200, "")]);
            assert!(matches!(
                write.run(&adapter, policy).await,
                Err(BackendError::Conflict { object }) if object.display_path == "file.txt"
            ));
            assert_heads_only(&http, 1);
        }
        let (adapter, http) = adapter(vec![
            response(200, ""),
            response(200, ""),
            response(404, ""),
            write.success(),
        ]);
        write
            .run(&adapter, ConflictResolution::Rename)
            .await
            .unwrap();
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[..3].iter().all(|(method, _)| method == "HEAD"));
        assert!(requests[1].1.contains("/file%20%281%29.txt"));
        assert!(requests[2].1.contains("/file%20%282%29.txt"));
        assert!(requests[3].1.contains("/file%20%282%29.txt"));
        assert!(http.responses.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn overwrite_does_not_depend_on_head() {
    for write in WRITES {
        let (mut adapter, http) = adapter(vec![write.success()]);
        adapter.config.custom_endpoint_conditional_writes_confirmed = false;
        write
            .run(&adapter, ConflictResolution::Overwrite)
            .await
            .unwrap();
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(http.conditions.lock().unwrap().iter().all(Option::is_none));
        assert_ne!(requests[0].0, "HEAD");
        assert!(requests[0].1.contains("/archive/file.txt"));
        assert!(http.responses.lock().unwrap().is_empty());
    }
}

// Non-retryable outcomes must never fall back to an unconditional write.
// Retryable cases and their budgets are covered separately below.
#[tokio::test]
async fn final_writes_are_conditional_except_overwrite() {
    for default_aws in [false, true] {
        for policy in POLICIES.into_iter().chain([ConflictResolution::Overwrite]) {
            for write in WRITES {
                for status in [200, 409, 412, 501] {
                    let overwrite = matches!(policy, ConflictResolution::Overwrite);
                    if !overwrite
                        && ((status == 409 && matches!(write, Write::Bytes | Write::Reader))
                            || (status == 412
                                && matches!(policy, ConflictResolution::Rename)
                                && !matches!(write, Write::Multipart)))
                    {
                        continue;
                    }
                    let mut responses = Vec::new();
                    if !overwrite {
                        responses.push(response(404, ""));
                    }
                    if matches!(write, Write::Multipart) {
                        responses.push(write.success());
                    }
                    responses.push(if status == 200 {
                    if matches!(write, Write::Multipart) {
                        response(200, "<CompleteMultipartUploadResult><ETag>test</ETag></CompleteMultipartUploadResult>")
                    } else {
                        write.success()
                    }
                } else {
                    response(status, "<Error><Code>ConditionalRequestConflict</Code></Error>")
                });
                    let expected_requests = responses.len();
                    let (mut adapter, http) = adapter(responses);
                    if default_aws {
                        adapter.config.endpoint_url = None;
                        adapter.config.custom_endpoint_conditional_writes_confirmed = false;
                    } else if overwrite {
                        adapter.config.custom_endpoint_conditional_writes_confirmed = false;
                    }
                    let result = if matches!(write, Write::Multipart) {
                        let session = adapter
                            .create_multipart_upload(&object("file.txt"), policy.clone())
                            .await
                            .unwrap();
                        adapter
                            .complete_multipart_upload(&session, vec![], policy.clone())
                            .await
                            .map(|_| ())
                    } else {
                        write.run(&adapter, policy.clone()).await
                    };
                    match (status, overwrite) {
                        (200, _) => result.unwrap(),
                        (412, false) => assert!(
                            matches!(&result, Err(BackendError::Conflict { object }) if object.display_path == "file.txt"),
                            "{policy:?} {write:?} {status}: {result:?}"
                        ),
                        (409 | 412, true) => assert!(
                            matches!(&result, Err(BackendError::Network(_))),
                            "{policy:?} {write:?} {status}: {result:?}"
                        ),
                        _ => assert!(matches!(result, Err(BackendError::Network(_)))),
                    }
                    let conditions = http.conditions.lock().unwrap();
                    assert_eq!(
                        conditions.len(),
                        expected_requests,
                        "{policy:?} {write:?} {status}"
                    );
                    assert_eq!(
                        conditions.last().unwrap().as_deref(),
                        if overwrite { None } else { Some("*") }
                    );
                    assert!(conditions[..conditions.len() - 1]
                        .iter()
                        .all(Option::is_none));
                    assert!(http.responses.lock().unwrap().is_empty());
                }
            }
        }
    }
}

#[tokio::test]
async fn streamed_multipart_keeps_policy_and_aborts_after_conflict() {
    for policy in POLICIES.into_iter().chain([ConflictResolution::Overwrite]) {
        for status in [200, 409, 412] {
            let mut responses = vec![
                Write::Multipart.success(),
                response(200, ""), // UploadPart
                response(
                    status,
                    if status == 200 {
                        "<CompleteMultipartUploadResult><ETag>test</ETag></CompleteMultipartUploadResult>"
                    } else {
                        "<Error><Code>PreconditionFailed</Code></Error>"
                    },
                ),
            ];
            if status != 200 {
                responses.push(response(204, "")); // AbortMultipartUpload
            }
            let (adapter, http) = adapter(responses);
            let result = adapter
                .upload_multipart_chunks(
                    "file.txt",
                    vec![b"abc".to_vec()],
                    Box::pin(tokio::io::empty()),
                    &policy,
                )
                .await;
            let overwrite = matches!(policy, ConflictResolution::Overwrite);
            if status == 412 && !overwrite {
                assert!(
                    matches!(&result, Err(BackendError::Conflict { .. })),
                    "{policy:?} {status}: {result:?}"
                );
            } else if status != 200 {
                if status == 409 && !overwrite {
                    assert!(matches!(&result, Err(BackendError::Network(detail))
                        if detail.message.contains("new multipart upload") && detail.message.contains("409")));
                }
                assert!(
                    matches!(&result, Err(BackendError::Network(_))),
                    "{policy:?} {status}: {result:?}"
                );
            } else {
                result.unwrap();
            }
            let conditions = http.conditions.lock().unwrap();
            assert_eq!(
                conditions[2].as_deref(),
                if matches!(policy, ConflictResolution::Overwrite) {
                    None
                } else {
                    Some("*")
                }
            );
            assert_eq!(conditions.len(), if status != 200 { 4 } else { 3 });
            if status != 200 {
                assert_eq!(http.requests.lock().unwrap()[3].0, "DELETE");
            }
            assert!(http.responses.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn list_parts_maps_only_no_such_upload_to_not_found() {
    use iris_core_domain::types::multipart::MultipartUploadSession;

    let session = MultipartUploadSession {
        destination: object("file.txt"),
        upload_id: "missing-upload".into(),
    };
    let (s3, http) = adapter(vec![response(
        404,
        "<Error><Code>NoSuchUpload</Code><Message>The specified multipart upload does not exist.</Message></Error>",
    )]);
    assert!(matches!(
        s3.list_multipart_parts(&session).await,
        Err(BackendError::NotFound { object }) if object.display_path == "file.txt"
    ));
    assert!(http.responses.lock().unwrap().is_empty());

    for failure in [
        response(403, "<Error><Code>AccessDenied</Code></Error>"),
        response(500, "<Error><Code>InternalError</Code></Error>"),
    ] {
        let (s3, http) = adapter(vec![failure]);
        assert!(matches!(
            s3.list_multipart_parts(&session).await,
            Err(BackendError::Network(_))
        ));
        assert!(http.responses.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn abort_is_idempotent_only_for_no_such_upload() {
    use iris_core_domain::types::multipart::MultipartUploadSession;
    let session = MultipartUploadSession {
        destination: object("file.txt"),
        upload_id: "missing-upload".into(),
    };
    // The definitive already-absent upload error must clean up without
    // retaining retry state.
    {
        let (s3, http) = adapter(vec![response(
            404,
            "<Error><Code>NoSuchUpload</Code><Message>The specified multipart upload does not exist.</Message></Error>",
        )]);
        s3.abort_multipart_upload(&session)
            .await
            .expect("NoSuchUpload retries must succeed");
        assert!(http.responses.lock().unwrap().is_empty());
    }

    // Permission, service, and transport failures must stay retryable.
    for failure in [
        response(403, "<Error><Code>AccessDenied</Code></Error>"),
        response(500, "<Error><Code>InternalError</Code></Error>"),
    ] {
        let (s3, http) = adapter(vec![failure]);
        let result = s3.abort_multipart_upload(&session).await;
        assert!(
            matches!(result, Err(BackendError::Network(_))),
            "unexpected abort result: {result:?}"
        );
        assert!(http.responses.lock().unwrap().is_empty());
    }
    let io_error: Result<HttpResponse, _> =
        Err(aws_smithy_runtime_api::client::result::ConnectorError::io(
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "test reset").into(),
        ));
    {
        let (s3, _) = adapter(vec![io_error]);
        assert!(matches!(
            s3.abort_multipart_upload(&session).await,
            Err(BackendError::Network(_))
        ));
    }
}

#[tokio::test]
async fn unconfirmed_custom_endpoint_stops_before_any_request() {
    for policy in POLICIES {
        let (mut adapter, http) = adapter(vec![]);
        adapter.config.custom_endpoint_conditional_writes_confirmed = false;
        for write in WRITES {
            assert!(matches!(
                write.run(&adapter, policy.clone()).await,
                Err(BackendError::Unsupported { .. })
            ));
        }
        // Resumed uploads must not bypass the guard at completion.
        let session = MultipartUploadSession {
            destination: object("file.txt"),
            upload_id: "existing-upload".into(),
        };
        assert!(matches!(
            adapter
                .complete_multipart_upload(&session, vec![], policy.clone())
                .await,
            Err(BackendError::Unsupported { .. })
        ));
        assert!(matches!(
            adapter
                .upload_multipart_chunks("file.txt", vec![], Box::pin(tokio::io::empty()), &policy)
                .await,
            Err(BackendError::Unsupported { .. })
        ));
        assert!(http.requests.lock().unwrap().is_empty());
    }
}

const PREFIX_LIST_RESPONSE: &str = r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>archive</Name><Prefix>foo/</Prefix><KeyCount>2</KeyCount><MaxKeys>1000</MaxKeys>
  <Delimiter>/</Delimiter><IsTruncated>false</IsTruncated>
  <Contents><Key>foo/file.txt</Key><ETag>&quot;file-etag&quot;</ETag><Size>7</Size></Contents>
  <CommonPrefixes><Prefix>foo/team/</Prefix></CommonPrefixes>
</ListBucketResult>"#;

#[tokio::test]
async fn listing_identity_uses_exact_keys_not_shared_or_changed_etags() {
    let responses = ["shared-etag", "changed-etag"].map(|etag| {
        response(
            200,
            format!(
                r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
                  <Contents><Key>foo/first.txt</Key><ETag>&quot;{etag}&quot;</ETag></Contents>
                  <Contents><Key>foo/second.txt</Key><ETag>&quot;{etag}&quot;</ETag></Contents>
                </ListBucketResult>"#
            ),
        )
    });
    let (adapter, http) = adapter_with_prefix(responses.into(), Some("foo"));
    let mut listings = Vec::new();
    for _ in 0..2 {
        let page = adapter.list_names(&object(""), None).await.unwrap();
        assert_eq!(page.entries.len(), 2);
        let mut by_identity = std::collections::HashMap::new();
        for entry in page.entries {
            let ListedEntry::WithMeta(entry) = entry else {
                panic!("S3 list entries include metadata");
            };
            let object_ref = entry.name.object_ref;
            assert_eq!(
                object_ref.key.stable_id.0,
                format!("foo/{}", object_ref.display_path)
            );
            assert!(by_identity
                .insert(object_ref.key, object_ref.display_path)
                .is_none());
        }
        assert_eq!(by_identity.len(), 2);
        for path in ["first.txt", "second.txt"] {
            assert_eq!(
                by_identity.get(&object(&format!("foo/{path}")).key),
                Some(&path.to_string())
            );
        }
        listings.push(by_identity);
    }
    assert_eq!(listings[0], listings[1]);
    assert!(http.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stable_id_agrees_with_listing_and_ignores_etag() {
    // Listing reports foo/file.txt with an ETag; a HEAD (if it were issued)
    // would report a different ETag. Identity must be the exact key on both
    // paths, so refresh/rename reconciliation cannot assign a second StableId.
    let mut head_response = aws_smithy_runtime_api::http::Response::new(
        aws_smithy_runtime_api::http::StatusCode::try_from(200).unwrap(),
        SdkBody::empty(),
    );
    head_response.headers_mut().insert("etag", "\"head-etag\"");
    let (adapter, http) = adapter_with_prefix(
        vec![response(200, PREFIX_LIST_RESPONSE), Ok(head_response)],
        Some("foo"),
    );

    let page = adapter.list_names(&object(""), None).await.unwrap();
    let listed = page
        .entries
        .iter()
        .find_map(|entry| match entry {
            ListedEntry::WithMeta(entry) if entry.name.name == "file.txt" => {
                Some(entry.name.object_ref.key.stable_id.clone())
            }
            _ => None,
        })
        .expect("listed file.txt");
    assert_eq!(listed, StableId("foo/file.txt".to_string()));

    let resolved = adapter.get_stable_id(&object("file.txt")).await.unwrap();
    assert_eq!(resolved, listed);
    assert_ne!(resolved, StableId("file-etag".to_string()));
    assert_ne!(resolved, StableId("\"file-etag\"".to_string()));
    assert_ne!(resolved, StableId("\"head-etag\"".to_string()));

    // get_stable_id needs no HEAD request; the listing consumed the first
    // response and the HEAD response must remain unconsumed.
    assert_eq!(http.responses.lock().unwrap().len(), 1);
    assert_eq!(http.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn configured_prefix_is_a_slash_delimited_root_for_listing_and_keys() {
    for configured_prefix in ["foo", "foo/"] {
        let (adapter, http) = adapter_with_prefix(
            vec![response(200, PREFIX_LIST_RESPONSE)],
            Some(configured_prefix),
        );
        assert_eq!(adapter.config.prefix.as_deref(), Some("foo/"));
        let page = adapter.list_names(&object(""), None).await.unwrap();

        assert!(http.requests.lock().unwrap()[0].1.contains("prefix=foo%2F"));
        assert_eq!(page.entries.len(), 2);
        let paths: Vec<_> = page
            .entries
            .iter()
            .map(|entry| match entry {
                ListedEntry::WithMeta(entry) => (
                    entry.name.name.as_str(),
                    entry.name.object_ref.display_path.as_str(),
                ),
                ListedEntry::NameOnly(_) => panic!("S3 list entries include metadata"),
            })
            .collect();
        assert!(paths.contains(&("file.txt", "file.txt")));
        assert!(paths.contains(&("team", "team/")));
        assert_eq!(
            adapter.object_key(&object("team/file.txt")),
            "foo/team/file.txt"
        );
        assert_eq!(
            adapter.display_path_from_key("foo/team/file.txt").unwrap(),
            "team/file.txt"
        );
        assert_eq!(
            adapter.display_path_from_key("foo//photos/").unwrap(),
            "/photos/"
        );
        assert_eq!(adapter.object_key(&object("/photos/")), "foo//photos/");
    }
}

#[tokio::test]
async fn configured_prefix_rejects_sibling_prefix_results() {
    let sibling_responses = [
        r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
          <Name>archive</Name><Prefix>foo/</Prefix><KeyCount>1</KeyCount><MaxKeys>1000</MaxKeys>
          <Delimiter>/</Delimiter><IsTruncated>false</IsTruncated>
          <CommonPrefixes><Prefix>foobar/</Prefix></CommonPrefixes>
        </ListBucketResult>"#,
        r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
          <Name>archive</Name><Prefix>foo/</Prefix><KeyCount>1</KeyCount><MaxKeys>1000</MaxKeys>
          <Delimiter>/</Delimiter><IsTruncated>false</IsTruncated>
          <Contents><Key>foobar/private.jpg</Key><Size>10</Size></Contents>
        </ListBucketResult>"#,
    ];

    for body in sibling_responses {
        let (adapter, http) = adapter_with_prefix(vec![response(200, body)], Some("foo"));
        assert!(matches!(
            adapter.list_names(&object(""), None).await,
            Err(BackendError::Internal(_))
        ));
        assert!(http.requests.lock().unwrap()[0].1.contains("prefix=foo%2F"));
    }
}

#[tokio::test]
async fn unprefixed_listing_and_keys_remain_unprefixed() {
    let body = r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
      <Name>archive</Name><Prefix></Prefix><KeyCount>1</KeyCount><MaxKeys>1000</MaxKeys>
      <Delimiter>/</Delimiter><IsTruncated>false</IsTruncated>
      <Contents><Key>file.txt</Key><Size>7</Size></Contents>
    </ListBucketResult>"#;
    for prefix in [None, Some("")] {
        let (adapter, http) = adapter_with_prefix(vec![response(200, body)], prefix);
        let page = adapter.list_names(&object(""), None).await.unwrap();

        assert_eq!(adapter.object_key(&object("file.txt")), "file.txt");
        assert_eq!(page.entries.len(), 1);
        assert!(matches!(
            &page.entries[0],
            ListedEntry::WithMeta(entry) if entry.name.object_ref.display_path == "file.txt"
        ));
        assert!(!http.requests.lock().unwrap()[0].1.contains("prefix=foo"));
    }
}

#[tokio::test]
async fn unprefixed_common_prefixes_preserve_leading_slashes_when_opened() {
    for prefix in [None, Some("")] {
        for (encoded, key) in [
            ("%2F", "/"),
            ("%2Fphotos%2F", "/photos/"),
            ("%2F%2Fphotos%2F", "//photos/"),
            ("photos%2F", "photos/"),
            ("%2F%252Fphotos%2F", "/%2Fphotos/"),
        ] {
            let body = format!(
                r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
                  <EncodingType>url</EncodingType><IsTruncated>false</IsTruncated>
                  <CommonPrefixes><Prefix>{encoded}</Prefix></CommonPrefixes>
                </ListBucketResult>"#
            );
            let (adapter, http) = adapter_with_prefix(
                vec![response(200, body), response(200, "<ListBucketResult/>")],
                prefix,
            );
            assert_eq!(adapter.display_path_from_key(key).unwrap(), key);
            let page = adapter.list_names(&object(""), None).await.unwrap();
            assert_eq!(page.entries.len(), 1);
            let ListedEntry::WithMeta(entry) = &page.entries[0] else {
                panic!("S3 list entries include metadata");
            };
            let directory = &entry.name.object_ref;
            assert_eq!(directory.display_path, key);
            assert_eq!(adapter.object_key(directory), key);

            adapter.list_names(directory, None).await.unwrap();
            let requests = http.requests.lock().unwrap();
            let uri = &requests[1].1;
            let expected_prefix = format!("prefix={encoded}");
            assert!(
                uri.split_once('?')
                    .unwrap()
                    .1
                    .split('&')
                    .any(|parameter| parameter == expected_prefix),
                "{uri}"
            );
            assert!(http.responses.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn buffered_put_retries_409_and_rename_412_with_same_body() {
    for status in [409, 412] {
        for source in 0..3 {
            // Vec, known-length reader, unknown-length small reader
            for policy in POLICIES {
                if status == 412 && !matches!(policy, ConflictResolution::Rename) {
                    continue; // Fail/Skip's definite conflict is covered by the status matrix.
                }
                let (s3, http) = adapter(vec![
                    response(404, ""),
                    response(
                        status,
                        "<Error><Code>ConditionalRequestConflict</Code></Error>",
                    ),
                    response(404, ""), // Re-resolve original (409) or next suffix (412).
                    response(200, ""),
                ]);
                let data = b"replay these bytes".to_vec();
                if source == 0 {
                    s3.write_object(&object("file.txt"), data.clone(), policy.clone())
                        .await
                        .unwrap();
                } else {
                    s3.write_from_reader(
                        &object("file.txt"),
                        Box::pin(std::io::Cursor::new(data.clone())),
                        (source == 1).then_some(data.len() as u64),
                        policy.clone(),
                    )
                    .await
                    .unwrap();
                }
                let requests = http.requests.lock().unwrap();
                assert_eq!(requests.len(), 4);
                assert_eq!(requests[2].0, "HEAD");
                assert!(requests[3].1.contains(if status == 412 {
                    "/file%20%281%29.txt"
                } else {
                    "/file.txt"
                }));
                assert_eq!(
                    *http.conditions.lock().unwrap(),
                    [None, Some("*".into()), None, Some("*".into())]
                );
                let bodies = http.bodies.lock().unwrap();
                assert_eq!(bodies[1], body_signature(&data));
                assert_eq!(bodies[3], bodies[1]);
                assert!(http.responses.lock().unwrap().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn put_409_reresolves_under_the_same_policy_and_has_a_retry_budget() {
    for policy in POLICIES {
        let mut responses = vec![response(404, ""), response(409, ""), response(200, "")];
        let rename = matches!(policy, ConflictResolution::Rename);
        if rename {
            responses.extend([response(404, ""), response(200, "")]);
        }
        let (s3, http) = adapter(responses);
        let result = Write::Bytes.run(&s3, policy).await;
        if rename {
            result.unwrap();
            assert!(http
                .requests
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .1
                .contains("/file%20%281%29.txt"));
        } else {
            assert!(matches!(result, Err(BackendError::Conflict { .. })));
            assert_eq!(http.requests.lock().unwrap().len(), 3);
        }
        assert!(http.responses.lock().unwrap().is_empty());
    }
    for write in [Write::Bytes, Write::Reader] {
        let mut responses = Vec::new();
        for _ in 0..=CONDITIONAL_WRITE_RETRIES {
            responses.extend([response(404, ""), response(409, "")]);
        }
        let (s3, http) = adapter(responses);
        assert!(matches!(write.run(&s3, ConflictResolution::Fail).await,
            Err(BackendError::Network(detail)) if detail.message.contains("retry budget exhausted")));
        assert_eq!(
            http.requests.lock().unwrap().len(),
            2 * (CONDITIONAL_WRITE_RETRIES + 1)
        );
        assert!(http.responses.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn copy_rename_retries_412_but_never_409() {
    // Start at an already suffixed destination. Always resolve against the
    // original name, not "file (1) (1).txt", and exclude the known occupied key.
    let (s3, http) = adapter(vec![
        response(200, ""),
        response(404, ""),
        response(412, ""),
        response(200, ""),
        response(404, ""),
        Write::Copy.success(),
    ]);
    Write::Copy
        .run(&s3, ConflictResolution::Rename)
        .await
        .unwrap();
    {
        let requests = http.requests.lock().unwrap();
        assert!(requests[2].1.contains("/file%20%281%29.txt"));
        assert!(requests[5].1.contains("/file%20%282%29.txt"));
        assert_eq!(
            *http.conditions.lock().unwrap(),
            [None, None, Some("*".into()), None, None, Some("*".into())]
        );
        assert!(http.responses.lock().unwrap().is_empty());
    }
    for policy in POLICIES {
        let (s3, http) = adapter(vec![response(404, ""), response(409, "")]);
        assert!(
            matches!(Write::Copy.run(&s3, policy).await, Err(BackendError::Network(detail))
            if detail.message.contains("CopyObject") && detail.message.contains("409"))
        );
        assert_eq!(http.requests.lock().unwrap().len(), 2);
        assert_eq!(http.conditions.lock().unwrap()[1].as_deref(), Some("*"));
    }
}

fn start_upload(id: u8) -> Result<HttpResponse, ConnectorError> {
    response(
        200,
        if id == 1 {
            "<InitiateMultipartUploadResult><UploadId>first</UploadId></InitiateMultipartUploadResult>"
        } else {
            "<InitiateMultipartUploadResult><UploadId>second</UploadId></InitiateMultipartUploadResult>"
        },
    )
}

fn completed_upload() -> Result<HttpResponse, ConnectorError> {
    response(
        200,
        "<CompleteMultipartUploadResult><ETag>test</ETag></CompleteMultipartUploadResult>",
    )
}

#[tokio::test]
async fn buffered_multipart_restarts_all_parts_on_409_or_rename_412() {
    // Two distinct parts prove the complete source, not just its last chunk,
    // is replayed into a fresh upload id.
    let mut data = vec![b'a'; MULTIPART_CHUNK_BYTES];
    data.extend_from_slice(b"last part");
    for status in [409, 412] {
        let (s3, http) = adapter(vec![
            response(404, ""),
            start_upload(1),
            response(200, ""),
            response(200, ""),
            response(status, ""),
            response(204, ""), // Abort failed upload.
            response(404, ""),
            start_upload(2),
            response(200, ""),
            response(200, ""),
            completed_upload(),
        ]);
        s3.write_object(
            &object("file.txt"),
            data.clone(),
            ConflictResolution::Rename,
        )
        .await
        .unwrap();
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 11);
        assert_eq!(requests[5].0, "DELETE");
        assert!(requests[5].1.contains("uploadId=first"));
        for index in [2, 3, 4] {
            assert!(requests[index].1.contains("uploadId=first"));
        }
        for index in [8, 9, 10] {
            assert!(requests[index].1.contains("uploadId=second"));
        }
        assert!(requests[7].1.contains(if status == 412 {
            "/file%20%281%29.txt?"
        } else {
            "/file.txt?"
        }));
        let conditions = http.conditions.lock().unwrap();
        for (index, condition) in conditions.iter().enumerate() {
            assert_eq!(
                condition.as_deref(),
                if [4, 10].contains(&index) {
                    Some("*")
                } else {
                    None
                }
            );
        }
        let bodies = http.bodies.lock().unwrap();
        assert_eq!(bodies[2], body_signature(&data[..MULTIPART_CHUNK_BYTES]));
        assert_eq!(bodies[3], body_signature(&data[MULTIPART_CHUNK_BYTES..]));
        assert_eq!(bodies[8], bodies[2]);
        assert_eq!(bodies[9], bodies[3]);
        assert!(http.responses.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn buffered_multipart_respects_conflict_policy_overwrite_and_retry_budget() {
    // Exercise the multipart policy matrix with a tiny part. The public Vec
    // entry point and its size threshold are exercised by the two-part test.
    let data = vec![1; 3];
    for policy in POLICIES.into_iter().chain([ConflictResolution::Overwrite]) {
        for status in [200, 409, 412] {
            let overwrite = matches!(policy, ConflictResolution::Overwrite);
            let mut responses = Vec::new();
            let retryable = !overwrite
                && (status == 409
                    || (status == 412 && matches!(policy, ConflictResolution::Rename)));
            let attempts = if retryable {
                CONDITIONAL_WRITE_RETRIES + 1
            } else {
                1
            };
            for _ in 0..attempts {
                if !overwrite {
                    responses.push(response(404, ""));
                }
                responses.extend([
                    start_upload(1),
                    response(200, ""),
                    if status == 200 {
                        completed_upload()
                    } else {
                        response(status, "")
                    },
                ]);
                if status != 200 {
                    responses.push(response(204, ""));
                }
            }
            let (mut s3, http) = adapter(responses);
            if overwrite {
                s3.config.custom_endpoint_conditional_writes_confirmed = false;
            }
            let key = s3
                .resolve_write_key("file.txt".into(), &policy)
                .await
                .unwrap();
            let result = s3
                .upload_buffered_multipart("file.txt", key, data.clone(), &policy)
                .await;
            match (status, overwrite) {
                (200, _) => {
                    result.unwrap();
                }
                (412, false) => assert!(matches!(result, Err(BackendError::Conflict { .. }))),
                _ => assert!(matches!(result, Err(BackendError::Network(_)))),
            }
            let requests = http.requests.lock().unwrap();
            assert_eq!(
                requests
                    .iter()
                    .filter(|(_, uri)| uri.contains("uploads"))
                    .count(),
                attempts
            );
            for ((method, uri), condition) in
                requests.iter().zip(http.conditions.lock().unwrap().iter())
            {
                assert_eq!(
                    condition.as_deref(),
                    if !overwrite && method == "POST" && uri.contains("uploadId=") {
                        Some("*")
                    } else {
                        None
                    }
                );
            }
            assert!(http.responses.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn streamed_multipart_409_aborts_without_replaying_consumed_reader() {
    let data = vec![7; SINGLE_PART_UPLOAD_MAX_BYTES + 1];
    for content_length in [None, Some(data.len() as u64)] {
        let (s3, http) = adapter(vec![
            response(404, ""),
            start_upload(1),
            response(200, ""),
            response(409, ""),
            response(204, ""),
        ]);
        assert!(
            matches!(s3.write_from_reader(&object("file.txt"), Box::pin(std::io::Cursor::new(data.clone())), content_length, ConflictResolution::Rename).await,
            Err(BackendError::Network(detail)) if detail.message.contains("new multipart upload") && detail.message.contains("409"))
        );
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[4].0, "DELETE");
        assert_eq!(http.conditions.lock().unwrap()[3].as_deref(), Some("*"));
        assert_eq!(http.bodies.lock().unwrap()[2], body_signature(&data));
        assert!(http.responses.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn rename_final_writes_have_a_retry_budget() {
    for write in [Write::Bytes, Write::Reader, Write::Copy] {
        let mut responses = Vec::new();
        for _ in 0..=CONDITIONAL_WRITE_RETRIES {
            responses.extend([response(404, ""), response(412, "")]);
        }
        let (s3, http) = adapter(responses);
        assert!(matches!(
            write.run(&s3, ConflictResolution::Rename).await,
            Err(BackendError::Conflict { .. })
        ));
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 2 * (CONDITIONAL_WRITE_RETRIES + 1));
        let conditions = http.conditions.lock().unwrap();
        for (index, condition) in conditions.iter().enumerate() {
            assert_eq!(
                condition.as_deref(),
                if index % 2 == 1 { Some("*") } else { None }
            );
        }
        assert!(http.responses.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn listing_decodes_url_keys_and_prefixes_once_and_preserves_pagination_tokens() {
    let xml = r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
      <EncodingType>url</EncodingType><IsTruncated>true</IsTruncated>
      <NextContinuationToken>opaque%2F+%not-hex/é</NextContinuationToken>
      <Contents><Key>root%20%2B%C3%A9%2F</Key></Contents>
      <Contents><Key>root%20%2B%C3%A9%2Fcontrol%01.txt</Key></Contents>
      <Contents><Key>root%20%2B%C3%A9%2Fliteral%252F%25+%20雪%C3%A9.txt</Key></Contents>
      <CommonPrefixes><Prefix>root%20%2B%C3%A9%2Fteam%252F+%20%E9%9B%AA%2f</Prefix></CommonPrefixes>
    </ListBucketResult>"#;
    let (adapter, http) = adapter_with_prefix(
        vec![response(200, xml), response(200, "<ListBucketResult/>")],
        Some("root +é"),
    );
    let page = adapter.list_names(&object(""), None).await.unwrap();
    // The encoded root marker is skipped only after decoding.
    assert_eq!(page.entries.len(), 3);
    let mut actual = Vec::new();
    for entry in page.entries {
        let ListedEntry::WithMeta(entry) = entry else {
            panic!("S3 list entries include metadata");
        };
        let path = &entry.name.object_ref.display_path;
        assert_eq!(
            entry.name.object_ref.key.stable_id.0,
            format!("root +é/{path}")
        );
        actual.push((entry.name.name, path.clone(), entry.name.is_dir));
    }
    assert_eq!(
        actual,
        vec![
            ("team%2F+ 雪".into(), "team%2F+ 雪/".into(), true),
            ("control\x01.txt".into(), "control\x01.txt".into(), false),
            (
                "literal%2F%+ 雪é.txt".into(),
                "literal%2F%+ 雪é.txt".into(),
                false
            ),
        ]
    );
    assert_eq!(page.next_cursor.as_ref().unwrap().0, "opaque%2F+%not-hex/é");
    adapter
        .list_names(&object(""), page.next_cursor)
        .await
        .unwrap();
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    // The mock client and adapter both have a custom endpoint configured.
    for (method, uri) in requests.iter() {
        assert_eq!(method, "GET");
        assert!(uri.starts_with("https://s3.test/archive/?"), "{uri}");
        assert!(uri.contains("encoding-type=url"), "{uri}");
        assert!(uri.contains("prefix=root%20%2B%C3%A9%2F"), "{uri}");
    }
    assert!(requests[1]
        .1
        .contains("continuation-token=opaque%252F%2B%25not-hex%2F%C3%A9"));
}

#[tokio::test]
async fn listing_leaves_unmarked_and_unknown_encoding_responses_raw() {
    for marker in ["", "<EncodingType>other</EncodingType>"] {
        let xml = format!(
            r#"<ListBucketResult>
          {marker}<Contents><Key>foo/raw%2F%FF%+雪.txt</Key></Contents>
          <CommonPrefixes><Prefix>foo/team%2F%+雪/</Prefix></CommonPrefixes>
        </ListBucketResult>"#
        );
        let (adapter, _) = adapter_with_prefix(vec![response(200, xml)], Some("foo"));
        let page = adapter.list_names(&object(""), None).await.unwrap();
        let actual: Vec<_> = page
            .entries
            .iter()
            .map(|entry| {
                let ListedEntry::WithMeta(entry) = entry else {
                    panic!("S3 list entries include metadata");
                };
                (
                    entry.name.name.as_str(),
                    entry.name.object_ref.display_path.as_str(),
                )
            })
            .collect();
        assert_eq!(
            actual,
            vec![
                ("team%2F%+雪", "team%2F%+雪/"),
                ("raw%2F%FF%+雪.txt", "raw%2F%FF%+雪.txt"),
            ]
        );
    }
}

#[tokio::test]
async fn listing_rejects_malformed_url_keys_and_prefixes() {
    for invalid in ["%", "%0", "%GG", "%0G", "%G0", "%FF", "%C3%28", "%E9%9B"] {
        for element in [
            format!("<Contents><Key>foo/{invalid}</Key></Contents>"),
            format!("<CommonPrefixes><Prefix>foo/{invalid}/</Prefix></CommonPrefixes>"),
        ] {
            let xml = format!(
                "<ListBucketResult><EncodingType>url</EncodingType>\
                <Contents><Key>foo/valid.txt</Key></Contents>{element}</ListBucketResult>"
            );
            let (adapter, _) = adapter_with_prefix(vec![response(200, xml)], Some("foo"));
            assert!(
                matches!(
                    adapter.list_names(&object(""), None).await,
                    Err(BackendError::Network(_))
                ),
                "accepted invalid URL encoding: {invalid}"
            );
        }
    }
}

fn version_response(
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

#[tokio::test]
async fn move_source_version_is_used_for_head_get_copy_and_delete() {
    use tokio::io::AsyncReadExt;

    let version = "v+/=&?";
    let encoded_version = "v%2B%2F%3D%26%3F";
    let mut copy_response = Write::Copy.success().unwrap();
    copy_response
        .headers_mut()
        .insert("x-amz-copy-source-version-id", version);
    let (mut adapter, http) = adapter_with_prefix(
        vec![
            sized_head(Some(version), 3),
            version_response(response(200, ""), Some(version)),
            sized_response(200, "abc", Some(version), 3),
            sized_response(206, "b", Some(version), 1),
            response(404, ""), // Exact destination preflight, not authorization to replace.
            sized_head(Some(version), COPY_OBJECT_MAX_BYTES),
            Ok(copy_response),
            response(204, ""),
            response(204, ""), // Explicit permanent delete keeps its old behavior.
        ],
        Some("prefix"),
    );
    // All SDK requests are intercepted; exercise the production default-endpoint policy.
    adapter.config.endpoint_url = None;
    assert!(adapter.capabilities().can_pin_move_source);
    let source = object("dir/a ?+#%é.txt");
    let pinned = adapter.pin_move_source(&source).await.unwrap();
    assert_eq!(source.key, pinned.key);
    adapter.stat(&pinned).await.unwrap();
    for (range, expected) in [
        (None, &b"abc"[..]),
        (
            Some(ByteRange {
                offset: 1,
                length: Some(1),
            }),
            &b"b"[..],
        ),
    ] {
        let mut bytes = Vec::new();
        adapter
            .read(&pinned, range)
            .await
            .unwrap()
            .stream
            .read_to_end(&mut bytes)
            .await
            .unwrap();
        assert_eq!(bytes, expected);
    }
    let dst = object("target.txt");
    adapter
        .copy(
            &pinned,
            &dst,
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
        )
        .await
        .unwrap();
    // A generic delete must not discard the pin and remove whichever version is live now.
    assert!(adapter
        .delete(&pinned, DeleteMode::Permanent)
        .await
        .is_err());
    adapter.delete_pinned_move_source(&pinned).await.unwrap();
    let ordinary = object("plain.txt");
    adapter
        .delete(&ordinary, DeleteMode::Permanent)
        .await
        .unwrap();
    let requests = http.requests.lock().unwrap();
    let source_url = "https://s3.test/archive/prefix/dir/a%20%3F%2B%23%25%C3%A9.txt";
    let pinned_url = format!("{source_url}?versionId={encoded_version}");
    let pinned_get = format!("{source_url}?x-id=GetObject&versionId={encoded_version}");
    let pinned_delete = format!("{source_url}?x-id=DeleteObject&versionId={encoded_version}");
    let target_url = "https://s3.test/archive/prefix/target.txt";
    let copy_url = "https://s3.test/archive/prefix/target.txt?x-id=CopyObject";
    assert_eq!(
        requests
            .iter()
            .map(|(method, uri)| (method.as_str(), uri.as_str()))
            .collect::<Vec<_>>(),
        [
            ("HEAD", source_url),
            ("HEAD", &pinned_url),
            ("GET", &pinned_get),
            ("GET", &pinned_get),
            ("HEAD", target_url),
            ("HEAD", &pinned_url), // Exactly 5 GB still uses a single CopyObject.
            ("PUT", copy_url),
            ("DELETE", &pinned_delete),
            (
                "DELETE",
                "https://s3.test/archive/prefix/plain.txt?x-id=DeleteObject"
            ),
        ]
    );
    assert_eq!(
        *http.copy_sources.lock().unwrap(),
        [format!(
            "archive/prefix/dir/a%20%3F%2B%23%25%C3%A9.txt?versionId={encoded_version}"
        )]
    );
    assert_eq!(*http.ranges.lock().unwrap(), ["bytes=1-1"]);
    assert_eq!(http.conditions.lock().unwrap()[6].as_deref(), Some("*"));
}

#[tokio::test]
async fn move_source_rejects_objects_over_single_get_limit_before_copy() {
    let (mut adapter, http) = adapter(vec![sized_head(
        Some("large-version"),
        SINGLE_GET_MAX_BYTES + 1,
    )]);
    adapter.config.endpoint_url = None;

    assert!(matches!(
        adapter.pin_move_source(&object("large.bin")).await,
        Err(BackendError::Unsupported {
            operation: S3_MOVE_VERIFY_SIZE_LIMIT
        })
    ));
    assert_eq!(http.requests.lock().unwrap().len(), 1);
    assert_eq!(http.requests.lock().unwrap()[0].0, "HEAD");
    assert!(http.copy_sources.lock().unwrap().is_empty());
}

#[tokio::test]
async fn full_unranged_get_rejects_oversize_or_unknown_response_before_exposing_stream() {
    for (response, expected) in [
        (
            sized_response(200, "synthetic", None, SINGLE_GET_MAX_BYTES + 1),
            S3_GET_SIZE_LIMIT,
        ),
        (response(200, "synthetic"), S3_GET_SIZE_UNKNOWN),
    ] {
        let (mut adapter, http) = adapter(vec![response]);
        adapter.config.endpoint_url = None;
        assert!(matches!(
            adapter.read(&object("large.bin"), None).await,
            Err(BackendError::Unsupported { operation }) if operation == expected
        ));
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "GET");
    }
}

#[tokio::test]
async fn explicit_ranges_over_single_get_limit_are_rejected_before_request() {
    let (mut adapter, http) = adapter(vec![]);
    adapter.config.endpoint_url = None;
    assert!(matches!(
        adapter
            .read(
                &object("large.bin"),
                Some(ByteRange {
                    offset: 0,
                    length: Some(SINGLE_GET_MAX_BYTES + 1),
                }),
            )
            .await,
        Err(BackendError::Unsupported {
            operation: S3_GET_SIZE_LIMIT
        })
    ));
    assert!(http.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn move_source_rejects_missing_null_and_custom_versions() {
    let object = object("file.txt");
    for version in [None, Some(""), Some("null")] {
        let (mut adapter, http) = adapter(vec![version_response(response(200, ""), version)]);
        adapter.config.endpoint_url = None;
        assert!(matches!(
            adapter.pin_move_source(&object).await,
            Err(BackendError::Unsupported {
                operation: S3_MOVE_VERSION_REQUIRED
            })
        ));
        assert!(adapter.delete_pinned_move_source(&object).await.is_err());
        assert_eq!(http.requests.lock().unwrap().len(), 1);
    }
    // Explicit conditional-write confirmation must not enable exact-version moves.
    let (adapter, http) = adapter(vec![]);
    assert!(!adapter.capabilities().can_pin_move_source);
    assert!(matches!(
        adapter.pin_move_source(&object).await,
        Err(BackendError::Unsupported {
            operation: S3_MOVE_CUSTOM_ENDPOINT
        })
    ));
    assert!(http.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn move_source_rejects_another_object_or_a_different_response_version() {
    let (mut adapter, http) = adapter(vec![
        sized_head(Some("old"), 3),
        version_response(response(200, ""), Some("new")),
        version_response(response(200, "new"), Some("new")),
        sized_head(Some("old"), 3),
        Write::Copy.success(), // Copy did not confirm the source version.
    ]);
    adapter.config.endpoint_url = None;
    let pinned = adapter.pin_move_source(&object("file.txt")).await.unwrap();
    let wrong_key = ObjectRef {
        display_path: "other.txt".into(),
        ..pinned.clone()
    };
    assert!(adapter.delete_pinned_move_source(&wrong_key).await.is_err());
    for range in [
        ByteRange {
            offset: 0,
            length: Some(0),
        },
        ByteRange {
            offset: u64::MAX,
            length: Some(2),
        },
    ] {
        assert!(adapter.read(&pinned, Some(range)).await.is_err());
    }
    assert!(adapter.stat(&pinned).await.is_err());
    assert!(adapter.read(&pinned, None).await.is_err());
    assert!(adapter
        .copy(
            &pinned,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Overwrite
            }
        )
        .await
        .is_err());
    assert_eq!(http.requests.lock().unwrap().len(), 5);
}

const COPY_VERSION: &str = "old+/=&?";
const COPY_DST: &str = "target.txt";
type MockResponse = Result<HttpResponse, ConnectorError>;

fn sized_head(version: Option<&str>, size: u64) -> MockResponse {
    let mut head = version_response(response(200, ""), version)?;
    head.headers_mut()
        .insert("content-length", size.to_string());
    Ok(head)
}

fn sized_response(
    status: u16,
    body: impl Into<SdkBody>,
    version: Option<&str>,
    size: u64,
) -> MockResponse {
    let mut response = version_response(response(status, body), version)?;
    response
        .headers_mut()
        .insert("content-length", size.to_string());
    Ok(response)
}

fn tagging(version: Option<&str>, tag_xml: &str) -> MockResponse {
    version_response(
        response(
            200,
            format!("<Tagging><TagSet>{tag_xml}</TagSet></Tagging>"),
        ),
        version,
    )
}

fn copied_part(version: Option<&str>, e_tag_xml: &str) -> MockResponse {
    let mut part = response(200, format!("<CopyPartResult>{e_tag_xml}</CopyPartResult>"))?;
    if let Some(version) = version {
        part.headers_mut()
            .insert("x-amz-copy-source-version-id", version.to_owned());
    }
    Ok(part)
}

fn pinned_parts() -> [MockResponse; 2] {
    [
        copied_part(Some(COPY_VERSION), "<ETag>\"opaque&amp;one\"</ETag>"),
        copied_part(Some(COPY_VERSION), "<ETag>opaque-two</ETag>"),
    ]
}

async fn pinned_copy_adapter(responses: Vec<MockResponse>) -> (S3Adapter, MockHttp, ObjectRef) {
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

async fn copy_to_target(
    adapter: &S3Adapter,
    source: &ObjectRef,
    on_conflict: ConflictResolution,
) -> Result<OperationTicket, BackendError> {
    adapter
        .copy(source, &object(COPY_DST), CopyOptions { on_conflict })
        .await
}

fn copy_with_source_version(version: Option<&str>) -> MockResponse {
    let mut copy = Write::Copy.success()?;
    if let Some(version) = version {
        copy.headers_mut()
            .insert("x-amz-copy-source-version-id", version.to_owned());
    }
    Ok(copy)
}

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

fn copy_get(body: impl Into<SdkBody>, length: Option<&str>) -> HttpResponse {
    let mut get = response(200, body).unwrap();
    if let Some(length) = length {
        get.headers_mut()
            .insert("content-length", length.to_owned());
    }
    get.headers_mut().insert("etag", "opaque-not-a-revision");
    get
}

fn uploaded_part(token: &str) -> MockResponse {
    let mut part = response(200, "")?;
    part.headers_mut().insert("etag", token.to_owned());
    Ok(part)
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

fn streamed_copy_adapter(responses: Vec<MockResponse>) -> (S3Adapter, MockHttp, ObjectRef) {
    let (mut s3, http) = adapter(responses);
    s3.config.endpoint_url = None;
    (s3, http, object("source.txt"))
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
async fn dropping_streamed_copy_aborts_even_while_create_or_upload_part_is_in_flight() {
    for cancel_during_create in [true, false] {
        let mut responses = vec![
            sized_head(None, COPY_OBJECT_MAX_BYTES + 1),
            Ok(copy_get("abc", Some("3"))),
            tagging(None, ""),
            start_upload(1),
        ];
        if !cancel_during_create {
            responses.push(uploaded_part("unused"));
        }
        responses.push(response(204, ""));
        let count = responses.len();
        let (s3, http, source) = streamed_copy_adapter(responses);
        let (started_tx, started) = oneshot::channel();
        let (resume, resume_rx) = oneshot::channel();
        *http.gate.lock().unwrap() = Some((count - 2, started_tx, resume_rx));
        let copy = tokio::spawn(async move {
            copy_to_target(&s3, &source, ConflictResolution::Overwrite).await
        });
        let timeout = std::time::Duration::from_secs(5);
        tokio::time::timeout(timeout, started)
            .await
            .unwrap()
            .unwrap();
        copy.abort();
        assert!(copy.await.unwrap_err().is_cancelled());
        if cancel_during_create {
            resume.send(()).unwrap(); // Create reveals its upload ID only after cancellation.
        }
        tokio::time::timeout(timeout, async {
            while http.requests.lock().unwrap().len() < count {
                http.request_sent.notified().await;
            }
        })
        .await
        .unwrap();
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), count);
        assert_eq!(requests[count - 1].0, "DELETE");
        assert!(requests[count - 1]
            .1
            .contains("target.txt?x-id=AbortMultipartUpload&uploadId=first"));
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

#[derive(Default)]
struct TestCopyControl(AtomicBool);

impl CopyControl for TestCopyControl {
    fn check_cancelled(&self) -> Result<(), BackendError> {
        if self.0.load(Ordering::Relaxed) {
            Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "transfer canceled",
            ))))
        } else {
            Ok(())
        }
    }
}

fn assert_copy_cancelled<T: std::fmt::Debug>(result: Result<T, BackendError>) {
    let Err(BackendError::Internal(error)) = result else {
        panic!("expected cancellation, got {result:?}");
    };
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
}

async fn cancel_pinned_copy_during(
    adapter: &S3Adapter,
    http: &MockHttp,
    source: &ObjectRef,
    request_index: usize,
) -> Result<OperationTicket, BackendError> {
    let (started_tx, started) = oneshot::channel();
    let (resume, resume_rx) = oneshot::channel();
    *http.gate.lock().unwrap() = Some((request_index, started_tx, resume_rx));
    let control = TestCopyControl::default();
    let dst = object(COPY_DST);
    let mut copy = std::pin::pin!(adapter.copy_with_control(
        source,
        &dst,
        CopyOptions {
            on_conflict: ConflictResolution::Fail
        },
        Some(&control),
    ));
    let timeout = std::time::Duration::from_secs(5);
    tokio::select! {
        result = &mut copy => panic!("copy returned before gated response: {result:?}"),
        ready = tokio::time::timeout(timeout, started) => ready.unwrap().unwrap(),
    }
    control.0.store(true, Ordering::Relaxed);
    assert!(
        futures_util::poll!(&mut copy).is_pending(),
        "issued request must settle"
    );
    assert_eq!(http.requests.lock().unwrap().len(), request_index + 1);
    resume.send(()).expect("issued request must not be dropped");
    tokio::time::timeout(timeout, copy).await.unwrap()
}

#[tokio::test]
async fn ordinary_copyobject_does_not_retry_an_ambiguous_outcome() {
    let (mut adapter, http, source) = streamed_copy_adapter(vec![
        sized_head(None, 3),
        Err(ConnectorError::timeout(
            "synthetic CopyObject timeout".into(),
        )),
    ]);
    let client = adapter.client.take().unwrap();
    adapter
        .client
        .set(S3Client::from_conf(
            client
                .config()
                .to_builder()
                .retry_config(aws_sdk_s3::config::retry::RetryConfig::standard())
                .build(),
        ))
        .unwrap();

    assert!(
        copy_to_target(&adapter, &source, ConflictResolution::Overwrite)
            .await
            .is_err()
    );
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 2); // Source HEAD and one CopyObject only.
    assert!(requests[1].1.contains("x-id=CopyObject"));
}

#[tokio::test]
async fn ordinary_copyobject_cancellation_awaits_issued_request() {
    let (adapter, http, source) =
        streamed_copy_adapter(vec![sized_head(None, 3), copy_with_source_version(None)]);
    let (started_tx, started) = oneshot::channel();
    let (resume, resume_rx) = oneshot::channel();
    *http.gate.lock().unwrap() = Some((1, started_tx, resume_rx));
    let control = TestCopyControl::default();
    let dst = object(COPY_DST);
    let mut copy = std::pin::pin!(adapter.copy_with_control(
        &source,
        &dst,
        CopyOptions {
            on_conflict: ConflictResolution::Overwrite,
        },
        Some(&control),
    ));
    let timeout = std::time::Duration::from_secs(5);
    tokio::select! {
        result = &mut copy => panic!("copy returned before gated CopyObject: {result:?}"),
        ready = tokio::time::timeout(timeout, started) => ready.unwrap().unwrap(),
    }
    control.0.store(true, Ordering::Relaxed);
    assert!(futures_util::poll!(&mut copy).is_pending());
    resume.send(()).expect("issued CopyObject must settle");
    tokio::time::timeout(timeout, copy).await.unwrap().unwrap();
    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].1.contains("x-id=CopyObject"));
}

#[tokio::test]
async fn ordinary_copy_cancelled_during_head_does_not_issue_copy_object() {
    let (adapter, http, source) = streamed_copy_adapter(vec![sized_head(None, 3)]);
    let (started_tx, started) = oneshot::channel();
    let (resume, resume_rx) = oneshot::channel();
    *http.gate.lock().unwrap() = Some((0, started_tx, resume_rx));
    let control = TestCopyControl::default();
    let dst = object(COPY_DST);
    let mut copy = std::pin::pin!(adapter.copy_with_control(
        &source,
        &dst,
        CopyOptions {
            on_conflict: ConflictResolution::Overwrite,
        },
        Some(&control),
    ));
    let timeout = std::time::Duration::from_secs(5);
    tokio::select! {
        result = &mut copy => panic!("copy returned before gated HEAD: {result:?}"),
        ready = tokio::time::timeout(timeout, started) => ready.unwrap().unwrap(),
    }
    control.0.store(true, Ordering::Relaxed);
    resume.send(()).expect("issued HEAD must settle");
    assert_copy_cancelled(tokio::time::timeout(timeout, copy).await.unwrap());
    assert_eq!(http.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn streamed_copy_cancelled_during_part_aborts_without_later_parts_or_completion() {
    let source_body = vec![b'a'; MULTIPART_CHUNK_BYTES + 1];
    let size = source_body.len() as u64;
    let size_header = size.to_string();
    let (adapter, http) = adapter(vec![
        Ok(copy_get(source_body, Some(&size_header))),
        tagging(None, ""),
        start_upload(1),
        uploaded_part("part-one"),
        response(204, ""),
    ]);
    let (started_tx, started) = oneshot::channel();
    let (resume, resume_rx) = oneshot::channel();
    *http.gate.lock().unwrap() = Some((3, started_tx, resume_rx));
    let control = TestCopyControl::default();
    let mut copy = std::pin::pin!(adapter.copy_streamed_multipart(
        "source.txt",
        size,
        COPY_DST,
        COPY_DST.to_owned(),
        &ConflictResolution::Overwrite,
        Some(&control),
    ));
    let timeout = std::time::Duration::from_secs(5);
    tokio::select! {
        result = &mut copy => panic!("copy returned before gated UploadPart: {result:?}"),
        ready = tokio::time::timeout(timeout, started) => ready.unwrap().unwrap(),
    }
    control.0.store(true, Ordering::Relaxed);
    resume.send(()).expect("issued part must settle");
    assert_copy_cancelled(tokio::time::timeout(timeout, copy).await.unwrap());

    let requests = http.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[3].0, "PUT");
    assert!(requests[3].1.contains("partNumber=1"));
    assert_eq!(http.bodies.lock().unwrap()[3].0, MULTIPART_CHUNK_BYTES);
    assert!(requests[4].0 == "DELETE" && requests[4].1.contains("AbortMultipartUpload"));
    assert!(http.completion_bodies.lock().unwrap().is_empty());
    assert_eq!(http.copy_sources.lock().unwrap().len(), 0);
    assert!(http.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn streamed_copy_completion_waits_for_success_or_unknown_outcome_without_abort() {
    for (completion, expect_success) in [
        (completed_upload(), true),
        (
            Err(ConnectorError::timeout(
                "synthetic completion timeout".into(),
            )),
            false,
        ),
        (response(409, ""), false), // A bare conflict is not definitive.
    ] {
        let (mut adapter, http) = adapter(vec![
            Ok(copy_get("abc", Some("3"))),
            tagging(None, ""),
            start_upload(1),
            uploaded_part("part-one"),
            completion,
        ]);
        let client = adapter.client.take().unwrap();
        adapter
            .client
            .set(S3Client::from_conf(
                client
                    .config()
                    .to_builder()
                    .retry_config(aws_sdk_s3::config::retry::RetryConfig::standard())
                    .build(),
            ))
            .unwrap();
        let completion_index = 4;
        let (started_tx, started) = oneshot::channel();
        let (resume, resume_rx) = oneshot::channel();
        *http.gate.lock().unwrap() = Some((completion_index, started_tx, resume_rx));
        let control = TestCopyControl::default();
        let mut copy = std::pin::pin!(adapter.copy_streamed_multipart(
            "source.txt",
            3,
            COPY_DST,
            COPY_DST.to_owned(),
            &ConflictResolution::Overwrite,
            Some(&control),
        ));
        let timeout = std::time::Duration::from_secs(5);
        tokio::select! {
            result = &mut copy => panic!("copy returned before gated completion: {result:?}"),
            ready = tokio::time::timeout(timeout, started) => ready.unwrap().unwrap(),
        }
        control.0.store(true, Ordering::Relaxed);
        resume.send(()).expect("issued completion must settle");
        let result = tokio::time::timeout(timeout, copy).await.unwrap();
        if expect_success {
            result.unwrap();
        } else {
            assert!(matches!(
                result,
                Err(BackendError::Network(detail))
                    if detail.message.contains("completion outcome is unknown")
            ));
        }
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), completion_index + 1);
        assert_eq!(http.completion_bodies.lock().unwrap().len(), 1);
        assert!(!requests
            .iter()
            .any(|(method, uri)| method == "DELETE" && uri.contains("AbortMultipartUpload")));
    }
}

#[tokio::test]
async fn pinned_copy_cancelled_before_create_does_not_start_upload() {
    let (adapter, http, source) = pinned_copy_adapter(vec![sized_head(
        Some(COPY_VERSION),
        COPY_OBJECT_MAX_BYTES + 1,
    )])
    .await;
    let control = TestCopyControl(AtomicBool::new(true));
    assert_copy_cancelled(
        adapter
            .copy_with_control(
                &source,
                &object(COPY_DST),
                CopyOptions {
                    on_conflict: ConflictResolution::Overwrite,
                },
                Some(&control),
            )
            .await,
    );
    assert_eq!(http.requests.lock().unwrap().len(), 1); // Only the source pin HEAD.
}

#[tokio::test]
async fn pinned_copy_cancelled_during_part_waits_then_aborts_without_completing() {
    for issued_parts in 1..=2 {
        let mut responses = vec![
            response(404, ""),
            sized_head(Some(COPY_VERSION), COPY_PART_MAX_BYTES + 1),
            tagging(Some(COPY_VERSION), ""),
            start_upload(1),
        ];
        responses.extend(pinned_parts().into_iter().take(issued_parts));
        let part_index = responses.len(); // The fixture adds the source pin HEAD.
        responses.push(response(204, ""));
        let (adapter, http, source) = pinned_copy_adapter(responses).await;
        assert_copy_cancelled(
            cancel_pinned_copy_during(&adapter, &http, &source, part_index).await,
        );
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), part_index + 2);
        assert_eq!(http.copy_ranges.lock().unwrap().len(), issued_parts);
        assert!(http.completion_bodies.lock().unwrap().is_empty());
        let deletes: Vec<_> = requests
            .iter()
            .filter(|(method, _)| method == "DELETE")
            .collect();
        assert_eq!(deletes.len(), 1);
        assert!(deletes[0]
            .1
            .contains("target.txt?x-id=AbortMultipartUpload&uploadId=first"));
    }
}

#[tokio::test]
async fn pinned_copy_cancelled_during_completion_awaits_success_or_ambiguity_without_abort() {
    for (completion, success) in [
        (completed_upload(), true),
        (
            Err(ConnectorError::timeout(
                "synthetic completion timeout".into(),
            )),
            false,
        ),
        (
            response(500, "<Error><Code>InternalError</Code></Error>"),
            false,
        ),
        (response(409, ""), false), // Bare status is not a confirmed conditional conflict.
        (response(200, "<CompleteMultipartUploadResult/>"), true),
    ] {
        let mut responses = vec![
            response(404, ""),
            sized_head(Some(COPY_VERSION), COPY_PART_MAX_BYTES + 1),
            tagging(Some(COPY_VERSION), ""),
            start_upload(1),
        ];
        responses.extend(pinned_parts());
        responses.push(completion);
        let completion_index = responses.len(); // The fixture adds the source pin HEAD.
        let (mut adapter, http, source) = pinned_copy_adapter(responses).await;
        // Verify that the operation opts out of retries even with a retrying client.
        let client = adapter.client.take().unwrap();
        adapter
            .client
            .set(S3Client::from_conf(
                client
                    .config()
                    .to_builder()
                    .retry_config(aws_sdk_s3::config::retry::RetryConfig::standard())
                    .build(),
            ))
            .unwrap();
        let result = cancel_pinned_copy_during(&adapter, &http, &source, completion_index).await;
        if success {
            result.unwrap();
        } else {
            assert!(
                matches!(result, Err(BackendError::Network(detail)) if detail.message.contains("completion outcome is unknown"))
            );
        }
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), completion_index + 1);
        assert!(!requests.iter().any(|(method, _)| method == "DELETE"));
        assert_eq!(http.completion_bodies.lock().unwrap().len(), 1);
    }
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
async fn dropping_pinned_copy_aborts_even_if_create_is_still_in_flight() {
    for cancel_during_create in [true, false] {
        let mut responses = vec![
            sized_head(Some(COPY_VERSION), COPY_OBJECT_MAX_BYTES + 1),
            tagging(Some(COPY_VERSION), ""),
            start_upload(1),
        ];
        if !cancel_during_create {
            responses.push(copied_part(Some(COPY_VERSION), "<ETag>unused</ETag>"));
        }
        responses.push(response(204, ""));
        let (adapter, http, source) = pinned_copy_adapter(responses).await;
        let index = if cancel_during_create { 3 } else { 4 };
        let (started_tx, started) = oneshot::channel();
        let (resume, resume_rx) = oneshot::channel();
        *http.gate.lock().unwrap() = Some((index, started_tx, resume_rx));
        let copy = tokio::spawn(async move {
            copy_to_target(&adapter, &source, ConflictResolution::Overwrite).await
        });
        let timeout = std::time::Duration::from_secs(5);
        tokio::time::timeout(timeout, started)
            .await
            .unwrap()
            .unwrap();
        copy.abort();
        assert!(copy.await.unwrap_err().is_cancelled());
        if cancel_during_create {
            resume.send(()).unwrap(); // Create reveals the upload ID after cancellation.
        }
        tokio::time::timeout(timeout, async {
            while http.requests.lock().unwrap().len() <= index + 1 {
                http.request_sent.notified().await;
            }
        })
        .await
        .unwrap();
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), index + 2);
        assert_eq!(requests[index + 1].0, "DELETE");
        assert!(requests[index + 1]
            .1
            .contains("target.txt?x-id=AbortMultipartUpload&uploadId=first"));
    }
}

// --- Exact-version full-object SHA-256 fast path (pinned Moves) ---

const FAST_SRC_VERSION: &str = "src-version-1";
const FAST_DST_VERSION: &str = "dst-version-1";
// Base64 SHA-256 of b"abc".
const ABC_SHA256_B64: &str = "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=";
// 32 zero bytes, definitely different from the digest above.
const ZERO_SHA256_B64: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

fn full_object_checksum_xml(sha_b64: &str) -> String {
    format!(
        "<Checksum><ChecksumSHA256>{sha_b64}</ChecksumSHA256>\
         <ChecksumType>FULL_OBJECT</ChecksumType></Checksum>"
    )
}

fn attributes_response(version: &str, checksum_xml: &str, size: u64) -> MockResponse {
    let mut response = response(
        200,
        format!(
            "<GetObjectAttributesResponse \
             xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <ETag>\"same-etag\"</ETag>{checksum_xml}<ObjectSize>{size}</ObjectSize>\
             </GetObjectAttributesResponse>"
        ),
    )?;
    response
        .headers_mut()
        .insert("x-amz-version-id", version.to_owned());
    Ok(response)
}

fn pinned_copy_result(src_version: &str, dst_version: &str) -> MockResponse {
    let mut result = Write::Copy.success()?;
    result
        .headers_mut()
        .insert("x-amz-copy-source-version-id", src_version.to_owned());
    result
        .headers_mut()
        .insert("x-amz-version-id", dst_version.to_owned());
    Ok(result)
}

fn expected_abc_digest() -> [u8; 32] {
    use base64::{prelude::BASE64_STANDARD, Engine as _};
    let decoded = BASE64_STANDARD.decode(ABC_SHA256_B64).unwrap();
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&decoded);
    digest
}

#[tokio::test]
async fn pinned_copy_captures_destination_version_and_proves_full_object_sha256() {
    let checksum = full_object_checksum_xml(ABC_SHA256_B64);
    let (mut adapter, http) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), 3),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), 3),
        pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
        // Fallback streaming stat on the destination pin stays versioned.
        sized_head(Some(FAST_DST_VERSION), 3),
        attributes_response(FAST_SRC_VERSION, &checksum, 3),
        attributes_response(FAST_DST_VERSION, &checksum, 3),
    ]);
    adapter.config.endpoint_url = None;

    let src = adapter
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("pinned copy is handled");
    // The returned destination carries the exact committed version.
    adapter.stat(&dst).await.unwrap();

    let proof = adapter
        .pinned_move_checksum_evidence(&src, &dst)
        .await
        .unwrap();
    let digest = expected_abc_digest();
    assert_eq!(
        proof,
        Some(
            iris_core_domain::backend_adapter::PinnedMoveChecksumEvidence {
                source: Some(iris_core_domain::backend_adapter::PinnedObjectChecksum {
                    sha256: digest,
                    size: 3,
                }),
                destination: Some(iris_core_domain::backend_adapter::PinnedObjectChecksum {
                    sha256: digest,
                    size: 3,
                }),
            }
        )
    );

    let requests = http.requests.lock().unwrap().clone();
    // Pin HEAD, destination preflight, copy-probe HEAD, CopyObject, versioned
    // destination stat, then two GetObjectAttributes. No body GETs.
    assert_eq!(requests.len(), 7);
    let gets: Vec<_> = requests.iter().filter(|(m, _)| *m == "GET").collect();
    assert_eq!(gets.len(), 2);
    for (_, uri) in &gets {
        assert!(uri.contains("attributes"), "{uri}");
    }
    // Every versioned request is pinned to its exact revision.
    assert!(requests[2]
        .1
        .contains(&format!("versionId={FAST_SRC_VERSION}")));
    assert!(requests[3].1.contains("x-id=CopyObject"));
    assert!(requests[4]
        .1
        .contains(&format!("versionId={FAST_DST_VERSION}")));
    assert!(requests[5]
        .1
        .contains(&format!("versionId={FAST_SRC_VERSION}")));
    assert!(requests[5].1.contains("attributes"));
    assert!(requests[6]
        .1
        .contains(&format!("versionId={FAST_DST_VERSION}")));
    assert!(requests[6].1.contains("attributes"));
    assert!(
        http.copy_sources.lock().unwrap()[0].contains(&format!("versionId={FAST_SRC_VERSION}")),
        "copy source must carry the pinned source version"
    );
    assert!(http.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pinned_checksum_composite_or_missing_on_both_sides_falls_back_to_streaming() {
    // No usable full-object checksum on either side means no evidence: the
    // caller must fall back to two-stream SHA-256. One-sided cases are covered
    // by `pinned_checksum_one_sided_evidence_for_source_only_and_destination_only`.
    let composite = format!(
        "<Checksum><ChecksumSHA256>{ABC_SHA256_B64}</ChecksumSHA256>\
         <ChecksumType>COMPOSITE</ChecksumType></Checksum>"
    );
    let malformed = "<Checksum><ChecksumSHA256>!!!</ChecksumSHA256>\
             <ChecksumType>FULL_OBJECT</ChecksumType></Checksum>"
        .to_string();
    for (name, src_checksum, dst_checksum) in [
        ("composite both", composite.clone(), composite.clone()),
        ("missing both", String::new(), String::new()),
        ("malformed both", malformed.clone(), malformed.clone()),
        (
            "composite source and missing destination",
            composite.clone(),
            String::new(),
        ),
    ] {
        let (mut adapter, http) = adapter(vec![
            sized_head(Some(FAST_SRC_VERSION), 3),
            response(404, ""),
            sized_head(Some(FAST_SRC_VERSION), 3),
            pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
            attributes_response(FAST_SRC_VERSION, &src_checksum, 3),
            attributes_response(FAST_DST_VERSION, &dst_checksum, 3),
        ]);
        adapter.config.endpoint_url = None;
        let src = adapter
            .pin_move_source(&object("source.txt"))
            .await
            .unwrap();
        let dst = adapter
            .copy_pinned_move(
                &src,
                &object("target.txt"),
                CopyOptions {
                    on_conflict: ConflictResolution::Fail,
                },
                None,
            )
            .await
            .unwrap()
            .expect("pinned copy is handled");
        let proof = adapter
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .unwrap();
        assert_eq!(proof, None, "{name} must fall back to streaming SHA-256");
        assert!(http.responses.lock().unwrap().is_empty(), "{name}");
    }
}

#[tokio::test]
async fn pinned_checksum_one_sided_evidence_for_source_only_and_destination_only() {
    use iris_core_domain::backend_adapter::{PinnedMoveChecksumEvidence, PinnedObjectChecksum};
    let valid = full_object_checksum_xml(ABC_SHA256_B64);
    let composite = format!(
        "<Checksum><ChecksumSHA256>{ABC_SHA256_B64}</ChecksumSHA256>\
         <ChecksumType>COMPOSITE</ChecksumType></Checksum>"
    );
    let malformed = "<Checksum><ChecksumSHA256>!!!</ChecksumSHA256>\
             <ChecksumType>FULL_OBJECT</ChecksumType></Checksum>"
        .to_string();
    let digest = expected_abc_digest();
    // (name, src_checksum, dst_checksum, expect_source, expect_destination)
    let cases: Vec<(String, String, String, bool, bool)> = vec![
        (
            "source-only missing destination".to_string(),
            valid.clone(),
            String::new(),
            true,
            false,
        ),
        (
            "source-only composite destination".to_string(),
            valid.clone(),
            composite.clone(),
            true,
            false,
        ),
        (
            "source-only malformed destination".to_string(),
            valid.clone(),
            malformed.clone(),
            true,
            false,
        ),
        (
            "destination-only missing source".to_string(),
            String::new(),
            valid.clone(),
            false,
            true,
        ),
        (
            "destination-only composite source".to_string(),
            composite.clone(),
            valid.clone(),
            false,
            true,
        ),
        (
            "destination-only malformed source".to_string(),
            malformed.clone(),
            valid.clone(),
            false,
            true,
        ),
    ];
    for (name, src_checksum, dst_checksum, expect_source, expect_destination) in cases {
        let (mut adapter, http) = adapter(vec![
            sized_head(Some(FAST_SRC_VERSION), 3),
            response(404, ""),
            sized_head(Some(FAST_SRC_VERSION), 3),
            pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
            attributes_response(FAST_SRC_VERSION, &src_checksum, 3),
            attributes_response(FAST_DST_VERSION, &dst_checksum, 3),
        ]);
        adapter.config.endpoint_url = None;
        let src = adapter
            .pin_move_source(&object("source.txt"))
            .await
            .unwrap();
        let dst = adapter
            .copy_pinned_move(
                &src,
                &object("target.txt"),
                CopyOptions {
                    on_conflict: ConflictResolution::Fail,
                },
                None,
            )
            .await
            .unwrap()
            .expect("pinned copy is handled");
        let proof = adapter
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .unwrap();
        let expected = Some(PinnedMoveChecksumEvidence {
            source: expect_source.then_some(PinnedObjectChecksum {
                sha256: digest,
                size: 3,
            }),
            destination: expect_destination.then_some(PinnedObjectChecksum {
                sha256: digest,
                size: 3,
            }),
        });
        assert_eq!(proof, expected, "{name} must return one-sided evidence");
        // Both exact revisions were still probed; no body GET was issued.
        let requests = http.requests.lock().unwrap().clone();
        let gets: Vec<_> = requests.iter().filter(|(m, _)| *m == "GET").collect();
        assert_eq!(gets.len(), 2, "{name}");
        for (_, uri) in &gets {
            assert!(uri.contains("attributes"), "{name}: {uri}");
        }
        assert!(http.responses.lock().unwrap().is_empty(), "{name}");
    }
}

#[tokio::test]
async fn pinned_checksum_attribute_request_failure_returns_no_evidence() {
    use aws_smithy_runtime_api::client::result::ConnectorError;
    fn transport_failure() -> MockResponse {
        Err(ConnectorError::io(
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "test reset").into(),
        ))
    }
    let valid = full_object_checksum_xml(ABC_SHA256_B64);
    // Source attributes fail; destination attributes succeed.
    let (mut adapter1, http1) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), 3),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), 3),
        pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
        transport_failure(),
        attributes_response(FAST_DST_VERSION, &valid, 3),
    ]);
    adapter1.config.endpoint_url = None;
    let src = adapter1
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter1
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("pinned copy is handled");
    assert_eq!(
        adapter1
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .unwrap(),
        None,
        "source attribute failure must return no evidence"
    );
    // The destination probe is skipped after the source failure, so its canned
    // response stays queued.
    assert_eq!(http1.responses.lock().unwrap().len(), 1);
    // Destination attributes fail; source attributes succeed.
    let (mut adapter2, http2) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), 3),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), 3),
        pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
        attributes_response(FAST_SRC_VERSION, &valid, 3),
        transport_failure(),
    ]);
    adapter2.config.endpoint_url = None;
    let src = adapter2
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter2
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("pinned copy is handled");
    assert_eq!(
        adapter2
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .unwrap(),
        None,
        "destination attribute failure must return no evidence"
    );
    assert!(http2.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pinned_checksum_delete_marker_fails_closed_for_one_sided_evidence() {
    let valid = full_object_checksum_xml(ABC_SHA256_B64);
    for (name, mark_source) in [
        ("source delete marker", true),
        ("destination delete marker", false),
    ] {
        let mut src_attr = attributes_response(FAST_SRC_VERSION, &valid, 3).unwrap();
        let mut dst_attr = attributes_response(FAST_DST_VERSION, &valid, 3).unwrap();
        if mark_source {
            src_attr
                .headers_mut()
                .insert("x-amz-delete-marker", "true".to_owned());
        } else {
            dst_attr
                .headers_mut()
                .insert("x-amz-delete-marker", "true".to_owned());
        }
        let (mut adapter, http) = adapter(vec![
            sized_head(Some(FAST_SRC_VERSION), 3),
            response(404, ""),
            sized_head(Some(FAST_SRC_VERSION), 3),
            pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
            Ok(src_attr),
            Ok(dst_attr),
        ]);
        adapter.config.endpoint_url = None;
        let src = adapter
            .pin_move_source(&object("source.txt"))
            .await
            .unwrap();
        let dst = adapter
            .copy_pinned_move(
                &src,
                &object("target.txt"),
                CopyOptions {
                    on_conflict: ConflictResolution::Fail,
                },
                None,
            )
            .await
            .unwrap()
            .expect("pinned copy is handled");
        assert!(
            adapter
                .pinned_move_checksum_evidence(&src, &dst)
                .await
                .is_err(),
            "{name} must fail closed"
        );
        assert!(http.responses.lock().unwrap().is_empty(), "{name}");
    }
}

#[tokio::test]
async fn pinned_checksum_mismatch_or_version_mismatch_fails_closed() {
    // Definite digest mismatch.
    let (mut adapter1, http) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), 3),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), 3),
        pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
        attributes_response(
            FAST_SRC_VERSION,
            &full_object_checksum_xml(ABC_SHA256_B64),
            3,
        ),
        attributes_response(
            FAST_DST_VERSION,
            &full_object_checksum_xml(ZERO_SHA256_B64),
            3,
        ),
    ]);
    adapter1.config.endpoint_url = None;
    let src = adapter1
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter1
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("pinned copy is handled");
    assert!(
        adapter1
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .is_err(),
        "digest mismatch must fail verification"
    );
    assert!(http.responses.lock().unwrap().is_empty());

    // Definite length mismatch with identical digests.
    let checksum = full_object_checksum_xml(ABC_SHA256_B64);
    let (mut adapter2, http) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), 3),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), 3),
        pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
        attributes_response(FAST_SRC_VERSION, &checksum, 3),
        attributes_response(FAST_DST_VERSION, &checksum, 4),
    ]);
    adapter2.config.endpoint_url = None;
    let src = adapter2
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter2
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("pinned copy is handled");
    assert!(
        adapter2
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .is_err(),
        "length mismatch must fail verification"
    );
    assert!(http.responses.lock().unwrap().is_empty());

    // Response version does not match the requested destination pin.
    let (mut adapter3, http) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), 3),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), 3),
        pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
        attributes_response(FAST_SRC_VERSION, &checksum, 3),
        attributes_response("other-version", &checksum, 3),
    ]);
    adapter3.config.endpoint_url = None;
    let src = adapter3
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter3
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("pinned copy is handled");
    assert!(
        adapter3
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .is_err(),
        "version mismatch must fail closed"
    );
    assert!(http.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pinned_copy_without_usable_destination_version_falls_back_without_recopy() {
    let checksum = full_object_checksum_xml(ABC_SHA256_B64);
    let mut copy_without_version = Write::Copy.success().unwrap();
    copy_without_version
        .headers_mut()
        .insert("x-amz-copy-source-version-id", FAST_SRC_VERSION);
    // No x-amz-version-id: versioning is suspended for the destination.
    let (mut adapter, http) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), 3),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), 3),
        Ok(copy_without_version),
        attributes_response(FAST_SRC_VERSION, &checksum, 3),
    ]);
    adapter.config.endpoint_url = None;
    let src = adapter
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("copy still handled without a destination version");
    // Without a destination pin there is no proof; verification falls back.
    assert_eq!(
        adapter
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .unwrap(),
        None
    );
    let requests = http.requests.lock().unwrap();
    assert_eq!(
        requests.iter().filter(|(m, _)| *m == "PUT").count(),
        1,
        "missing destination version must not trigger a second copy"
    );
    assert!(http.responses.lock().unwrap().len() == 1);
}

#[tokio::test]
async fn unpinned_copy_pinned_move_returns_none_without_copying() {
    // Ordinary sources do not use the pinned hook: no destination resolution or
    // CopyObject is issued, so the executor falls back to exactly one ordinary copy.
    let (mut no_pin_adapter, no_pin_http) = adapter(vec![]);
    no_pin_adapter.config.endpoint_url = None;
    let result = no_pin_adapter
        .copy_pinned_move(
            &object("source.txt"),
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap();
    assert!(result.is_none());
    assert!(no_pin_http.requests.lock().unwrap().is_empty());
    assert!(no_pin_http.responses.lock().unwrap().is_empty());

    // A pinned source with a foreign destination is also unhandled without copying.
    let (mut adapter2, http2) = adapter(vec![sized_head(Some(FAST_SRC_VERSION), 3)]);
    adapter2.config.endpoint_url = None;
    let src = adapter2
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let mut foreign = object("target.txt");
    foreign.key.backend_id = BackendId("other".into());
    let result = adapter2
        .copy_pinned_move(
            &src,
            &foreign,
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap();
    assert!(result.is_none());
    // Only the pin HEAD was issued; no destination preflight or CopyObject.
    assert_eq!(http2.requests.lock().unwrap().len(), 1);
    assert!(http2.responses.lock().unwrap().is_empty());
}

fn completed_upload_with_version(version: &str) -> MockResponse {
    let mut completed = completed_upload()?;
    completed
        .headers_mut()
        .insert("x-amz-version-id", version.to_owned());
    Ok(completed)
}

#[tokio::test]
async fn pinned_multipart_copy_captures_completion_version_for_streaming_fallback() {
    // Large pinned copies cannot prove equality with composite checksums, but the
    // committed destination version from the same CompleteMultipartUpload response
    // still pins streaming fallback reads to the copied revision.
    const BIG: u64 = COPY_OBJECT_MAX_BYTES + 1;
    let composite = format!(
        "<Checksum><ChecksumSHA256>{ABC_SHA256_B64}</ChecksumSHA256>\
         <ChecksumType>COMPOSITE</ChecksumType></Checksum>"
    );
    let (mut adapter, http) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), BIG),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), BIG),
        tagging(Some(FAST_SRC_VERSION), ""),
        start_upload(1),
        copied_part(Some(FAST_SRC_VERSION), "<ETag>opaque-token</ETag>"),
        completed_upload_with_version(FAST_DST_VERSION),
        // Version-pinned fallback stat on the copied revision.
        sized_head(Some(FAST_DST_VERSION), BIG),
        attributes_response(FAST_SRC_VERSION, &composite, BIG),
        attributes_response(FAST_DST_VERSION, &composite, BIG),
    ]);
    adapter.config.endpoint_url = None;

    let src = adapter
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("pinned multipart copy is handled");
    // The completion version pins the destination for fallback streaming reads.
    adapter.stat(&dst).await.unwrap();
    // Composite checksums are not proof; verification falls back to streaming.
    assert_eq!(
        adapter
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .unwrap(),
        None
    );

    let requests = http.requests.lock().unwrap().clone();
    // Pin HEAD, destination preflight, probe HEAD, tagging, Create, one
    // UploadPartCopy, Complete, versioned stat, then two GetObjectAttributes.
    assert_eq!(requests.len(), 10);
    assert!(requests[5].1.contains("partNumber=1"));
    assert!(requests[6].1.contains("uploadId=first"));
    assert!(
        requests[7]
            .1
            .contains(&format!("versionId={FAST_DST_VERSION}")),
        "fallback stat must stay pinned to the committed destination version: {}",
        requests[7].1
    );
    let gets: Vec<_> = requests.iter().filter(|(m, _)| *m == "GET").collect();
    assert_eq!(gets.len(), 3);
    for (_, uri) in &gets {
        assert!(
            uri.contains("tagging") || uri.contains("attributes"),
            "{uri}"
        );
    }
    assert!(http.copy_ranges.lock().unwrap().len() == 1);
    assert!(http.completion_bodies.lock().unwrap().len() == 1);
    assert!(http.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pinned_multipart_copy_without_completion_version_stays_unpinned() {
    // When CompleteMultipartUpload exposes no version id the destination stays
    // unpinned so verification falls back to streaming the current key, exactly
    // like the single-part no-version case, without issuing a second copy.
    const BIG: u64 = COPY_OBJECT_MAX_BYTES + 1;
    let (mut adapter, http) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), BIG),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), BIG),
        tagging(Some(FAST_SRC_VERSION), ""),
        start_upload(1),
        copied_part(Some(FAST_SRC_VERSION), "<ETag>opaque-token</ETag>"),
        completed_upload(),
        // Unpinned fallback stat reads the current key.
        sized_head(None, BIG),
    ]);
    adapter.config.endpoint_url = None;

    let src = adapter
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("multipart copy without a version is still handled without recopy");
    // No destination pin means no proof; verification must fall back.
    assert_eq!(
        adapter
            .pinned_move_checksum_evidence(&src, &dst)
            .await
            .unwrap(),
        None,
        "composite evidence without a destination pin must fall back"
    );
    // The fallback stat is unversioned because no committed version was exposed.
    adapter.stat(&dst).await.unwrap();
    let requests = http.requests.lock().unwrap();
    assert!(
        !requests[7].1.contains("versionId="),
        "stat without a committed version must not pin a revision: {}",
        requests[7].1
    );
    assert_eq!(
        requests.iter().filter(|(m, _)| *m == "PUT").count(),
        1,
        "one UploadPartCopy only"
    );
    assert_eq!(
        requests.iter().filter(|(m, _)| *m == "POST").count(),
        2,
        "one Create plus one Complete only"
    );
    // Composite attributes were not needed: without a destination pin there is
    // no proof to check, so no GetObjectAttributes were issued.
    assert!(requests.iter().all(|(_, uri)| !uri.contains("attributes")));
    assert!(http.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pinned_destination_currentness_permits_unchanged_key() {
    // After pin + CopyObject, an unversioned HEAD that still names the captured
    // destination VersionId permits source deletion; no ETag is consulted.
    let (mut adapter, http) = adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), 3),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), 3),
        pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
        sized_head(Some(FAST_DST_VERSION), 3),
    ]);
    adapter.config.endpoint_url = None;
    let src = adapter
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("pinned copy is handled");
    adapter
        .verify_pinned_move_destination_current(&src, &dst)
        .await
        .expect("unchanged destination must stay current");
    let requests = http.requests.lock().unwrap();
    let probe = requests.last().expect("currentness HEAD must be issued");
    assert_eq!(probe.0, "HEAD");
    assert!(
        probe.1.contains("/target.txt") && !probe.1.contains("versionId="),
        "currentness re-resolves the live key, not the pinned revision: {}",
        probe.1
    );
    assert!(http.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pinned_destination_currentness_fails_closed_on_supersession_missing_and_marker() {
    // Superseded version, missing key, unversioned response, and delete-marker
    // currentness all fail closed so the pinned source is kept.
    fn queue(current: MockResponse) -> Vec<MockResponse> {
        vec![
            sized_head(Some(FAST_SRC_VERSION), 3),
            response(404, ""),
            sized_head(Some(FAST_SRC_VERSION), 3),
            pinned_copy_result(FAST_SRC_VERSION, FAST_DST_VERSION),
            current,
        ]
    }
    let mut delete_marker = sized_head(Some(FAST_DST_VERSION), 3).unwrap();
    delete_marker
        .headers_mut()
        .insert("x-amz-delete-marker", "true".to_owned());
    for (label, current) in [
        ("superseded", sized_head(Some("dst-version-2"), 3)),
        ("missing", response(404, "")),
        ("unversioned", sized_head(None, 3)),
        ("delete-marker", Ok(delete_marker)),
    ] {
        let (mut adapter, http) = adapter(queue(current));
        adapter.config.endpoint_url = None;
        let src = adapter
            .pin_move_source(&object("source.txt"))
            .await
            .unwrap();
        let dst = adapter
            .copy_pinned_move(
                &src,
                &object("target.txt"),
                CopyOptions {
                    on_conflict: ConflictResolution::Fail,
                },
                None,
            )
            .await
            .unwrap()
            .expect("pinned copy is handled");
        assert!(
            adapter
                .verify_pinned_move_destination_current(&src, &dst)
                .await
                .is_err(),
            "{label} destination must fail closed"
        );
        assert!(http.responses.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn pinned_destination_currentness_requires_captured_version_for_pinned_source() {
    let build_adapter = adapter;
    // A pinned S3 source cannot be removed if CopyObject did not identify a
    // destination version; there is no safe live-key currentness proof.
    let mut copy_without_version = Write::Copy.success().unwrap();
    copy_without_version
        .headers_mut()
        .insert("x-amz-copy-source-version-id", FAST_SRC_VERSION);
    let (mut adapter, http) = build_adapter(vec![
        sized_head(Some(FAST_SRC_VERSION), 3),
        response(404, ""),
        sized_head(Some(FAST_SRC_VERSION), 3),
        Ok(copy_without_version),
    ]);
    adapter.config.endpoint_url = None;
    let src = adapter
        .pin_move_source(&object("source.txt"))
        .await
        .unwrap();
    let dst = adapter
        .copy_pinned_move(
            &src,
            &object("target.txt"),
            CopyOptions {
                on_conflict: ConflictResolution::Fail,
            },
            None,
        )
        .await
        .unwrap()
        .expect("copy still handled");
    assert!(adapter
        .verify_pinned_move_destination_current(&src, &dst)
        .await
        .is_err());
    assert_eq!(http.requests.lock().unwrap().len(), 4);
    assert!(http.responses.lock().unwrap().is_empty());

    // The hook does not affect an ordinary unpinned ref.
    let (adapter, http) = build_adapter(vec![]);
    adapter
        .verify_pinned_move_destination_current(&object("source.txt"), &object("target.txt"))
        .await
        .unwrap();
    assert!(http.requests.lock().unwrap().is_empty());
}
