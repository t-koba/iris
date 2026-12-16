use super::super::multipart::COPY_PART_MAX_BYTES;
use super::super::*;
use super::common::*;
use crate::s3::test_support::{response, MockHttp};
use aws_smithy_runtime_api::client::result::ConnectorError;
use std::sync::atomic::AtomicBool;
use tokio::sync::oneshot;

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
