//! Shared fixtures used by multiple executor behavior test modules.
use super::*;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;

pub(super) fn make_ref(backend_id: &str, display_path: &str) -> ObjectRef {
    ObjectRef {
        context: None,
        local_path_is_lossy: false,
        key: ObjectKey {
            backend_id: BackendId(backend_id.to_string()),
            stable_id: StableId("test".to_string()),
        },
        parent_stable_id: None,
        display_path: display_path.to_string(),
    }
}

pub(super) type MockMultipartUploads = Arc<Mutex<HashMap<String, (String, HashMap<i32, Vec<u8>>)>>>;

pub(super) struct VerificationReadGate {
    pub(super) started: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    pub(super) cancel_on_finish: Option<TransferControl>,
}

pub(super) const STREAM_PROBE_CHUNK_BYTES: usize = 64 * 1024;

pub(super) struct StreamWriteGate {
    pub(super) source_bytes_read: Arc<AtomicU64>,
    pub(super) source_bytes_at_first_write: AtomicU64,
    pub(super) started: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}

impl StreamWriteGate {
    pub(super) fn new(source_bytes_read: Arc<AtomicU64>) -> Self {
        Self {
            source_bytes_read,
            source_bytes_at_first_write: AtomicU64::new(0),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        }
    }
}

pub(super) struct GeneratedReader {
    pub(super) position: u64,
    pub(super) end: u64,
    pub(super) bytes_read: Arc<AtomicU64>,
}

impl AsyncRead for GeneratedReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let count = (this.end.saturating_sub(this.position) as usize)
            .min(buf.remaining())
            .min(STREAM_PROBE_CHUNK_BYTES);
        if count == 0 {
            return Poll::Ready(Ok(()));
        }
        let start = this.position;
        for (index, byte) in buf.initialize_unfilled_to(count).iter_mut().enumerate() {
            *byte = ((start + index as u64) % 251) as u8;
        }
        buf.advance(count);
        this.position += count as u64;
        this.bytes_read.fetch_add(count as u64, Ordering::Relaxed);
        Poll::Ready(Ok(()))
    }
}

pub(super) struct PinnedBytesGuard {
    pub(super) bytes: Vec<u8>,
    pub(super) drops: Arc<AtomicU32>,
}

impl Drop for PinnedBytesGuard {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) fn pinned_bytes(object: &ObjectRef) -> Option<&Vec<u8>> {
    let context = object.context.as_ref()?;
    if let Some(bytes) = context.downcast_ref::<Vec<u8>>() {
        return Some(bytes);
    }
    context
        .downcast_ref::<PinnedBytesGuard>()
        .map(|guard| &guard.bytes)
}

pub(super) struct MockBackend {
    pub(super) backend_id: String,
    pub(super) files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    pub(super) deleted: Arc<Mutex<Vec<String>>>,
    pub(super) read_ranges: Arc<Mutex<Vec<Option<ByteRange>>>>,
    pub(super) conditional_reads: Arc<Mutex<Vec<String>>>,
    pub(super) write_lengths: Arc<Mutex<Vec<Option<u64>>>>,
    pub(super) on_second_range: Option<Box<dyn Fn() -> Result<(), BackendError> + Send + Sync>>,
    pub(super) on_third_range: Option<Box<dyn Fn() -> Result<(), BackendError> + Send + Sync>>,
    pub(super) stream_writes: Arc<Mutex<u32>>,
    pub(super) range_writes: Arc<AtomicU32>,
    pub(super) read_failures_remaining: Arc<AtomicU32>,
    pub(super) short_reads_remaining: Arc<AtomicU32>,
    pub(super) range_write_failures_remaining: Arc<AtomicU32>,
    pub(super) range_write_supported: bool,
    pub(super) range_read_supported: bool,
    pub(super) read_without_content_length: bool,
    pub(super) metadata_size_override: Option<u64>,
    pub(super) metadata_has_size: bool,
    pub(super) metadata_has_etag: bool,
    pub(super) metadata_etag_override: Option<String>,
    pub(super) can_etag: bool,
    pub(super) can_verify_move_destination_current: bool,
    pub(super) write_outcome_etag: Option<String>,
    pub(super) write_outcome_destination: bool,
    pub(super) conditional_trash_etag: Option<Mutex<Option<String>>>,
    pub(super) versioned: bool,
    pub(super) cancel_during_server_copy: Option<TransferControl>,
    pub(super) on_destination_check: Option<Box<dyn Fn() + Send + Sync>>,
    pub(super) removed_revision: Mutex<Option<Vec<u8>>>,
    pub(super) pin_release_calls: AtomicU32,
    pub(super) pin_drop_counter: Option<Arc<AtomicU32>>,
    pub(super) require_content_length: bool,
    pub(super) generated_source: Option<(String, u64)>,
    pub(super) source_bytes_read: Arc<AtomicU64>,
    pub(super) stream_write_gate: Option<Arc<StreamWriteGate>>,
    pub(super) expect_overwrite: bool,
    pub(super) multipart_uploads: MockMultipartUploads,
    pub(super) multipart_next_id: Arc<AtomicU32>,
    pub(super) multipart_successes_remaining: Arc<AtomicU32>,
    pub(super) multipart_competing_data: Option<Vec<u8>>,
    pub(super) multipart_abort_calls: Arc<AtomicU32>,
    pub(super) multipart_abort_failures_remaining: Arc<AtomicU32>,
    pub(super) multipart_list_failures_remaining: Arc<AtomicU32>,
    pub(super) multipart_list_calls: AtomicU32,
    pub(super) multipart_list_gate_at: Option<(u32, Arc<VerificationReadGate>)>,
    pub(super) multipart_complete_failures_remaining: Arc<AtomicU32>,
    pub(super) multipart_interrupt_after_abort: Arc<AtomicU32>,
    pub(super) multipart_interrupt_after_completion: bool,
    pub(super) multipart_interrupted: tokio::sync::Notify,
    pub(super) corrupt_writes: bool,
    pub(super) verification_read_gate: Option<Arc<VerificationReadGate>>,
    pub(super) pinned_proof: Mutex<Option<PinnedMoveChecksumEvidence>>,
    pub(super) pinned_proof_error: AtomicU32,
    pub(super) copy_pinned_calls: AtomicU32,
    pub(super) copy_calls: AtomicU32,
    pub(super) hook_unhandled: AtomicU32,
    pub(super) checksum_calls: AtomicU32,
    pub(super) destination_current_calls: AtomicU32,
    pub(super) stale_destination: AtomicU32,
}

impl MockBackend {
    pub(super) fn new(backend_id: &str, corrupt_writes: bool) -> Self {
        Self {
            backend_id: backend_id.to_string(),
            files: Arc::new(Mutex::new(HashMap::new())),
            deleted: Arc::new(Mutex::new(Vec::new())),
            read_ranges: Arc::new(Mutex::new(Vec::new())),
            conditional_reads: Arc::new(Mutex::new(Vec::new())),
            write_lengths: Arc::new(Mutex::new(Vec::new())),
            on_second_range: None,
            on_third_range: None,
            stream_writes: Arc::new(Mutex::new(0)),
            range_writes: Arc::new(AtomicU32::new(0)),
            read_failures_remaining: Arc::new(AtomicU32::new(0)),
            short_reads_remaining: Arc::new(AtomicU32::new(0)),
            range_write_failures_remaining: Arc::new(AtomicU32::new(0)),
            range_write_supported: true,
            range_read_supported: true,
            read_without_content_length: false,
            metadata_size_override: None,
            metadata_has_size: true,
            metadata_has_etag: true,
            metadata_etag_override: None,
            can_etag: true,
            can_verify_move_destination_current: false,
            write_outcome_etag: None,
            write_outcome_destination: true,
            conditional_trash_etag: None,
            versioned: false,
            cancel_during_server_copy: None,
            on_destination_check: None,
            removed_revision: Mutex::new(None),
            pin_release_calls: AtomicU32::new(0),
            pin_drop_counter: None,
            require_content_length: false,
            generated_source: None,
            source_bytes_read: Arc::new(AtomicU64::new(0)),
            stream_write_gate: None,
            expect_overwrite: false,
            multipart_uploads: Arc::new(Mutex::new(HashMap::new())),
            multipart_next_id: Arc::new(AtomicU32::new(1)),
            multipart_successes_remaining: Arc::new(AtomicU32::new(u32::MAX)),
            multipart_competing_data: None,
            multipart_abort_calls: Arc::new(AtomicU32::new(0)),
            multipart_abort_failures_remaining: Arc::new(AtomicU32::new(0)),
            multipart_list_failures_remaining: Arc::new(AtomicU32::new(0)),
            multipart_list_calls: AtomicU32::new(0),
            multipart_list_gate_at: None,
            multipart_complete_failures_remaining: Arc::new(AtomicU32::new(0)),
            multipart_interrupt_after_abort: Arc::new(AtomicU32::new(0)),
            multipart_interrupt_after_completion: false,
            multipart_interrupted: tokio::sync::Notify::new(),
            corrupt_writes,
            verification_read_gate: None,
            pinned_proof: Mutex::new(None),
            pinned_proof_error: AtomicU32::new(0),
            copy_pinned_calls: AtomicU32::new(0),
            copy_calls: AtomicU32::new(0),
            hook_unhandled: AtomicU32::new(0),
            checksum_calls: AtomicU32::new(0),
            destination_current_calls: AtomicU32::new(0),
            stale_destination: AtomicU32::new(0),
        }
    }

    pub(super) fn put(&self, path: &str, bytes: &[u8]) {
        self.files
            .lock()
            .expect("files lock")
            .insert(path.to_string(), bytes.to_vec());
    }

    pub(super) fn generate_source(&mut self, path: &str, len: u64) {
        self.generated_source = Some((path.to_string(), len));
    }

    pub(super) fn get(&self, path: &str) -> Option<Vec<u8>> {
        self.files.lock().expect("files lock").get(path).cloned()
    }

    pub(super) fn deleted_paths(&self) -> Vec<String> {
        self.deleted.lock().expect("deleted lock").clone()
    }

    pub(super) fn read_ranges(&self) -> Vec<Option<ByteRange>> {
        self.read_ranges.lock().expect("read_ranges lock").clone()
    }

    pub(super) fn stream_write_count(&self) -> u32 {
        *self.stream_writes.lock().expect("stream_writes lock")
    }

    pub(super) fn fail_next_reads(&self, count: u32) {
        self.read_failures_remaining.store(count, Ordering::Relaxed);
    }

    pub(super) fn fail_next_range_writes(&self, count: u32) {
        self.range_write_failures_remaining
            .store(count, Ordering::Relaxed);
    }

    pub(super) fn short_next_reads(&self, count: u32) {
        self.short_reads_remaining.store(count, Ordering::Relaxed);
    }

    pub(super) fn range_write_count(&self) -> u32 {
        self.range_writes.load(Ordering::Relaxed)
    }

    pub(super) fn fail_multipart_after_successes(&self, count: u32) {
        self.multipart_successes_remaining
            .store(count, Ordering::Relaxed);
    }

    pub(super) fn fail_next_aborts(&self, count: u32) {
        self.multipart_abort_failures_remaining
            .store(count, Ordering::Relaxed);
    }

    pub(super) fn fail_next_lists(&self, count: u32) {
        self.multipart_list_failures_remaining
            .store(count, Ordering::Relaxed);
    }

    pub(super) fn fail_next_completes(&self, count: u32) {
        self.multipart_complete_failures_remaining
            .store(count, Ordering::Relaxed);
    }

    pub(super) fn abort_call_count(&self) -> u32 {
        self.multipart_abort_calls.load(Ordering::Relaxed)
    }

    pub(super) fn created_multipart_uploads(&self) -> u32 {
        self.multipart_next_id.load(Ordering::Relaxed) - 1
    }
}

pub(super) struct MockRangeWrite<'a> {
    pub(super) backend: &'a MockBackend,
    pub(super) staging: ObjectRef,
    pub(super) dst: ObjectRef,
    pub(super) final_size: u64,
}

impl Drop for MockRangeWrite<'_> {
    fn drop(&mut self) {
        self.backend
            .files
            .lock()
            .unwrap()
            .remove(&self.staging.display_path);
    }
}

#[async_trait]
impl iris_core_domain::backend_adapter::RangeWriteSession for MockRangeWrite<'_> {
    async fn write_range(
        &self,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        range: ByteRange,
    ) -> Result<(), BackendError> {
        self.backend.range_writes.fetch_add(1, Ordering::Relaxed);
        if consume_failure(&self.backend.range_write_failures_remaining) {
            return Err(injected_network_error("range write"));
        }
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| BackendError::Internal(Box::new(e)))?;
        if self.backend.corrupt_writes {
            bytes.truncate(1);
        }
        let expected = range.length.unwrap_or(self.final_size - range.offset);
        if bytes.len() as u64 != expected {
            return Err(BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short mock range write",
            ))));
        }
        let mut files = self.backend.files.lock().unwrap();
        let file = files
            .entry(self.staging.display_path.clone())
            .or_insert_with(|| vec![0; self.final_size as usize]);
        let start = range.offset as usize;
        file[start..start + bytes.len()].copy_from_slice(&bytes);
        Ok(())
    }

    async fn complete(
        self: Box<Self>,
        control: Option<Arc<dyn CopyControl>>,
    ) -> Result<(), BackendError> {
        if let Some(control) = control {
            control.check_cancelled()?;
        }
        let mut files = self.backend.files.lock().unwrap();
        if files.contains_key(&self.dst.display_path) {
            return Err(BackendError::Conflict {
                object: Box::new(self.dst.clone()),
            });
        }
        let data = files.remove(&self.staging.display_path).expect("staging");
        files.insert(self.dst.display_path.clone(), data);
        Ok(())
    }
}

#[async_trait]
impl BackendAdapter for MockBackend {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        Ok(BackendSession {
            backend_id: BackendId(self.backend_id.clone()),
            display_name: self.backend_id.clone(),
        })
    }

    async fn list_names(
        &self,
        _dir: &ObjectRef,
        _cursor: Option<iris_core_domain::types::list::ListCursor>,
    ) -> Result<iris_core_domain::types::list::ListPage, BackendError> {
        Err(BackendError::Unsupported { operation: "list" })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        self.get_metadata(object, MetadataLevel::L1).await
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        if let Some(gate) = &self.verification_read_gate {
            gate.started.notify_one();
            gate.release.notified().await;
            if let Some(control) = &gate.cancel_on_finish {
                control.cancel();
            }
        }
        self.read_ranges
            .lock()
            .expect("read_ranges lock")
            .push(range.clone());
        if range
            .as_ref()
            .is_some_and(|range| range.offset == crate::chunked::CHUNKED_RANGE_CHUNK_BYTES)
        {
            if let Some(hook) = &self.on_second_range {
                hook()?;
            }
        }
        if range
            .as_ref()
            .is_some_and(|range| range.offset == crate::chunked::CHUNKED_RANGE_CHUNK_BYTES * 2)
        {
            if let Some(hook) = &self.on_third_range {
                hook()?;
            }
        }
        if consume_failure(&self.read_failures_remaining) {
            return Err(injected_network_error("range read"));
        }
        if let Some((_, total_len)) = self
            .generated_source
            .as_ref()
            .filter(|(path, _)| path == &object.display_path)
        {
            let start = range
                .as_ref()
                .map_or(0, |range| range.offset)
                .min(*total_len);
            let end = range
                .as_ref()
                .and_then(|range| range.length)
                .map_or(*total_len, |length| {
                    start.saturating_add(length).min(*total_len)
                })
                .max(start);
            return Ok(ReadHandle {
                stream: Box::pin(GeneratedReader {
                    position: start,
                    end,
                    bytes_read: Arc::clone(&self.source_bytes_read),
                }),
                content_length: Some(end - start),
                content_range: range,
            });
        }
        let data = pinned_bytes(object)
            .cloned()
            .or_else(|| self.get(&object.display_path))
            .unwrap_or_default();
        let mut payload = match &range {
            Some(range) => {
                let start = usize::try_from(range.offset)
                    .unwrap_or(data.len())
                    .min(data.len());
                let end = match range.length {
                    Some(length) => start
                        .saturating_add(usize::try_from(length).unwrap_or(usize::MAX))
                        .min(data.len()),
                    None => data.len(),
                };
                data[start..end].to_vec()
            }
            None => data,
        };
        let mut len = payload.len() as u64;
        if consume_failure(&self.short_reads_remaining) {
            payload.truncate(payload.len() / 2);
            // Whole-stream failures retain the advertised original length. Keep the existing
            // range-read fixture semantics for chunk retry tests.
            if range.is_some() {
                len = payload.len() as u64;
            }
        }
        Ok(ReadHandle {
            stream: Box::pin(Cursor::new(payload)),
            content_length: (!self.read_without_content_length || range.is_some()).then_some(len),
            content_range: range,
        })
    }

    async fn read_with_etag(
        &self,
        object: &ObjectRef,
        etag: &str,
    ) -> Result<ReadHandle, BackendError> {
        let metadata = self.get_metadata(object, MetadataLevel::L1).await?;
        if metadata.etag.as_deref() != Some(etag) {
            return Err(BackendError::Conflict {
                object: Box::new(object.clone()),
            });
        }
        self.conditional_reads
            .lock()
            .expect("conditional_reads lock")
            .push(etag.to_owned());
        let mut handle = self.read(object, None).await?;
        handle.content_length = None;
        Ok(handle)
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        _on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let bytes = if self.corrupt_writes {
            data.into_iter().take(1).collect()
        } else {
            data
        };
        self.files
            .lock()
            .expect("files lock")
            .insert(dst.display_path.clone(), bytes);
        Ok(OperationTicket {
            id: TicketId(1),
            kind: OperationKind::Copy,
        })
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        self.write_lengths
            .lock()
            .expect("write_lengths lock")
            .push(content_length);
        if self.require_content_length && content_length.is_none() {
            return Err(BackendError::Unsupported {
                operation: "write requires content length",
            });
        }
        if self.expect_overwrite {
            assert!(matches!(on_conflict, ConflictResolution::Overwrite));
        }
        let mut data = Vec::new();
        if let Some(gate) = &self.stream_write_gate {
            let mut buffer = [0; STREAM_PROBE_CHUNK_BYTES];
            let mut first_read = true;
            loop {
                let bytes_read = reader
                    .read(&mut buffer)
                    .await
                    .map_err(|e| BackendError::Internal(Box::new(e)))?;
                if bytes_read == 0 {
                    break;
                }
                data.extend_from_slice(&buffer[..bytes_read]);
                if first_read {
                    gate.source_bytes_at_first_write.store(
                        gate.source_bytes_read.load(Ordering::Relaxed),
                        Ordering::Relaxed,
                    );
                    gate.started.notify_one();
                    gate.release.notified().await;
                    first_read = false;
                }
            }
        } else {
            reader
                .read_to_end(&mut data)
                .await
                .map_err(|e| BackendError::Internal(Box::new(e)))?;
        }
        let bytes = if self.corrupt_writes {
            data.into_iter().take(1).collect()
        } else {
            data
        };
        self.files
            .lock()
            .expect("files lock")
            .insert(dst.display_path.clone(), bytes);
        *self.stream_writes.lock().expect("stream_writes lock") += 1;
        Ok(WriteOutcome {
            ticket: OperationTicket {
                id: TicketId(1),
                kind: OperationKind::Copy,
            },
            destination: self.write_outcome_destination.then(|| dst.clone()),
            stable_id: None,
            etag: self.write_outcome_etag.clone(),
        })
    }

    async fn begin_range_write(
        &self,
        dst: &ObjectRef,
        final_size: u64,
        on_conflict: ConflictResolution,
    ) -> Result<Box<dyn iris_core_domain::backend_adapter::RangeWriteSession + '_>, BackendError>
    {
        assert!(matches!(on_conflict, ConflictResolution::Fail));
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let staging = make_ref(
            &self.backend_id,
            &format!("stage-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        );
        Ok(Box::new(MockRangeWrite {
            backend: self,
            staging,
            dst: dst.clone(),
            final_size,
        }))
    }

    fn multipart_part_size(&self) -> Option<u64> {
        self.backend_id
            .starts_with("s3-multipart")
            .then_some(crate::chunked::CHUNKED_RANGE_CHUNK_BYTES)
    }

    async fn create_multipart_upload(
        &self,
        dst: &ObjectRef,
        on_conflict: ConflictResolution,
    ) -> Result<MultipartUploadSession, BackendError> {
        if self.expect_overwrite {
            assert!(matches!(on_conflict, ConflictResolution::Overwrite));
        }
        let id = format!(
            "upload-{}",
            self.multipart_next_id.fetch_add(1, Ordering::Relaxed)
        );
        self.multipart_uploads
            .lock()
            .expect("multipart uploads lock")
            .insert(id.clone(), (dst.display_path.clone(), HashMap::new()));
        Ok(MultipartUploadSession {
            upload_id: id.clone(),
            destination: ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: BackendId(self.backend_id.clone()),
                    stable_id: StableId(id),
                },
                parent_stable_id: dst.parent_stable_id.clone(),
                display_path: dst.display_path.clone(),
            },
        })
    }

    async fn list_multipart_parts(
        &self,
        session: &MultipartUploadSession,
    ) -> Result<Vec<MultipartPart>, BackendError> {
        let call = self.multipart_list_calls.fetch_add(1, Ordering::Relaxed);
        if let Some((gate_call, gate)) = &self.multipart_list_gate_at {
            if call == *gate_call {
                gate.started.notify_one();
                gate.release.notified().await;
            }
        }
        if consume_failure(&self.multipart_list_failures_remaining) {
            return Err(injected_network_error("multipart list"));
        }
        let uploads = self
            .multipart_uploads
            .lock()
            .expect("multipart uploads lock");
        let (_, parts) = uploads
            .get(&session.upload_id)
            .ok_or_else(|| BackendError::NotFound {
                object: Box::new(session.destination.clone()),
            })?;
        let mut result = parts
            .iter()
            .map(|(part_number, data)| MultipartPart {
                part_number: *part_number,
                etag: format!("part-etag-{part_number}"),
                size: data.len() as u64,
            })
            .collect::<Vec<_>>();
        result.sort_by_key(|part| part.part_number);
        Ok(result)
    }

    async fn upload_multipart_part(
        &self,
        session: &MultipartUploadSession,
        part_number: i32,
        data: Arc<[u8]>,
    ) -> Result<MultipartPart, BackendError> {
        let allowed = self.multipart_successes_remaining.try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |remaining| {
                if remaining == u32::MAX {
                    None
                } else {
                    remaining.checked_sub(1)
                }
            },
        );
        if self.multipart_successes_remaining.load(Ordering::Relaxed) == 0 && allowed.is_err() {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                "injected multipart interruption",
            ))));
        }
        let size = data.len() as u64;
        let mut uploads = self
            .multipart_uploads
            .lock()
            .expect("multipart uploads lock");
        let (_, parts) = uploads.get_mut(&session.upload_id).ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "multipart upload not found",
            )))
        })?;
        parts.insert(part_number, data.to_vec());
        Ok(MultipartPart {
            part_number,
            etag: format!("part-etag-{part_number}"),
            size,
        })
    }

    async fn complete_multipart_upload(
        &self,
        session: &MultipartUploadSession,
        parts: Vec<MultipartPart>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        if consume_failure(&self.multipart_complete_failures_remaining) {
            return Err(injected_network_error("multipart complete"));
        }
        let (_, uploaded) = self
            .multipart_uploads
            .lock()
            .expect("multipart uploads lock")
            .get(&session.upload_id)
            .cloned()
            .ok_or_else(|| {
                BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "multipart upload not found",
                )))
            })?;
        let mut data = Vec::new();
        for part in parts {
            data.extend_from_slice(uploaded.get(&part.part_number).ok_or_else(|| {
                BackendError::Internal(Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "multipart part missing",
                )))
            })?);
        }
        if let Some(competing) = &self.multipart_competing_data {
            // Another creator wins just before conditional completion.
            self.put(&session.destination.display_path, competing);
        }
        if !matches!(on_conflict, ConflictResolution::Overwrite)
            && self.get(&session.destination.display_path).is_some()
        {
            return Err(BackendError::Conflict {
                object: Box::new(session.destination.clone()),
            });
        }
        self.files
            .lock()
            .expect("files lock")
            .insert(session.destination.display_path.clone(), data);
        self.multipart_uploads
            .lock()
            .unwrap()
            .remove(&session.upload_id);
        if self.multipart_interrupt_after_completion {
            self.multipart_interrupted.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(OperationTicket {
            id: TicketId(1),
            kind: OperationKind::Copy,
        })
    }

    async fn abort_multipart_upload(
        &self,
        session: &MultipartUploadSession,
    ) -> Result<(), BackendError> {
        self.multipart_abort_calls.fetch_add(1, Ordering::Relaxed);
        if consume_failure(&self.multipart_abort_failures_remaining) {
            return Err(injected_network_error("multipart abort"));
        }
        let existed = self
            .multipart_uploads
            .lock()
            .expect("multipart uploads lock")
            .remove(&session.upload_id)
            .is_some();
        if !existed {
            // Faithful to the real S3 NoSuchUpload on a repeated abort
            // after a crash between remote success and local removal.
            // Only this definitive absent error is idempotent success.
            return Err(BackendError::NotFound {
                object: Box::new(session.destination.clone()),
            });
        }
        if consume_failure(&self.multipart_interrupt_after_abort) {
            self.multipart_interrupted.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn mkdir(&self, _parent: &ObjectRef, _name: &str) -> Result<ObjectRef, BackendError> {
        Err(BackendError::Unsupported { operation: "mkdir" })
    }

    async fn pin_move_source(&self, src: &ObjectRef) -> Result<ObjectRef, BackendError> {
        assert!(self.versioned);
        let bytes = self.get(&src.display_path).unwrap();
        let context = match &self.pin_drop_counter {
            Some(counter) => ObjectContext::new(PinnedBytesGuard {
                bytes,
                drops: Arc::clone(counter),
            }),
            None => ObjectContext::new(bytes),
        };
        Ok(ObjectRef {
            context: Some(context),
            ..src.clone()
        })
    }

    async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
        *self.removed_revision.lock().unwrap() = Some(pinned_bytes(source).unwrap().clone());
        Ok(())
    }

    async fn release_move_source_pin(&self, _source: &ObjectRef) -> Result<(), BackendError> {
        self.pin_release_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn copy_pinned_move(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        control: Option<&dyn CopyControl>,
    ) -> Result<Option<ObjectRef>, BackendError> {
        self.copy_pinned_calls.fetch_add(1, Ordering::Relaxed);
        if self.hook_unhandled.load(Ordering::Relaxed) != 0 {
            return Ok(None);
        }
        if !self.versioned {
            return Ok(None);
        }
        // Mirror the ordinary server copy, then pin the destination for the
        // checksum hook. A missing destination pin would fall back to streaming.
        self.copy_with_control(src, dst, options, control).await?;
        let proof = *self.pinned_proof.lock().unwrap();
        if proof.is_none() && self.pinned_proof_error.load(Ordering::Relaxed) == 0 {
            // No proof configured: return an unpinned destination so the
            // move still completes via streaming verification.
            return Ok(Some(dst.clone()));
        }
        Ok(Some(ObjectRef {
            context: Some(ObjectContext::new(self.get(&dst.display_path).unwrap())),
            ..dst.clone()
        }))
    }

    async fn pinned_move_checksum_evidence(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
    ) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
        self.checksum_calls.fetch_add(1, Ordering::Relaxed);
        if !self.versioned {
            return Ok(None);
        }
        // Both revisions must be pinned; otherwise fall back to streaming.
        if pinned_bytes(src).is_none() || pinned_bytes(dst).is_none() {
            return Ok(None);
        }
        if self.pinned_proof_error.load(Ordering::Relaxed) != 0 {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                "pinned checksum mismatch",
            ))));
        }
        Ok(*self.pinned_proof.lock().unwrap())
    }

    async fn verify_pinned_move_destination_current(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
    ) -> Result<(), BackendError> {
        self.destination_current_calls
            .fetch_add(1, Ordering::Relaxed);
        if let Some(action) = &self.on_destination_check {
            action();
        }
        if self.stale_destination.load(Ordering::Relaxed) != 0 {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                "pinned destination superseded",
            ))));
        }
        Ok(())
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        self.copy_calls.fetch_add(1, Ordering::Relaxed);
        if !self.versioned {
            return Err(BackendError::Unsupported { operation: "copy" });
        }
        assert!(matches!(options.on_conflict, ConflictResolution::Fail));
        let original = pinned_bytes(src).expect("server copy must use the pinned source");
        let mut newer = original.clone();
        newer[0] ^= 1;
        // Replace the live revision, but keep its length and the mock's length-based ETag.
        self.put(&src.display_path, &newer);
        self.put(
            &dst.display_path,
            if self.corrupt_writes {
                &newer
            } else {
                original
            },
        );
        Ok(OperationTicket {
            id: TicketId(1),
            kind: OperationKind::Copy,
        })
    }

    async fn copy_with_control(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        control: Option<&dyn CopyControl>,
    ) -> Result<OperationTicket, BackendError> {
        if let Some(cancel) = &self.cancel_during_server_copy {
            assert!(pinned_bytes(src).is_some());
            let control = control.expect("server-side Move must pass its control");
            control.check_cancelled()?;
            cancel.cancel();
            control.check_cancelled()?;
            panic!("adapter did not observe the transfer cancellation");
        }
        self.copy(src, dst, options).await
    }

    async fn move_object(
        &self,
        _src: &ObjectRef,
        _dst: &ObjectRef,
        _options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        Err(BackendError::Unsupported {
            operation: "move_object",
        })
    }

    async fn trash_if_match(
        &self,
        object: &ObjectRef,
        expected: &str,
    ) -> Result<OperationTicket, BackendError> {
        let etag = self
            .conditional_trash_etag
            .as_ref()
            .unwrap()
            .lock()
            .unwrap();
        if etag.as_deref() != Some(expected) {
            return Err(BackendError::Conflict {
                object: Box::new(object.clone()),
            });
        }
        self.files.lock().unwrap().remove(&object.display_path);
        Ok(OperationTicket {
            id: TicketId(2),
            kind: OperationKind::Delete,
        })
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        _mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        self.deleted
            .lock()
            .expect("deleted lock")
            .push(object.display_path.clone());
        self.files
            .lock()
            .expect("files lock")
            .remove(&object.display_path);
        Ok(OperationTicket {
            id: TicketId(2),
            kind: OperationKind::Delete,
        })
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        let len = self
            .generated_source
            .as_ref()
            .filter(|(path, _)| path == &object.display_path)
            .map(|(_, len)| *len)
            .unwrap_or_else(|| {
                self.files
                    .lock()
                    .expect("files lock")
                    .get(&object.display_path)
                    .map(|v| v.len() as u64)
                    .unwrap_or(0)
            });
        Ok(MetadataResult {
            level,
            is_dir: false,
            is_type_known: true,
            size: self
                .metadata_has_size
                .then_some(self.metadata_size_override.unwrap_or(len)),
            mtime: None,
            ctime: None,
            content_type: None,
            etag: if let Some(etag) = &self.conditional_trash_etag {
                etag.lock().unwrap().clone()
            } else {
                self.metadata_has_etag.then(|| {
                    self.metadata_etag_override.clone().unwrap_or_else(|| {
                        format!("\"etag-{}\"", self.metadata_size_override.unwrap_or(len))
                    })
                })
            },
        })
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        if self.multipart_part_size().is_some() {
            Ok(StableId(object.display_path.clone()))
        } else {
            Ok(object.key.stable_id.clone())
        }
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            can_range_read: self.range_read_supported,
            can_range_write: self.range_write_supported,
            can_rename: !self.versioned,
            can_pin_move_source: self.versioned,
            can_server_side_copy: self.versioned,
            can_provide_progress: true,
            can_verify_by_checksum: true,
            can_etag: self.can_etag,
            can_verify_move_destination_current: self.can_verify_move_destination_current,
            can_conditional_trash: self.conditional_trash_etag.is_some(),
            ..CapabilitySet::default()
        }
    }
}

pub(super) fn consume_failure(remaining: &AtomicU32) -> bool {
    remaining
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            count.checked_sub(1)
        })
        .is_ok()
}

pub(super) fn injected_network_error(operation: &'static str) -> BackendError {
    BackendError::Network(NetworkErrorDetail {
        message: format!("injected {operation} failure"),
        is_timeout: false,
    })
}

#[derive(Clone)]
pub(super) enum MidCopyFault {
    ReadFailure,
    Cancel(TransferControl),
    #[cfg(windows)]
    Stall(Arc<tokio::sync::Notify>),
}

pub(super) struct MidCopyFaultReader {
    pub(super) inner: Pin<Box<dyn AsyncRead + Send>>,
    pub(super) fault: MidCopyFault,
    pub(super) forwarded_first_byte: bool,
}

impl AsyncRead for MidCopyFaultReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.forwarded_first_byte {
            #[cfg(windows)]
            if let MidCopyFault::Stall(pending) = &this.fault {
                pending.notify_one();
                return Poll::Pending;
            }
            return Poll::Ready(Err(std::io::Error::other(
                "injected mid-copy source read failure",
            )));
        }

        let mut byte = [0_u8; 1];
        let mut one_byte = ReadBuf::new(&mut byte);
        match this.inner.as_mut().poll_read(cx, &mut one_byte) {
            Poll::Ready(Ok(())) => {
                let read = one_byte.filled();
                if !read.is_empty() {
                    buf.put_slice(read);
                    this.forwarded_first_byte = true;
                    // Return the real byte; ProgressReader must stop the next read.
                    if let MidCopyFault::Cancel(control) = &this.fault {
                        control.cancel();
                    }
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}
