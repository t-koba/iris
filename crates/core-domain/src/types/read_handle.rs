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

/// Ordered readback through the same bound handle that wrote a private stage.
/// Call `begin` after the final write acknowledgment, before issuing reads.
#[async_trait::async_trait]
pub trait StageReadback: Send {
    async fn begin(&mut self, stage: &tokio::fs::File) -> std::io::Result<()>;
    fn update(&mut self, bytes: &[u8]);
}
