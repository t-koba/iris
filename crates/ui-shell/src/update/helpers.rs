use crate::i18n::tr;
use crate::messages::{DirectoryMessage, Message, PaneMessage};
use crate::runtime::{app_runtime, BackendErrorGuidance, StorageCategory};
use crate::state::{AppState, DirectoryTarget, PaneLoadState, StorageUsage};
use crate::update::preview::clear_preview_state;
use crate::update::thumbnail::clear_thumbnail_cache;
use iced::futures::SinkExt;
use iced::stream;
use iced::Task;
use iris_core_domain::types::list::ListEntry;
use iris_core_domain::types::metadata::MetadataLevel;
use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const DIRECTORY_HEAD_LIMIT: usize = 100;
const DIRECTORY_BATCH_LIMIT: usize = 500;
const PROJECTION_BATCH_LIMIT: usize = 2_000;
const PROJECTION_BATCH_DELAY: Duration = Duration::from_millis(16);

/// Accumulates streamed rows before publishing a new full UI projection.
/// Initial results remain immediate; later rows flush at a frame-sized interval
/// or a bounded batch size, whichever comes first.
pub(super) struct ProjectionBatch {
    entries: Vec<ListEntry>,
    started_at: Option<tokio::time::Instant>,
}

impl Default for ProjectionBatch {
    fn default() -> Self {
        Self {
            entries: Vec::with_capacity(PROJECTION_BATCH_LIMIT),
            started_at: None,
        }
    }
}

impl ProjectionBatch {
    pub(super) fn push(&mut self, entry: ListEntry) {
        if self.entries.is_empty() {
            self.started_at = Some(tokio::time::Instant::now());
        }
        self.entries.push(entry);
    }

    pub(super) fn extend(&mut self, entries: Vec<ListEntry>) {
        if entries.is_empty() {
            return;
        }
        if self.entries.is_empty() {
            self.started_at = Some(tokio::time::Instant::now());
        }
        self.entries.extend(entries);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.started_at
            .map(|started_at| started_at + PROJECTION_BATCH_DELAY)
    }

    pub(super) fn is_due(&self) -> bool {
        self.entries.len() >= PROJECTION_BATCH_LIMIT
            || self
                .deadline()
                .is_some_and(|deadline| deadline <= tokio::time::Instant::now())
    }

    pub(super) fn take(&mut self) -> Vec<ListEntry> {
        self.started_at = None;
        std::mem::replace(
            &mut self.entries,
            Vec::with_capacity(PROJECTION_BATCH_LIMIT),
        )
    }
}
pub(super) struct FolderOpenGuidance {
    not_found: String,
    permission: String,
    not_a_folder: String,
}

impl FolderOpenGuidance {
    pub(super) fn localized() -> Self {
        Self {
            not_found: tr("folder-error-not-found"),
            permission: tr("folder-error-permission"),
            not_a_folder: tr("folder-error-not-a-folder"),
        }
    }
}

mod directory;
mod layout;
mod storage;

pub use directory::*;
pub use layout::*;
pub use storage::*;

#[cfg(test)]
mod tests {
    use super::directory::folder_open_error;
    use super::storage::clear_disk_cache_dirs;
    use super::*;

    #[test]
    fn directory_signature_distinguishes_backend_identity_for_duplicate_paths() {
        let entry = |backend_id: &str| {
            ListEntry::new(
                ObjectRef {
                    key: ObjectKey {
                        backend_id: BackendId(backend_id.to_string()),
                        stable_id: StableId("same-id".to_string()),
                    },
                    parent_stable_id: None,
                    display_path: "remote:/same-name".to_string(),
                    context: None,
                    local_path_is_lossy: false,
                },
                "same-name".to_string(),
                true,
            )
        };

        let left = vec![entry("remote:first"), entry("remote:second")];
        let mut reversed = vec![entry("remote:second"), entry("remote:first")];

        assert_eq!(directory_signature(&left), directory_signature(&reversed));
        assert_ne!(
            directory_signature(&left[..1]),
            directory_signature(&reversed[..1])
        );
        reversed[0].is_dir = false;
        assert_ne!(directory_signature(&left), directory_signature(&reversed));
    }

    #[tokio::test]
    async fn missing_folder_reports_a_plain_message() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("gone");

        let error = read_directory_task(missing.to_string_lossy().into_owned().into(), false)
            .await
            .expect_err("missing folder");

        assert_eq!(error, tr("folder-error-not-found"));
    }

    #[test]
    fn folder_open_guidance_uses_captured_ui_locale_on_worker() {
        for (ui_locale, worker_locale) in [("en", "ja"), ("ja", "en")] {
            crate::i18n::initialize(Some(ui_locale));
            let guidance = FolderOpenGuidance::localized();
            let cases = [
                (std::io::ErrorKind::NotFound, tr("folder-error-not-found")),
                (
                    std::io::ErrorKind::PermissionDenied,
                    tr("folder-error-permission"),
                ),
                (
                    std::io::ErrorKind::NotADirectory,
                    tr("folder-error-not-a-folder"),
                ),
            ];
            std::thread::spawn(move || {
                crate::i18n::initialize(Some(worker_locale));
                for (kind, expected) in cases {
                    assert_ne!(
                        expected,
                        tr(match kind {
                            std::io::ErrorKind::NotFound => "folder-error-not-found",
                            std::io::ErrorKind::PermissionDenied => "folder-error-permission",
                            std::io::ErrorKind::NotADirectory => "folder-error-not-a-folder",
                            _ => unreachable!(),
                        })
                    );
                    let error = std::io::Error::from(kind);
                    assert_eq!(folder_open_error(&error, &guidance), expected);
                }
                let error = std::io::Error::other("raw OS failure");
                assert_eq!(folder_open_error(&error, &guidance), "raw OS failure");
            })
            .join()
            .unwrap();
        }
        crate::i18n::initialize(None);
    }

    #[test]
    fn read_directory_task_captures_locale_before_worker_handoff() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("gone");

        for (ui_locale, worker_locale) in [("en", "ja"), ("ja", "en")] {
            crate::i18n::initialize(Some(ui_locale));
            let expected = tr("folder-error-not-found");
            let future = read_directory_task(missing.to_string_lossy().into_owned().into(), false);
            let error = std::thread::spawn(move || {
                crate::i18n::initialize(Some(worker_locale));
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("worker runtime")
                    .block_on(future)
                    .expect_err("missing folder")
            })
            .join()
            .expect("worker");
            assert_eq!(error, expected);
        }
        crate::i18n::initialize(None);
    }

    #[cfg(unix)]
    #[test]
    fn pane_paths_resolve_dot_segments_but_keep_symlinked_folders() {
        let temp = tempfile::tempdir().expect("tempdir");
        let real = temp.path().join("real");
        std::fs::create_dir(&real).expect("create real");
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("create link");

        let through_link = link.join("sub").join("..");
        assert_eq!(
            pane_display_path(through_link.to_string_lossy().into_owned()),
            link.to_string_lossy()
        );
        // Nothing is read from disk: a path that does not exist normalizes the same way.
        assert_eq!(
            pane_display_path("/no/such/./dir/../folder".to_string()),
            "/no/such/folder"
        );
    }

    #[tokio::test]
    async fn read_directory_snapshots_hidden_entries_independently_of_current_filter() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("visible.txt"), b"visible").expect("visible file");
        std::fs::write(temp.path().join(".hidden.txt"), b"hidden").expect("hidden file");
        let root = temp.path().to_string_lossy().to_string();

        let visible = read_directory_task(root.clone().into(), false)
            .await
            .expect("read directory");
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "visible.txt");

        let cached = app_runtime().cached_directory_entries(&root, true);
        assert_eq!(cached.len(), 2);
        assert!(cached.iter().any(|entry| entry.name == ".hidden.txt"));
    }

    #[tokio::test]
    async fn read_directory_keeps_all_entries_across_progressive_batch_boundaries() {
        let temp = tempfile::tempdir().expect("tempdir");
        for index in 0..500 {
            std::fs::File::create(temp.path().join(format!("file-{index:03}.txt")))
                .expect("create fixture");
        }
        let cjk_name = "\u{65e5}\u{672c}\u{8a9e}\u{306e}\u{9577}\u{3044}\
                        \u{30d5}\u{30a1}\u{30a4}\u{30eb}\u{540d}.txt";
        std::fs::File::create(temp.path().join(cjk_name)).expect("create CJK fixture");

        let entries = read_directory_task(temp.path().to_string_lossy().into_owned().into(), false)
            .await
            .expect("read directory");

        assert_eq!(entries.len(), 501);
        assert!(entries.iter().any(|entry| entry.name == cjk_name));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_l0_entry_does_not_stat_symlink_target_kind() {
        use super::directory::build_local_l0_entry_safe;

        let temp = tempfile::tempdir().expect("tempdir");
        tokio::fs::create_dir(temp.path().join("target-dir"))
            .await
            .expect("target dir");
        std::os::unix::fs::symlink("target-dir", temp.path().join("link-to-dir")).expect("symlink");

        let mut read_dir = tokio::fs::read_dir(temp.path()).await.expect("read dir");
        let mut symlink_entry = None;
        while let Some(entry) = read_dir.next_entry().await.expect("next entry") {
            if entry.file_name().to_string_lossy() == "link-to-dir" {
                symlink_entry = Some(entry);
                break;
            }
        }

        let entry = build_local_l0_entry_safe(
            symlink_entry.expect("symlink entry"),
            "link-to-dir".to_string(),
            &BackendId("local".to_string()),
            &StableId("parent".to_string()),
        )
        .await;

        assert!(entry.is_symlink);
        assert!(!entry.is_dir);
        assert_eq!(entry.metadata_level, MetadataLevel::L0);
        assert!(entry.metadata_pending());
    }

    #[test]
    fn clear_disk_cache_dirs_removes_all_cache_categories_and_recreates_dirs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let thumbnail_dir = temp.path().join("thumbnails");
        let open_dir = temp.path().join("open-cache");
        let tile_dir = temp.path().join("tiles");
        std::fs::create_dir_all(&thumbnail_dir).expect("thumbnail dir");
        std::fs::create_dir_all(&open_dir).expect("open dir");
        std::fs::create_dir_all(&tile_dir).expect("tile dir");
        std::fs::write(thumbnail_dir.join("thumb.bin"), b"thumb").expect("thumb");
        std::fs::write(open_dir.join("preview"), b"open").expect("preview");
        std::fs::write(tile_dir.join("8-227-100.png"), b"tile").expect("tile");

        clear_disk_cache_dirs(&[thumbnail_dir.clone(), open_dir.clone(), tile_dir.clone()])
            .expect("clear cache dirs");

        for dir in [thumbnail_dir, open_dir, tile_dir] {
            assert!(dir.is_dir());
            assert_eq!(
                std::fs::read_dir(&dir).expect("read dir").count(),
                0,
                "{} should be empty",
                dir.display()
            );
        }
    }
}
