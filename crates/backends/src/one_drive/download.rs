use super::{absolute_url, GraphClient, GraphError};
use futures_util::{stream, TryStreamExt};
use iris_core_domain::types::{progress::ByteRange, read_handle::ReadHandle};
use reqwest::{header, Response, StatusCode, Url};
use std::io;
use tokio_util::io::StreamReader;

impl GraphClient {
    pub(super) async fn download(
        &self,
        id: &str,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, GraphError> {
        let requested = range.map(RequestedRange::new).transpose()?;
        let redirect = self.graph_get(self.item_url(id, Some("content"))?).await?;
        if redirect.status() != StatusCode::FOUND {
            return Err(GraphError::Status(redirect.status()));
        }
        let location = single_header(&redirect, header::LOCATION)
            .and_then(absolute_url)
            .filter(|url| download_scheme_allowed(&self.base, url))
            .ok_or(GraphError::InvalidDownloadLocation)?;
        drop(redirect);

        // Graph authorizes the first request only. The Location already grants access,
        // and Graph accepts the Range header on the download host, not /content.
        let mut request = self
            .http
            .get(location)
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(range) = &requested {
            request = request.header(header::RANGE, range.header());
        }
        self.token_provider.ensure_request_admission()?;
        let response = request.send().await.map_err(GraphError::transport)?;
        let expected_status = if requested.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        };
        if response.status() != expected_status {
            return Err(if response.status().is_success() {
                GraphError::InvalidDownload
            } else {
                GraphError::DownloadStatus(response.status())
            });
        }
        if !response
            .headers()
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity"))
        {
            return Err(GraphError::InvalidDownload);
        }
        let content_range = if let Some(range) = requested {
            Some(
                range
                    .served_by(&response)
                    .ok_or(GraphError::InvalidDownload)?,
            )
        } else if response.headers().contains_key(header::CONTENT_RANGE) {
            return Err(GraphError::InvalidDownload);
        } else {
            None
        };
        let content_length = content_range
            .as_ref()
            .and_then(|range| range.length)
            .or_else(|| response.content_length());
        let chunks = response.bytes_stream().map_err(GraphError::transport);
        // Enforce the reported span even with a chunked body and no Content-Length.
        let body = stream::try_unfold(
            (chunks, content_length),
            |(mut chunks, mut remaining)| async move {
                match chunks.try_next().await? {
                    Some(chunk) => {
                        if let Some(left) = &mut remaining {
                            *left = left
                                .checked_sub(chunk.len() as u64)
                                .ok_or(GraphError::InvalidDownload)?;
                        }
                        Ok(Some((chunk, (chunks, remaining))))
                    }
                    None if remaining.unwrap_or(0) == 0 => Ok(None),
                    None => Err(GraphError::InvalidDownload),
                }
            },
        )
        .map_err(|error| {
            let kind = if error == GraphError::Timeout {
                io::ErrorKind::TimedOut
            } else {
                io::ErrorKind::Other
            };
            io::Error::new(kind, error)
        });
        Ok(ReadHandle {
            stream: Box::pin(StreamReader::new(Box::pin(body))),
            content_length,
            content_range,
        })
    }
}

fn download_scheme_allowed(_base: &Url, url: &Url) -> bool {
    #[cfg(test)]
    if _base.scheme() == "http" && url.scheme() == "http" {
        return super::is_loopback(url);
    }
    url.scheme() == "https"
}

fn single_header(response: &Response, name: header::HeaderName) -> Option<&str> {
    let mut values = response.headers().get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

struct RequestedRange {
    start: u64,
    end: Option<u64>,
}

impl RequestedRange {
    fn new(range: ByteRange) -> Result<Self, GraphError> {
        let start = range.offset;
        let end = range
            .length
            .map(|n| {
                n.checked_sub(1)
                    .and_then(|n| start.checked_add(n))
                    .ok_or(GraphError::InvalidRange)
            })
            .transpose()?;
        Ok(Self { start, end })
    }

    fn header(&self) -> String {
        let end = self.end.map_or_else(String::new, |n| n.to_string());
        format!("bytes={}-{end}", self.start)
    }

    fn served_by(self, response: &Response) -> Option<ByteRange> {
        let (unit, value) = single_header(response, header::CONTENT_RANGE)?.split_once(' ')?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return None;
        }
        let (span, total) = value.split_once('/')?;
        let (start, end) = span.split_once('-')?;
        let (start, end) = (decimal(start)?, decimal(end)?);
        // A known EOF can shorten a bounded request or complete an open-ended one.
        let expected_end = if total == "*" {
            self.end?
        } else {
            let last = decimal(total)?.checked_sub(1)?;
            self.end.unwrap_or(last).min(last)
        };
        if start != self.start || end != expected_end {
            return None;
        }
        let length = end.checked_sub(start)?.checked_add(1)?;
        if response.headers().contains_key(header::CONTENT_LENGTH)
            && decimal(single_header(response, header::CONTENT_LENGTH)?)? != length
        {
            return None;
        }
        Some(ByteRange {
            offset: start,
            length: Some(length),
        })
    }
}

fn decimal(s: &str) -> Option<u64> {
    s.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| s.parse().ok())
        .flatten()
}
