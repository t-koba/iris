//! Read the container harness's flat fixtures through the mapped-copy client.
use iris_remote_transport::{SftpClient, SftpConnectionOptions, SshAuthKind};
use std::{env, path::Path, time::Instant};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let [port, fixture, remote, output]: [String; 4] = env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "expected port, fixture, remote path and output")?;
    let fixture = Path::new(&fixture);
    let output = Path::new(&output);
    let mut files = Vec::new();
    if fixture.is_dir() {
        std::fs::create_dir(output)?;
        for entry in std::fs::read_dir(fixture)? {
            let entry = entry?;
            let name = entry.file_name();
            files.push((
                entry.path(),
                format!("{remote}/{}", name.to_str().ok_or("invalid fixture name")?),
                output.join(name),
            ));
        }
    } else {
        files.push((fixture.to_owned(), remote, output.to_owned()));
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
    for (source, path, destination) in files {
        let metadata = source.metadata()?;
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
    let elapsed = started.elapsed();
    println!(
        "kind=sftp direction=Download bytes={bytes} elapsed_ms={} throughput_mib_s={:.2}",
        elapsed.as_millis(),
        bytes as f64 / 1048576.0 / elapsed.as_secs_f64()
    );
    Ok(())
}
