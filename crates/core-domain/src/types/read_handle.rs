use crate::types::progress::ByteRange;
use std::pin::Pin;
use tokio::io::AsyncRead;

/// Async byte stream returned by `read()`; covers only the requested range for range reads.
pub struct ReadHandle {
    pub stream: Pin<Box<dyn AsyncRead + Send>>,
    /// Known byte count produced by the stream, not just a requested range's upper bound.
    pub content_length: Option<u64>,
    pub content_range: Option<ByteRange>,
}

const FILE_BUFFER_BYTES: usize = 2 * 1024 * 1024;

/// Keep small file and range buffers proportional, with room to probe EOF even for empty files.
pub fn file_buffer_capacity(length: Option<u64>) -> usize {
    length
        .unwrap_or(u64::MAX)
        .clamp(1, FILE_BUFFER_BYTES as u64) as usize
}

impl ReadHandle {
    /// Batch disk I/O independently of network requests. The caller bounds
    /// ranges; never cap a whole file at its reported length (detect growth).
    pub fn buffered_file(
        reader: impl AsyncRead + Send + 'static,
        length: u64,
        content_range: Option<ByteRange>,
    ) -> Self {
        let capacity = file_buffer_capacity(Some(length));
        Self {
            stream: Box::pin(tokio::io::BufReader::with_capacity(capacity, reader)),
            content_length: Some(length),
            content_range,
        }
    }
}

/// Ordered readback through a handle bound to the same private stage as the writer
/// before the first payload byte. Never reopen the stage by name for verification.
/// The stream yields ranges in offset order and may supply a range while later
/// writes are still in flight, but never a range whose write is unacknowledged.
#[async_trait::async_trait]
pub trait StageReadback: Send {
    async fn verify(
        &mut self,
        stage: &tokio::fs::File,
        stream: &mut (dyn tokio::io::AsyncBufRead + Send + Unpin),
    ) -> std::io::Result<()>;
}

/// Compare in offset order while later replies are still in flight.
pub async fn compare_readback(
    original: impl AsyncRead + Unpin,
    length_hint: u64,
    stream: &mut (dyn tokio::io::AsyncBufRead + Send + Unpin),
) -> std::io::Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    // Keep disk reads independent of the server's packet size. Poll both
    // refills together, advancing only through the common prefix.
    let mut original = BufReader::with_capacity(file_buffer_capacity(Some(length_hint)), original);
    loop {
        let (expected, data) = tokio::try_join!(original.fill_buf(), stream.fill_buf())?;
        let n = expected.len().min(data.len());
        if n == 0 && expected.len() == data.len() {
            return Ok(());
        }
        if n == 0 || expected[..n] != data[..n] {
            return Err(std::io::Error::other("move verification failed"));
        }
        original.consume(n);
        stream.consume(n);
    }
}

#[cfg(test)]
#[tokio::test]
async fn move_readback_requires_equal_bytes_across_packet_boundaries() {
    let mut packets = tokio::io::BufReader::with_capacity(2, b"abc".as_slice());
    compare_readback(b"abc".as_slice(), 3, &mut packets)
        .await
        .unwrap();
    for mut bytes in [b"abd".as_slice(), b"ab", b"abcd"] {
        assert!(compare_readback(b"abc".as_slice(), 3, &mut bytes)
            .await
            .is_err());
    }
}
