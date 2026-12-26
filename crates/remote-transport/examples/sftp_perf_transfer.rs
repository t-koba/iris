//! Round-trip fixtures through an SSH server sharing the mounted stage directory.
use blake3::Hasher;
use iris_core_domain::types::read_handle::{file_buffer_capacity, ReadHandle, StageReadback};
use iris_remote_transport::{SftpClient, SftpConnectionOptions, SshAuthKind, StageUpload};
use std::{
    env,
    path::Path,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader, BufWriter, ReadBuf};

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
            let mut input = UploadInput {
                file: ReadHandle::buffered_file(tokio::fs::File::open(source).await?, length, None),
                first_poll: None,
                eof: None,
            };
            let stage = target.with_extension("part");
            let mut readback = moving.then_some(Readback {
                source,
                length,
                started: None,
            });
            let mut writer = tokio::fs::File::create_new(&stage).await?;
            let binding = Instant::now();
            if !client
                .try_upload_stage(
                    &remote(mount, &stage)?,
                    &mut writer,
                    Pin::<&mut UploadInput>::new(&mut input),
                    length,
                    match readback.as_mut() {
                        Some(r) => StageUpload::Move { readback: Some(r) },
                        None => StageUpload::Copy,
                    },
                )
                .await?
            {
                return Err("mapped upload unavailable".into());
            }
            let first = input.first_poll.ok_or("upload did not read input")?;
            phases.bind += first.duration_since(binding);
            phases.payload += input.eof.ok_or("missing upload EOF")?.duration_since(first);
            if let Some(observed) = readback {
                phases.readback += observed.started.ok_or("missing upload readback")?.elapsed();
                phases.sync(&writer).await?;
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
            // Match the local relay's buffers instead of issuing a file write
            // for every 8 KiB returned by tokio::io::copy.
            let file = tokio::fs::File::create_new(destination).await?;
            file.set_len(metadata.len()).await?;
            let capacity = file_buffer_capacity(handle.content_length);
            let mut input = BufReader::with_capacity(capacity, handle.stream);
            let mut output = BufWriter::with_capacity(capacity, file);
            let mut observed = moving.then(Hasher::new);
            let mut copied = 0;
            loop {
                let chunk = input.fill_buf().await?;
                if chunk.is_empty() {
                    break;
                }
                if let Some(hash) = &mut observed {
                    hash.update(chunk);
                }
                output.write_all(chunk).await?;
                let len = chunk.len();
                copied += len as u64;
                input.consume(len);
            }
            output.flush().await?;
            if copied != metadata.len() {
                return Err("incomplete download".into());
            }
            if let Some(hash) = observed {
                #[cfg(target_os = "linux")]
                {
                    let start = Instant::now();
                    iris_platform_integration::copy::start_writeback(output.get_ref())?;
                    phases.writeback += start.elapsed();
                }
                let start = Instant::now();
                check_download(hash, destination, copied)?;
                phases.verify += start.elapsed();
                phases.sync(output.get_ref()).await?;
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
    readback: Duration,
    writeback: Duration,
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

// The uploader starts reading after binding the stage and probes EOF
// after draining WRITE replies. Observe both boundaries without changing
// the transfer path or excluding setup and verification from elapsed time.
struct UploadInput {
    file: ReadHandle,
    first_poll: Option<Instant>,
    eof: Option<Instant>,
}

impl AsyncRead for UploadInput {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.first_poll.get_or_insert_with(Instant::now);
        let available = buf.remaining();
        std::task::ready!(self.file.stream.as_mut().poll_read(cx, buf))?;
        if available != 0 && buf.remaining() == available {
            self.eof = Some(Instant::now());
        }
        Poll::Ready(Ok(()))
    }
}

struct Readback<'a> {
    source: &'a Path,
    length: u64,
    started: Option<Instant>,
}

#[async_trait::async_trait]
impl StageReadback for Readback<'_> {
    async fn verify(
        &mut self,
        _: &tokio::fs::File,
        stream: &mut (dyn tokio::io::AsyncBufRead + Send + Unpin),
    ) -> std::io::Result<()> {
        self.started = Some(Instant::now());
        iris_core_domain::types::read_handle::compare_readback(
            tokio::fs::File::open(self.source).await?,
            self.length,
            stream,
        )
        .await
    }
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
    // Align parallel trials across processes. Individual durations and rates
    // always use Instant, never wall time.
    let end_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    println!(
        "kind=sftp direction={direction} bytes={bytes} elapsed_ms={} throughput_mib_s={:.2} login_ms={} bind_ms={} upload_payload_ms={} readback_close_ms={} writeback_ms={} verify_ms={} sync_ms={} end_ms={end_ms}",
        elapsed.as_millis(),
        bytes as f64 / 1048576.0 / elapsed.as_secs_f64(),
        phases.login.as_millis(),
        phases.bind.as_millis(),
        phases.payload.as_millis(),
        phases.readback.as_millis(),
        phases.writeback.as_millis(),
        phases.verify.as_millis(),
        phases.sync.as_millis()
    );
}
