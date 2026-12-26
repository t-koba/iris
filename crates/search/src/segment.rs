#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum IndexedKind {
    File = 0,
    Directory = 1,
    Image = 2,
    Video = 3,
    Pdf = 4,
    Other = 255,
}

impl IndexedKind {
    /// Kind of a directory entry, from its extension.
    pub fn for_path(path: impl AsRef<std::path::Path>, is_dir: bool) -> Self {
        use iris_core_domain::media::MediaFormat;
        if is_dir {
            return Self::Directory;
        }
        match MediaFormat::from_path(path) {
            Some(format) if format.is_image() => Self::Image,
            Some(MediaFormat::Video) => Self::Video,
            Some(MediaFormat::Pdf) => Self::Pdf,
            _ => Self::File,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SegmentRecord {
    /// Lossless native path encoding for identity, not permission to access a lossy path.
    pub native_locator: Option<String>,
    pub path: String,
    /// The display path cannot be used to address the original native path.
    pub local_path_is_lossy: bool,
    pub name: String,
    pub size: u64,
    pub mtime_secs: i64,
    pub kind: IndexedKind,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub capture_secs: Option<i64>,
    pub capture_offset_min: Option<i16>,
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub gps_lat: Option<f32>,
    pub gps_lon: Option<f32>,
}

/// One minimal file record for tests; a test overrides only the fields it cares about.
#[cfg(test)]
pub(crate) mod test_support {
    use super::{IndexedKind, SegmentRecord};

    pub(crate) fn record(path: &str, size: u64, mtime_secs: i64) -> SegmentRecord {
        SegmentRecord {
            native_locator: None,
            local_path_is_lossy: false,
            path: path.to_string(),
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            size,
            mtime_secs,
            kind: IndexedKind::File,
            width: None,
            height: None,
            capture_secs: None,
            capture_offset_min: None,
            camera: None,
            lens: None,
            gps_lat: None,
            gps_lon: None,
        }
    }
}
