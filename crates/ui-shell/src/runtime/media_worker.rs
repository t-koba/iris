//! One local PDF/video operation per child. This contains native crashes, not
//! filesystem access: the child runs with the user's normal permissions.
use super::thumbnail_bridge::ThumbnailGenerationError as Error;
use iris_core_domain::types::thumbnail::{ImageFormat, ThumbnailResult, ThumbnailSource};
use iris_thumb_preview::{pdf, video};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const MODE: &str = "--iris-media-worker";

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) enum Media {
    Pdf,
    Video,
}

// A JSON request over stdin keeps filenames out of process listings. The
// response is one JSON metadata line (pages or seconds) and optionally JPEG.
pub fn run_media_worker() -> bool {
    if std::env::args_os().nth(1).as_deref() != Some(MODE.as_ref()) {
        return false;
    }
    if serve().is_err() {
        std::process::exit(1);
    }
    true
}

fn serve() -> io::Result<()> {
    let (media, path, dimension): (Media, String, Option<u32>) =
        serde_json::from_reader(io::stdin().lock())?;
    let path = Path::new(&path);
    let mut output = io::stdout().lock();
    let (value, data) = match dimension {
        Some(size) => {
            let image = match media {
                Media::Pdf => pdf::extract_pdf_thumbnail(path, size),
                Media::Video => video::extract_video_thumbnail(path, size),
            };
            let Some(image) = image else { return Ok(()) };
            (
                image.duration_secs.or(image.page_count.map(u64::from)),
                image.data,
            )
        }
        None => (
            match media {
                Media::Pdf => pdf::pdf_page_count(path).map(u64::from),
                Media::Video => video::extract_video_duration(path, &CancellationToken::new()),
            },
            Vec::new(),
        ),
    };
    serde_json::to_writer(&mut output, &value)?;
    output.write_all(b"\n")?;
    output.write_all(&data)?;
    output.flush()
}

// Shared by metadata and thumbnail requests for this runtime only. Don't
// retry a crashing decoder on every visit, but forget a replaced revision.
#[derive(Default)]
pub(super) struct MediaWorkers {
    failures: Mutex<HashMap<PathBuf, (u64, SystemTime)>>,
}

impl MediaWorkers {
    // Called only on the blocking pool, after hydration and cache checks.
    fn request(
        &self,
        media: Media,
        path: &Path,
        size: Option<u32>,
        cancel: &CancellationToken,
    ) -> Result<(Option<u64>, Vec<u8>), Error> {
        let revision = path
            .metadata()
            .ok()
            .and_then(|m| Some((m.len(), m.modified().ok()?)));
        if let Some(stamp) = revision {
            let mut failed = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            if failed.get(path) == Some(&stamp) {
                return Err(Error::Failed("previous media worker failure".into()));
            }
            failed.remove(path);
        }
        let remember = || {
            if let Some(stamp) = revision {
                self.failures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(path.to_owned(), stamp);
            }
        };
        let timeout = std::env::var("IRIS_MEDIA_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(30);
        let run = async {
            let request = serde_json::to_vec(&(media, path, size))?;
            let mut child = tokio::process::Command::new(std::env::current_exe()?)
                .arg(MODE)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            child.stdin.take().unwrap().write_all(&request).await?;
            // Allow a raw RGBA frame plus JPEG tables/header. Never trust a
            // length supplied by the child, or wait on it with a full pipe.
            let edge = u64::from(size.unwrap_or_default());
            let limit = edge
                .saturating_mul(edge)
                .saturating_mul(4)
                .saturating_add(65536);
            let mut bytes = Vec::new();
            child
                .stdout
                .take()
                .unwrap()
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
                    result.map_err(|_| { remember(); Error::Failed("media worker timed out".into()) })?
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
        self.request(media, path, None, cancel).ok()?.0
    }

    pub(super) fn thumbnail(
        &self,
        media: Media,
        path: &Path,
        size: u32,
        cancel: &CancellationToken,
    ) -> Result<ThumbnailResult, Error> {
        let (value, data) = self.request(media, path, Some(size), cancel)?;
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
