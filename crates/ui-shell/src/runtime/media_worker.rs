//! One native decoder operation per child. This contains native crashes, not
//! filesystem access: the child runs with the user's normal permissions.
use super::thumbnail_bridge::ThumbnailGenerationError as Error;
use iris_core_domain::media::MediaFormat;
use iris_core_domain::types::object::ObjectKey;
use iris_core_domain::types::thumbnail::{ImageFormat, ThumbnailResult, ThumbnailSource};
use iris_thumb_preview::{
    io::binary_reader::{BlockingBinaryReader, RemoteRangeReader},
    pipeline::{self, MediaInput},
};
use iris_thumb_preview::{pdf, video};
use pipeline::Revision;
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const MODE: &str = "--iris-media-worker";

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) enum Media {
    Pdf,
    Video,
    Still,
}

// A JSON request over stdin keeps filenames out of process listings. The
// response is one JSON metadata line (pages or seconds) and optionally JPEG.
pub fn run_media_worker() -> bool {
    if std::env::args_os().nth(1).as_deref() != Some(MODE.as_ref()) {
        pipeline::install_media_decoder(decode_media);
        return false;
    }
    if serve().is_err() {
        std::process::exit(1);
    }
    true
}

fn window(offset: u64, count: usize) -> io::Result<Vec<u8>> {
    let mut out = io::stdout().lock();
    out.write_all(b"R")?;
    out.write_all(&offset.to_be_bytes())?;
    out.flush()?;
    let mut data = vec![0; count];
    io::stdin().read_exact(&mut data)?;
    Ok(data)
}

fn serve() -> io::Result<()> {
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    let (media, path, dimension, len): (Media, String, Option<u32>, Option<u64>) =
        serde_json::from_str(&line)?;
    let path = Path::new(&path);
    let token = CancellationToken::new();
    let (value, image) = if let Some(len) = len {
        let kind = match media {
            Media::Still => return Err(io::ErrorKind::InvalidInput.into()),
            Media::Pdf => MediaFormat::Pdf,
            Media::Video => MediaFormat::Video,
        };
        pipeline::decode_media_reader(
            kind,
            path,
            dimension,
            token,
            RemoteRangeReader::from_windows(len, window),
        )
    } else {
        match (media, dimension) {
            (Media::Still, Some(size)) => (
                None,
                iris_thumb_preview::image_generic::decode_native_still(path, size),
            ),
            (Media::Still, None) => return Err(io::ErrorKind::InvalidInput.into()),
            (Media::Pdf, Some(size)) => (None, pdf::extract_pdf_thumbnail(path, size)),
            (Media::Video, Some(size)) => (None, video::extract_video_thumbnail(path, size)),
            (Media::Pdf, None) => (pdf::pdf_page_count(path).map(u64::from), None),
            (Media::Video, None) => (video::extract_video_duration(path, &token), None),
        }
    };
    let (value, data) = match image {
        Some(image) => (
            match media {
                Media::Still => Some(u64::from(matches!(
                    image.source,
                    ThumbnailSource::FullDecode
                ))),
                _ => image.duration_secs.or(image.page_count.map(u64::from)),
            },
            image.data,
        ),
        None => (value, Vec::new()),
    };
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &value)?;
    output.write_all(b"\n")?;
    output.write_all(&data)?;
    output.flush()
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum FileKey {
    Local(PathBuf),
    Remote(ObjectKey),
}

// Shared by metadata and thumbnail requests for this session. Don't
// retry a crashing decoder on every visit, but forget a replaced revision.
#[derive(Default)]
pub(super) struct MediaWorkers {
    failures: Mutex<HashMap<FileKey, (u64, Revision)>>,
}

pub(super) static WORKERS: std::sync::LazyLock<MediaWorkers> =
    std::sync::LazyLock::new(MediaWorkers::default);

impl MediaWorkers {
    // Called only on the blocking pool, after hydration and cache checks.
    fn request(
        &self,
        media: Media,
        path: &Path,
        size: Option<u32>,
        cancel: &CancellationToken,
        input: MediaInput<'_>,
    ) -> Result<(Option<u64>, Vec<u8>), Error> {
        let (source, revision) = match input {
            MediaInput::Ranges(source, key, stamp) => {
                let known =
                    stamp.mtime.is_some() || stamp.etag.as_ref().is_some_and(|tag| !tag.is_empty());
                (
                    Some(source),
                    known.then(|| (FileKey::Remote(key.clone()), (source.len(), stamp))),
                )
            }
            MediaInput::Local => {
                let local = path.metadata().ok().and_then(|m| {
                    let stamp = Revision {
                        mtime: Some(m.modified().ok()?),
                        etag: None,
                    };
                    Some((FileKey::Local(path.to_owned()), (m.len(), stamp)))
                });
                (None, local)
            }
            MediaInput::Temporary => (None, None),
        };
        if let Some((key, stamp)) = &revision {
            let mut failed = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            if failed.get(key) == Some(stamp) {
                return Err(Error::Failed("previous media worker failure".into()));
            }
            failed.remove(key);
        }
        let remember = || {
            if let Some((key, stamp)) = &revision {
                self.failures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key.clone(), stamp.clone());
            }
        };
        let timeout = std::env::var("IRIS_MEDIA_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(30);
        let run = async {
            let mut request =
                serde_json::to_vec(&(media, path, size, source.map(BlockingBinaryReader::len)))?;
            request.push(b'\n');
            let mut child = tokio::process::Command::new(std::env::current_exe()?)
                .arg(MODE)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            let (Some(mut input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
                return Err(io::Error::other("media worker pipes unavailable"));
            };
            let mut output = tokio::io::BufReader::new(output);
            input.write_all(&request).await?;
            // A range message is R and a big-endian offset. JSON metadata
            // begins with a digit or null, so it ends the request stream.
            if let Some(source) = source {
                use tokio::io::AsyncBufReadExt;
                while output.fill_buf().await?.first() == Some(&b'R') {
                    output.consume(1);
                    let offset = output.read_u64().await?;
                    let data = source.fetch_window(offset).await?;
                    input.write_all(&data).await?;
                }
            }
            drop(input);
            // Allow a raw RGBA frame plus JPEG tables/header. Never trust a
            // length supplied by the child, or wait on it with a full pipe.
            let edge = u64::from(size.unwrap_or_default());
            let limit = edge
                .saturating_mul(edge)
                .saturating_mul(4)
                .saturating_add(65536);
            let mut bytes = Vec::new();
            output
                .take(limit.saturating_add(1))
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() as u64 > limit || !child.wait().await?.success() {
                remember();
                return Err(io::Error::other("media worker failed"));
            }
            let end = bytes
                .iter()
                .position(|b| *b == b'\n')
                .ok_or_else(|| io::Error::other("no media preview"))?;
            let value = serde_json::from_slice(&bytes[..end])?;
            bytes.drain(..=end);
            Ok((value, bytes))
        };
        tokio::runtime::Handle::current().block_on(async {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(Error::Canceled),
                result = tokio::time::timeout(Duration::from_secs(timeout.into()), run) => {
                    result.map_err(|_| {
                        // A slow backend can exhaust the deadline without a decoder hang.
                        if source.is_none() { remember(); }
                        Error::Failed("media worker timed out".into())
                    })?
                        .map_err(|error| Error::Failed(error.to_string()))
                }
            }
        })
    }

    pub(super) fn metadata(
        &self,
        media: Media,
        path: &Path,
        cancel: &CancellationToken,
    ) -> Option<u64> {
        self.request(media, path, None, cancel, MediaInput::Local)
            .ok()?
            .0
    }

    fn frame(
        media: Media,
        size: u32,
        value: Option<u64>,
        data: Vec<u8>,
    ) -> Result<ThumbnailResult, Error> {
        let (width, height) =
            image::ImageReader::with_format(io::Cursor::new(&data), image::ImageFormat::Jpeg)
                .into_dimensions()
                .map_err(|_| Error::Failed("invalid worker JPEG".into()))?;
        if width.max(height) > size || width.min(height) == 0 {
            return Err(Error::Failed("invalid worker dimensions".into()));
        }
        let (source, page_count, duration_secs) = match media {
            Media::Pdf => (
                ThumbnailSource::FullDecode,
                value.and_then(|n| n.try_into().ok()),
                None,
            ),
            Media::Still if value == Some(1) => (ThumbnailSource::FullDecode, None, None),
            Media::Still => (ThumbnailSource::PartialDecode, None, None),
            Media::Video => (ThumbnailSource::PartialDecode, None, value),
        };
        Ok(ThumbnailResult {
            data,
            format: ImageFormat::Jpeg,
            width,
            height,
            source,
            page_count,
            duration_secs,
        })
    }
}

fn decode_media(
    kind: MediaFormat,
    path: &Path,
    size: Option<u32>,
    cancel: &CancellationToken,
    input: MediaInput<'_>,
) -> pipeline::MediaResult {
    let media = match kind {
        MediaFormat::Image => Media::Still,
        MediaFormat::Video => Media::Video,
        MediaFormat::Pdf => Media::Pdf,
        _ => return (None, None),
    };
    let Ok((value, data)) = WORKERS.request(media, path, size, cancel, input) else {
        return (None, None);
    };
    (
        value,
        size.and_then(|edge| MediaWorkers::frame(media, edge, value, data).ok()),
    )
}
