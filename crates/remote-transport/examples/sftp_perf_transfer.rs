//! Round-trip fixtures through an SSH server sharing the mounted stage directory.
use iris_core_domain::types::read_handle::StageReadback;
use iris_remote_transport::{SftpClient, SftpConnectionOptions, SshAuthKind};
use ring::digest::{Context, SHA256};
use std::{env, path::Path, time::Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};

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
    let mut files = Vec::new();
    let mut moves = Vec::new();
    let mut add =
        |source: std::path::PathBuf, target, destination, returned| -> std::io::Result<()> {
            let name = files.len().to_string();
            let copy = local.path().join(&name);
            std::fs::copy(&source, &copy)?;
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
        let mut bytes = 0;
        for (source, target, _) in &files {
            let length = source.metadata()?.len();
            let mut input = tokio::fs::File::open(source).await?;
            let stage = target.with_extension("part");
            let mut readback = moving.then(|| Readback(Context::new(&SHA256)));
            let mut writer = tokio::fs::File::create_new(&stage).await?;
            if !client
                .try_upload_stage(
                    &remote(mount, &stage)?,
                    &mut writer,
                    std::pin::Pin::<&mut tokio::fs::File>::new(&mut input),
                    length,
                    readback.as_mut().map(|r| r as &mut dyn StageReadback),
                )
                .await?
            {
                return Err("mapped upload unavailable".into());
            }
            writer.sync_all().await?;
            drop(writer);
            if let Some(observed) = readback {
                observed.check(source)?;
            }
            std::fs::rename(stage, target)?;
            if moving {
                std::fs::remove_file(source)?;
            }
            bytes += length;
        }
        report(if moving { "MoveUpload" } else { "Upload" }, bytes, started);
        drop(client);
        // Each direction includes one login, even for the directory workload.
        let started = Instant::now();
        let client = SftpClient::connect(&options).await?;
        bytes = 0;
        for (_, target, destination) in files {
            let metadata = target.metadata()?;
            let path = remote(mount, &target)?;
            let handle = client
                .open_mapped_read(&path, metadata.len(), metadata.modified()?)
                .await
                .ok_or("mapped read unavailable")?;
            // Match the local relay's buffers instead of issuing a file write
            // for every 8 KiB returned by tokio::io::copy.
            let file = tokio::fs::File::create_new(&destination).await?;
            let mut input = BufReader::with_capacity(1024 * 1024, handle.stream);
            let mut output = BufWriter::with_capacity(1024 * 1024, file);
            let mut observed = moving.then(|| Readback(Context::new(&SHA256)));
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
            output.get_ref().sync_all().await?;
            if copied != metadata.len() {
                return Err("incomplete download".into());
            }
            if let Some(hash) = observed {
                hash.check(&destination)?;
                std::fs::remove_file(target)?;
            }
            bytes += copied;
        }
        report(
            if moving { "MoveDownload" } else { "Download" },
            bytes,
            started,
        );
    }
    Ok(())
}

struct Readback(Context);

#[async_trait::async_trait]
impl StageReadback for Readback {
    async fn begin(&mut self, _: &tokio::fs::File) -> std::io::Result<()> {
        Ok(())
    }
    fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
}

impl Readback {
    fn check(self, path: &Path) -> std::io::Result<()> {
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut hash = Context::new(&SHA256);
        let mut buffer = vec![0; 1024 * 1024];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        if hash.finish().as_ref() != self.0.finish().as_ref() {
            return Err(std::io::Error::other("Move verification failed"));
        }
        Ok(())
    }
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
