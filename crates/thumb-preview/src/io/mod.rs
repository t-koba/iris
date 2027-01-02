pub mod binary_reader;

use iris_core_domain::memory_budget::{MemoryBudget, MemoryBudgetPermit};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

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

/// An encoded media buffer whose source bytes remain charged to the shared budget.
#[derive(Debug)]
pub struct BudgetedMediaInput {
    bytes: Vec<u8>,
    permit: MemoryBudgetPermit,
}

impl BudgetedMediaInput {
    /// Moves the bytes and permit together so callers can retain accounting through handoff.
    pub fn into_parts(self) -> (Vec<u8>, MemoryBudgetPermit) {
        (self.bytes, self.permit)
    }
}

impl Deref for BudgetedMediaInput {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.bytes
    }
}

/// Reads a bounded whole-file image or cache input under the shared budget.
/// Returns `WouldBlock` when current capacity is unavailable; async preview
/// pipelines reserve capacity first and use `read_media_with_permit`.
/// Streaming decoders can use `open_media`.
pub fn read_media(path: &Path) -> io::Result<BudgetedMediaInput> {
    read_media_with_budget(path, &MemoryBudget::global())
}

/// Reads a whole media file only after reserving its encoded bytes.
pub(crate) fn read_media_with_budget(
    path: &Path,
    budget: &Arc<MemoryBudget>,
) -> io::Result<BudgetedMediaInput> {
    let (file, size) = open_sized_media(path)?;
    let size = checked_media_size(size, budget.cap_bytes())?;
    let permit = budget.try_acquire(size).ok_or_else(|| {
        io::Error::new(io::ErrorKind::WouldBlock, "media input memory unavailable")
    })?;
    let bytes = read_media_from_file(file, size)?;
    Ok(BudgetedMediaInput { bytes, permit })
}

/// Reads using a reservation acquired by an async caller before entering blocking work.
pub(crate) fn read_media_with_permit(
    path: &Path,
    permit: &MemoryBudgetPermit,
) -> io::Result<Vec<u8>> {
    let (file, size) = open_sized_media(path)?;
    let size = checked_media_size(size, permit.bytes())?;
    read_media_from_file(file, size)
}

pub(crate) fn media_size(path: &Path) -> io::Result<usize> {
    let (_, size) = open_sized_media(path)?;
    usize::try_from(size).map_err(|_| {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            "media input size is not representable",
        )
    })
}

fn checked_media_size(size: u64, limit: usize) -> io::Result<usize> {
    if size > limit as u64 {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "media input exceeds memory budget",
        ));
    }
    usize::try_from(size).map_err(|_| {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            "media input size is not representable",
        )
    })
}

fn read_media_from_file(mut file: File, size: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(io::Error::other)?;
    bytes.resize(size, 0);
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
fn whole_file_media_inputs_hold_shared_capacity_until_dropped() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), [0u8; 60]).unwrap();
    let budget = Arc::new(MemoryBudget::new(100));

    let first = read_media_with_budget(file.path(), &budget).expect("first input permit");
    assert_eq!(first.len(), 60);
    assert_eq!(budget.allocated_bytes(), 60);
    assert_eq!(
        read_media_with_budget(file.path(), &budget)
            .expect_err("second input must not exceed the shared cap")
            .kind(),
        io::ErrorKind::WouldBlock
    );

    drop(first);
    assert_eq!(budget.allocated_bytes(), 0);
    let second = read_media_with_budget(file.path(), &budget).expect("released capacity");
    assert_eq!(second.len(), 60);
    drop(second);
    assert_eq!(budget.allocated_bytes(), 0);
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
