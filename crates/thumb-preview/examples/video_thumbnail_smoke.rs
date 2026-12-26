//! Exercises Iris's decoder against validation video clips.

use sha2::{Digest, Sha256};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("expected test clip path")?;
    let mode = std::env::args_os().nth(2);
    let still = mode.as_deref().is_some_and(|arg| arg == "--still");
    let thumbnail = if still {
        let bytes = std::fs::read(&path)?;
        let from_bytes = iris_thumb_preview::image_generic::still_from_bytes(
            &bytes,
            "png",
            32,
            &tokio_util::sync::CancellationToken::new(),
        )
        .ok_or("Iris FFmpeg still-byte fallback failed")?;
        let from_file = iris_thumb_preview::video::extract_still_thumbnail(path.as_ref(), 32)
            .ok_or("Iris FFmpeg still-file fallback failed")?;
        if from_bytes.data != from_file.data {
            return Err("still-file and still-byte fallback outputs differ".into());
        }
        from_file
    } else {
        iris_thumb_preview::video::extract_video_thumbnail(path.as_ref(), 32)
            .ok_or("Iris video thumbnail extraction failed")?
    };
    if thumbnail.width == 0
        || thumbnail.height == 0
        || thumbnail.width > 32
        || thumbnail.height > 32
        || !thumbnail.data.starts_with(&[0xff, 0xd8])
    {
        return Err("video thumbnail exceeds the requested bounds or is not JPEG".into());
    }
    let sha256 = Sha256::digest(&thumbnail.data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    println!(
        "Video smoke passed: {}x{}, {} bytes, sha256={}",
        thumbnail.width,
        thumbnail.height,
        thumbnail.data.len(),
        sha256
    );
    #[cfg(windows)]
    if mode
        .as_deref()
        .is_some_and(|arg| arg == "--wait-for-attribution")
    {
        // Keep the successful smoke process alive for the parent's DLL snapshot.
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
    }
    Ok(())
}
