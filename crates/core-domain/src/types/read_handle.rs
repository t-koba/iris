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
/// Supply the stream only after every write is acknowledged.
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
    mut original: impl AsyncRead + Unpin,
    stream: &mut (dyn tokio::io::AsyncBufRead + Send + Unpin),
) -> std::io::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut expected = Vec::new();
    loop {
        let data = stream.fill_buf().await?;
        if data.is_empty() {
            if original.read(&mut [0]).await? != 0 {
                return Err(std::io::Error::other(
                    "move source grew during verification",
                ));
            }
            return Ok(());
        }
        let n = data.len();
        expected.resize(n, 0);
        original.read_exact(&mut expected).await?;
        if expected != data {
            return Err(std::io::Error::other("move verification failed"));
        }
        stream.consume(n);
    }
}

#[cfg(test)]
#[tokio::test]
async fn move_readback_rejects_substitution_and_incomplete_streams() {
    for mut bytes in [b"abd".as_slice(), b"ab", b"abcd"] {
        assert!(compare_readback(b"abc".as_slice(), &mut bytes)
            .await
            .is_err());
    }
}
