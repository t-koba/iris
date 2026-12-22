use super::*;

pub(super) fn single_header(response: &Response, name: header::HeaderName) -> Option<&str> {
    let mut values = response.headers().get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

pub(super) fn upload_session(initiation: &Url, response: &Response) -> Result<Url, DriveError> {
    let invalid = DriveError::InvalidUploadSession;
    let location = single_header(response, header::LOCATION).ok_or(invalid)?;
    let url = Url::parse(location).map_err(|_| invalid)?;
    let (_, rest) = location.split_once("://").ok_or(invalid)?;
    let (authority, _) = rest.split_once('/').ok_or(invalid)?;
    let (raw_path, query) = rest[authority.len()..].split_once('?').ok_or(invalid)?;
    // Check the raw authority and path as well: URL parsing can normalize away empty
    // userinfo and dot segments. Do not decode or rebuild the session query.
    if url.origin() != initiation.origin()
        || authority.contains(['@', '\\'])
        || url.fragment().is_some()
        || raw_path != url.path()
        || (raw_path != UPLOAD_PATH && raw_path != initiation.path())
        || query.is_empty()
        || url.query() != Some(query)
    {
        return Err(invalid);
    }
    Ok(url)
}

pub(super) fn acknowledged(response: &Response) -> Option<u64> {
    let end = single_header(response, header::RANGE)?.strip_prefix("bytes=0-")?;
    decimal(end)?.checked_add(1)
}

pub(super) fn native_mime(mime: &str) -> bool {
    mime.get(..NATIVE_MIME_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(NATIVE_MIME_PREFIX))
}

pub(super) fn full_response_length(response: &Response) -> Result<Option<u64>, DriveError> {
    if response.status() != StatusCode::OK || response.headers().contains_key(header::CONTENT_RANGE)
    {
        return Err(DriveError::InvalidMediaResponse);
    }
    Ok(response.content_length())
}

pub(super) fn response_stream(response: Response) -> DriveStream {
    Box::pin(response.bytes_stream().map_err(DriveError::transport))
}

pub(super) fn decimal(value: &str) -> Option<u64> {
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

pub(super) fn range_length(
    response: &Response,
    requested_start: u64,
    requested_end: Option<u64>,
) -> Option<u64> {
    if response.status() != StatusCode::PARTIAL_CONTENT
        || !response
            .headers()
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return None;
    }
    let (unit, value) = single_header(response, header::CONTENT_RANGE)?.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end) = (decimal(start)?, decimal(end)?);
    let eof = match total {
        "*" => None,
        _ => Some(decimal(total)?.checked_sub(1)?),
    };
    // Only a known EOF can shorten a bounded request or complete an open-ended one.
    let expected_end = match eof {
        Some(last) => requested_end.map_or(last, |end| end.min(last)),
        None => requested_end?,
    };
    if start != requested_start || end != expected_end {
        return None;
    }
    let length = end.checked_sub(start)?.checked_add(1)?;
    let values = response.headers().get_all(header::CONTENT_LENGTH);
    let mut values = values.iter();
    if let Some(value) = values.next() {
        if values.next().is_some() || decimal(value.to_str().ok()?)? != length {
            return None;
        }
    }
    Some(length)
}
