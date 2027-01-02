use super::super::*;
use super::common::*;
use crate::s3::test_support::response;
use aws_sdk_s3::primitives::SdkBody;

const PREFIX_LIST_RESPONSE: &str = r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>archive</Name><Prefix>foo/</Prefix><KeyCount>2</KeyCount><MaxKeys>1000</MaxKeys>
  <Delimiter>/</Delimiter><IsTruncated>false</IsTruncated>
  <Contents><Key>foo/file.txt</Key><ETag>&quot;file-etag&quot;</ETag><Size>7</Size></Contents>
  <CommonPrefixes><Prefix>foo/team/</Prefix></CommonPrefixes>
</ListBucketResult>"#;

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
    for (uri, expected) in [
        (&requests[0].1, "max-keys=100"),
        (&requests[1].1, "max-keys=1000"),
    ] {
        assert!(
            uri.split_once('?')
                .unwrap()
                .1
                .split('&')
                .any(|parameter| parameter == expected),
            "{uri}"
        );
    }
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
