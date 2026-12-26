use iris_core_domain::backend_adapter::BackendAdapter;
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::progress::ByteRange;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

/// Remote reads are fetched in windows of this size so nearby header reads share one request.
const WINDOW_BYTES: usize = 256 * 1024;
const MAX_CACHED_WINDOWS: usize = 8;
const REMOTE_READ_CHUNK_BYTES: usize = 64 * 1024;

pub trait BlockingBinaryReader {
    fn read_range(&self, offset: u64, len: usize) -> Option<Vec<u8>>;
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug)]
pub struct SourceFile {
    file: Mutex<File>,
    len: u64,
}

impl SourceFile {
    pub fn open(path: &Path) -> Option<Self> {
        let file = crate::io::open_media(path).ok()?;
        let len = file.metadata().ok()?.len();
        Some(Self {
            file: Mutex::new(file),
            len,
        })
    }

    pub(crate) fn into_file(self) -> File {
        self.file
            .into_inner()
            .unwrap_or_else(|error| error.into_inner())
    }
}

impl BlockingBinaryReader for SourceFile {
    fn read_range(&self, offset: u64, len: usize) -> Option<Vec<u8>> {
        if len == 0 {
            return Some(Vec::new());
        }
        if offset.checked_add(len as u64)? > self.len {
            return None;
        }
        let mut file = self.file.lock().unwrap_or_else(|error| error.into_inner());
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    fn len(&self) -> u64 {
        self.len
    }
}

/// Most recently used windows, keyed by start offset.
#[derive(Default)]
struct WindowCache {
    order: VecDeque<u64>,
    windows: HashMap<u64, Arc<[u8]>>,
}

impl WindowCache {
    fn get(&mut self, start: u64) -> Option<Arc<[u8]>> {
        let bytes = self.windows.get(&start)?.clone();
        self.touch(start);
        Some(bytes)
    }

    fn insert(&mut self, start: u64, bytes: Arc<[u8]>) {
        if self.windows.insert(start, bytes).is_none() && self.order.len() >= MAX_CACHED_WINDOWS {
            if let Some(oldest) = self.order.pop_front() {
                self.windows.remove(&oldest);
            }
        }
        self.touch(start);
    }

    fn touch(&mut self, start: u64) {
        self.order.retain(|entry| *entry != start);
        self.order.push_back(start);
    }
}

/// Blocking reads of a remote object through its backend, for parsers that run on a blocking
/// thread. Small reads go through a window cache; the first failure is kept for `take_error`.
pub struct RemoteWindowSource {
    backend: Arc<dyn BackendAdapter>,
    object: ObjectRef,
    len: u64,
    runtime_handle: tokio::runtime::Handle,
    cancel_token: CancellationToken,
    cache: Mutex<WindowCache>,
    first_error: Mutex<Option<io::Error>>,
}

impl RemoteWindowSource {
    pub fn new(
        backend: Arc<dyn BackendAdapter>,
        object: ObjectRef,
        len: u64,
        runtime_handle: tokio::runtime::Handle,
        cancel_token: CancellationToken,
    ) -> Self {
        Self {
            backend,
            object,
            len,
            runtime_handle,
            cancel_token,
            cache: Mutex::new(WindowCache::default()),
            first_error: Mutex::new(None),
        }
    }

    /// Run synchronous decoders off the executor. Dropping the caller stops
    /// pending backend reads even if the blocking task has already started.
    pub(crate) async fn decode<T: Send + 'static>(
        backend: Arc<dyn BackendAdapter>,
        object: &ObjectRef,
        len: u64,
        parent: &CancellationToken,
        decode: impl FnOnce(Arc<Self>, CancellationToken) -> T + Send + 'static,
    ) -> Result<T, BackendError> {
        let token = parent.child_token();
        let _cancel = token.clone().drop_guard();
        let source = Arc::new(Self::new(
            backend,
            object.clone(),
            len,
            tokio::runtime::Handle::current(),
            token.clone(),
        ));
        tokio::task::spawn_blocking(move || {
            let check = || {
                ensure_not_cancelled(&token, &source.object.display_path)
                    .map_err(|error| BackendError::Internal(Box::new(error)))
            };
            check()?;
            let output = decode(source.clone(), token.clone());
            // A decoder may mask a callback failure despite returning a value.
            if let Some(error) = source.take_error() {
                return Err(error);
            }
            check()?;
            Ok(output)
        })
        .await
        .map_err(|error| BackendError::Internal(Box::new(io::Error::other(error))))?
    }

    /// The first read failure, if any.
    pub fn take_error(&self) -> Option<BackendError> {
        self.first_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .map(|error| BackendError::Internal(Box::new(error)))
    }

    pub fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.record_error(self.read_unrecorded(offset, len))
    }

    fn record_error<T>(&self, result: io::Result<T>) -> io::Result<T> {
        if let Err(error) = &result {
            let mut slot = self
                .first_error
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if slot.is_none() {
                *slot = Some(io::Error::new(error.kind(), error.to_string()));
            }
        }
        result
    }

    fn read_unrecorded(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        offset
            .checked_add(len as u64)
            .filter(|end| *end <= self.len)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "range exceeds source bounds for {}: {offset}+{len} > {}",
                        self.object.display_path, self.len
                    ),
                )
            })?;
        if len > WINDOW_BYTES {
            return self.fetch(offset, len);
        }

        let mut data = vec![0; len];
        self.read_windowed(offset, &mut data)?;
        Ok(data)
    }

    fn read_windowed(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        read_windows(
            &self.cache,
            self.len,
            offset,
            buf,
            |start, len| self.fetch(start, len),
            || ensure_not_cancelled(&self.cancel_token, &self.object.display_path),
        )
    }

    /// A worker chooses only the aligned offset, never the object or byte count.
    pub async fn fetch_window(&self, offset: u64) -> io::Result<Vec<u8>> {
        if offset >= self.len || !offset.is_multiple_of(WINDOW_BYTES as u64) {
            return Err(io::Error::other("invalid media window"));
        }
        let len = (self.len - offset).min(WINDOW_BYTES as u64) as usize;
        self.record_error(self.fetch_async(offset, len).await)
    }

    fn fetch(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.runtime_handle.block_on(self.fetch_async(offset, len))
    }

    async fn fetch_async(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let path = &self.object.display_path;
        let fetch = async {
            let handle = self
                .backend
                .read(
                    &self.object,
                    Some(ByteRange {
                        offset,
                        length: Some(len as u64),
                    }),
                )
                .await
                .map_err(|error| io::Error::other(error.to_string()))?;
            if !handle
                .content_range
                .as_ref()
                .is_some_and(|range| range.offset == offset && range.length == Some(len as u64))
                || handle
                    .content_length
                    .is_some_and(|length| length != len as u64)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "backend returned an unexpected range",
                ));
            }
            let mut reader = handle.stream;
            let mut buf = Vec::with_capacity(len);
            let mut chunk = vec![0u8; REMOTE_READ_CHUNK_BYTES.min(len.max(1))];
            while buf.len() < len {
                ensure_not_cancelled(&self.cancel_token, path)?;
                let read_len = chunk.len().min(len - buf.len());
                let bytes_read = reader.read(&mut chunk[..read_len]).await?;
                if bytes_read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!(
                            "short range read for {path}: requested {len}, got {}",
                            buf.len()
                        ),
                    ));
                }
                buf.extend_from_slice(&chunk[..bytes_read]);
            }
            Ok(buf)
        };
        tokio::select! {
            biased;
            _ = self.cancel_token.cancelled() => Err(cancellation_error(path)),
            result = fetch => result,
        }
    }
}

impl BlockingBinaryReader for RemoteWindowSource {
    fn read_range(&self, offset: u64, len: usize) -> Option<Vec<u8>> {
        self.read(offset, len).ok()
    }

    fn len(&self) -> u64 {
        self.len
    }
}

fn cancellation_error(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        format!("remote range read canceled for {path}"),
    )
}

fn ensure_not_cancelled(cancel_token: &CancellationToken, path: &str) -> io::Result<()> {
    if cancel_token.is_cancelled() {
        Err(cancellation_error(path))
    } else {
        Ok(())
    }
}

fn read_windows(
    cache: &Mutex<WindowCache>,
    len: u64,
    mut offset: u64,
    mut buf: &mut [u8],
    fetch: impl Fn(u64, usize) -> io::Result<Vec<u8>>,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    while !buf.is_empty() {
        check()?;
        let start = (offset % WINDOW_BYTES as u64) as usize;
        let base = offset - start as u64;
        let cached = cache.lock().unwrap_or_else(|e| e.into_inner()).get(base);
        let window = match cached {
            Some(bytes) => bytes,
            None => {
                let count = (len - base).min(WINDOW_BYTES as u64) as usize;
                let bytes = Arc::<[u8]>::from(fetch(base, count)?);
                if bytes.len() != count {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(base, bytes.clone());
                bytes
            }
        };
        let count = buf.len().min(window.len() - start);
        buf[..count].copy_from_slice(&window[start..start + count]);
        buf = &mut buf[count..];
        offset += count as u64;
    }
    Ok(())
}

type ReadAt = dyn Fn(u64, &mut [u8]) -> io::Result<()> + Send + Sync;

/// `Read + Seek` over a remote source, for decoders that expect a file.
pub struct RemoteRangeReader {
    read_at: Box<ReadAt>,
    len: u64,
    position: u64,
}

impl RemoteRangeReader {
    pub fn new(source: Arc<RemoteWindowSource>) -> Self {
        Self {
            len: source.len,
            position: 0,
            read_at: Box::new(move |offset, buf| {
                source.record_error(source.read_windowed(offset, buf))
            }),
        }
    }

    pub fn from_windows(
        len: u64,
        fetch: impl Fn(u64, usize) -> io::Result<Vec<u8>> + Send + Sync + 'static,
    ) -> Self {
        let cache = Mutex::default();
        Self {
            len,
            position: 0,
            read_at: Box::new(move |offset, buf| {
                read_windows(&cache, len, offset, buf, &fetch, || Ok(()))
            }),
        }
    }
}

impl Read for RemoteRangeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.position >= self.len {
            return Ok(0);
        }
        let available = (self.len - self.position).min(buf.len() as u64) as usize;
        // PDFium's callback issues a single Read, not read_exact. Fill the requested buffer
        // across windows rather than returning a short read or issuing one oversized request.
        (self.read_at)(self.position, &mut buf[..available]).map_err(|error| {
            // read_exact retries Interrupted forever. Preserve cancellation in
            // take_error(), but signal a terminal read failure to the decoder.
            if error.kind() == io::ErrorKind::Interrupted {
                io::Error::other(error)
            } else {
                error
            }
        })?;
        self.position += available as u64;
        Ok(available)
    }
}

impl Seek for RemoteRangeReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let (base, delta) = match pos {
            SeekFrom::Start(position) => {
                self.position = position;
                return Ok(position);
            }
            SeekFrom::Current(delta) => (self.position, delta),
            SeekFrom::End(delta) => (self.len, delta),
        };
        self.position = base.checked_add_signed(delta).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot seek before the start of the stream",
            )
        })?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::{object, MemoryBackend};

    #[tokio::test]
    async fn remote_reader_fills_large_reads_using_bounded_windows() {
        let mut backend = MemoryBackend {
            bytes: vec![0; 4 * WINDOW_BYTES],
            ..MemoryBackend::default()
        };
        backend.bytes[WINDOW_BYTES..2 * WINDOW_BYTES].fill(1);
        backend.bytes[2 * WINDOW_BYTES..3 * WINDOW_BYTES].fill(2);
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let backend = Arc::new(backend);
            let source = Arc::new(RemoteWindowSource::new(
                backend.clone(),
                object("sample.pdf"),
                backend.bytes.len() as u64,
                runtime,
                CancellationToken::new(),
            ));
            let mut reader = RemoteRangeReader::new(source);
            let mut buf = vec![0; WINDOW_BYTES + 1];
            reader.seek(SeekFrom::Start(WINDOW_BYTES as u64)).unwrap();
            assert_eq!(reader.read(&mut buf).unwrap(), buf.len());
            assert!(buf[..WINDOW_BYTES].iter().all(|&byte| byte == 1));
            assert_eq!(buf[WINDOW_BYTES], 2);
            let reads = backend.reads.lock().unwrap();
            assert_eq!(reads.len(), 2);
            for (i, range) in reads.iter().enumerate() {
                let range = range.as_ref().expect("expected bounded range");
                assert_eq!(range.offset, ((i + 1) * WINDOW_BYTES) as u64);
                assert_eq!(range.length, Some(WINDOW_BYTES as u64));
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn remote_reader_records_backend_failures_and_pending_read_cancellation() {
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let object = object("sample.pdf");
            for (kind, message) in [
                (io::ErrorKind::Other, "injected range error"),
                (io::ErrorKind::Interrupted, "remote range read canceled"),
            ] {
                let token = CancellationToken::new();
                let backend = MemoryBackend {
                    range_read_error: (kind == io::ErrorKind::Other).then_some(message),
                    cancel_range_read: (kind == io::ErrorKind::Interrupted).then(|| token.clone()),
                    ..MemoryBackend::default()
                };
                let source = Arc::new(RemoteWindowSource::new(
                    Arc::new(backend),
                    object.clone(),
                    1,
                    runtime.clone(),
                    token,
                ));
                let error = RemoteRangeReader::new(source.clone())
                    .read(&mut [0])
                    .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::Other);
                assert!(error.to_string().contains(message));
                assert!(
                    matches!(source.take_error(), Some(BackendError::Internal(recorded))
                    if recorded.downcast_ref::<io::Error>().unwrap().kind() == kind
                        && recorded.to_string() == error.to_string())
                );
            }
        })
        .await
        .unwrap();
    }
}
