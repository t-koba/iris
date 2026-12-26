//! Round-trip fixtures through an SSH server sharing the mounted stage directory.
use iris_remote_transport::{SftpClient, SftpConnectionOptions, SshAuthKind};
use std::{env, path::Path, time::Instant};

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
    let mut files = Vec::new();
    if fixture.is_dir() {
        std::fs::create_dir(output)?;
        for entry in std::fs::read_dir(fixture)? {
            let entry = entry?;
            let name = entry.file_name();
            files.push((entry.path(), mount.join(&name), output.join(name)));
        }
    } else {
        files.push((
            fixture.to_owned(),
            mount.join(output.file_name().ok_or("invalid output")?),
            output.to_owned(),
        ));
    }
    let started = Instant::now();
    let client = SftpClient::connect(&SftpConnectionOptions {
        host: "127.0.0.1".into(),
        port: port.parse()?,
        username: env::var("IRIS_FIXTURE_USER")?,
        auth: SshAuthKind::Password,
        identity_file: String::new(),
        password: env::var("IRIS_FIXTURE_PASSWORD")?,
    })
    .await?;
    let mut bytes = 0;
    for (source, target, _) in &files {
        let length = source.metadata()?.len();
        let mut input = tokio::fs::File::open(source).await?;
        let stage = target.with_extension("part");
        let mut writer = tokio::fs::File::create_new(&stage).await?;
        if !client
            .try_upload_stage(
                &remote(&stage)?,
                &mut writer,
                std::pin::Pin::<&mut tokio::fs::File>::new(&mut input),
                length,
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
    let started = Instant::now();
    bytes = 0;
    for (_, target, destination) in files {
        let metadata = target.metadata()?;
        let path = remote(&target)?;
        let mut handle = client
            .open_mapped_read(&path, metadata.len(), metadata.modified()?)
            .await
            .ok_or("mapped read unavailable")?;
        let mut file = tokio::fs::File::create_new(destination).await?;
        let copied = tokio::io::copy(&mut handle.stream, &mut file).await?;
        file.sync_all().await?;
        if copied != metadata.len() {
            return Err("incomplete download".into());
        }
        bytes += copied;
    }
    report("Download", bytes, started);
    Ok(())
}

fn remote(path: &Path) -> Result<String, &'static str> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid fixture name")?;
    Ok(format!("/stages/{name}"))
}

fn report(direction: &str, bytes: u64, started: Instant) {
    let elapsed = started.elapsed();
    println!(
        "kind=sftp direction={direction} bytes={bytes} elapsed_ms={} throughput_mib_s={:.2}",
        elapsed.as_millis(),
        bytes as f64 / 1048576.0 / elapsed.as_secs_f64()
    );
}
