use async_trait::async_trait;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::memory_budget::MemoryBudget;
use crate::types::capability::CapabilitySet;
use crate::types::error::BackendError;
use crate::types::list::{ListCursor, ListPage};
use crate::types::metadata::{MetadataLevel, MetadataResult};
use crate::types::multipart::{MultipartPart, MultipartUploadSession};
use crate::types::object::{ObjectRef, StableId};
use crate::types::operation::{
    CopyOutcome, CopyUndoGuard, ExactMove, OperationTicket, WriteOutcome,
};
use crate::types::options::{
    ConflictResolution, CopyOptions, DeleteMode, ExactMoveOptions, MoveOptions,
};
use crate::types::progress::ByteRange;
use crate::types::read_handle::ReadHandle;
use crate::types::session::BackendSession;
use crate::types::thumbnail::ThumbnailHint;

const WRITE_FROM_READER_MISSING_LENGTH_OPERATION: &str =
    "write_from_reader requires content length";
const WRITE_FROM_READER_MEMORY_BUDGET_OPERATION: &str =
    "write_from_reader buffer exceeds memory budget";
const WRITE_FROM_READER_LENGTH_EXCEEDED_OPERATION: &str =
    "write_from_reader stream exceeds content length";
const WRITE_FROM_READER_BUFFER_BYTES: usize = 8 * 1024;

/// An exclusively owned staging object, or its identity-proven installed file. Persisted
/// chunks are reusable only in a reopened session with the exact identity binding;
/// checksums or matching public-destination bytes alone never establish ownership.
#[async_trait]
pub trait RangeWriteSession: Send + Sync {
    /// Opaque stable OS file identity, persisted before any write or install.
    fn file_identity(&self) -> Result<Option<String>, BackendError> {
        Ok(None)
    }

    /// Native ID of the resulting file, when known before commit. Does not authorize Undo.
    fn install_id(&self) -> Option<StableId> {
        None
    }

    /// Installed recovery is read-only and requires every journaled range to verify.
    fn is_installed(&self) -> bool {
        false
    }

    async fn write_range(
        &self,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        range: ByteRange,
    ) -> Result<(), BackendError>;

    /// Read only this owned file to validate a persisted completed range.
    async fn read_range(&self, _range: ByteRange) -> Result<Vec<u8>, BackendError> {
        Err(BackendError::Unsupported {
            operation: "read owned staging range",
        })
    }

    /// Install the completed staging object using the conflict policy selected at creation.
    /// Check cancellation after preparation, before publishing a new file. Do not
    /// turn an already installed result into a cancellation.
    async fn complete(
        self: Box<Self>,
        control: Option<Arc<dyn CopyControl>>,
    ) -> Result<(), BackendError>;
}

/// Full-object SHA-256 plus exact byte length for one pinned revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedObjectChecksum {
    /// Raw 32-byte SHA-256 of the full object for the exact pinned revision.
    pub sha256: [u8; 32],
    /// Exact byte length observed alongside the checksum for that revision.
    pub size: u64,
}

/// Minimal public checksum evidence for an exact pinned source/destination pair.
///
/// Each present side was validated against its exact revision identity
/// (version binding) and is not a delete marker. `None` on a side means that
/// side offered no usable full-object checksum; `None` for the whole proof
/// means no evidence is available and the caller must stream both sides.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinnedMoveChecksumEvidence {
    /// Validated full-object checksum for the exact source ref, if usable.
    pub source: Option<PinnedObjectChecksum>,
    /// Validated full-object checksum for the exact destination ref, if usable.
    pub destination: Option<PinnedObjectChecksum>,
}

/// Cooperative cancellation for a copy that can stop between backend requests.
pub trait CopyControl: Send + Sync {
    /// Returns the caller's cancellation error if cancellation has been requested.
    fn check_cancelled(&self) -> Result<(), BackendError>;
}

/// Common trait implemented by every storage backend.
#[async_trait]
pub trait BackendAdapter: Send + Sync + std::any::Any {
    async fn connect(&self) -> Result<BackendSession, BackendError>;

    /// Encode a raw child name as used in this backend's display paths.
    fn encode_path_component(&self, name: &str) -> String {
        name.to_owned()
    }

    /// Recover the raw child name from a display-path component.
    fn decode_path_component(&self, component: &str) -> Result<String, BackendError> {
        Ok(component.to_owned())
    }

    /// Name listing (stage A). Size and timestamps are resolved lazily via stat/get_metadata.
    /// A `None` cursor starts from the beginning.
    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError>;

    /// L1 metadata (size, mtime, kind).
    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError>;

    /// Reads the whole object, or only `range` when given.
    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError>;

    /// Read a full object only if its strong entity tag still matches. Backends that
    /// cannot bind the response to this representation fail closed.
    async fn read_with_etag(
        &self,
        _object: &ObjectRef,
        _etag: &str,
    ) -> Result<ReadHandle, BackendError> {
        Err(BackendError::Unsupported {
            operation: "conditional full-object read",
        })
    }

    /// Pin the current file to an immutable, source-specific revision before a move writes
    /// anything. The returned ref keeps the object's key but carries an in-memory binding
    /// for this adapter: stat, metadata, full/range reads and server-side copy (as source)
    /// must address only that revision, even if the live name changes. Never persist this ref.
    /// If acquiring a pin is interrupted or its response is ambiguous, the implementation
    /// must safely release any resource it may have acquired before returning/dropping.
    async fn pin_move_source(&self, _source: &ObjectRef) -> Result<ObjectRef, BackendError> {
        Err(BackendError::Unsupported {
            operation: "pin immutable move source",
        })
    }

    /// After verifying the copy, delete only the revision bound by `pin_move_source`.
    /// An ordinary ref, missing revision, or invalid binding must never delete the live name.
    async fn delete_pinned_move_source(&self, _source: &ObjectRef) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "delete immutable move source",
        })
    }

    /// Release resources held by a pinned source after the move attempt, including
    /// cancellation and verification/copy failures. Implementations must be idempotent,
    /// and resource-owning pins must also clean up safely if the transfer future is dropped.
    async fn release_move_source_pin(&self, _source: &ObjectRef) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "release immutable move source",
        })
    }

    /// Writes the destination side of a client relay copy.
    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError>;

    /// The default implementation buffers into memory and calls `write_object`.
    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        let expected_len = content_length
            .and_then(|len| usize::try_from(len).ok())
            .ok_or(BackendError::Unsupported {
                operation: WRITE_FROM_READER_MISSING_LENGTH_OPERATION,
            })?;
        let _permit = MemoryBudget::global().acquire(expected_len).await.ok_or(
            BackendError::Unsupported {
                operation: WRITE_FROM_READER_MEMORY_BUDGET_OPERATION,
            },
        )?;

        let mut data = Vec::with_capacity(expected_len);
        let mut buffer = [0_u8; WRITE_FROM_READER_BUFFER_BYTES];
        loop {
            let bytes_read = reader
                .read(&mut buffer)
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
            if bytes_read == 0 {
                break;
            }
            let next_len = data
                .len()
                .checked_add(bytes_read)
                .ok_or(BackendError::Unsupported {
                    operation: WRITE_FROM_READER_LENGTH_EXCEEDED_OPERATION,
                })?;
            if next_len > expected_len {
                return Err(BackendError::Unsupported {
                    operation: WRITE_FROM_READER_LENGTH_EXCEEDED_OPERATION,
                });
            }
            data.extend_from_slice(&buffer[..bytes_read]);
        }
        self.write_object(dst, data, on_conflict)
            .await
            .map(WriteOutcome::from)
    }

    /// Relays already check cancellation while reading. A backend with a
    /// separate publication step can also veto that step after the last read.
    async fn write_from_reader_with_control(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
        _control: Option<Arc<dyn CopyControl>>,
    ) -> Result<WriteOutcome, BackendError> {
        self.write_from_reader(dst, reader, content_length, on_conflict)
            .await
    }

    /// Return an opaque, lossless local staging locator before bytes are created.
    /// The journal persists this locator and an exact identity binding before opening
    /// the session. Only the local staging implementation interprets the locator.
    fn range_staging_path(
        &self,
        _dst: &ObjectRef,
        _session_id: &str,
    ) -> Result<String, BackendError> {
        Err(BackendError::Unsupported {
            operation: "persistent range staging",
        })
    }

    async fn open_range_write(
        &self,
        _dst: &ObjectRef,
        _final_size: u64,
        _session_id: &str,
        _binding: &str,
        _file_identity: Option<&str>,
    ) -> Result<Box<dyn RangeWriteSession + '_>, BackendError> {
        Err(BackendError::Unsupported {
            operation: "persistent range staging",
        })
    }

    /// Begin a fresh, non-resumable owned stage. Drop cleans uninstalled data;
    /// no writes touch the final name before `complete`. Unsupported policies fail closed.
    async fn begin_range_write(
        &self,
        _dst: &ObjectRef,
        _final_size: u64,
        _on_conflict: ConflictResolution,
    ) -> Result<Box<dyn RangeWriteSession + '_>, BackendError> {
        Err(BackendError::Unsupported {
            operation: "begin_range_write",
        })
    }

    fn multipart_part_size(&self) -> Option<u64> {
        None
    }

    async fn create_multipart_upload(
        &self,
        _dst: &ObjectRef,
        _on_conflict: ConflictResolution,
    ) -> Result<MultipartUploadSession, BackendError> {
        Err(BackendError::Unsupported {
            operation: "create_multipart_upload",
        })
    }

    async fn list_multipart_parts(
        &self,
        _session: &MultipartUploadSession,
    ) -> Result<Vec<MultipartPart>, BackendError> {
        Err(BackendError::Unsupported {
            operation: "list_multipart_parts",
        })
    }

    async fn upload_multipart_part(
        &self,
        _session: &MultipartUploadSession,
        _part_number: i32,
        _data: Arc<[u8]>,
    ) -> Result<MultipartPart, BackendError> {
        Err(BackendError::Unsupported {
            operation: "upload_multipart_part",
        })
    }

    /// Finalize with the caller's conflict policy; non-overwrite policies must
    /// protect the destination even if it was absent when the upload started.
    async fn complete_multipart_upload(
        &self,
        _session: &MultipartUploadSession,
        _parts: Vec<MultipartPart>,
        _on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        Err(BackendError::Unsupported {
            operation: "complete_multipart_upload",
        })
    }

    async fn abort_multipart_upload(
        &self,
        _session: &MultipartUploadSession,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "abort_multipart_upload",
        })
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError>;

    /// Preserve a relay file's time using the write result. Backends with
    /// native install identities must check them before modifying the file.
    async fn set_installed_file_mtime(
        &self,
        installed: &ObjectRef,
        mtime: std::time::SystemTime,
    ) -> Result<(), BackendError> {
        self.set_mtime(installed, mtime).await
    }

    /// Gives an object that a copy just created the source's modification time.
    ///
    /// Creating a file or directory always stamps the current time, so copies call this for that
    /// one value and leave every other piece of metadata alone. Implementations skip the update
    /// when the object already has `mtime`. Backends that cannot store a modification time (S3
    /// `LastModified` is the upload time) keep this default.
    async fn set_mtime(
        &self,
        _object: &ObjectRef,
        _mtime: std::time::SystemTime,
    ) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "set_mtime",
        })
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError>;

    /// Copy with optional cancellation at adapter-defined safe boundaries. The default
    /// preserves ordinary copy behavior. Callers must await issued requests, not drop
    /// the copy future on cancellation.
    async fn copy_with_control(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        _control: Option<&dyn CopyControl>,
    ) -> Result<OperationTicket, BackendError> {
        self.copy(src, dst, options).await
    }

    /// Copy and return a delete guard only when the backend can bind deletion to the exact
    /// installed revision. Ordinary copy behavior remains unchanged for unsupported backends.
    async fn copy_with_undo_guard(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        control: Option<Arc<dyn CopyControl>>,
    ) -> Result<CopyOutcome, BackendError> {
        self.copy_with_control(src, dst, options, control.as_deref())
            .await
            .map(|ticket| CopyOutcome {
                ticket,
                destination: None,
                undo_guard: None,
            })
    }

    /// Server-side copy for a pinned Move that may return the exact destination
    /// revision. `Some(destination)` means this hook performed the copy; the
    /// returned ref is the final destination, pinned to its exact committed
    /// version when the adapter could capture one and unpinned otherwise.
    /// `None` means this backend did not handle the copy and the caller must
    /// fall back to `copy_with_control`. The default preserves ordinary behavior.
    async fn copy_pinned_move(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
        _options: CopyOptions,
        _control: Option<&dyn CopyControl>,
    ) -> Result<Option<ObjectRef>, BackendError> {
        Ok(None)
    }

    /// Checksum proof for an exact pinned source/destination pair. `None`
    /// means no proof is available and the caller must fall back to streaming
    /// SHA-256. `Some(evidence)` carries validated per-side evidence for the
    /// exact source and destination refs; each present side holds the
    /// full-object SHA-256 and byte length observed for that exact revision.
    /// A two-sided proof with equal digests and sizes proves equality without
    /// body reads; a one-sided proof lets the caller hash only the opposite
    /// exact ref and compare both digest and streamed length. An `Err` fails
    /// verification fail-closed (definite two-sided digest/length mismatch or
    /// an exact-version response mismatch) so the source is never deleted.
    /// The default offers no proof; existing backends are unchanged.
    async fn pinned_move_checksum_evidence(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
    ) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
        Ok(None)
    }

    /// After exact verification, confirm the same-backend destination key still
    /// resolves to the VersionId captured by the pinned copy. Missing,
    /// superseded, unversioned, delete-marker, or ambiguous responses must fail
    /// closed so the pinned source is kept. Uses no ETag and claims no
    /// cross-key atomicity. The default is a no-op.
    async fn verify_pinned_move_destination_current(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    /// Construct a child reference from the known parent's exact identity and one decoded name.
    /// `None` leaves resolution to the caller; this does not look up or create the child.
    fn object_ref_for_child(
        &self,
        _parent: &ObjectRef,
        _name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        Ok(None)
    }

    /// Resolve an uncached slash-separated path of decoded names relative to backend root.
    /// This is a display path, not a URL or encoded key; `None` leaves resolution to caller.
    fn object_ref_for_relative_path(
        &self,
        _relative_path: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        Ok(None)
    }

    /// Construct the requested sibling destination without resolving its name.
    /// `None` leaves destination resolution to the caller.
    fn rename_destination(
        &self,
        _source: &ObjectRef,
        _name: &str,
    ) -> Result<Option<ObjectRef>, BackendError> {
        Ok(None)
    }

    /// Whether a native move keeps the source and descendant keys at the requested
    /// destination. Path-addressed or unknown identities must be rediscovered by listing.
    fn move_preserves_stable_ids(&self) -> bool {
        false
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: MoveOptions,
    ) -> Result<OperationTicket, BackendError>;

    /// Relocate the exact source ID into the destination's exact parent. `name: None`
    /// keeps the backend name. `expected_name` pins that name during undo/redo.
    /// Returns `None` when the operation is a no-op or explicitly skips a conflict.
    async fn move_with_identity(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
        _options: ExactMoveOptions<'_>,
    ) -> Result<Option<ExactMove>, BackendError> {
        Err(BackendError::Unsupported {
            operation: "move with identity",
        })
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError>;

    /// Delete only the exact revision returned by a guarded copy. The default refuses; a path
    /// lookup followed by ordinary deletion is not a valid implementation.
    async fn delete_copy_revision(&self, _guard: &CopyUndoGuard) -> Result<(), BackendError> {
        Err(BackendError::Unsupported {
            operation: "delete copied revision",
        })
    }

    /// Trash an exact file only if its current strong ETag matches the supplied revision.
    /// The backend must enforce the condition at mutation time, not just at lookup.
    async fn trash_if_match(
        &self,
        _object: &ObjectRef,
        _expected_strong_etag: &str,
    ) -> Result<OperationTicket, BackendError> {
        Err(BackendError::Unsupported {
            operation: "conditional trash",
        })
    }

    /// Remove a directory only if the storage system can enforce emptiness at deletion.
    /// Returns `Ok(false)` for a non-empty directory, without removing any entries.
    /// A listing followed by a recursive delete does not satisfy this contract.
    async fn remove_empty_directory(&self, _object: &ObjectRef) -> Result<bool, BackendError> {
        Err(BackendError::Unsupported {
            operation: "remove empty directory",
        })
    }

    /// Return encoded service thumbnail bytes, bounding the body while reading it.
    /// The preview pipeline validates the image and measures the decoded tile.
    async fn get_thumbnail(
        &self,
        _object: &ObjectRef,
        _hint: ThumbnailHint,
    ) -> Result<Vec<u8>, BackendError> {
        Err(BackendError::Unsupported {
            operation: "get_thumbnail",
        })
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError>;

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError>;

    fn capabilities(&self) -> CapabilitySet;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::object::{BackendId, ObjectKey};
    use crate::types::operation::{OperationKind, TicketId};
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct DefaultBufferingBackend {
        written: Arc<Mutex<Vec<u8>>>,
    }

    fn test_object(path: &str) -> ObjectRef {
        ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: BackendId("test".to_string()),
                stable_id: StableId(path.to_string()),
            },
            parent_stable_id: None,
            display_path: path.to_string(),
        }
    }

    fn unsupported<T>(operation: &'static str) -> Result<T, BackendError> {
        Err(BackendError::Unsupported { operation })
    }

    #[async_trait]
    impl BackendAdapter for DefaultBufferingBackend {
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
            unsupported("list_names")
        }

        async fn stat(&self, _object: &ObjectRef) -> Result<MetadataResult, BackendError> {
            unsupported("stat")
        }

        async fn read(
            &self,
            _object: &ObjectRef,
            _range: Option<ByteRange>,
        ) -> Result<ReadHandle, BackendError> {
            unsupported("read")
        }

        async fn write_object(
            &self,
            _dst: &ObjectRef,
            data: Vec<u8>,
            _on_conflict: ConflictResolution,
        ) -> Result<OperationTicket, BackendError> {
            *self.written.lock().expect("written lock") = data;
            Ok(OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            })
        }

        async fn mkdir(&self, _parent: &ObjectRef, _name: &str) -> Result<ObjectRef, BackendError> {
            unsupported("mkdir")
        }

        async fn copy(
            &self,
            _src: &ObjectRef,
            _dst: &ObjectRef,
            _options: CopyOptions,
        ) -> Result<OperationTicket, BackendError> {
            unsupported("copy")
        }

        async fn move_object(
            &self,
            _src: &ObjectRef,
            _dst: &ObjectRef,
            _options: MoveOptions,
        ) -> Result<OperationTicket, BackendError> {
            unsupported("move_object")
        }

        async fn delete(
            &self,
            _object: &ObjectRef,
            _mode: DeleteMode,
        ) -> Result<OperationTicket, BackendError> {
            unsupported("delete")
        }

        async fn get_metadata(
            &self,
            _object: &ObjectRef,
            _level: MetadataLevel,
        ) -> Result<MetadataResult, BackendError> {
            unsupported("get_metadata")
        }

        async fn get_stable_id(&self, _object: &ObjectRef) -> Result<StableId, BackendError> {
            unsupported("get_stable_id")
        }

        fn capabilities(&self) -> CapabilitySet {
            CapabilitySet::default()
        }
    }

    #[tokio::test]
    async fn default_write_from_reader_buffers_with_declared_length() {
        let backend = DefaultBufferingBackend::default();
        let payload = b"hello memory budget".to_vec();
        let outcome = backend
            .write_from_reader(
                &test_object("/dst"),
                Box::pin(Cursor::new(payload.clone())),
                Some(payload.len() as u64),
                ConflictResolution::Fail,
            )
            .await
            .expect("write_from_reader should succeed");

        assert!(matches!(outcome.ticket.kind, OperationKind::Copy) && outcome.stable_id.is_none());
        assert_eq!(*backend.written.lock().expect("written lock"), payload);
    }

    #[tokio::test]
    async fn default_write_from_reader_requires_content_length() {
        let backend = DefaultBufferingBackend::default();
        let error = backend
            .write_from_reader(
                &test_object("/dst"),
                Box::pin(Cursor::new(b"payload".to_vec())),
                None,
                ConflictResolution::Fail,
            )
            .await
            .expect_err("missing content length must fail");

        assert!(matches!(
            error,
            BackendError::Unsupported {
                operation: WRITE_FROM_READER_MISSING_LENGTH_OPERATION
            }
        ));
        assert!(backend.written.lock().expect("written lock").is_empty());
    }

    #[tokio::test]
    async fn default_write_from_reader_rejects_stream_longer_than_declared_length() {
        let backend = DefaultBufferingBackend::default();
        let error = backend
            .write_from_reader(
                &test_object("/dst"),
                Box::pin(Cursor::new(b"payload".to_vec())),
                Some(3),
                ConflictResolution::Fail,
            )
            .await
            .expect_err("overlong stream must fail");

        assert!(matches!(
            error,
            BackendError::Unsupported {
                operation: WRITE_FROM_READER_LENGTH_EXCEEDED_OPERATION
            }
        ));
        assert!(backend.written.lock().expect("written lock").is_empty());
    }
}
