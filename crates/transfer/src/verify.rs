use iris_core_domain::backend_adapter::{
    BackendAdapter, PinnedMoveChecksumEvidence, PinnedObjectChecksum,
};
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
use iris_core_domain::types::object::ObjectRef;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tracing::debug;

const VERIFY_HASH_BUFFER_SIZE: usize = 1024 * 1024;

#[derive(Debug)]
pub enum VerifyResult {
    Match,
    /// The copies definitely differ (for example, their sizes).
    Mismatch {
        reason: String,
    },
    /// Metadata differs in a way that does not prove the content differs: many destinations
    /// cannot keep the source mtime (S3 `LastModified` is the upload time, FAT keeps 2 s) and
    /// ETags are backend-specific (multipart uploads change them). Only a content hash decides.
    Inconclusive {
        reason: String,
    },
}

/// VerifyLight: compares size, then mtime and ETag.
///
/// A size difference is a [`VerifyResult::Mismatch`]; mtime or ETag differences are
/// [`VerifyResult::Inconclusive`] and must be settled by [`verify_strong`].
pub async fn verify_light(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
) -> Result<VerifyResult, BackendError> {
    Ok(light_check(src_backend, src, dst_backend, dst).await?.0)
}

async fn light_check(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
) -> Result<(VerifyResult, Option<u64>), BackendError> {
    let src_meta = src_backend.get_metadata(src, MetadataLevel::L1).await?;
    let dst_meta = dst_backend.get_metadata(dst, MetadataLevel::L1).await?;

    let result = compare_metadata(&src_meta, &dst_meta);
    if matches!(result, VerifyResult::Match) {
        debug!("VerifyLight passed for {:?}", dst.display_path);
    }
    // Conflicting sizes already fail light verification. Otherwise either known
    // size constrains the shared full-object checksum.
    Ok((result, src_meta.size.or(dst_meta.size)))
}

fn compare_metadata(src_meta: &MetadataResult, dst_meta: &MetadataResult) -> VerifyResult {
    if let (Some(src_size), Some(dst_size)) = (src_meta.size, dst_meta.size) {
        if src_size != dst_size {
            return VerifyResult::Mismatch {
                reason: format!("size mismatch: src={}, dst={}", src_size, dst_size),
            };
        }
    }

    // Only when both sides have an mtime.
    if let (Some(src_mtime), Some(dst_mtime)) = (src_meta.mtime, dst_meta.mtime) {
        if src_mtime != dst_mtime {
            return VerifyResult::Inconclusive {
                reason: format!("mtime mismatch: src={:?}, dst={:?}", src_mtime, dst_mtime),
            };
        }
    }

    // Only when both sides have an ETag.
    if let (Some(ref src_etag), Some(ref dst_etag)) = (&src_meta.etag, &dst_meta.etag) {
        if src_etag != dst_etag {
            return VerifyResult::Inconclusive {
                reason: format!("etag mismatch: src={}, dst={}", src_etag, dst_etag),
            };
        }
    }

    VerifyResult::Match
}

/// VerifyStrong: full hash comparison.
pub async fn verify_strong(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
) -> Result<VerifyResult, BackendError> {
    Ok(
        match verified_sha256(src_backend, src, dst_backend, dst, None).await? {
            Ok(_) => VerifyResult::Match,
            Err(reason) => VerifyResult::Mismatch { reason },
        },
    )
}

/// Server-side checksum evidence for one exact pinned revision pair on the same backend.
/// Returns `Some(evidence)` with validated per-side full-object SHA-256 + size;
/// `None` falls back to streaming SHA-256. An `Err` fails closed.
async fn pinned_checksum_proof(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
    if src.key.backend_id != dst.key.backend_id {
        return Ok(None);
    }
    if let Some(evidence) = src_backend.pinned_move_checksum_evidence(src, dst).await? {
        // A degenerate proof with neither side is no proof at all.
        if evidence.source.is_some() || evidence.destination.is_some() {
            debug!(
                "VerifyStrong pinned checksum evidence for {:?}",
                dst.display_path
            );
            return Ok(Some(evidence));
        }
    }
    if !std::ptr::eq(src_backend, dst_backend) {
        if let Some(evidence) = dst_backend.pinned_move_checksum_evidence(src, dst).await? {
            if evidence.source.is_some() || evidence.destination.is_some() {
                debug!(
                    "VerifyStrong pinned checksum evidence for {:?}",
                    dst.display_path
                );
                return Ok(Some(evidence));
            }
        }
    }
    Ok(None)
}

async fn full_checksum(
    backend: &dyn BackendAdapter,
    object: &ObjectRef,
    proof: Option<PinnedObjectChecksum>,
) -> Result<(PinnedObjectChecksum, Option<u64>), BackendError> {
    if let Some(proof) = proof {
        return Ok((proof, None));
    }
    let handle = backend.read(object, None).await?;
    let (sha256, size) = read_sha256_counted(handle.stream)
        .await
        .map_err(|error| BackendError::Internal(Box::new(error)))?;
    Ok((PinnedObjectChecksum { sha256, size }, handle.content_length))
}

async fn verified_sha256(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    expected_size: Option<u64>,
) -> Result<Result<[u8; 32], String>, BackendError> {
    let evidence = pinned_checksum_proof(src_backend, src, dst_backend, dst).await?;
    let proofs = evidence.unwrap_or_default();
    let (source, src_length) = full_checksum(src_backend, src, proofs.source).await?;
    let (destination, dst_length) = full_checksum(dst_backend, dst, proofs.destination).await?;
    if source != destination {
        let kind = if evidence.is_some() {
            "pinned checksum"
        } else {
            "hash"
        };
        return Ok(Err(format!(
            "{kind} mismatch: src sha256={:02x?} size={} dst sha256={:02x?} size={}",
            source.sha256, source.size, destination.sha256, destination.size
        )));
    }
    for (origin, length) in [
        ("src content length", src_length),
        ("dst content length", dst_length),
        ("metadata", expected_size),
    ] {
        if let Some(expected) = length {
            if source.size != expected {
                return Ok(Err(format!(
                    "size mismatch: {origin}={expected}, verified={}",
                    source.size
                )));
            }
        }
    }
    debug!("VerifyStrong passed for {:?}", dst.display_path);
    Ok(Ok(source.sha256))
}

/// Whether VerifyLight must be followed by VerifyStrong.
pub fn should_escalate_to_strong(
    src_backend_id: &str,
    dst_backend_id: &str,
    light_result: &VerifyResult,
    user_requested: bool,
    high_risk_path: bool,
) -> bool {
    if user_requested {
        return true;
    }

    // Copies between different backends.
    if src_backend_id != dst_backend_id {
        return true;
    }

    if !matches!(light_result, VerifyResult::Match) {
        return true;
    }

    if high_risk_path {
        return true;
    }

    false
}

/// Runs VerifyLight and, when required or when it is inconclusive, VerifyStrong.
///
/// Returns the shared digest when a full hash was required, or `None` for a light match.
/// Returns `Ok(Err(reason))` when the copies differ, so callers keep the source.
pub async fn verify_copy(
    src_backend: &dyn BackendAdapter,
    src: &ObjectRef,
    dst_backend: &dyn BackendAdapter,
    dst: &ObjectRef,
    user_requested_strong: bool,
    high_risk_path: bool,
) -> Result<Result<Option<[u8; 32]>, String>, BackendError> {
    let (light, expected_size) = light_check(src_backend, src, dst_backend, dst).await?;
    let must_strong = should_escalate_to_strong(
        &src.key.backend_id.0,
        &dst.key.backend_id.0,
        &light,
        user_requested_strong,
        high_risk_path,
    );
    match light {
        VerifyResult::Mismatch { reason } => {
            return Ok(Err(format!("verify light failed: {reason}")));
        }
        VerifyResult::Inconclusive { reason } => {
            debug!("VerifyLight inconclusive ({reason}); escalating to VerifyStrong");
        }
        VerifyResult::Match => {}
    }
    if must_strong {
        return Ok(
            verified_sha256(src_backend, src, dst_backend, dst, expected_size)
                .await?
                .map(Some)
                .map_err(|reason| format!("verify strong failed: {reason}")),
        );
    }
    Ok(Ok(None))
}

/// Hash a full stream without buffering the file.
pub async fn read_sha256(reader: impl AsyncRead + Unpin) -> std::io::Result<[u8; 32]> {
    Ok(read_sha256_counted(reader).await?.0)
}

/// Hash a full stream while counting streamed bytes, without buffering the file.
/// The byte count is the exact number of streamed bytes hashed.
async fn read_sha256_counted(
    mut reader: impl AsyncRead + Unpin,
) -> std::io::Result<([u8; 32], u64)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; VERIFY_HASH_BUFFER_SIZE];
    let mut len: u64 = 0;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        len = len
            .checked_add(n as u64)
            .ok_or_else(|| std::io::Error::other("streamed byte count overflow"))?;
    }
    Ok((hasher.finalize().into(), len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use iris_core_domain::types::capability::CapabilitySet;
    use iris_core_domain::types::list::{ListCursor, ListPage};
    use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
    use iris_core_domain::types::object::{BackendId, ObjectKey, StableId};
    use iris_core_domain::types::operation::{
        OperationKind, OperationTicket, TicketId, WriteOutcome,
    };
    use iris_core_domain::types::options::{
        ConflictResolution, CopyOptions, DeleteMode, MoveOptions,
    };
    use iris_core_domain::types::progress::ByteRange;
    use iris_core_domain::types::read_handle::ReadHandle;
    use iris_core_domain::types::session::BackendSession;

    use std::pin::Pin;
    use std::time::{Duration, SystemTime};
    use tokio::io::AsyncRead;

    struct MetadataOnlyBackend {
        metadata: MetadataResult,
        body: Vec<u8>,
        content_length: Option<u64>,
        checksum_evidence: Option<PinnedMoveChecksumEvidence>,
        reads: std::sync::Mutex<Vec<String>>,
    }

    impl MetadataOnlyBackend {
        fn new(metadata: MetadataResult) -> Self {
            Self {
                metadata,
                body: Vec::new(),
                content_length: None,
                checksum_evidence: None,
                reads: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn with_body(mut self, body: &[u8]) -> Self {
            self.body = body.to_vec();
            self.content_length = Some(body.len() as u64);
            self
        }

        fn with_checksum_evidence(mut self, evidence: PinnedMoveChecksumEvidence) -> Self {
            self.checksum_evidence = Some(evidence);
            self
        }

        fn read_paths(&self) -> Vec<String> {
            self.reads.lock().expect("reads lock").clone()
        }
    }

    #[async_trait]
    impl BackendAdapter for MetadataOnlyBackend {
        async fn connect(&self) -> Result<BackendSession, BackendError> {
            Ok(BackendSession {
                backend_id: BackendId("test".to_string()),
                display_name: "test".to_string(),
            })
        }

        async fn list_names(
            &self,
            _dir: &ObjectRef,
            _cursor: Option<ListCursor>,
        ) -> Result<ListPage, BackendError> {
            Err(BackendError::Unsupported { operation: "list" })
        }

        async fn stat(&self, _object: &ObjectRef) -> Result<MetadataResult, BackendError> {
            Ok(self.metadata.clone())
        }

        async fn read(
            &self,
            object: &ObjectRef,
            _range: Option<ByteRange>,
        ) -> Result<ReadHandle, BackendError> {
            self.reads
                .lock()
                .expect("reads lock")
                .push(object.display_path.clone());
            let reader: Pin<Box<dyn AsyncRead + Send>> =
                Box::pin(std::io::Cursor::new(self.body.clone()));
            Ok(ReadHandle {
                stream: reader,
                content_length: self.content_length,
                content_range: None,
            })
        }

        async fn pinned_move_checksum_evidence(
            &self,
            _src: &ObjectRef,
            _dst: &ObjectRef,
        ) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
            Ok(self.checksum_evidence)
        }

        async fn write_object(
            &self,
            _dst: &ObjectRef,
            _data: Vec<u8>,
            _on_conflict: ConflictResolution,
        ) -> Result<OperationTicket, BackendError> {
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            })
        }

        async fn write_from_reader(
            &self,
            _dst: &ObjectRef,
            _reader: Pin<Box<dyn AsyncRead + Send>>,
            _content_length: Option<u64>,
            _on_conflict: ConflictResolution,
        ) -> Result<WriteOutcome, BackendError> {
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            }
            .into())
        }

        async fn mkdir(&self, _parent: &ObjectRef, _name: &str) -> Result<ObjectRef, BackendError> {
            Err(BackendError::Unsupported { operation: "mkdir" })
        }

        async fn copy(
            &self,
            _src: &ObjectRef,
            _dst: &ObjectRef,
            _options: CopyOptions,
        ) -> Result<OperationTicket, BackendError> {
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            })
        }

        async fn move_object(
            &self,
            _src: &ObjectRef,
            _dst: &ObjectRef,
            _options: MoveOptions,
        ) -> Result<OperationTicket, BackendError> {
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Move,
            })
        }

        async fn delete(
            &self,
            _object: &ObjectRef,
            _mode: DeleteMode,
        ) -> Result<OperationTicket, BackendError> {
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Delete,
            })
        }

        async fn get_metadata(
            &self,
            _object: &ObjectRef,
            _level: MetadataLevel,
        ) -> Result<MetadataResult, BackendError> {
            Ok(self.metadata.clone())
        }

        async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
            Ok(object.key.stable_id.clone())
        }

        fn capabilities(&self) -> CapabilitySet {
            CapabilitySet {
                can_range_read: true,
                can_rename: true,
                can_provide_progress: true,
                can_verify_by_checksum: true,
                can_trash: true,
                can_etag: true,
                ..CapabilitySet::default()
            }
        }
    }

    fn object_ref() -> ObjectRef {
        ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: BackendId("test".to_string()),
                stable_id: StableId("object".to_string()),
            },
            parent_stable_id: None,
            display_path: "object".to_string(),
        }
    }

    fn metadata(size: u64, mtime: SystemTime, etag: &str) -> MetadataResult {
        MetadataResult {
            level: MetadataLevel::L1,
            is_dir: false,
            is_type_known: true,
            size: Some(size),
            mtime: Some(mtime),
            ctime: None,
            content_type: None,
            etag: Some(etag.to_string()),
        }
    }

    #[tokio::test]
    async fn verify_light_reports_size_difference_as_mismatch() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let src_backend = MetadataOnlyBackend::new(metadata(123, base, "etag"));
        let dst_backend = MetadataOnlyBackend::new(metadata(124, base, "etag"));

        let result = verify_light(&src_backend, &object_ref(), &dst_backend, &object_ref())
            .await
            .expect("verify_light should succeed");
        assert!(matches!(result, VerifyResult::Mismatch { reason } if reason.contains("size")));
    }

    #[tokio::test]
    async fn verify_light_etag_difference_is_inconclusive() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let src_backend = MetadataOnlyBackend::new(metadata(123, base, "single-part"));
        let dst_backend = MetadataOnlyBackend::new(metadata(123, base, "multipart-2"));

        let result = verify_light(&src_backend, &object_ref(), &dst_backend, &object_ref())
            .await
            .expect("verify_light should succeed");
        assert!(matches!(result, VerifyResult::Inconclusive { reason } if reason.contains("etag")));
    }

    #[tokio::test]
    async fn verify_copy_settles_metadata_differences_by_content_hash() {
        // Destinations such as S3 report the upload time instead of the source mtime.
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let src_backend = MetadataOnlyBackend::new(metadata(0, base, "etag"));
        let dst_backend =
            MetadataOnlyBackend::new(metadata(0, base + Duration::from_secs(3600), "etag"));

        let verdict = verify_copy(
            &src_backend,
            &object_ref(),
            &dst_backend,
            &object_ref(),
            false,
            false,
        )
        .await
        .expect("verify should run");
        assert_eq!(verdict, Ok(Some(Sha256::digest([]).into())));
    }

    #[tokio::test]
    async fn verify_light_detects_mtime_mismatch() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let src_backend = MetadataOnlyBackend::new(MetadataResult {
            level: MetadataLevel::L1,
            is_dir: false,
            is_type_known: true,
            size: Some(123),
            mtime: Some(base),
            ctime: None,
            content_type: None,
            etag: Some("etag".to_string()),
        });
        let dst_backend = MetadataOnlyBackend::new(MetadataResult {
            level: MetadataLevel::L1,
            is_dir: false,
            is_type_known: true,
            size: Some(123),
            mtime: Some(base + Duration::from_secs(1)),
            ctime: None,
            content_type: None,
            etag: Some("etag".to_string()),
        });

        let result = verify_light(&src_backend, &object_ref(), &dst_backend, &object_ref())
            .await
            .expect("verify_light should succeed");
        assert!(
            matches!(result, VerifyResult::Inconclusive { reason } if reason.contains("mtime"))
        );
    }

    #[test]
    fn high_risk_path_escalates_to_strong_verify() {
        assert!(should_escalate_to_strong(
            "local",
            "local",
            &VerifyResult::Match,
            false,
            true,
        ));
    }

    #[test]
    fn strong_verify_hash_buffer_is_one_mib() {
        assert_eq!(VERIFY_HASH_BUFFER_SIZE, 1024 * 1024);
    }

    #[tokio::test]
    async fn equal_checksums_must_agree_with_full_read_and_light_sizes() {
        let bytes = b"prefix";
        let proof = PinnedObjectChecksum {
            sha256: Sha256::digest(bytes).into(),
            size: bytes.len() as u64,
        };
        let mut unknown = metadata(0, SystemTime::UNIX_EPOCH, "etag");
        unknown.size = None;
        for source in [None, Some(proof)] {
            let mut src = MetadataOnlyBackend::new(unknown.clone()).with_body(bytes);
            let mut dst = MetadataOnlyBackend::new(metadata(10, SystemTime::UNIX_EPOCH, "etag"))
                .with_body(bytes);
            src.checksum_evidence = Some(PinnedMoveChecksumEvidence {
                source,
                destination: None,
            });
            dst.content_length = Some(5);
            assert!(matches!(
                verify_strong(&src, &object_ref(), &dst, &object_ref()).await,
                Ok(VerifyResult::Mismatch { reason }) if reason.contains("dst content length")
            ));
            dst.content_length = None;
            src.checksum_evidence = Some(PinnedMoveChecksumEvidence {
                source,
                destination: Some(proof),
            });
            assert!(matches!(
                verify_copy(&src, &object_ref(), &dst, &object_ref(), true, false).await,
                Ok(Err(reason)) if reason.contains("metadata=10")
            ));
        }
    }

    #[tokio::test]
    async fn one_sided_checksum_hashes_only_the_unproven_ref() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let bytes = b"same pinned bytes";
        let digest: [u8; 32] = Sha256::digest(bytes).into();

        for source_has_proof in [true, false] {
            let evidence = PinnedMoveChecksumEvidence {
                source: source_has_proof.then_some(PinnedObjectChecksum {
                    sha256: digest,
                    size: bytes.len() as u64,
                }),
                destination: (!source_has_proof).then_some(PinnedObjectChecksum {
                    sha256: digest,
                    size: bytes.len() as u64,
                }),
            };
            let source_backend = MetadataOnlyBackend::new(metadata(17, base, "etag"))
                .with_body(bytes)
                .with_checksum_evidence(evidence);
            let destination_backend =
                MetadataOnlyBackend::new(metadata(17, base, "etag")).with_body(bytes);
            let mut src = object_ref();
            src.display_path = "source".to_string();
            let mut dst = object_ref();
            dst.display_path = "destination".to_string();

            assert!(matches!(
                verify_strong(&source_backend, &src, &destination_backend, &dst).await,
                Ok(VerifyResult::Match)
            ));
            if source_has_proof {
                assert!(source_backend.read_paths().is_empty());
                assert_eq!(destination_backend.read_paths(), ["destination"]);
            } else {
                assert_eq!(source_backend.read_paths(), ["source"]);
                assert!(destination_backend.read_paths().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn one_sided_checksum_requires_matching_streamed_size() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let bytes = b"pinned bytes";
        let evidence = PinnedMoveChecksumEvidence {
            source: Some(PinnedObjectChecksum {
                sha256: Sha256::digest(bytes).into(),
                size: bytes.len() as u64 + 1,
            }),
            destination: None,
        };
        let source_backend =
            MetadataOnlyBackend::new(metadata(12, base, "etag")).with_checksum_evidence(evidence);
        let destination_backend =
            MetadataOnlyBackend::new(metadata(12, base, "etag")).with_body(bytes);
        let mut src = object_ref();
        src.display_path = "source".to_string();
        let mut dst = object_ref();
        dst.display_path = "destination".to_string();

        assert!(matches!(
            verify_strong(&source_backend, &src, &destination_backend, &dst).await,
            Ok(VerifyResult::Mismatch { reason }) if reason.contains("pinned checksum mismatch")
        ));
        assert!(source_backend.read_paths().is_empty());
        assert_eq!(destination_backend.read_paths(), ["destination"]);
    }
}
