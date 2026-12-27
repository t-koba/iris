//! Cursor, path, mime and listing helpers for the Google Drive adapter.

use super::*;
use std::time::SystemTime;

pub(super) fn list_cursor(token: Option<String>) -> Option<ListCursor> {
    token.filter(|token| !token.is_empty()).map(ListCursor)
}

/// Opaque pagination cursor for Drive file listings. It binds the logical folder ID
/// seen by the caller to the resolved physical folder and drive so a retargeted
/// shortcut cannot reuse a stale page token. The catalog cursor stays a raw token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct DriveFileCursor {
    #[serde(rename = "l")]
    pub(super) logical: String,
    #[serde(rename = "p")]
    pub(super) physical: String,
    #[serde(rename = "d", default, skip_serializing_if = "Option::is_none")]
    pub(super) drive: Option<String>,
    #[serde(rename = "t")]
    pub(super) token: String,
}

pub(super) fn encode_drive_cursor(
    logical: &str,
    physical: &str,
    drive: Option<&str>,
    token: Option<String>,
) -> Result<Option<ListCursor>, BackendError> {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(None);
    };
    let cursor = DriveFileCursor {
        logical: logical.to_owned(),
        physical: physical.to_owned(),
        drive: drive.map(str::to_owned),
        token,
    };
    serde_json::to_string(&cursor)
        .map(ListCursor)
        .map(Some)
        .map_err(|_| invalid_data("could not encode Google Drive listing cursor"))
}

pub(super) fn decode_drive_cursor(cursor: &str) -> Result<DriveFileCursor, BackendError> {
    let bound: DriveFileCursor =
        serde_json::from_str(cursor).map_err(|_| invalid_data("invalid Drive listing cursor"))?;
    if bound.token.is_empty()
        || !(bound.logical == ROOT_ALIAS || actual_id(&bound.logical))
        || !(bound.physical == ROOT_ALIAS || actual_id(&bound.physical))
        || bound
            .drive
            .as_deref()
            .is_some_and(|drive| !actual_id(drive))
    {
        return Err(invalid_data("invalid Drive listing cursor"));
    }
    Ok(bound)
}

pub(super) fn map_drive_children(
    adapter: &GoogleDriveAdapter,
    dir: &ObjectRef,
    files: Vec<DriveFile>,
    drive_id: Option<&str>,
    parent_key: Option<&str>,
) -> Result<Vec<ListedEntry>, BackendError> {
    files
        .into_iter()
        .map(|mut file| {
            if !actual_id(&file.id)
                || drive_id.is_some_and(|id| file.drive_id.as_deref() != Some(id))
            {
                return Err(invalid_data(
                    "Google Drive listing contains an invalid file or drive ID",
                ));
            }
            let is_shortcut = shortcut_mime(&file.mime_type);
            let export = workspace_export(&file.mime_type);
            let (size, mtime, ctime) =
                content_metadata(&file, (!is_shortcut).then_some(&file), export.is_some());
            file.name = listed_name(&file, &file.name).into_owned();
            let is_dir = display_mime(&file) == Some(FOLDER_MIME_TYPE);
            let display_path =
                child_display_path(&dir.display_path, &drive_path_component(&file.name));
            let name = EntryNameOnly {
                object_ref: adapter.child_ref(
                    dir,
                    file.id,
                    display_path,
                    file.resource_key,
                    parent_key,
                ),
                name: file.name,
                is_dir,
                is_type_known: true,
                is_symlink: is_shortcut,
                is_inaccessible: false,
            };
            Ok(ListedEntry::WithMeta(EntryWithMeta {
                name,
                size,
                mtime,
                ctime,
            }))
        })
        .collect()
}

pub(super) fn q_literal(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

pub(super) fn children_query(parent: &str) -> String {
    format!("{} in parents and trashed = false", q_literal(parent))
}

pub(super) fn drive_path_component(name: &str) -> String {
    if name.is_empty() {
        return "%EMPTY".into();
    }
    let dot_segment = matches!(name, "." | "..");
    let mut component = String::with_capacity(name.len());
    for character in name.chars() {
        if matches!(character, '/' | '\\' | '%') || character.is_control() || dot_segment {
            let mut encoded = [0; 4];
            for byte in character.encode_utf8(&mut encoded).bytes() {
                component.push('%');
                component.push(char::from(b"0123456789ABCDEF"[(byte >> 4) as usize]));
                component.push(char::from(b"0123456789ABCDEF"[(byte & 0x0F) as usize]));
            }
        } else {
            component.push(character);
        }
    }
    component
}

pub(super) fn decode_drive_path_component(component: &str) -> Option<String> {
    if component == "%EMPTY" {
        return Some(String::new());
    }
    let mut decoded = Vec::with_capacity(component.len());
    let mut bytes = component.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
        } else {
            byte
        });
    }
    let name = String::from_utf8(decoded).ok()?;
    // Reject alternate spellings as well as raw separators and dot segments.
    (drive_path_component(&name) == component).then_some(name)
}

pub(super) fn parent_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

pub(super) fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

pub(super) fn split_extension(name: &str) -> (&str, &str) {
    name.rsplit_once('.')
        .filter(|(base, _)| !base.is_empty())
        .map_or((name, ""), |(base, _)| (base, &name[base.len()..]))
}

pub(super) fn media_handle(
    body: crate::google_drive::DriveStream,
    content_length: Option<u64>,
    content_range: Option<ByteRange>,
) -> ReadHandle {
    let body = body.map_err(|error| {
        let kind = match error {
            DriveError::Timeout => io::ErrorKind::TimedOut,
            DriveError::InvalidMediaResponse | DriveError::ExportTooLarge => {
                io::ErrorKind::InvalidData
            }
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, error)
    });
    ReadHandle {
        stream: Box::pin(StreamReader::new(body)),
        content_length,
        content_range,
    }
}

// files.update interprets parent parameters as comma-separated lists.
pub(super) fn move_id(id: &str) -> bool {
    actual_id(id) && !id.contains(',')
}

pub(super) fn single_parent(file: &DriveFile) -> Result<&str, BackendError> {
    match file.parents.as_deref() {
        Some([parent]) if move_id(parent) && parent != &file.id => Ok(parent),
        _ => Err(invalid_data("Google Drive move requires one actual parent")),
    }
}

pub(super) fn shortcut_target_access(shortcut: &DriveFile) -> Result<FileAccess<'_>, BackendError> {
    if shortcut.trashed {
        return Err(invalid_data("Google Drive shortcut is trashed"));
    }
    let invalid = || invalid_data("Google Drive shortcut has no valid target ID");
    let details = shortcut.shortcut_details.as_ref().ok_or_else(invalid)?;
    let id = details
        .target_id
        .as_deref()
        .filter(|id| actual_id(id) && !id.chars().any(char::is_whitespace) && *id != shortcut.id)
        .ok_or_else(invalid)?;
    Ok(FileAccess {
        id,
        key: details.target_resource_key.as_deref(),
    })
}

pub(super) fn display_mime(file: &DriveFile) -> Option<&str> {
    // A shortcut's target MIME hint is for presentation only.
    if shortcut_mime(&file.mime_type) {
        file.shortcut_details
            .as_ref()
            .and_then(|details| details.target_mime_type.as_deref())
    } else {
        Some(&file.mime_type)
    }
}

pub(super) fn listed_name<'a>(file: &DriveFile, name: &'a str) -> std::borrow::Cow<'a, str> {
    if let Some((_, suffix)) = display_mime(file).and_then(workspace_export) {
        if !name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case(&suffix[1..]))
        {
            return format!("{name}{suffix}").into();
        }
    }
    name.into()
}

pub(super) fn child_display_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

pub(super) fn validate_name(name: &str, allow_slash: bool) -> Result<(), BackendError> {
    if matches!(name, "" | "." | "..")
        || (!allow_slash && name.contains('/'))
        || name.chars().any(char::is_control)
    {
        return Err(invalid_data("invalid Google Drive child name"));
    }
    Ok(())
}

pub(super) fn actual_id(id: &str) -> bool {
    !matches!(id, ROOT_ALIAS | SHARED_DRIVE_CATALOG_ROOT_ID) && validate_file_id(id).is_ok()
}

pub(super) fn matches_child(file: &DriveFile, parent: &str, name: &str) -> bool {
    actual_id(&file.id)
        && file.id != parent
        && file.name == name
        && !file.trashed
        && file
            .parents
            .as_deref()
            .is_some_and(|parents| parents == [parent])
}

pub(super) fn shortcut_mime(mime: &str) -> bool {
    mime.trim().eq_ignore_ascii_case(SHORTCUT_MIME_TYPE)
}

pub(super) fn binary_mime(mime: &str) -> bool {
    let mime = mime.trim();
    !native_mime(mime) && mime.parse::<mime_guess::Mime>().is_ok()
}

// Map Workspace MIME types to their export MIME type and filename suffix.
pub(super) fn workspace_export(mime: &str) -> Option<(&'static str, &'static str)> {
    let mime = mime.trim();
    if mime.eq_ignore_ascii_case("application/vnd.google-apps.document") {
        Some((
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ".docx",
        ))
    } else if mime.eq_ignore_ascii_case("application/vnd.google-apps.spreadsheet") {
        Some((
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ".xlsx",
        ))
    } else if mime.eq_ignore_ascii_case("application/vnd.google-apps.presentation") {
        Some((
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ".pptx",
        ))
    } else if mime.eq_ignore_ascii_case("application/vnd.google-apps.drawing") {
        Some(("image/svg+xml", ".svg"))
    } else {
        None
    }
}

pub(super) fn content_metadata(
    alias: &DriveFile,
    content: Option<&DriveFile>,
    is_export: bool,
) -> (Option<u64>, Option<SystemTime>, Option<SystemTime>) {
    // The native size does not describe the export and must not trigger ranged transfers.
    let size = if is_export {
        None
    } else {
        content
            .and_then(|file| file.size.as_deref())
            .and_then(decimal)
    };
    let file = content.unwrap_or(alias);
    (
        size,
        file.modified_time.as_deref().and_then(rfc3339_time),
        file.created_time.as_deref().and_then(rfc3339_time),
    )
}

pub(super) fn invalid_data(message: &'static str) -> BackendError {
    BackendError::Internal(Box::new(io::Error::new(
        io::ErrorKind::InvalidData,
        message,
    )))
}

pub(super) fn backend_error(
    error: DriveError,
    object: &ObjectRef,
    operation: &'static str,
) -> BackendError {
    match error {
        DriveError::InvalidToken
        | DriveError::TokenUnavailable
        | DriveError::Status(StatusCode::UNAUTHORIZED) => {
            BackendError::Auth(AuthErrorDetail {
                message: error.to_string(),
                // Unauthorized does not distinguish expiration from revocation or other failures.
                is_token_expired: false,
            })
        }
        DriveError::Status(StatusCode::FORBIDDEN) => BackendError::PermissionDenied {
            object: Box::new(object.clone()),
            operation,
        },
        DriveError::Status(StatusCode::NOT_FOUND | StatusCode::GONE) => BackendError::NotFound {
            object: Box::new(object.clone()),
        },
        DriveError::Timeout | DriveError::Transport => BackendError::Network(NetworkErrorDetail {
            message: error.to_string(),
            is_timeout: error == DriveError::Timeout,
        }),
        DriveError::Status(status)
            if status.is_server_error()
                || matches!(
                    status,
                    StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                ) =>
        {
            BackendError::Network(NetworkErrorDetail {
                message: error.to_string(),
                is_timeout: matches!(
                    status,
                    StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT
                ),
            })
        }
        // DriveError never retains server bodies, request URLs or Authorization headers.
        _ => BackendError::Internal(Box::new(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_drive_path_component, drive_path_component};
    use std::collections::HashSet;

    #[test]
    fn drive_path_components_round_trip_without_collisions() {
        let mut components = HashSet::new();
        for name in [
            "Sales/EMEA",
            "Sales%2FEMEA",
            "Sales%252FEMEA",
            "Sales%2fEMEA",
            "",
            "%EMPTY",
            ".",
            "..",
            "%2E",
            ".hello",
            "report.pdf",
            "Ops\\Tokyo",
            "Ops%5CTokyo",
            "日本語🗺",
            "line\n",
            "line%0A",
            "\u{0085}",
            "%C2%85",
            "\0",
        ] {
            let component = drive_path_component(name);
            assert_eq!(
                decode_drive_path_component(&component).as_deref(),
                Some(name)
            );
            assert!(components.insert(component));
        }
        for invalid in [
            "", ".", "..", "/", "\\", "\n", "%", "%0", "%ZZ", "%FF", "%2f", "%41", "%2Ex",
            "%EMPTYx",
        ] {
            assert_eq!(decode_drive_path_component(invalid), None, "{invalid:?}");
        }
    }
}
