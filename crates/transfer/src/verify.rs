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
mod tests;
