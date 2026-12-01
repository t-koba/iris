use super::{decimal, invalid_data, status_error, DavPath, WebDavAdapter};
use iris_core_domain::types::{
    error::BackendError,
    metadata::{MetadataLevel, MetadataResult},
    object::ObjectRef,
};
use reqwest::StatusCode;
use std::{
    collections::HashSet,
    time::{Duration, SystemTime},
};
use xml::reader::{ParserConfig2, XmlEvent};

pub(super) const PROPERTIES: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/>
<D:getlastmodified/><D:getcontenttype/><D:getetag/></D:prop></D:propfind>"#;

pub(super) type Propfind = (MetadataResult, Vec<(DavPath, MetadataResult)>);

pub(super) fn parse(
    adapter: &WebDavAdapter,
    object: &ObjectRef,
    requested: &DavPath,
    listing: bool,
    body: &[u8],
) -> Result<Propfind, BackendError> {
    let root = parse_xml(body, adapter.limits.max_multistatus_elements)?;
    if !root.is("multistatus") {
        return Err(invalid_data("expected DAV:multistatus"));
    }
    root.check_container()?;
    let mut own = None;
    let mut children = Vec::new();
    let mut names = HashSet::new();
    for response in root.elements("response") {
        let href = response.required("href")?.value()?;
        let path = adapter
            .base
            .href(href)
            .ok_or_else(|| invalid_data("invalid or out-of-base DAV:href"))?;
        let self_response = path.segments == requested.segments;
        if self_response && own.is_some() {
            return Err(invalid_data(
                "duplicate WebDAV response for requested object",
            ));
        }
        if !self_response {
            let relative = path.segments.strip_prefix(requested.segments.as_slice());
            let Some([child]) = relative.filter(|_| listing) else {
                return Err(invalid_data("WebDAV response exceeds requested Depth"));
            };
            if !names.insert(child.name.clone()) {
                return Err(invalid_data("duplicate WebDAV child name"));
            }
        }
        let meta = metadata(response, || {
            if self_response {
                object.clone()
            } else {
                adapter.make_child(&path, object)
            }
        })?;
        if !meta.is_dir && (path.collection || (self_response && requested.collection)) {
            return Err(invalid_data("file metadata for WebDAV collection URL"));
        }
        if self_response {
            own = Some(meta);
        } else {
            children.push((path, meta));
        }
    }
    let own = own.ok_or_else(|| invalid_data("missing WebDAV response for requested object"))?;
    if listing && !own.is_dir {
        return Err(invalid_data("WebDAV listing target is not a collection"));
    }
    Ok((own, children))
}

fn metadata(
    response: &Element,
    object: impl FnOnce() -> ObjectRef,
) -> Result<MetadataResult, BackendError> {
    response.check_container()?;
    if let Some(status) = response.optional("status")? {
        let status = status_code(status)?;
        if response.elements("propstat").next().is_some() || status.is_success() {
            return Err(invalid_data("invalid WebDAV response status"));
        }
        return Err(status_error(status, &object(), "PROPFIND"));
    }
    let mut meta = MetadataResult {
        level: MetadataLevel::L1,
        is_dir: false,
        size: None,
        mtime: None,
        ctime: None,
        content_type: None,
        etag: None,
    };
    let mut kind = None;
    for propstat in response.elements("propstat") {
        propstat.check_container()?;
        let prop = propstat.required("prop")?;
        prop.check_container()?;
        let status = status_code(propstat.required("status")?)?;
        if status != StatusCode::OK {
            // Missing or forbidden optional properties are normal; never guess the resource type.
            if matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN)
                && prop.optional("resourcetype")?.is_none()
            {
                continue;
            }
            return Err(status_error(status, &object(), "PROPFIND"));
        }
        for field in prop.children.iter().filter(|field| field.dav) {
            match field.name.as_str() {
                "resourcetype" => {
                    if field.optional("redirectref")?.is_some() {
                        return Err(BackendError::Unsupported {
                            operation: "WebDAV redirect reference",
                        });
                    }
                    let collection = field.optional("collection")?;
                    if let Some(node) = collection {
                        if !node.value()?.is_empty() {
                            return Err(invalid_data("invalid DAV:collection"));
                        }
                    }
                    field.check_container()?;
                    set_once(&mut kind, collection.is_some())?;
                }
                "getcontentlength" => {
                    let size = decimal(field.value()?)
                        .ok_or_else(|| invalid_data("invalid DAV:getcontentlength"))?;
                    set_once(&mut meta.size, size)?;
                }
                "getlastmodified" => {
                    let time = chrono::DateTime::parse_from_rfc2822(field.value()?)
                        .map_err(|_| invalid_data("invalid DAV:getlastmodified"))?;
                    let secs = time.timestamp();
                    let delta = Duration::from_secs(secs.unsigned_abs());
                    let time = if secs < 0 {
                        SystemTime::UNIX_EPOCH.checked_sub(delta)
                    } else {
                        SystemTime::UNIX_EPOCH.checked_add(delta)
                    }
                    .ok_or_else(|| invalid_data("DAV:getlastmodified is out of range"))?;
                    set_once(&mut meta.mtime, time)?;
                }
                "getcontenttype" => set_once(&mut meta.content_type, field.value()?.to_owned())?,
                "getetag" => {
                    let value = field.value()?;
                    let quoted = value.strip_prefix("W/").unwrap_or(value);
                    let valid = quoted
                        .strip_prefix('"')
                        .and_then(|tag| tag.strip_suffix('"'))
                        .is_some_and(|tag| {
                            tag.bytes().all(|b| b == 0x21 || (b >= 0x23 && b != 0x7f))
                        });
                    if !valid {
                        return Err(invalid_data("invalid DAV:getetag"));
                    }
                    set_once(&mut meta.etag, value.to_owned())?;
                }
                _ => {}
            }
        }
    }
    meta.is_dir = kind.ok_or_else(|| invalid_data("missing DAV:resourcetype"))?;
    if meta.is_dir {
        meta.size = None;
    }
    Ok(meta)
}

fn set_once<T>(field: &mut Option<T>, value: T) -> Result<(), BackendError> {
    if field.replace(value).is_some() {
        return Err(invalid_data("duplicate WebDAV property"));
    }
    Ok(())
}

fn status_code(node: &Element) -> Result<StatusCode, BackendError> {
    let mut parts = node.value()?.splitn(3, ' ');
    if !matches!(
        parts.next(),
        Some("HTTP/1.0" | "HTTP/1.1" | "HTTP/2" | "HTTP/2.0" | "HTTP/3")
    ) {
        return Err(invalid_data("invalid DAV:status line"));
    }
    parts
        .next()
        .and_then(|code| StatusCode::from_bytes(code.as_bytes()).ok())
        .ok_or_else(|| invalid_data("invalid DAV:status code"))
}

struct Element {
    dav: bool,
    name: String,
    text: String,
    children: Vec<Self>,
}

impl Element {
    fn is(&self, name: &str) -> bool {
        self.dav && self.name == name
    }

    fn elements<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> + 'a {
        self.children.iter().filter(move |child| child.is(name))
    }

    fn optional<'a>(&'a self, name: &str) -> Result<Option<&'a Self>, BackendError> {
        let mut found = self.children.iter().filter(|child| child.is(name));
        let first = found.next();
        if found.next().is_some() {
            return Err(invalid_data("duplicate WebDAV XML element"));
        }
        Ok(first)
    }

    fn required(&self, name: &str) -> Result<&Self, BackendError> {
        self.optional(name)?
            .ok_or_else(|| invalid_data("missing WebDAV XML element"))
    }

    fn check_container(&self) -> Result<(), BackendError> {
        if !self.text.trim().is_empty() {
            return Err(invalid_data("unexpected text in WebDAV XML container"));
        }
        Ok(())
    }

    fn value(&self) -> Result<&str, BackendError> {
        if !self.children.is_empty() {
            return Err(invalid_data("unexpected markup in WebDAV property"));
        }
        Ok(self.text.trim())
    }
}

fn parse_xml(body: &[u8], max_elements: usize) -> Result<Element, BackendError> {
    // xml-rs's pull parser handles namespaces and well-formedness. It accepts internal
    // DTDs, so exclude the declaration before invoking it, including alternate encodings.
    let text = std::str::from_utf8(body).map_err(|_| invalid_data("WebDAV XML is not UTF-8"))?;
    if text.contains('\0') || text.contains("<!DOCTYPE") {
        return Err(invalid_data("WebDAV XML must not contain a DTD or NUL"));
    }
    let mut stack: Vec<Element> = Vec::new();
    let mut root = None;
    let mut count = 0;
    // Attribute duplicate checks in the XML parser are quadratic per element.
    let parser = ParserConfig2::new()
        .allow_multiple_root_elements(false)
        .max_attributes(64);
    for event in parser.create_reader(body) {
        match event.map_err(|_| invalid_data("malformed WebDAV XML"))? {
            XmlEvent::StartDocument { encoding, .. } if !encoding.eq_ignore_ascii_case("UTF-8") => {
                return Err(invalid_data("WebDAV XML is not UTF-8"));
            }
            XmlEvent::StartElement { name, .. } => {
                // DAV properties are shallow. Keep tree traversal and destruction bounded.
                if stack.len() == 32 || count == max_elements {
                    return Err(invalid_data("WebDAV XML exceeds structural limits"));
                }
                count += 1;
                stack.push(Element {
                    dav: name.namespace.as_deref() == Some("DAV:"),
                    name: name.local_name,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            XmlEvent::EndElement { .. } => {
                let node = stack
                    .pop()
                    .ok_or_else(|| invalid_data("invalid WebDAV XML nesting"))?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    set_once(&mut root, node)?;
                }
            }
            XmlEvent::Characters(text) | XmlEvent::CData(text) | XmlEvent::Whitespace(text) => {
                if let Some(node) = stack.last_mut() {
                    node.text.push_str(&text);
                } else if !text.trim().is_empty() {
                    return Err(invalid_data("invalid text outside WebDAV XML root"));
                }
            }
            _ => {}
        }
    }
    root.ok_or_else(|| invalid_data("empty WebDAV XML"))
}
