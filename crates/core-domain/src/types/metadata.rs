use std::time::SystemTime;

/// How much metadata has been fetched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MetadataLevel {
    /// Listing result (first paint).
    L0,
    /// stat result: size, mtime, kind.
    L1,
    /// Basic metadata: basic EXIF, orientation, attributes.
    L2,
    /// Deep analysis: embedded preview, RAW header, extras.
    L3,
}

#[derive(Clone, Debug)]
pub struct MetadataResult {
    pub level: MetadataLevel,
    pub is_dir: bool,
    /// Whether `is_dir` reflects a known object type rather than incomplete protocol evidence.
    pub is_type_known: bool,
    pub size: Option<u64>,
    pub mtime: Option<SystemTime>,
    pub ctime: Option<SystemTime>,
    pub content_type: Option<String>,
    pub etag: Option<String>,
}

/// Checks the HTTP entity-tag syntax, including syntactically valid weak tags.
pub fn is_valid_http_etag(etag: &str) -> bool {
    let tag = etag.strip_prefix("W/").unwrap_or(etag);
    tag.strip_prefix('"')
        .and_then(|tag| tag.strip_suffix('"'))
        .is_some_and(|tag| {
            tag.bytes()
                .all(|byte| byte == 0x21 || (byte >= 0x23 && byte != 0x7f))
        })
}

/// Checks for a syntactically valid strong HTTP entity tag.
pub fn is_strong_http_etag(etag: &str) -> bool {
    !etag.starts_with("W/") && is_valid_http_etag(etag)
}

#[cfg(test)]
mod tests {
    use super::{is_strong_http_etag, is_valid_http_etag};

    #[test]
    fn http_etag_syntax_accepts_empty_opaque_tag_and_distinguishes_weak_tags() {
        assert!(is_valid_http_etag("\"\""));
        assert!(is_valid_http_etag("W/\"\""));
        assert!(is_strong_http_etag("\"\""));
        assert!(!is_strong_http_etag("W/\"\""));
        for invalid in ["", "unquoted", "\"unterminated", "W/", "\"bad\"tag\""] {
            assert!(!is_valid_http_etag(invalid), "accepted {invalid:?}");
        }
    }
}

/// Media metadata used by filter/index pipelines.
///
/// This is intentionally typed and compact. Display-oriented EXIF rows can
/// continue to live next to it, but filter predicates should depend on this
/// structure instead of parsing localized strings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaMetadata {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub capture_naive_secs: Option<i64>,
    pub capture_offset_min: Option<i16>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
}

impl MediaMetadata {
    /// "Make Model", or just the model when it already starts with the make.
    pub fn camera_label(&self) -> Option<String> {
        let make = self
            .camera_make
            .as_deref()
            .filter(|value| !value.is_empty());
        let model = self
            .camera_model
            .as_deref()
            .filter(|value| !value.is_empty());
        match (make, model) {
            (Some(make), Some(model)) if model.to_lowercase().starts_with(&make.to_lowercase()) => {
                Some(model.to_string())
            }
            (Some(make), Some(model)) => Some(format!("{make} {model}")),
            (Some(value), None) | (None, Some(value)) => Some(value.to_string()),
            (None, None) => None,
        }
    }
}
