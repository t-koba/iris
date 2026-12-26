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
    for (_, target, destination) in files {
        let metadata = target.metadata()?;
        let path = remote(mount, &target)?;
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

fn report(direction: &str, bytes: u64, started: Instant) {
    let elapsed = started.elapsed();
    println!(
        "kind=sftp direction={direction} bytes={bytes} elapsed_ms={} throughput_mib_s={:.2}",
        elapsed.as_millis(),
        bytes as f64 / 1048576.0 / elapsed.as_secs_f64()
    );
}
