use super::{preauthenticated_url, GraphClient, GraphError, GraphPage};
use futures_util::{stream, TryStreamExt};
use iris_core_domain::types::{
    progress::ByteRange,
    read_handle::ReadHandle,
    thumbnail::{ImageFormat, ThumbnailResult, ThumbnailSource},
};
use reqwest::{header, Response, StatusCode};
use std::io;
use tokio_util::io::StreamReader;

#[derive(serde::Deserialize)]
struct ThumbnailSet {
    medium: Option<Medium>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct Medium {
    width: u32,
    height: u32,
    url: String,
}

fn check_encoding(response: &Response) -> Result<(), GraphError> {
    if !response
        .headers()
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(GraphError::InvalidDownload);
    }
    Ok(())
}

impl GraphClient {
    async fn fetch(
        &self,
        location: reqwest::Url,
        requested: Option<&RequestedRange>,
    ) -> Result<Response, GraphError> {
        let mut request = self
            .http
            .get(location)
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(range) = requested {
            request = request.header(header::RANGE, range.header());
        }
        self.send(request).await
    }

    pub(super) async fn thumbnail(&self, id: &str) -> Result<Option<ThumbnailResult>, GraphError> {
        let mut endpoint = self.item_url(id, Some("thumbnails"))?;
        endpoint.query_pairs_mut().append_pair("select", "medium");
        let page: GraphPage<ThumbnailSet> = self.json(endpoint).await?;
        let Some(medium) = page.items.into_iter().find_map(|set| set.medium) else {
            return Ok(None);
        };
        if medium.url.is_empty() {
            return Ok(None);
        }
        let location = preauthenticated_url(&self.base, &medium.url)
            .ok_or(GraphError::InvalidDownloadLocation)?;
        let response = self.fetch(location, None).await?;
        if response.status() != StatusCode::OK {
            return Err(GraphError::DownloadStatus(response.status()));
        }
        check_encoding(&response)?;
        if response.headers().contains_key(header::CONTENT_RANGE) {
            return Err(GraphError::InvalidDownload);
        }
        let data = Self::bounded_body(
            response,
            self.limits.max_thumbnail_bytes,
            GraphError::InvalidDownload,
        )
        .await?;
        // Provisional metadata only. The pipeline decodes and measures before caching.
        let format = match data.as_slice() {
            [0xff, 0xd8, 0xff, ..] => ImageFormat::Jpeg,
            bytes if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => ImageFormat::Png,
            bytes if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => {
                ImageFormat::WebP
            }
            _ => return Ok(None),
        };
        Ok(Some(ThumbnailResult {
            data,
            format,
            width: medium.width,
            height: medium.height,
            source: ThumbnailSource::DirectApi,
            duration_secs: None,
            page_count: None,
        }))
    }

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
            .and_then(|raw| preauthenticated_url(&self.base, raw))
            .ok_or(GraphError::InvalidDownloadLocation)?;
        drop(redirect);

        // Graph authorizes the first request only. The Location already grants access,
        // and Graph accepts the Range header on the download host, not /content.
        let response = self.fetch(location, requested.as_ref()).await?;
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
        check_encoding(&response)?;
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
