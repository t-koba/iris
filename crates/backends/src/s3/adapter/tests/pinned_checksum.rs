// Exact-version full-object SHA-256 fast path (pinned moves).

use super::super::*;
use super::common::*;
use crate::s3::test_support::response;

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

fn completed_upload_with_version(version: &str) -> MockResponse {
    let mut completed = completed_upload()?;
    completed
        .headers_mut()
        .insert("x-amz-version-id", version.to_owned());
    Ok(completed)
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
