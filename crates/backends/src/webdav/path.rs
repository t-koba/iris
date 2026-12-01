use super::invalid_input;
use iris_core_domain::types::error::BackendError;
use iris_path_service::url_encode_component;
use reqwest::Url;

/// A credential-free HTTPS collection URL. Parse the original string, before any
/// URL parser can remove dot segments or otherwise reinterpret its path.
#[derive(Clone)]
pub struct WebDavBaseUrl {
    url: Url,
    path: DavPath,
}

impl WebDavBaseUrl {
    pub fn parse(value: &str) -> Result<Self, BackendError> {
        let (mut url, mut path) = absolute_uri(value)
            .ok_or_else(|| invalid_input("invalid WebDAV HTTPS collection URL"))?;
        path.collection = true;
        url.set_path(&format!("/{}", path.wire()));
        Ok(Self { url, path })
    }

    pub(super) fn url(&self, path: &DavPath) -> Url {
        let mut url = self.url.clone();
        if !path.segments.is_empty() {
            url.set_path(&format!("{}{}", self.url.path(), path.wire()));
        }
        url
    }

    pub(super) fn href(&self, href: &str) -> Option<DavPath> {
        let mut path = if href.starts_with('/') {
            uri_path(href)?
        } else {
            let (url, path) = absolute_uri(href)?;
            if url.origin() != self.url.origin() {
                return None;
            }
            path
        };
        if !path.segments.starts_with(&self.path.segments) {
            return None;
        }
        path.segments.drain(..self.path.segments.len());
        Some(path)
    }
}

#[derive(Clone, Default)]
pub(super) struct DavPath {
    pub segments: Vec<Segment>,
    pub collection: bool,
}

impl DavPath {
    pub fn from_names(path: &str) -> Option<Self> {
        Self::parse(path, Segment::from_name)
    }

    pub fn from_wire(path: &str) -> Option<Self> {
        Self::parse(path, Segment::from_wire)
    }

    fn parse(path: &str, segment: fn(&str) -> Option<Segment>) -> Option<Self> {
        if path.is_empty() {
            return Some(Self::default());
        }
        let collection = path.ends_with('/');
        let path = path.strip_suffix('/').unwrap_or(path);
        Some(Self {
            segments: path.split('/').map(segment).collect::<Option<_>>()?,
            collection,
        })
    }

    pub fn wire(&self) -> String {
        let mut path = self
            .segments
            .iter()
            .map(|part| part.wire.as_str())
            .collect::<Vec<_>>()
            .join("/");
        if self.collection && !path.is_empty() {
            path.push('/');
        }
        path
    }

    pub fn display(&self) -> String {
        self.segments
            .iter()
            .map(|part| part.name.as_str())
            .collect::<Vec<_>>()
            .join("/")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Segment {
    wire: String,
    pub name: String,
}

impl Segment {
    pub fn from_name(name: &str) -> Option<Self> {
        valid_name(name).then(|| Self {
            wire: url_encode_component(name),
            name: name.to_owned(),
        })
    }

    fn from_wire(segment: &str) -> Option<Self> {
        let mut wire = String::with_capacity(segment.len());
        let mut name = Vec::with_capacity(segment.len());
        let mut bytes = segment.bytes();
        while let Some(byte) = bytes.next() {
            let byte = match byte {
                b'%' => {
                    let value = (bytes.next()? as char).to_digit(16)? * 16
                        + (bytes.next()? as char).to_digit(16)?;
                    let byte = value as u8;
                    if unreserved(byte) {
                        wire.push(byte as char);
                    } else {
                        // Reserved escapes need not address the same resource as raw reserved chars.
                        const HEX: &[u8; 16] = b"0123456789ABCDEF";
                        wire.push('%');
                        wire.push(HEX[(byte >> 4) as usize] as char);
                        wire.push(HEX[(byte & 15) as usize] as char);
                    }
                    byte
                }
                b if unreserved(b) || b"!$&'()*+,;=:@".contains(&b) => {
                    wire.push(b as char);
                    b
                }
                _ => return None,
            };
            name.push(byte);
        }
        let name = String::from_utf8(name).ok()?;
        valid_name(&name).then_some(Self { wire, name })
    }
}

fn unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn uri_path(path: &str) -> Option<DavPath> {
    DavPath::from_wire(path.strip_prefix('/')?)
}

fn absolute_uri(value: &str) -> Option<(Url, DavPath)> {
    let (scheme, rest) = value.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https")
        || value.contains(['?', '#', '\\'])
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    if authority.is_empty() || authority.contains(['@', '%']) {
        return None;
    }
    let path = if path.is_empty() {
        DavPath::default()
    } else {
        uri_path(path)?
    };
    let url = Url::parse(value).ok()?;
    Some((url, path))
}
