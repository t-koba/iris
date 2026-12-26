pub mod binary_reader;

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

/// Open a local media source without waiting for a named pipe's writer.
/// Check the handle: the entry may have changed since the directory listing.
pub fn open_media(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular media file",
        ));
    }
    Ok(file)
}

pub fn read_media(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_media(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn image_reader(path: &Path) -> Option<image::ImageReader<BufReader<File>>> {
    let mut reader = image::ImageReader::new(BufReader::new(open_media(path).ok()?));
    if let Ok(format) = image::ImageFormat::from_path(path) {
        reader.set_format(format);
    }
    Some(reader)
}
