use super::media_worker::Media;
use super::*;
use futures_util::FutureExt;
use iris_core_domain::media::MediaFormat;
use iris_core_domain::types::error::BackendError;
use iris_thumb_preview::pipeline::SourceSize;
use std::fmt;
use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use tokio_util::sync::CancellationToken;

use cache::{
    persistent_thumbnail_is_current, thumbnail_result_from_cached_bytes,
    thumbnail_session_cache_key,
};

mod cache;

enum ThumbnailCache {
    Session(String),
    Persistent(CachedObject),
}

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
    // A disconnected share can leave a readable local path behind. Check
    // before even a cache lookup: the key belongs to the original backend.
    fn preview_backend(
        &self,
        object: &ObjectRef,
    ) -> Result<ResolvedBackend, ThumbnailGenerationError> {
        object
            .ensure_operable()
            .map_err(ThumbnailGenerationError::from_backend_error)?;
        let resolved = self.resolve_backend(Path::new(&object.display_path));
        if resolved.backend_id != object.key.backend_id {
            return Err(ThumbnailGenerationError::Failed(
                "Preview location changed".into(),
            ));
        }
        Ok(resolved)
    }

    pub fn set_direct_thumbnail_limits(&self, limits: DirectThumbnailLimits) {
        *self
            .direct_thumbnail
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = limits;
    }

    #[tracing::instrument(
        skip(self, hint, cancel_token),
        fields(path = %object.display_path, max_dimension = hint.max_dimension)
    )]
    pub async fn generate_thumbnail(
        self: &Arc<Self>,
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
        self: &Arc<Self>,
        object: &ObjectRef,
        hint: &ThumbnailHint,
        content_type: Option<&str>,
        cancel_token: &CancellationToken,
    ) -> Result<ThumbnailResult, ThumbnailGenerationError> {
        let resolved = self.preview_backend(object)?;
        let path = Path::new(&object.display_path);
        let (source_metadata, source_size) = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => return Err(ThumbnailGenerationError::Canceled),
            result = self.load_source_metadata(object, &resolved, content_type) => result
                .map(|(metadata, size)| (Some(metadata), size))
                .unwrap_or((None, SourceSize::Unavailable)),
        };
        let dimension = hint.max_dimension;
        let mut cache = None;
        if let Some(metadata) = source_metadata {
            let runtime = Arc::clone(self);
            let kind = resolved.kind;
            // Even the automatic encryption policy can require filesystem I/O.
            let lookup = tokio::task::spawn_blocking(move || {
                if runtime.should_encrypt_cache(Path::new(&metadata.display_path), kind) {
                    let session = runtime.session_cache.as_ref()?;
                    let key = thumbnail_session_cache_key(dimension, &metadata);
                    let hit = session.read(&key).ok().and_then(|bytes| {
                        let result = thumbnail_result_from_cached_bytes(Path::new(""), bytes, None);
                        if result.is_none() {
                            let _ = session.remove(&key);
                        }
                        result
                    });
                    Some((hit, ThumbnailCache::Session(key)))
                } else {
                    let hit = runtime.load_persistent_thumbnail(dimension, &metadata);
                    Some((hit, ThumbnailCache::Persistent(metadata)))
                }
            })
            .await;
            if let Ok(Some((hit, target))) = lookup {
                if let Some(hit) = hit {
                    return Ok(hit);
                }
                cache = Some(target);
            }
        }

        // Keep synchronous local filesystem checks and decodes off async workers.
        // Hydration-risk sources are rejected before even the local existence
        // check: Windows/macOS use placeholder flags, while Linux requires a
        // recognized local or network filesystem before automatic content reads.
        #[cfg(target_os = "linux")]
        let shared_base = self.shared_thumbnail_base.as_ref().filter(|_| {
            resolved.kind == VolumeKind::Local
                && matches!(cache, Some(ThumbnailCache::Persistent(_)))
        });
        let local_generated = if resolved.kind == VolumeKind::Local {
            let path = path.to_path_buf();
            let hint = hint.clone();
            let content_type = content_type.map(str::to_owned);
            let cancel_token = cancel_token.clone();
            #[cfg(target_os = "linux")]
            let shared_base = shared_base.cloned();
            let workers = self.media_workers.clone();
            tokio::task::spawn_blocking(move || {
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                if !local_source_may_be_opened(&path, local_source_may_hydrate) {
                    return Err(ThumbnailGenerationError::Unsupported(
                        "cloud-backed or non-local filesystem",
                    ));
                }
                // Even a shared hit opens the source to verify read access.
                // Keep that lookup behind the same guard as generation.
                #[cfg(target_os = "linux")]
                if let Some(base) = shared_base {
                    if let Some(hit) = Self::load_shared_thumbnail(&base, &path, &hint) {
                        return Ok(Some(hit));
                    }
                }
                if !path.exists() {
                    return Ok(None);
                }
                let media = match iris_thumb_preview::pipeline::classify_for_local_path(
                    &path,
                    content_type.as_deref(),
                ) {
                    Some(MediaFormat::Video)
                        if iris_thumb_preview::video::supports_video_thumbnails() =>
                    {
                        Some(Media::Video)
                    }
                    Some(MediaFormat::Pdf)
                        if iris_thumb_preview::pdf::supports_pdf_thumbnails() =>
                    {
                        Some(Media::Pdf)
                    }
                    _ => None,
                };
                if let Some(media) = media {
                    return workers
                        .thumbnail(media, &path, hint.max_dimension, &cancel_token)
                        .map(Some);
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
            .map_err(|error| ThumbnailGenerationError::Failed(error.to_string()))??
        } else {
            None
        };

        let generated = if let Some(generated) = local_generated {
            if matches!(generated.source, ThumbnailSource::Cached) {
                return Ok(generated);
            }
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
        let Some(target) = cache else {
            return Ok(generated);
        };
        // Cache failures (including a lost blocking task) must not discard a
        // usable preview. Share the buffer until the writer has finished.
        let generated = Arc::new(generated);
        let thumbnail = Arc::clone(&generated);
        let runtime = Arc::clone(self);
        #[cfg(target_os = "linux")]
        let shared_base = shared_base.cloned();
        let _ = tokio::task::spawn_blocking(move || match target {
            ThumbnailCache::Session(key) => {
                if let Some(session) = &runtime.session_cache {
                    let _ = session.put(&key, &thumbnail.data);
                }
            }
            ThumbnailCache::Persistent(metadata) => {
                let _ = runtime.store_persistent_thumbnail(dimension, &thumbnail, &metadata);
                #[cfg(target_os = "linux")]
                if let (Some(base), Some(mtime), Some(size)) =
                    (shared_base, metadata.mtime, metadata.size)
                {
                    super::shared_thumbnail_cache::store_generated_in(
                        &base,
                        Path::new(&metadata.display_path),
                        dimension,
                        &thumbnail,
                        mtime,
                        size,
                    );
                }
            }
        })
        .await;
        Ok(Arc::unwrap_or_clone(generated))
    }

    pub async fn read_object_prefix(&self, object: &ObjectRef, max_len: usize) -> Option<Vec<u8>> {
        let path = Path::new(&object.display_path);
        let resolved = self.preview_backend(object).ok()?;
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
        let path = Path::new(&object.display_path);
        let resolved = self.preview_backend(object).ok()?;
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
        let path = Path::new(&object.display_path);
        if !local_video_duration_probe_supported_for(path) {
            return None;
        }
        let resolved = self.preview_backend(object).ok()?;
        if resolved.kind == VolumeKind::Local {
            let workers = self.media_workers.clone();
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
                workers.metadata(Media::Video, path, &token)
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
        let path = Path::new(&object.display_path);
        if !local_pdf_page_count_probe_supported_for(path) {
            return None;
        }
        let resolved = self.preview_backend(object).ok()?;
        if resolved.kind == VolumeKind::Local {
            let workers = self.media_workers.clone();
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
                    workers.metadata(Media::Pdf, path, &token)?.try_into().ok()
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

        if let Some(cached) = self
            .cached_remote_source_metadata(object, content_type)
            .await
        {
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

    async fn cached_remote_source_metadata(
        &self,
        object: &ObjectRef,
        content_type: Option<&str>,
    ) -> Option<CachedObject> {
        let catalog = Arc::clone(&self.catalog);
        let key = object.key.clone();
        let mut cached = tokio::task::spawn_blocking(move || {
            catalog
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_object(&key.backend_id.0, &key.stable_id.0)
                .ok()
                .flatten()
        })
        .await
        .ok()??;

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
        dimension: u32,
        metadata: &CachedObject,
    ) -> Option<ThumbnailResult> {
        let entry = self
            .catalog()
            .get_thumbnail(&metadata.backend_id, &metadata.stable_id, dimension)
            .ok()??;
        if !persistent_thumbnail_is_current(&entry, metadata) {
            return None;
        }
        let bytes = iris_thumb_preview::io::read_media(&entry.cache_file_path).ok()?;
        if bytes.len() as u64 != entry.byte_size {
            return None;
        }
        thumbnail_result_from_cached_bytes(&entry.cache_file_path, bytes, Some(entry.format))
    }

    #[cfg(target_os = "linux")]
    fn load_shared_thumbnail(
        base: &Path,
        path: &Path,
        hint: &ThumbnailHint,
    ) -> Option<ThumbnailResult> {
        let bytes =
            super::shared_thumbnail_cache::load_verified_in(base, path, hint.max_dimension)?;
        thumbnail_result_from_cached_bytes(path, bytes, Some(ImageFormat::Png))
    }

    fn store_persistent_thumbnail(
        &self,
        dimension: u32,
        generated: &ThumbnailResult,
        source_metadata: &CachedObject,
    ) -> Option<()> {
        use std::io::Write;
        let dir = self.cache_dir("thumbnail-cache")?;
        std::fs::create_dir_all(&dir).ok()?;
        // Each revision owns its bytes. Publish the new path only after the
        // complete write; dropping the temporary path rolls back a failed insert.
        let mut file = tempfile::NamedTempFile::new_in(&dir).ok()?;
        file.write_all(&generated.data).ok()?;
        let path = file.into_temp_path();
        path.to_str()?;
        let thumbnail_entry = ThumbnailEntry {
            backend_id: source_metadata.backend_id.clone(),
            stable_id: source_metadata.stable_id.clone(),
            dimension,
            format: generated.format.clone(),
            cache_file_path: path.to_path_buf(),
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
                    &source_metadata.backend_id,
                    &source_metadata.stable_id,
                    dimension,
                )
                .ok()?;
            catalog.upsert_object(source_metadata).ok()?;
            let published = path.keep().ok()?;
            if catalog.upsert_thumbnail(&thumbnail_entry).is_err() {
                let _ = std::fs::remove_file(published);
                return None;
            }
            let writes = self.thumbnail_cache_writes.fetch_add(1, Ordering::Relaxed);
            if writes == 0 || (writes + 1).is_multiple_of(THUMBNAIL_CACHE_MAINTENANCE_INTERVAL) {
                let _ = catalog.evict();
            }
            previous
                .map(|entry| entry.cache_file_path)
                .filter(|path| path.parent() == Some(dir.as_path()) && path != &published)
        };

        if let Some(previous_thumbnail_path) = previous_thumbnail_path {
            let _ = std::fs::remove_file(previous_thumbnail_path);
        }

        Some(())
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
