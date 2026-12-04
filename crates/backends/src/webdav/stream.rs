use super::{
    decimal, invalid_data, invalid_input, status_error, tokens, transport_error, WebDavAdapter,
    RANGE,
};
use bytes::Bytes;
use futures_util::{stream, Stream, StreamExt, TryStreamExt};
use iris_core_domain::types::{
    error::BackendError, object::ObjectRef, progress::ByteRange, read_handle::ReadHandle,
};
use reqwest::{header, Body, RequestBuilder, Response, StatusCode};
use std::{
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc,
    },
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::io::{ReaderStream, StreamReader};

pub(super) async fn read(
    adapter: &WebDavAdapter,
    mut request: RequestBuilder,
    object: &ObjectRef,
    range: Option<ByteRange>,
    expected_etag: Option<&str>,
) -> Result<ReadHandle, BackendError> {
    let requested = range
        .map(|range| {
            let end = range
                .length
                .map(|len| {
                    len.checked_sub(1)
                        .and_then(|last| range.offset.checked_add(last))
                        .ok_or_else(|| invalid_input("invalid WebDAV byte range"))
                })
                .transpose()?;
            Ok::<_, BackendError>((range.offset, end))
        })
        .transpose()?;
    if let Some((start, end)) = requested {
        request = request.header(
            header::RANGE,
            format!(
                "bytes={start}-{}",
                end.map_or_else(String::new, |n| n.to_string())
            ),
        );
    }
    let response = request.send().await.map_err(transport_error)?;
    let status = response.status();
    if expected_etag.is_some_and(|expected| {
        response
            .headers()
            .get(header::ETAG)
            .is_some_and(|actual| actual.as_bytes() != expected.as_bytes())
    }) {
        return Err(invalid_data(
            "WebDAV response entity tag changed during conditional read",
        ));
    }
    let mut length = response.content_length();
    let content_range = match requested {
        Some((start, end)) if status == StatusCode::PARTIAL_CONTENT => {
            ensure_identity(&response)?;
            let actual = validated_range(&response, start, end)?;
            if length.is_some() && length != actual.length {
                return Err(invalid_data(
                    "WebDAV Content-Length does not match Content-Range",
                ));
            }
            length = actual.length;
            adapter.observed.fetch_or(RANGE, Relaxed);
            Some(actual)
        }
        Some(_) if status == StatusCode::OK => {
            adapter.observed.fetch_and(!RANGE, Relaxed);
            return Err(BackendError::Unsupported {
                operation: "WebDAV server ignored Range",
            });
        }
        None if status == StatusCode::OK => {
            ensure_identity(&response)?;
            if response.headers().contains_key(header::CONTENT_RANGE) {
                return Err(invalid_data("unexpected WebDAV Content-Range on full GET"));
            }
            if advertises_ranges(&response) {
                adapter.observed.fetch_or(RANGE, Relaxed);
            }
            None
        }
        _ => return Err(status_error(status, object, "GET")),
    };
    let body = response.bytes_stream().map_err(|error| {
        if error.is_timeout() {
            io::Error::new(io::ErrorKind::TimedOut, "WebDAV response stream timed out")
        } else {
            io::Error::other("WebDAV response stream failed")
        }
    });
    let body = checked_stream(body, length, None);
    Ok(ReadHandle {
        stream: Box::pin(StreamReader::new(Box::pin(body))),
        content_length: length,
        content_range,
    })
}

fn validated_range(
    response: &Response,
    start: u64,
    end: Option<u64>,
) -> Result<ByteRange, BackendError> {
    let header = response.headers().get_all(header::CONTENT_RANGE);
    let mut values = header.iter();
    let parsed = values.next().and_then(|value| {
        let (unit, range) = value.to_str().ok()?.split_once(' ')?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return None;
        }
        let (range, total) = range.split_once('/')?;
        let (first, last) = range.split_once('-')?;
        let expected_end = if total == "*" {
            end?
        } else {
            let eof = decimal(total)?.checked_sub(1)?;
            end.unwrap_or(eof).min(eof)
        };
        Some((decimal(first)?, decimal(last)?, expected_end))
    });
    let (first, last, expected_end) = parsed
        .filter(|_| values.next().is_none())
        .ok_or_else(|| invalid_data("invalid WebDAV Content-Range"))?;
    if first != start || last < first || last != expected_end {
        return Err(invalid_data(
            "WebDAV Content-Range does not cover the requested bytes",
        ));
    }
    Ok(ByteRange {
        offset: first,
        length: Some(last - first + 1),
    })
}

pub(super) fn advertises_ranges(response: &Response) -> bool {
    tokens(response, header::ACCEPT_RANGES).any(|value| value.eq_ignore_ascii_case("bytes"))
}

pub(super) fn ensure_identity(response: &Response) -> Result<(), BackendError> {
    if !response
        .headers()
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(invalid_data("unexpected WebDAV Content-Encoding"));
    }
    Ok(())
}

pub(super) async fn bounded_body(
    mut response: Response,
    limit: usize,
) -> Result<Vec<u8>, BackendError> {
    let too_large = || invalid_data("WebDAV XML exceeds byte limit");
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > limit - body.len() {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) async fn upload_body(
    mut reader: Pin<Box<dyn AsyncRead + Send>>,
    length: Option<u64>,
) -> Result<(Body, Arc<AtomicBool>), BackendError> {
    if length == Some(0) {
        if reader
            .read(&mut [0])
            .await
            .map_err(|_| invalid_data("WebDAV upload source read failed"))?
            != 0
        {
            return Err(invalid_data(
                "WebDAV upload exceeds declared Content-Length",
            ));
        }
        return Ok((Body::from(Bytes::new()), Arc::new(AtomicBool::new(true))));
    }
    let done = Arc::new(AtomicBool::new(false));
    let stream = checked_stream(ReaderStream::new(reader), length, Some(done.clone()));
    Ok((Body::wrap_stream(stream), done))
}

fn checked_stream<S: Stream<Item = io::Result<Bytes>>>(
    source: S,
    length: Option<u64>,
    done: Option<Arc<AtomicBool>>,
) -> impl Stream<Item = io::Result<Bytes>> {
    stream::try_unfold(
        (Box::pin(source.fuse()), length, done),
        |(mut source, mut remaining, done)| async move {
            let next = next_chunk(&mut source).await?;
            let Some(chunk) = next else {
                if remaining.is_some_and(|len| len != 0) {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "short WebDAV stream",
                    ));
                }
                if let Some(done) = done {
                    done.store(true, Relaxed);
                }
                return Ok(None);
            };
            if let Some(len) = remaining.as_mut() {
                const LONG_STREAM: &str = "WebDAV stream exceeds expected length";
                *len = len
                    .checked_sub(chunk.len() as u64)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, LONG_STREAM))?;
                // A Content-Length framed HTTP sender may never poll after its final data.
                // Check for EOF before yielding that data, so oversize inputs aren't truncated.
                if *len == 0 {
                    if next_chunk(&mut source).await?.is_some() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, LONG_STREAM));
                    }
                    if let Some(done) = &done {
                        done.store(true, Relaxed);
                    }
                    return Ok(Some((chunk, (source, remaining, None))));
                }
            }
            Ok(Some((chunk, (source, remaining, done))))
        },
    )
}

async fn next_chunk<S: Stream<Item = io::Result<Bytes>> + Unpin>(
    stream: &mut S,
) -> io::Result<Option<Bytes>> {
    loop {
        match stream.try_next().await? {
            Some(chunk) if chunk.is_empty() => continue,
            next => return Ok(next),
        }
    }
}
