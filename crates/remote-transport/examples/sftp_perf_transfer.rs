//! Round-trip fixtures through an SSH server sharing the mounted stage directory.
use blake3::Hasher;
use iris_core_domain::types::read_handle::{file_buffer_capacity, ReadHandle, StageReadback};
use iris_remote_transport::{
    SftpClient, SftpConnectionOptions, SshAuthKind, StageUpload, StageUploadEvent, StageUploadTrace,
};
use std::{
    env,
    path::Path,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, ReadBuf};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let [port, fixture, mount, output]: [String; 4] = env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "expected port, fixture, mount and output")?;
    let fixture = Path::new(&fixture);
    let mount = Path::new(&mount);
    let output = Path::new(&output);
    let target = mount.join(output.file_name().ok_or("invalid output")?);
    // Only remove disposable copies created by this process. Keep both
    // round trips for independent byte comparisons by the caller.
    let local = tempfile::tempdir_in(output.parent().ok_or("missing parent")?)?;
    let remote_dir = tempfile::tempdir_in(mount)?;
    let moved = output.with_extension("moved");
    let comparing = env::var_os("IRIS_PERF_SFTP_BASELINE").is_some_and(|path| !path.is_empty());
    let mut files = Vec::new();
    let mut moves = Vec::new();
    let mut add =
        |source: std::path::PathBuf, target, destination, returned| -> std::io::Result<()> {
            let name = files.len().to_string();
            let copy = local.path().join(&name);
            std::fs::copy(&source, &copy)?;
            // Don't charge setup writeback to the first stage challenge.
            if comparing {
                std::fs::File::open(&copy)?.sync_all()?;
            }
            moves.push((copy, remote_dir.path().join(name), returned));
            files.push((source, target, destination));
            Ok(())
        };
    if fixture.is_dir() {
        std::fs::create_dir(output)?;
        std::fs::create_dir(&moved)?;
        std::fs::create_dir(&target)?;
        for entry in std::fs::read_dir(fixture)? {
            let entry = entry?;
            let name = entry.file_name();
            add(
                entry.path(),
                target.join(&name),
                output.join(&name),
                moved.join(name),
            )?;
        }
    } else {
        add(fixture.to_owned(), target, output.to_owned(), moved)?;
    }
    let options = SftpConnectionOptions {
        setup_timeout: SftpConnectionOptions::DEFAULT_SETUP_TIMEOUT,
        host: "127.0.0.1".into(),
        port: port.parse()?,
        username: env::var("IRIS_FIXTURE_USER")?,
        auth: SshAuthKind::Password,
        identity_file: String::new(),
        password: env::var("IRIS_FIXTURE_PASSWORD")?,
    };
    for (moving, files) in [(false, files), (true, moves)] {
        let started = Instant::now();
        let client = SftpClient::connect(&options).await?;
        let mut phases = Phases {
            login: started.elapsed(),
            ..Default::default()
        };
        let mut bytes = 0;
        for (source, target, _) in &files {
            let length = source.metadata()?.len();
            let trace =
                (moving && length > 8 * 1024 * 1024).then(|| StageUploadTrace::new(started));
            let (source_hash, readback) = if moving {
                let (sender, receiver) = tokio::sync::watch::channel(None);
                (
                    Some(SourceHash {
                        hasher: Hasher::new(),
                        bytes: 0,
                        length,
                        sender,
                        sent: false,
                    }),
                    Some(Readback {
                        expected: receiver,
                        length,
                        elapsed: None,
                        trace: trace.as_ref(),
                    }),
                )
            } else {
                (None, None)
            };
            let mut input = UploadInput {
                file: ReadHandle::buffered_file(tokio::fs::File::open(source).await?, length, None),
                first_poll: None,
                eof: None,
                source_hash,
            };
            let stage = target.with_extension("part");
            let mut readback = readback;
            let mut writer = tokio::fs::File::create_new(&stage).await?;
            let binding = Instant::now();
            if !client
                .try_upload_stage(
                    &remote(mount, &stage)?,
                    &mut writer,
                    Pin::<&mut UploadInput>::new(&mut input),
                    length,
                    match readback.as_mut() {
                        Some(r) => StageUpload::Move {
                            readback: Some(r),
                            trace: trace.as_ref(),
                        },
                        None => StageUpload::Copy,
                    },
                )
                .await?
            {
                return Err("mapped upload unavailable".into());
            }
            let finished = Instant::now();
            if let (Some(trace), Some(eof)) = (trace.as_ref(), input.eof) {
                trace.mark_at(StageUploadEvent::SourceEof, eof);
            }
            let first = input.first_poll.ok_or("upload did not read input")?;
            phases.bind += first.duration_since(binding);
            let eof = input.eof.ok_or("missing upload EOF")?;
            phases.payload += eof.duration_since(first);
            phases.remote_finish += finished.duration_since(eof);
            if let Some(observed) = readback {
                phases.readback += observed.elapsed.ok_or("missing upload readback")?;
                phases.sync(&writer).await?;
            }
            if let Some(trace) = trace.as_ref() {
                let (read_payload, write_payload, read_request_window, write_request_window) =
                    match trace.transfer_parameters() {
                        Some(parameters) => (
                            parameters.read_payload_bytes.to_string(),
                            parameters.write_payload_bytes.to_string(),
                            parameters.read_request_window.to_string(),
                            parameters.write_request_window.to_string(),
                        ),
                        None => (
                            "-".to_owned(),
                            "-".to_owned(),
                            "-".to_owned(),
                            "-".to_owned(),
                        ),
                    };
                println!(
                    "trace=sftp_move_upload read_payload_bytes={} write_payload_bytes={} read_request_window={} write_request_window={} source_eof_ms={} fsync_started_ms={} fsync_finished_ms={} fstat_finished_ms={} writeback_hint_finished_ms={} readback_started_ms={} readback_finished_ms={} readback_close_started_ms={} readback_close_finished_ms={} upload_close_started_ms={} upload_close_finished_ms={} returned_ms={:.3}",
                    read_payload,
                    write_payload,
                    read_request_window,
                    write_request_window,
                    trace_ms(trace, StageUploadEvent::SourceEof),
                    trace_ms(trace, StageUploadEvent::FsyncStarted),
                    trace_ms(trace, StageUploadEvent::FsyncFinished),
                    trace_ms(trace, StageUploadEvent::FinalFstatFinished),
                    trace_ms(trace, StageUploadEvent::WritebackHintFinished),
                    trace_ms(trace, StageUploadEvent::ReadbackStarted),
                    trace_ms(trace, StageUploadEvent::ReadbackFinished),
                    trace_ms(trace, StageUploadEvent::ReadbackCloseStarted),
                    trace_ms(trace, StageUploadEvent::ReadbackCloseFinished),
                    trace_ms(trace, StageUploadEvent::UploadCloseStarted),
                    trace_ms(trace, StageUploadEvent::UploadCloseFinished),
                    finished.duration_since(started).as_secs_f64() * 1000.0,
                );
            }
            drop(writer);
            if stage.metadata()?.len() != length {
                return Err("incomplete mounted upload".into());
            }
            std::fs::rename(stage, target)?;
            if moving {
                std::fs::remove_file(source)?;
            }
            bytes += length;
        }
        report(
            if moving { "MoveUpload" } else { "Upload" },
            bytes,
            started,
            phases,
        );
        drop(client);
        // As in compare-sftp.py, settle Copy outputs between measurements.
        // All Move syncs remain inside the timed operations.
        if comparing && !moving {
            for (_, target, _) in &files {
                std::fs::File::open(target)?.sync_all()?;
            }
        }
        // Each direction includes one login, even for the directory workload.
        let started = Instant::now();
        let client = SftpClient::connect(&options).await?;
        let mut phases = Phases {
            login: started.elapsed(),
            ..Default::default()
        };
        bytes = 0;
        for (_, target, destination) in &files {
            let metadata = target.metadata()?;
            let path = remote(mount, target)?;
            let handle = client
                .open_mapped_read(&path, metadata.len(), metadata.modified()?)
                .await
                .ok_or("mapped read unavailable")?;
            let mut file = tokio::fs::File::create_new(destination).await?;
            file.set_len(metadata.len()).await?;
            let capacity = file_buffer_capacity(handle.content_length);
            let mut observed = moving.then(Hasher::new);
            let stream_started = Instant::now();
            let copied = iris_platform_integration::copy::stream_to_stage(
                handle.stream,
                &mut file,
                capacity,
                moving && metadata.len() > capacity as u64,
                moving,
                |chunk| {
                    if let Some(hash) = &mut observed {
                        hash.update(chunk);
                    }
                },
            )
            .await?;
            phases.stage_stream += stream_started.elapsed();
            if copied != metadata.len() {
                return Err("incomplete download".into());
            }
            if let Some(hash) = observed {
                let start = Instant::now();
                check_download(hash, destination, copied)?;
                phases.verify += start.elapsed();
                phases.sync(&file).await?;
                std::fs::remove_file(target)?;
            }
            bytes += copied;
        }
        report(
            if moving { "MoveDownload" } else { "Download" },
            bytes,
            started,
            phases,
        );
        if comparing && !moving {
            for (_, _, destination) in &files {
                std::fs::File::open(destination)?.sync_all()?;
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Phases {
    login: Duration,
    bind: Duration,
    payload: Duration,
    remote_finish: Duration, // FSTAT through CLOSE, including any sync and readback
    readback: Duration,
    stage_stream: Duration,
    verify: Duration,
    sync: Duration,
}

impl Phases {
    async fn sync(&mut self, stage: &tokio::fs::File) -> std::io::Result<()> {
        let start = Instant::now();
        stage.sync_all().await?;
        self.sync += start.elapsed();
        Ok(())
    }
}

// Match the product move path: hash source bytes as the uploader reads them,
// then hash the independently read-back stage instead of reopening the source.
struct UploadInput {
    file: ReadHandle,
    first_poll: Option<Instant>,
    eof: Option<Instant>,
    source_hash: Option<SourceHash>,
}

struct SourceHash {
    hasher: Hasher,
    bytes: u64,
    length: u64,
    sender: tokio::sync::watch::Sender<Option<blake3::Hash>>,
    sent: bool,
}

impl SourceHash {
    fn observe(&mut self, bytes: &[u8]) {
        if self.sent {
            return;
        }
        let count = self
            .length
            .saturating_sub(self.bytes)
            .min(bytes.len() as u64) as usize;
        self.hasher.update(&bytes[..count]);
        self.bytes += count as u64;
        self.finish();
    }

    fn finish(&mut self) {
        if !self.sent && self.bytes == self.length {
            self.sender.send_replace(Some(self.hasher.finalize()));
            self.sent = true;
        }
    }
}

impl AsyncRead for UploadInput {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.first_poll.get_or_insert_with(Instant::now);
        let available = buf.remaining();
        let filled = buf.filled().len();
        match self.file.stream.as_mut().poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if let Some(source_hash) = &mut self.source_hash {
                    let read = &buf.filled()[filled..];
                    if read.is_empty() {
                        source_hash.finish();
                    } else {
                        source_hash.observe(read);
                    }
                }
                if available != 0 && buf.remaining() == available {
                    self.eof = Some(Instant::now());
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => Poll::Pending,
        }
    }
}

struct Readback<'a> {
    expected: tokio::sync::watch::Receiver<Option<blake3::Hash>>,
    length: u64,
    elapsed: Option<Duration>,
    trace: Option<&'a StageUploadTrace>,
}

#[async_trait::async_trait]
impl StageReadback for Readback<'_> {
    async fn verify(
        &mut self,
        _: &tokio::fs::File,
        stream: &mut (dyn tokio::io::AsyncBufRead + Send + Unpin),
    ) -> std::io::Result<()> {
        use tokio::io::AsyncReadExt;

        let start = Instant::now();
        if let Some(trace) = self.trace {
            trace.mark(StageUploadEvent::ReadbackStarted);
        }
        let mut hasher = Hasher::new();
        let mut buffer = vec![0; 256 * 1024];
        let mut bytes = 0_u64;
        while bytes < self.length {
            let capacity = (self.length - bytes).min(buffer.len() as u64) as usize;
            let count = stream.read(&mut buffer[..capacity]).await?;
            if count == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "move readback ended early",
                ));
            }
            hasher.update(&buffer[..count]);
            bytes += count as u64;
        }
        let mut extra = [0; 1];
        if stream.read(&mut extra).await? != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "move readback grew",
            ));
        }
        let expected = loop {
            if let Some(expected) = self.expected.borrow().as_ref().copied() {
                break expected;
            }
            self.expected
                .changed()
                .await
                .map_err(|_| std::io::Error::other("move source hash unavailable"))?;
        };
        if hasher.finalize() != expected {
            return Err(std::io::Error::other("move readback verification failed"));
        }
        self.elapsed = Some(start.elapsed());
        if let Some(trace) = self.trace {
            trace.mark(StageUploadEvent::ReadbackFinished);
        }
        Ok(())
    }
}

fn trace_ms(trace: &StageUploadTrace, event: StageUploadEvent) -> String {
    trace
        .elapsed(event)
        .map(|elapsed| format!("{:.3}", elapsed.as_secs_f64() * 1000.0))
        .unwrap_or_else(|| "-".to_owned())
}

fn check_download(observed: Hasher, path: &Path, length: u64) -> std::io::Result<()> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hash = Hasher::new();
    let mut buffer = vec![0; length.clamp(1, 256 * 1024) as usize];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if hash.finalize() != observed.finalize() {
        return Err(std::io::Error::other("Move verification failed"));
    }
    Ok(())
}

fn remote(mount: &Path, path: &Path) -> Result<String, &'static str> {
    let relative = path
        .strip_prefix(mount)
        .ok()
        .and_then(Path::to_str)
        .ok_or("invalid fixture name")?;
    Ok(format!(
        "/stages/{}",
        relative.replace(std::path::MAIN_SEPARATOR, "/")
    ))
}

fn report(direction: &str, bytes: u64, started: Instant, phases: Phases) {
    let elapsed = started.elapsed();
    println!(
        "kind=sftp direction={direction} bytes={bytes} elapsed_ms={} throughput_mib_s={:.2} login_ms={} bind_ms={} upload_payload_ms={} remote_finish_ms={} readback_ms={} stage_stream_ms={} verify_ms={} sync_ms={}",
        elapsed.as_millis(),
        bytes as f64 / 1048576.0 / elapsed.as_secs_f64(),
        phases.login.as_millis(),
        phases.bind.as_millis(),
        phases.payload.as_millis(),
        phases.remote_finish.as_millis(),
        phases.readback.as_millis(),
        phases.stage_stream.as_millis(),
        phases.verify.as_millis(),
        phases.sync.as_millis()
    );
}
