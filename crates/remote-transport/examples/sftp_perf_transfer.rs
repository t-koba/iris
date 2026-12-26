//! Round-trip fixtures through an SSH server sharing the mounted stage directory.
use iris_remote_transport::{SftpClient, SftpConnectionOptions, SshAuthKind};
use std::{env, path::Path, time::Instant};
use tokio::io::{AsyncWriteExt, BufReader, BufWriter};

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
    let mut files = Vec::new();
    if fixture.is_dir() {
        std::fs::create_dir(output)?;
        std::fs::create_dir(&target)?;
        for entry in std::fs::read_dir(fixture)? {
            let entry = entry?;
            let name = entry.file_name();
            files.push((entry.path(), target.join(&name), output.join(name)));
        }
    } else {
        files.push((fixture.to_owned(), target, output.to_owned()));
    }
    let options = SftpConnectionOptions {
        host: "127.0.0.1".into(),
        port: port.parse()?,
        username: env::var("IRIS_FIXTURE_USER")?,
        auth: SshAuthKind::Password,
        identity_file: String::new(),
        password: env::var("IRIS_FIXTURE_PASSWORD")?,
    };
    let started = Instant::now();
    let client = SftpClient::connect(&options).await?;
    let mut bytes = 0;
    for (source, target, _) in &files {
        let length = source.metadata()?.len();
        let mut input = tokio::fs::File::open(source).await?;
        let stage = target.with_extension("part");
        let mut writer = tokio::fs::File::create_new(&stage).await?;
        if !client
            .try_upload_stage(
                &remote(mount, &stage)?,
                &mut writer,
                std::pin::Pin::<&mut tokio::fs::File>::new(&mut input),
                length,
                None,
            )
            .await?
        {
            return Err("mapped upload unavailable".into());
        }
        writer.sync_all().await?;
        drop(writer);
        std::fs::rename(stage, target)?;
        bytes += length;
    }
    report("Upload", bytes, started);
    drop(client);
    // Each direction includes one login, even for the directory workload.
    let started = Instant::now();
    let client = SftpClient::connect(&options).await?;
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
        let mut input = BufReader::with_capacity(1024 * 1024, handle.stream);
        let mut output = BufWriter::with_capacity(1024 * 1024, file);
        let copied = tokio::io::copy_buf(&mut input, &mut output).await?;
        output.flush().await?;
        output.get_ref().sync_all().await?;
        if copied != metadata.len() {
            return Err("incomplete download".into());
        }
        bytes += copied;
    }
    report("Download", bytes, started);

    // Verified Move mirrors the application components at transport level:
    // MoveUpload re-reads the bound stage over SSH and hashes it before
    // publishing and removing the local source; MoveDownload hashes the
    // stream, re-hashes the local destination, then removes the server file.
    let output_name = output
        .file_name()
        .ok_or("invalid output")?
        .to_string_lossy()
        .into_owned();
    let parent = output.parent().ok_or("invalid output")?;
    let move_src_root = parent.join(format!("{output_name}-move-src"));
    if fixture.is_dir() {
        std::fs::create_dir(&move_src_root)?;
    }
    let mut move_sources = Vec::new();
    for (source, target, _) in &files {
        let name = target
            .file_name()
            .ok_or("invalid fixture name")?
            .to_string_lossy()
            .into_owned();
        let copy = move_src_root.join(&name);
        std::fs::copy(source, &copy)?;
        move_sources.push((copy, name));
    }
    let started = Instant::now();
    let client = SftpClient::connect(&options).await?;
    bytes = 0;
    for (source, name) in &move_sources {
        let length = source.metadata()?.len();
        let mut input = HashReader {
            inner: Box::pin(tokio::fs::File::open(source).await?),
            hash: 0xcbf2_9ce4_8422_2325,
        };
        let final_path = mount.join(format!("{output_name}-{name}.move-up"));
        let stage = final_path.with_extension("part");
        let mut writer = tokio::fs::File::create_new(&stage).await?;
        if !client
            .try_upload_stage(
                &remote(mount, &stage)?,
                &mut writer,
                std::pin::Pin::<&mut HashReader>::new(&mut input),
                length,
                None,
            )
            .await?
        {
            return Err("mapped upload unavailable".into());
        }
        writer.sync_all().await?;
        drop(writer);
        let stage_meta = std::fs::metadata(&stage)?;
        let handle = client
            .open_mapped_read(&remote(mount, &stage)?, length, stage_meta.modified()?)
            .await
            .ok_or("mapped read unavailable")?;
        let mut readback = HashReader {
            inner: Box::pin(handle.stream),
            hash: 0xcbf2_9ce4_8422_2325,
        };
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            use tokio::io::AsyncReadExt;
            let read = readback.read(&mut buf).await?;
            if read == 0 {
                break;
            }
        }
        if readback.hash != input.hash {
            return Err("move readback mismatch".into());
        }
        std::fs::rename(&stage, &final_path)?;
        std::fs::remove_file(source)?;
        bytes += length;
    }
    report_move("MoveUpload", bytes, started);
    drop(client);

    let move_down_root = parent.join(format!("{output_name}-move-down"));
    std::fs::create_dir(&move_down_root)?;
    let started = Instant::now();
    let client = SftpClient::connect(&options).await?;
    bytes = 0;
    for (_, target, _) in &files {
        let metadata = target.metadata()?;
        let path = remote(mount, target)?;
        let handle = client
            .open_mapped_read(&path, metadata.len(), metadata.modified()?)
            .await
            .ok_or("mapped read unavailable")?;
        let name = target
            .file_name()
            .ok_or("invalid fixture name")?
            .to_string_lossy()
            .into_owned();
        let destination = move_down_root.join(&name);
        let file = tokio::fs::File::create_new(&destination).await?;
        let mut hashed = HashReader {
            inner: Box::pin(handle.stream),
            hash: 0xcbf2_9ce4_8422_2325,
        };
        let mut input = BufReader::with_capacity(1024 * 1024, &mut hashed);
        let mut output_writer = BufWriter::with_capacity(1024 * 1024, file);
        let copied = tokio::io::copy_buf(&mut input, &mut output_writer).await?;
        output_writer.flush().await?;
        output_writer.get_ref().sync_all().await?;
        drop(output_writer);
        drop(input);
        if copied != metadata.len() || local_hash(&destination)? != hashed.hash {
            return Err("move download mismatch".into());
        }
        std::fs::remove_file(target)?;
        bytes += copied;
    }
    report_move("MoveDownload", bytes, started);
    Ok(())
}

/// Timing mirror only: cheap lane mixing sized like the application's
/// digest pass, so the measured cost is the extra transfer pass itself.
struct HashReader {
    inner: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    hash: u64,
}

// The boxed reader's allocation does not move when this wrapper moves.
impl Unpin for HashReader {}

fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
    for chunk in bytes.chunks(8) {
        let mut lane = [0u8; 8];
        lane[..chunk.len()].copy_from_slice(chunk);
        hash = hash
            .wrapping_add(u64::from_le_bytes(lane))
            .rotate_left(23)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    hash
}

impl tokio::io::AsyncRead for HashReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let start = buf.filled().len();
        let result = self.inner.as_mut().poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = result {
            self.hash = mix(self.hash, &buf.filled()[start..]);
        }
        result
    }
}

fn local_hash(path: &Path) -> std::io::Result<u64> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hash = 0xcbf2_9ce4_8422_2325;
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            return Ok(hash);
        }
        hash = mix(hash, &buf[..read]);
    }
}

fn report_move(direction: &str, bytes: u64, started: Instant) {
    let elapsed = started.elapsed();
    println!(
        "kind=sftp-move direction={direction} bytes={bytes} elapsed_ms={} throughput_mib_s={:.2}",
        elapsed.as_millis(),
        bytes as f64 / 1048576.0 / elapsed.as_secs_f64()
    );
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

fn report(direction: &str, bytes: u64, started: Instant) {
    let elapsed = started.elapsed();
    println!(
        "kind=sftp direction={direction} bytes={bytes} elapsed_ms={} throughput_mib_s={:.2}",
        elapsed.as_millis(),
        bytes as f64 / 1048576.0 / elapsed.as_secs_f64()
    );
}
