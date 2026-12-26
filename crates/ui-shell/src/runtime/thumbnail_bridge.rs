use super::*;
use futures_util::FutureExt;
use iris_core_domain::types::error::BackendError;
use iris_thumb_preview::pipeline::SourceSize;
use std::fmt;
use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use tokio_util::sync::CancellationToken;

use cache::{
    persistent_thumbnail_is_current, persistent_thumbnail_path, thumbnail_result_from_cached_bytes,
    thumbnail_session_cache_key,
};

mod cache;

const THUMBNAIL_CACHE_MAINTENANCE_INTERVAL: u64 = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThumbnailGenerationError {
    Unsupported(&'static str),
    Canceled,
    Failed(String),
}

async fn contain_thumbnail_panic<T>(
    future: impl Future<Output = Result<T, ThumbnailGenerationError>>,
) -> Result<T, ThumbnailGenerationError> {
    AssertUnwindSafe(future)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| {
            Err(ThumbnailGenerationError::Failed(
                "thumbnail decoder panicked".to_owned(),
            ))
        })
}

impl fmt::Display for ThumbnailGenerationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(operation) => write!(f, "unsupported operation: {}", operation),
            Self::Canceled => write!(f, "thumbnail generation canceled"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl ThumbnailGenerationError {
    fn from_backend_error(error: BackendError) -> Self {
        match error {
            BackendError::Unsupported { operation } => Self::Unsupported(operation),
            BackendError::Internal(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|io_error| io_error.kind() == io::ErrorKind::Interrupted) =>
            {
                Self::Canceled
            }
            other => Self::Failed(other.to_string()),
        }
    }
}

pub(super) fn local_source_may_be_opened(
    path: &Path,
    has_hydration_risk: impl FnOnce(&Path) -> bool,
) -> bool {
    !has_hydration_risk(path)
}

/// Classify and read on the blocking pool. A suppressed local read must not
/// fall through to a backend that would open the same placeholder.
async fn local_preview_probe<T: Send + 'static>(
    path: &Path,
    probe: impl FnOnce(&Path) -> Option<T> + Send + 'static,
) -> Option<T> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        if local_source_may_hydrate(&path) {
            return None;
        }
        probe(&path)
    })
    .await
    .ok()
    .flatten()
}

/// Only the test's own paths get a synthetic provider verdict. Stand-ins
/// exercise the video/PDF entry points even on minimal builds without codecs.
#[cfg(test)]
struct TestLocalMediaProbeOverrides {
    paths: Vec<PathBuf>,
    hydration_risk: bool,
    video_started: Arc<std::sync::atomic::AtomicBool>,
    video_result: Option<u64>,
    pdf_started: Arc<std::sync::atomic::AtomicBool>,
    pdf_result: Option<u32>,
}

#[cfg(test)]
static TEST_LOCAL_MEDIA_PROBE_OVERRIDES: Mutex<Option<Arc<TestLocalMediaProbeOverrides>>> =
    Mutex::new(None);

/// Clears the installed [`TestLocalMediaProbeOverrides`] on drop, so parallel
/// tests never observe a stale verdict. Mirrors the guard in
/// `with_test_jobs_runtime` (`runtime.rs`).
#[cfg(test)]
struct TestLocalMediaProbeGuard;

#[cfg(test)]
impl Drop for TestLocalMediaProbeGuard {
    fn drop(&mut self) {
        *TEST_LOCAL_MEDIA_PROBE_OVERRIDES
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

#[cfg(test)]
fn install_test_local_media_probe_overrides(
    overrides: Arc<TestLocalMediaProbeOverrides>,
) -> TestLocalMediaProbeGuard {
    *TEST_LOCAL_MEDIA_PROBE_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(overrides);
    TestLocalMediaProbeGuard
}

#[cfg(test)]
fn test_local_media_probe_overrides() -> Option<Arc<TestLocalMediaProbeOverrides>> {
    TEST_LOCAL_MEDIA_PROBE_OVERRIDES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

/// Installed overrides, but only when they name `path`. Any other path falls
/// through to the production implementation, so parallel tests probing their
/// own files never observe the guard test's verdicts or stand-in results.
#[cfg(test)]
fn test_local_media_probe_overrides_for(path: &Path) -> Option<Arc<TestLocalMediaProbeOverrides>> {
    test_local_media_probe_overrides().filter(|overrides| {
        overrides
            .paths
            .iter()
            .any(|guarded| guarded.as_path() == path)
    })
}

/// Support gate for the local video-duration probe: forced open only for a
/// guarded path while test overrides are installed, otherwise the production
/// capability check.
fn local_video_duration_probe_supported_for(path: &Path) -> bool {
    #[cfg(test)]
    if test_local_media_probe_overrides_for(path).is_some() {
        return true;
    }
    #[cfg(not(test))]
    let _ = path;
    iris_thumb_preview::video::supports_video_thumbnails()
}

/// Support gate for the local PDF page-count probe: forced open only for a
/// guarded path while test overrides are installed, otherwise the production
/// capability check.
fn local_pdf_page_count_probe_supported_for(path: &Path) -> bool {
    #[cfg(test)]
    if test_local_media_probe_overrides_for(path).is_some() {
        return true;
    }
    #[cfg(not(test))]
    let _ = path;
    iris_thumb_preview::pdf::supports_pdf_thumbnails()
}

fn local_source_may_hydrate(path: &Path) -> bool {
    #[cfg(test)]
    if let Some(overrides) = test_local_media_probe_overrides_for(path) {
        return overrides.hydration_risk;
    }
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        cloud_files::source_may_hydrate(path)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        false
    }
}

impl AppRuntime {
    pub fn set_direct_thumbnail_limits(&self, limits: DirectThumbnailLimits) {
        *self
            .direct_thumbnail
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = limits;
    }

    pub fn track_thumbnail_task(
        &self,
        path: &str,
        abort_handle: AbortHandle,
        cancel_token: CancellationToken,
    ) {
        self.thumbnail_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                path.to_string(),
                TrackedThumbnailTask {
                    abort_handle,
                    cancel_token,
                },
            );
    }

    pub fn finish_thumbnail_task(&self, path: &str) {
        self.thumbnail_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(path);
    }

    pub fn cancel_thumbnails<I>(&self, paths: I)
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let mut handles = self
            .thumbnail_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for path in paths {
            if let Some(task) = handles.remove(path.as_ref()) {
                task.cancel_token.cancel();
                task.abort_handle.abort();
            }
        }
    }

    #[tracing::instrument(
        skip(self, hint, cancel_token),
        fields(path = %object.display_path, max_dimension = hint.max_dimension)
    )]
    pub async fn generate_thumbnail(
        &self,
        object: &ObjectRef,
        hint: &ThumbnailHint,
        content_type: Option<&str>,
        cancel_token: &CancellationToken,
    ) -> Result<ThumbnailResult, ThumbnailGenerationError> {
        contain_thumbnail_panic(self.generate_thumbnail_inner(
            object,
            hint,
            content_type,
            cancel_token,
        ))
        .await
    }

    async fn generate_thumbnail_inner(
        &self,
        object: &ObjectRef,
        hint: &ThumbnailHint,
        content_type: Option<&str>,
        cancel_token: &CancellationToken,
    ) -> Result<ThumbnailResult, ThumbnailGenerationError> {
        object
            .ensure_operable()
            .map_err(ThumbnailGenerationError::from_backend_error)?;
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        let (source_metadata, source_size) = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(ThumbnailGenerationError::Canceled),
            result = self.load_source_metadata(object, &resolved, content_type) => result
                .map(|(metadata, size)| (Some(metadata), size))
                .unwrap_or((None, SourceSize::Unavailable)),
        };
        let encrypt = self.should_encrypt_cache(path, resolved.kind);

        let persistent = source_metadata.as_ref().filter(|_| !encrypt);
        let session = self
            .session_cache
            .as_ref()
            .filter(|_| encrypt)
            .zip(source_metadata.as_ref())
            .map(|(cache, metadata)| {
                (
                    cache,
                    thumbnail_session_cache_key(object, hint.max_dimension, metadata),
                )
            });
        let cached = if let Some((cache, key)) = &session {
            Self::load_session_thumbnail(cache, key)
        } else if let Some(metadata) = persistent {
            self.load_persistent_thumbnail(object, hint, metadata)
        } else {
            Ok(None)
        };
        if let Some(cached) = cached.map_err(ThumbnailGenerationError::Failed)? {
            return Ok(cached);
        }

        // Freedesktop shared cache (Linux, plain local files only): session,
        // then private disk, then shared, then generate. Encrypted-cache
        // sources stay in the session cache and never touch the shared one.
        #[cfg(target_os = "linux")]
        if resolved.kind == VolumeKind::Local && persistent.is_some() {
            if let Some(shared) = Self::load_shared_thumbnail_blocking(path, hint).await {
                return Ok(shared);
            }
        }

        // Keep synchronous local filesystem checks and decodes off async workers.
        // Hydration-risk sources are rejected before even the local existence
        // check: Windows/macOS use placeholder flags, while Linux requires a
        // recognized local or network filesystem before automatic content reads.
        let local_generated = if resolved.kind == VolumeKind::Local {
            let path = path.to_path_buf();
            let hint = hint.clone();
            let content_type = content_type.map(str::to_owned);
            let cancel_token = cancel_token.clone();
            let generated = tokio::task::spawn_blocking(move || {
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                if !local_source_may_be_opened(&path, local_source_may_hydrate) {
                    return Err(ThumbnailGenerationError::Unsupported(
                        "cloud-backed or non-local filesystem",
                    ));
                }
                if !path.exists() {
                    return Ok(None);
                }
                ThumbnailPipeline::generate_from_path(
                    &path,
                    &hint,
                    content_type.as_deref(),
                    &cancel_token,
                )
                .map(Some)
                .map_err(ThumbnailGenerationError::from_backend_error)
            })
            .await
            .map_err(|error| ThumbnailGenerationError::Failed(error.to_string()))??;
            Some(generated)
        } else {
            None
        };

        let generated = if let Some(Some(generated)) = local_generated {
            generated
        } else {
            let object_ref = self
                .source_object_ref(object, &resolved)
                .map_err(ThumbnailGenerationError::Failed)?;
            let limits = *self
                .direct_thumbnail
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            ThumbnailPipeline::generate(
                resolved.adapter,
                &object_ref,
                source_size,
                limits,
                hint,
                content_type,
                cancel_token,
            )
            .await
            .map_err(ThumbnailGenerationError::from_backend_error)?
        };

        if cancel_token.is_cancelled() {
            return Err(ThumbnailGenerationError::Canceled);
        }
        if let Some((cache, cache_key)) = session {
            cache
                .put(&cache_key, &generated.data)
                .map_err(|error| ThumbnailGenerationError::Failed(error.to_string()))?;
        } else if let Some(metadata) = persistent {
            self.store_persistent_thumbnail(object, hint, &generated, metadata)
                .map_err(ThumbnailGenerationError::Failed)?;
        }
        #[cfg(target_os = "linux")]
        if resolved.kind == VolumeKind::Local {
            // Publish only against the revision captured before generation;
            // if the source changed underneath decoding, the store refuses.
            if let Some(metadata) = persistent {
                if let (Some(mtime), Some(size)) = (metadata.mtime, metadata.size) {
                    Self::store_shared_thumbnail_blocking(
                        path,
                        hint.max_dimension,
                        &generated,
                        mtime,
                        size,
                    )
                    .await;
                }
            }
        }

        Ok(generated)
    }

    pub async fn read_object_prefix(&self, object: &ObjectRef, max_len: usize) -> Option<Vec<u8>> {
        object.ensure_operable().ok()?;
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        if resolved.backend_id != object.key.backend_id {
            return None;
        }
        if resolved.kind == VolumeKind::Local && !self.is_virtual_display_path(&object.display_path)
        {
            return local_preview_probe(path, move |path| {
                let mut bytes = Vec::new();
                iris_thumb_preview::io::open_media(path)
                    .ok()?
                    .take(max_len as u64)
                    .read_to_end(&mut bytes)
                    .ok()?;
                Some(bytes)
            })
            .await;
        }
        let source = self.source_object_ref(object, &resolved).ok()?;
        let handle = resolved
            .adapter
            .read(
                &source,
                Some(ByteRange {
                    offset: 0,
                    length: Some(max_len as u64),
                }),
            )
            .await
            .ok()?;
        let mut bytes = Vec::new();
        handle
            .stream
            .take(max_len as u64)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        Some(bytes)
    }

    pub async fn extract_image_metadata(&self, object: &ObjectRef) -> Option<ImageMetadata> {
        object.ensure_operable().ok()?;
        let path = Path::new(&object.display_path);
        let resolved = self.resolve_backend(path);
        if resolved.backend_id != object.key.backend_id {
            return None;
        }
        if resolved.kind == VolumeKind::Local && !self.is_virtual_display_path(&object.display_path)
        {
            return local_preview_probe(path, |path| {
                Some(iris_thumb_preview::metadata::extract_image_metadata_from_path(path))
            })
            .await;
        }
        let source = self.source_object_ref(object, &resolved).ok()?;
        iris_thumb_preview::metadata::extract_image_metadata_from_backend(resolved.adapter, source)
            .await
            .ok()
    }

    /// Reads duration from local input or remote ranges without generating a thumbnail.
    pub async fn extract_video_duration(
        &self,
        object: &ObjectRef,
        cancel_token: &CancellationToken,
    ) -> Option<u64> {
        if cancel_token.is_cancelled() {
            return None;
        }
        object.ensure_operable().ok()?;
        let path = Path::new(&object.display_path);
        if !local_video_duration_probe_supported_for(path) {
            return None;
        }
        let resolved = self.resolve_backend(path);
        if resolved.backend_id != object.key.backend_id {
            return None;
        }
        if resolved.kind == VolumeKind::Local {
            let token = cancel_token.clone();
            return local_preview_probe(path, move |path| {
                if token.is_cancelled() {
                    return None;
                }
                #[cfg(test)]
                if let Some(overrides) = test_local_media_probe_overrides_for(path) {
                    overrides
                        .video_started
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    return overrides.video_result;
                }
                iris_thumb_preview::video::extract_video_duration(path, &token)
            })
            .await;
        }
        if !resolved.adapter.capabilities().can_range_read {
            return None;
        }
        let (_, source_size) = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return None,
            result = self.load_source_metadata(object, &resolved, None) => result.ok()?,
        };
        let source = self.source_object_ref(object, &resolved).ok()?;
        ThumbnailPipeline::extract_video_duration(
            resolved.adapter,
            &source,
            source_size,
            cancel_token,
        )
        .await
        .ok()
        .flatten()
    }

    /// Reads PDF page count from local input or remote ranges, never a full download.
    pub async fn extract_pdf_page_count(
        &self,
        object: &ObjectRef,
        cancel_token: &CancellationToken,
    ) -> Option<u32> {
        if cancel_token.is_cancelled() {
            return None;
        }
        object.ensure_operable().ok()?;
        let path = Path::new(&object.display_path);
        if !local_pdf_page_count_probe_supported_for(path) {
            return None;
        }
        let resolved = self.resolve_backend(path);
        if resolved.backend_id != object.key.backend_id {
            return None;
        }
        if resolved.kind == VolumeKind::Local {
            let token = cancel_token.clone();
            let probe = local_preview_probe(path, move |path| {
                if token.is_cancelled() {
                    None
                } else {
                    #[cfg(test)]
                    if let Some(overrides) = test_local_media_probe_overrides_for(path) {
                        overrides
                            .pdf_started
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        return overrides.pdf_result;
                    }
                    iris_thumb_preview::pdf::pdf_page_count(path)
                }
            });
            return tokio::select! {
                biased;
                _ = cancel_token.cancelled() => None,
                result = probe => result,
            };
        }
        if cfg!(target_os = "macos") || !resolved.adapter.capabilities().can_range_read {
            return None;
        }
        let (_, source_size) = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return None,
            result = self.load_source_metadata(object, &resolved, None) => result.ok()?,
        };
        let source = self.source_object_ref(object, &resolved).ok()?;
        ThumbnailPipeline::extract_pdf_page_count(
            resolved.adapter,
            &source,
            source_size,
            cancel_token,
        )
        .await
        .ok()
        .flatten()
    }

    async fn load_source_metadata(
        &self,
        object: &ObjectRef,
        resolved: &ResolvedBackend,
        content_type: Option<&str>,
    ) -> Result<(CachedObject, SourceSize), String> {
        if resolved.kind == VolumeKind::Local {
            let metadata = tokio::fs::metadata(&object.display_path)
                .await
                .map_err(|error| error.to_string())?;
            let snapshot = CachedObject {
                backend_id: object.key.backend_id.0.clone(),
                stable_id: object.key.stable_id.0.clone(),
                display_path: object.display_path.clone(),
                size: if metadata.is_file() {
                    Some(metadata.len())
                } else {
                    None
                },
                mtime: metadata.modified().ok(),
                content_type: content_type.map(str::to_string),
                etag: None,
                cached_level: MetadataLevel::L1,
                last_accessed: SystemTime::now(),
            };
            let size = SourceSize::Current(snapshot.size);
            return Ok((snapshot, size));
        }

        if let Some(cached) = self.cached_remote_source_metadata(object, content_type) {
            return Ok((cached, SourceSize::Cached));
        }

        let source = self.source_object_ref(object, resolved)?;
        let metadata = resolved
            .adapter
            .stat(&source)
            .await
            .map_err(|error| error.to_string())?;

        let snapshot = CachedObject {
            backend_id: object.key.backend_id.0.clone(),
            stable_id: object.key.stable_id.0.clone(),
            display_path: object.display_path.clone(),
            size: metadata.size,
            mtime: metadata.mtime,
            content_type: metadata
                .content_type
                .or_else(|| content_type.map(str::to_string)),
            etag: metadata.etag,
            cached_level: metadata.level,
            last_accessed: SystemTime::now(),
        };
        let size = SourceSize::Current(snapshot.size);
        Ok((snapshot, size))
    }

    fn cached_remote_source_metadata(
        &self,
        object: &ObjectRef,
        content_type: Option<&str>,
    ) -> Option<CachedObject> {
        let mut cached = self
            .catalog()
            .get_object(&object.key.backend_id.0, &object.key.stable_id.0)
            .ok()
            .flatten()?;

        if cached
            .last_accessed
            .elapsed()
            .ok()
            .is_none_or(|age| age > REMOTE_SOURCE_METADATA_CACHE_TTL)
        {
            return None;
        }
        if cached.size.is_none() && cached.mtime.is_none() && cached.content_type.is_none() {
            return None;
        }

        if cached.content_type.is_none() {
            cached.content_type = content_type.map(str::to_string);
        }
        cached.last_accessed = SystemTime::now();
        Some(cached)
    }

    fn load_persistent_thumbnail(
        &self,
        object: &ObjectRef,
        hint: &ThumbnailHint,
        source_metadata: &CachedObject,
    ) -> Result<Option<ThumbnailResult>, String> {
        let thumbnail_entry = self
            .catalog()
            .get_thumbnail(
                &object.key.backend_id.0,
                &object.key.stable_id.0,
                hint.max_dimension,
            )
            .map_err(|error| error.to_string())?;
        let Some(thumbnail_entry) = thumbnail_entry else {
            return Ok(None);
        };
        if !persistent_thumbnail_is_current(&thumbnail_entry, source_metadata)
            || !thumbnail_entry.cache_file_path.exists()
        {
            return Ok(None);
        }

        let bytes = iris_thumb_preview::io::read_media(Path::new(&thumbnail_entry.cache_file_path))
            .map_err(|error| {
                format!(
                    "failed to read cached thumbnail {}: {}",
                    thumbnail_entry.cache_file_path.display(),
                    error
                )
            })?;
        Ok(thumbnail_result_from_cached_bytes(
            &thumbnail_entry.cache_file_path,
            bytes,
            Some(thumbnail_entry.format),
        ))
    }

    /// Shared-cache lookup on the Tokio blocking pool.
    ///
    /// The synchronous lookup opens/stats the source, reads the cache file,
    /// and inspects/decodes image bytes (regular-file I/O, PNG chunk parsing,
    /// and image decode fallback), none of which yield to the async runtime.
    /// Running it here instead of inline keeps thumbnail bursts from occupying
    /// async workers serving unrelated work. `spawn_blocking` is pooled and
    /// bounded by the runtime, so no custom thread pool is created.
    ///
    /// Cancellation: a `spawn_blocking` task cannot be aborted mid-run. That
    /// matches the previous inline behavior, where cancellation was only
    /// observed at the explicit checkpoints around this lookup (the
    /// `cancelled()` select before it and the `is_cancelled()` check after
    /// generation): the blocking read still runs to completion while an abort
    /// only stops awaiting its result. A join error (panicked or otherwise
    /// lost blocking task) maps to a cache miss, so the request falls through
    /// to generation exactly as a miss did before.
    /// Single `spawn_blocking` offload for shared-cache lookups (test seam).
    ///
    /// Production [`Self::load_shared_thumbnail_blocking`] passes the real
    /// lookup as `op`; tests pass a gate-blocking probe through this same
    /// function, so replacing the `spawn_blocking` below with an inline call
    /// blocks async workers and fails the burst test. A join error maps to a
    /// cache miss, exactly as a miss did before.
    #[cfg(target_os = "linux")]
    async fn load_shared_thumbnail_blocking_with(
        op: impl FnOnce() -> Option<ThumbnailResult> + Send + 'static,
    ) -> Option<ThumbnailResult> {
        tokio::task::spawn_blocking(op).await.unwrap_or(None)
    }

    #[cfg(target_os = "linux")]
    async fn load_shared_thumbnail_blocking(
        path: &Path,
        hint: &ThumbnailHint,
    ) -> Option<ThumbnailResult> {
        let path = path.to_path_buf();
        let hint = hint.clone();
        Self::load_shared_thumbnail_blocking_with(move || Self::load_shared_thumbnail(&path, &hint))
            .await
    }

    /// Shared-cache publish on the Tokio blocking pool (best effort).
    ///
    /// Same blocking-pool rationale as
    /// [`Self::load_shared_thumbnail_blocking`]: the publish path re-stats
    /// the source, decodes and re-encodes the rendition, and writes/renames
    /// the cache file. The result (including a join error) is ignored, just
    /// as every publish failure was ignored before; a blocking task that
    /// outlives an abort still only writes the revision-guarded entry it
    /// already validated against `mtime`/`size`.
    /// Single `spawn_blocking` offload for shared-cache publishes (test seam).
    ///
    /// Production [`Self::store_shared_thumbnail_blocking`] passes the real
    /// publish as `op`; tests pass a gate-blocking probe through this same
    /// function, so replacing the `spawn_blocking` below with an inline call
    /// blocks async workers and fails the burst test. The `Option` carries the
    /// join result (`None` on join error); production ignores it because every
    /// publish failure was already best-effort.
    #[cfg(target_os = "linux")]
    async fn store_shared_thumbnail_blocking_with<R: Send + 'static>(
        op: impl FnOnce() -> R + Send + 'static,
    ) -> Option<R> {
        tokio::task::spawn_blocking(op).await.ok()
    }

    #[cfg(target_os = "linux")]
    async fn store_shared_thumbnail_blocking(
        path: &Path,
        max_dimension: u32,
        generated: &ThumbnailResult,
        mtime: SystemTime,
        size: u64,
    ) {
        let path = path.to_path_buf();
        let generated = generated.clone();
        let _ = Self::store_shared_thumbnail_blocking_with(move || {
            super::shared_thumbnail_cache::store_generated(
                &path,
                max_dimension,
                &generated,
                mtime,
                size,
            )
        })
        .await;
    }

    #[cfg(target_os = "linux")]
    fn load_shared_thumbnail(path: &Path, hint: &ThumbnailHint) -> Option<ThumbnailResult> {
        let bytes = super::shared_thumbnail_cache::load_verified(path, hint.max_dimension)?;
        // Probe against the shared entry path so the format fallback sees the
        // real `.png` extension rather than the source's.
        let cache_path =
            super::shared_thumbnail_cache::shared_thumbnail_path(path, hint.max_dimension)
                .unwrap_or_else(|| path.to_path_buf());
        thumbnail_result_from_cached_bytes(&cache_path, bytes, Some(ImageFormat::Png))
    }

    /// [`Self::load_shared_thumbnail`] with an explicit cache base directory.
    ///
    /// Same decode as production; the only difference is the `_in` lookup so
    /// tests need not mutate the process-wide `XDG_CACHE_HOME`. Used through
    /// [`Self::load_shared_thumbnail_blocking_with`] for fidelity assertions.
    #[cfg(target_os = "linux")]
    #[cfg_attr(not(test), allow(dead_code))]
    fn load_shared_thumbnail_in(
        base: &Path,
        source: &Path,
        max_dimension: u32,
    ) -> Option<ThumbnailResult> {
        let bytes = super::shared_thumbnail_cache::load_verified_in(base, source, max_dimension)?;
        // Probe against the shared entry path so the format fallback sees the
        // real `.png` extension rather than the source's.
        let cache_path =
            super::shared_thumbnail_cache::shared_thumbnail_path_in(base, source, max_dimension)
                .unwrap_or_else(|| source.to_path_buf());
        thumbnail_result_from_cached_bytes(&cache_path, bytes, Some(ImageFormat::Png))
    }

    fn load_session_thumbnail(
        cache: &SessionCache,
        cache_key: &str,
    ) -> Result<Option<ThumbnailResult>, String> {
        match cache.read(cache_key) {
            Ok(bytes) => {
                let result = thumbnail_result_from_cached_bytes(Path::new(""), bytes, None);
                if result.is_none() {
                    let _ = cache.remove(cache_key);
                }
                Ok(result)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn store_persistent_thumbnail(
        &self,
        object: &ObjectRef,
        hint: &ThumbnailHint,
        generated: &ThumbnailResult,
        source_metadata: &CachedObject,
    ) -> Result<(), String> {
        let Some(dir) = self.cache_dir("thumbnail-cache") else {
            return Ok(());
        };
        let cache_file_path =
            persistent_thumbnail_path(&dir, object, hint.max_dimension, &generated.format);

        if let Some(parent) = cache_file_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(&cache_file_path, &generated.data).map_err(|error| {
            format!(
                "failed to write cached thumbnail {}: {}",
                cache_file_path.display(),
                error
            )
        })?;

        let thumbnail_entry = ThumbnailEntry {
            backend_id: object.key.backend_id.0.clone(),
            stable_id: object.key.stable_id.0.clone(),
            dimension: hint.max_dimension,
            format: generated.format.clone(),
            cache_file_path: cache_file_path.clone(),
            byte_size: generated.data.len() as u64,
            generated_at: SystemTime::now(),
            source_size: source_metadata.size,
            source_mtime: source_metadata.mtime,
            source_etag: source_metadata.etag.clone(),
        };

        let previous_thumbnail_path = {
            let catalog = self.catalog();
            let previous = catalog
                .get_thumbnail(
                    &object.key.backend_id.0,
                    &object.key.stable_id.0,
                    hint.max_dimension,
                )
                .map_err(|error| error.to_string())?;
            catalog
                .upsert_object(source_metadata)
                .map_err(|error| error.to_string())?;
            catalog
                .upsert_thumbnail(&thumbnail_entry)
                .map_err(|error| error.to_string())?;
            let writes = self.thumbnail_cache_writes.fetch_add(1, Ordering::Relaxed);
            if writes == 0 || (writes + 1).is_multiple_of(THUMBNAIL_CACHE_MAINTENANCE_INTERVAL) {
                let _ = catalog.evict();
            }
            previous
                .map(|entry| entry.cache_file_path)
                .filter(|path| path != &cache_file_path)
        };

        if let Some(previous_thumbnail_path) = previous_thumbnail_path {
            let _ = std::fs::remove_file(previous_thumbnail_path);
        }

        Ok(())
    }

    fn should_encrypt_cache(&self, source_path: &Path, kind: VolumeKind) -> bool {
        match *self
            .cache_encryption_policy
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            CacheEncryptionPolicy::Never => false,
            CacheEncryptionPolicy::Always => true,
            CacheEncryptionPolicy::Auto => {
                kind == VolumeKind::Local && is_boot_volume_path(source_path)
            }
        }
    }
}

#[cfg(test)]
mod tests;
