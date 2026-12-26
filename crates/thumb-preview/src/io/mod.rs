pub mod binary_reader;

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

/// Open a local media source without waiting for a named pipe's writer.
/// Check the handle: the entry may have changed since the directory listing.
pub fn open_media(path: &Path) -> io::Result<File> {
    open_sized_media(path).map(|(file, _)| file)
}

fn open_sized_media(path: &Path) -> io::Result<(File, u64)> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular media file",
        ));
    }
    Ok((file, metadata.len()))
}

/// Bound whole-file image and cache inputs, including remote downloads
/// reopened from a temporary path. Streaming decoders can use `open_media`.
pub fn read_media(path: &Path) -> io::Result<Vec<u8>> {
    let (mut file, size) = open_sized_media(path)?;
    let limit = iris_core_domain::memory_budget::MemoryBudget::global().cap_bytes();
    if size > limit as u64 {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "media input exceeds memory budget",
        ));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size as usize)
        .map_err(io::Error::other)?;
    bytes.resize(size as usize, 0);
    file.read_exact(&mut bytes)?;
    if file.read(&mut [0])? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "media input grew during read",
        ));
    }
    Ok(bytes)
}

#[test]
fn oversized_media_is_streamable_but_not_buffered() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let limit = iris_core_domain::memory_budget::MemoryBudget::global().cap_bytes();
    file.as_file().set_len(limit as u64 + 1).unwrap();
    assert!(open_media(file.path()).is_ok());
    assert_eq!(
        read_media(file.path()).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
}

pub(crate) fn image_reader(path: &Path) -> Option<image::ImageReader<BufReader<File>>> {
    let mut reader = image::ImageReader::new(BufReader::new(open_media(path).ok()?));
    if let Ok(format) = image::ImageFormat::from_path(path) {
        reader.set_format(format);
    }
    Some(reader)
}
