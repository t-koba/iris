use std::path::{Component, Path, PathBuf};

pub fn normalize_relative_display_path(path: &str) -> String {
    let mut normalized = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(segment) => {
                normalized.push(segment.to_string_lossy().to_string());
            }
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    normalized.join("/")
}

pub fn normalize_local_path(path: &Path) -> String {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            // The platform's separator ("\\" on Windows), not a literal "/".
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::Normal(segment) => normalized.push(segment),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = normalized.pop();
            }
        }
    }

    let normalized = normalized.to_string_lossy().to_string();
    if normalized.is_empty() {
        "/".to_string()
    } else {
        normalized
    }
}

pub fn expand_home_path(path: &str) -> Option<String> {
    if path == "~" {
        return dirs_next::home_dir().map(|home| home.to_string_lossy().to_string());
    }

    path.strip_prefix("~/").and_then(|rest| {
        dirs_next::home_dir().map(|home| home.join(rest).to_string_lossy().to_string())
    })
}

/// Why a name typed by the user cannot name a file or folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileNameProblem {
    Empty,
    /// `/` or `\` would address another folder.
    PathSeparator,
    /// `.` and `..` name the folder itself and its parent; on Windows also
    /// device names such as `CON` or `NUL.txt`, which never name a regular file.
    Reserved,
    /// Control characters anywhere; on Windows also `<>:"|?*` and a trailing dot or space.
    InvalidCharacter,
}

/// Checks a single file or folder name (not a path) before it is created or renamed to.
pub fn file_name_problem(name: &str) -> Option<FileNameProblem> {
    file_name_problem_with_slash(name, false)
}

/// Allows a slash only for callers that encode it as part of a virtual name.
pub fn file_name_problem_with_slash(name: &str, allow_slash: bool) -> Option<FileNameProblem> {
    if name.trim().is_empty() {
        return Some(FileNameProblem::Empty);
    }
    if name.contains('\\') || (!allow_slash && name.contains('/')) {
        return Some(FileNameProblem::PathSeparator);
    }
    if name == "." || name == ".." {
        return Some(FileNameProblem::Reserved);
    }
    if cfg!(windows) && windows_reserved_name(name) {
        return Some(FileNameProblem::Reserved);
    }
    if name.chars().any(char::is_control)
        || (cfg!(windows)
            && (name.contains(['<', '>', ':', '"', '|', '?', '*']) || name.ends_with(['.', ' '])))
    {
        return Some(FileNameProblem::InvalidCharacter);
    }
    None
}

/// Windows keeps these device names reserved even with an extension, so
/// `CON.txt` and `COM1.log` still address devices instead of files.
fn windows_reserved_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            stem.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        )
}

pub fn sanitize_file_name(name: &str) -> String {
    let sanitized = name
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => ch,
        })
        .collect::<String>();

    let sanitized = if sanitized.is_empty() {
        "download".to_string()
    } else {
        sanitized
    };

    if cfg!(windows) && windows_reserved_name(&sanitized) {
        format!("_{sanitized}")
    } else {
        sanitized
    }
}

#[cfg(test)]
mod file_name_tests {
    use super::*;

    #[test]
    fn file_name_problem_rejects_names_that_address_other_files() {
        assert_eq!(file_name_problem("  "), Some(FileNameProblem::Empty));
        assert_eq!(
            file_name_problem("a/b"),
            Some(FileNameProblem::PathSeparator)
        );
        assert_eq!(
            file_name_problem("a\\b"),
            Some(FileNameProblem::PathSeparator)
        );
        assert_eq!(file_name_problem(".."), Some(FileNameProblem::Reserved));
        assert_eq!(file_name_problem("."), Some(FileNameProblem::Reserved));
        assert_eq!(
            file_name_problem("a\0b"),
            Some(FileNameProblem::InvalidCharacter)
        );
        assert_eq!(
            file_name_problem("line\nbreak"),
            Some(FileNameProblem::InvalidCharacter)
        );
        assert_eq!(file_name_problem(".hidden"), None);
        assert_eq!(file_name_problem("...and more"), None);
        assert_eq!(file_name_problem("Café 2024"), None);
    }

    #[test]
    fn windows_reserved_name_matches_devices_with_or_without_extensions() {
        for name in [
            "CON", "con", "NUL.txt", "COM1.log", "lpt9", "AUX", "PRN.", "CON .txt",
        ] {
            assert!(windows_reserved_name(name), "{name} should be reserved");
        }
        for name in [
            "CONS",
            "COM",
            "COM0",
            "COM10",
            "LPT",
            "connection.txt",
            ".CON",
            "",
        ] {
            assert!(
                !windows_reserved_name(name),
                "{name} should not be reserved"
            );
        }
    }
}

#[cfg(test)]
mod normalize_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn normalize_local_path_uses_the_native_separator() {
        assert_eq!(
            normalize_local_path(Path::new(r"C:\Users\me")),
            r"C:\Users\me"
        );
        assert_eq!(normalize_local_path(Path::new(r"C:\")), r"C:\");
    }

    #[cfg(unix)]
    #[test]
    fn normalize_local_path_uses_the_native_separator() {
        assert_eq!(normalize_local_path(Path::new("/Users/me")), "/Users/me");
        assert_eq!(normalize_local_path(Path::new("/")), "/");
    }
}
