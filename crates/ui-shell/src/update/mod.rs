mod connections;
mod dialogs;
mod directory;
mod file_actions;
pub mod file_ops;
pub mod helpers;
mod interactions;
mod jobs;
pub(crate) mod metadata_hydration;
mod navigation;
pub mod pane;
pub mod preview;
mod remote_transport;
mod settings;
mod sidebar;
mod tabs;
pub mod thumbnail;
pub(crate) mod undo_ops;
mod workspace;

use crate::config::LayoutConfig;
use crate::i18n::{tr, tr_with_locale, LocaleSnapshot};
use crate::input::dnd::{DndState, DndTarget};
use crate::messages::{
    AppMenuCommand, Message, NavigationMessage, PaneMessage, SettingsMessage, SidebarMessage,
};
use crate::runtime::app_runtime;
use crate::state::{
    AppState, DialogState, JobDisplayInfo, ListColumnKind, NotificationSeverity, PaneLoadState,
    PendingFileOperation, PendingUndoAction, PreviewPosition, ResizeState, ResizeTarget,
    SidebarGroup, SidebarItem,
};
use file_ops::*;
use helpers::*;
use iced::clipboard;
use iced::window;
use iced::Task;
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::options::ConflictResolution;
use iris_core_domain::types::progress::ProgressInfo;
use iris_core_domain::types::transfer::JobState;
use preview::{clear_preview_state, refresh_preview_for_selection};
use std::path::Path;
use std::time::Duration;
use thumbnail::*;

/// Source guides are bundled so Help works in installed builds, where the source tree does not exist.
const HELP_DOCUMENT_EN: &str = include_str!("../../../../README.en.md");
const HELP_DOCUMENT_JA: &str = include_str!("../../../../README.md");
const GOOGLE_DRIVE_EN: &str = include_str!("../../../../docs/google-drive.md");
const GOOGLE_DRIVE_JA: &str = include_str!("../../../../docs/google-drive-ja.md");
const ONEDRIVE_EN: &str = include_str!("../../../../docs/onedrive.md");
const ONEDRIVE_JA: &str = include_str!("../../../../docs/onedrive-ja.md");
const WEBDAV_EN: &str = include_str!("../../../../docs/webdav.md");
const WEBDAV_JA: &str = include_str!("../../../../docs/webdav-ja.md");
const SFTP_EN: &str = include_str!("../../../../docs/sftp.md");
const SFTP_JA: &str = include_str!("../../../../docs/sftp-ja.md");
const RELEASE_EN: &str = include_str!("../../../../docs/release.md");
const RELEASE_JA: &str = include_str!("../../../../docs/release-ja.md");
const FFMPEG_CANDIDATE_GUIDE: &str = include_str!("../../../../packaging/macos/ffmpeg-README.md");

const HELP_GUIDES_EN: &[(&str, &str)] = &[
    ("help-guide-google-drive", GOOGLE_DRIVE_EN),
    ("help-guide-onedrive", ONEDRIVE_EN),
    ("help-guide-webdav", WEBDAV_EN),
    ("help-guide-sftp", SFTP_EN),
    ("help-guide-release", RELEASE_EN),
    ("help-guide-ffmpeg", FFMPEG_CANDIDATE_GUIDE),
];
const HELP_GUIDES_JA: &[(&str, &str)] = &[
    ("help-guide-google-drive-japanese", GOOGLE_DRIVE_JA),
    ("help-guide-google-drive-english", GOOGLE_DRIVE_EN),
    ("help-guide-onedrive-japanese", ONEDRIVE_JA),
    ("help-guide-onedrive-english", ONEDRIVE_EN),
    ("help-guide-webdav-japanese", WEBDAV_JA),
    ("help-guide-webdav-english", WEBDAV_EN),
    ("help-guide-sftp-japanese", SFTP_JA),
    ("help-guide-sftp-english", SFTP_EN),
    ("help-guide-release-japanese", RELEASE_JA),
    ("help-guide-release-english", RELEASE_EN),
    ("help-guide-ffmpeg", FFMPEG_CANDIDATE_GUIDE),
];

const HELP_LINK_REWRITE_TARGETS: &[(&str, &str)] = &[
    ("README.md", "help-link-readme"),
    ("README.en.md", "help-link-readme"),
    ("docs/google-drive-ja.md", "help-link-google-drive"),
    ("docs/google-drive.md", "help-link-google-drive"),
    ("docs/onedrive-ja.md", "help-link-onedrive"),
    ("docs/onedrive.md", "help-link-onedrive"),
    ("docs/webdav-ja.md", "help-link-webdav"),
    ("docs/webdav.md", "help-link-webdav"),
    ("docs/sftp-ja.md", "help-link-sftp"),
    ("docs/sftp.md", "help-link-sftp"),
    ("packaging/macos/ffmpeg-README.md", "help-link-ffmpeg"),
    ("docs/release-ja.md#windows", "help-link-release-windows"),
    ("docs/release.md#windows", "help-link-release-windows"),
    ("docs/release-ja.md", "help-link-release"),
    ("docs/release.md", "help-link-release"),
];

fn help_document_for_locale(locale: LocaleSnapshot) -> String {
    let (source, guides) = if locale.is_japanese() {
        (HELP_DOCUMENT_JA, HELP_GUIDES_JA)
    } else {
        (HELP_DOCUMENT_EN, HELP_GUIDES_EN)
    };
    let mut document = rewrite_help_links(source, locale);
    document.push_str("\n\n## ");
    document.push_str(&tr_with_locale(locale, "help-bundled-guides-title", &[]));
    document.push_str("\n\n");
    document.push_str(&tr_with_locale(locale, "help-bundled-guides-note", &[]));
    document.push('\n');
    for (title_key, guide) in guides {
        document.push_str("\n\n---\n\n## ");
        document.push_str(&tr_with_locale(locale, title_key, &[]));
        document.push_str("\n\n");
        document.push_str(guide.trim());
    }
    document
}

fn rewrite_help_links(source: &str, locale: LocaleSnapshot) -> String {
    let mut document = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        let (content, ending) = if let Some(content) = line.strip_suffix("\r\n") {
            (content, "\r\n")
        } else if let Some(content) = line.strip_suffix('\n') {
            (content, "\n")
        } else {
            (line, "")
        };
        document.push_str(&rewrite_help_link_line(content, locale));
        document.push_str(ending);
    }
    document
}

fn rewrite_help_link_line(line: &str, locale: LocaleSnapshot) -> String {
    let mut rewritten = String::with_capacity(line.len());
    let mut cursor = 0;
    while let Some(open_offset) = line[cursor..].find('[') {
        let start = cursor + open_offset;
        let Some((end, target)) = markdown_link_at(line, start) else {
            rewritten.push_str(&line[cursor..=start]);
            cursor = start + 1;
            continue;
        };
        let key = HELP_LINK_REWRITE_TARGETS
            .iter()
            .find(|(known_target, _)| *known_target == target)
            .map(|(_, key)| *key);
        let Some(key) = key else {
            rewritten.push_str(&line[cursor..end]);
            cursor = end;
            continue;
        };
        let replacement_end = if line[end..].starts_with(" / ") {
            let second_start = end + " / ".len();
            markdown_link_at(line, second_start)
                .filter(|(second_end, second_target)| {
                    second_end > &second_start
                        && HELP_LINK_REWRITE_TARGETS
                            .iter()
                            .any(|(known_target, known_key)| {
                                *known_target == *second_target && *known_key == key
                            })
                })
                .map_or(end, |(second_end, _)| second_end)
        } else {
            end
        };
        rewritten.push_str(&line[cursor..start]);
        rewritten.push_str(&tr_with_locale(locale, key, &[]));
        cursor = replacement_end;
    }
    rewritten.push_str(&line[cursor..]);
    rewritten
}

fn markdown_link_at(line: &str, start: usize) -> Option<(usize, &str)> {
    let label_end = start + line.get(start..)?.find("](")?;
    let target_start = label_end + 2;
    let target_end = target_start + line.get(target_start..)?.find(')')?;
    Some((target_end + 1, &line[target_start..target_end]))
}

fn write_help_document(path: &Path, document: &str) -> Result<(), String> {
    if std::fs::read_to_string(path).ok().as_deref() != Some(document) {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(path, document).map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Writes the bundled help next to the app's other data (plain text, which every OS can show)
/// and opens it.
fn open_help_document(locale: LocaleSnapshot) -> Result<(), String> {
    let dir = dirs_next::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("iris")
        .join("help");
    let path = dir.join("Iris-Help.txt");
    let document = help_document_for_locale(locale);
    write_help_document(&path, &document)?;
    open::that(&path).map_err(|error| error.to_string())
}

pub fn update(state: &mut AppState, message: Message) -> Task<Message> {
    // Open tabs and their folders are part of the saved layout; persist them whenever they
    // change instead of relying on some later setting change to write them.
    let saves_tabs = !matches!(message, Message::LayoutConfigLoaded(..));
    let tabs_before = state.tab_layout_fingerprint();
    let task = dispatch(state, message);
    cancel_stale_sftp_open(state);
    #[cfg(windows)]
    gc_stale_retained_move(state);
    if saves_tabs && state.tab_layout_fingerprint() != tabs_before {
        return Task::batch([task, Task::done(Message::SaveLayoutConfig)]);
    }
    task
}

fn cancel_stale_sftp_open(state: &mut AppState) {
    let stale = state
        .pending_sftp_open
        .as_ref()
        .filter(|pending| !state.sftp_open_context_matches(pending))
        .map(|pending| (pending.id.clone(), pending.generation.clone()));
    if let Some((id, generation)) = stale {
        state.pending_sftp_open = None;
        app_runtime().cancel_sftp_connection(&id, &generation);
    }
}

#[cfg(windows)]
fn gc_stale_retained_move(state: &AppState) {
    let active = match &state.active_dialog {
        Some(crate::state::DialogState::RetainedMoveConfirm { job_id, .. }) => Some(job_id),
        _ => None,
    };
    crate::runtime::app_runtime().gc_retained_move_proposals(
        active,
        state.retained_move_preparing.as_ref(),
        state
            .pending_operation
            .as_ref()
            .map(|pending| &pending.job_id),
    );
}

fn dispatch(state: &mut AppState, message: Message) -> Task<Message> {
    #[cfg(windows)]
    let retained_busy = state.retained_move_preparing.is_some()
        || matches!(
            &state.active_dialog,
            Some(crate::state::DialogState::RetainedMoveConfirm { .. })
        );
    #[cfg(not(windows))]
    let retained_busy = false;
    let mutation_is_busy = (state.pending_operation.is_some() || retained_busy)
        && matches!(
            &message,
            Message::Paste
                | Message::DeleteSelected
                | Message::Rename(..)
                | Message::BatchRenameSelected
                | Message::CreateFolder
                | Message::CopyToOtherPane
                | Message::MoveToOtherPane
        );
    if mutation_is_busy {
        state.add_notification(
            NotificationSeverity::Warning,
            tr("notification-operation-busy-title"),
            tr("notification-operation-busy-message"),
            vec![],
        );
        return Task::none();
    }

    if state.context_menu.is_some() && matches!(message, Message::Sidebar(_) | Message::Tab(_)) {
        state.context_menu = None;
    }

    #[cfg(windows)]
    if matches!(
        message,
        Message::RetainedMoveReady(..) | Message::ConfirmRetainedMove(..)
    ) {
        return file_actions::handle(state, message);
    }

    match message {
        Message::ActivatePaneAndRun { pane, message } => {
            state.active_pane = pane.min(1);
            update(state, *message)
        }
        Message::Pane(pane_idx, pane_msg) => pane::handle_pane_message(state, pane_idx, pane_msg),
        Message::Navigation(message) => navigation::handle(state, message),
        Message::Directory(message) => directory::handle(state, message),
        Message::Sidebar(message) => sidebar::handle(state, message),
        Message::Connection(message) => connections::handle(state, message),
        Message::Settings(message) => settings::handle(state, message),
        Message::RemoteTransport(message) => remote_transport::handle(state, message),
        Message::Tab(message) => tabs::handle(state, message),
        Message::DragStart { .. }
        | Message::DragHover(..)
        | Message::DragLeave(..)
        | Message::DragEnd
        | Message::WindowEvent(..)
        | Message::CommitExternalDrop(..)
        | Message::KeyPressed(..)
        | Message::ModifiersChanged(..)
        | Message::Refresh
        | Message::ToggleHiddenFiles
        | Message::WindowResized(..)
        | Message::BeginWindowDrag
        | Message::AppMenuCommand(..)
        | Message::OpenHelpCompleted(..)
        | Message::ConfigFileChanged
        | Message::ResizeStart(..)
        | Message::SystemThemeChanged(..)
        | Message::FocusFilter
        | Message::ClearFilter
        | Message::MouseMoved(..)
        | Message::ResizeEnd => interactions::handle(state, message),
        Message::TogglePreviewPanel
        | Message::ToggleQuickLook
        | Message::CloseQuickLook
        | Message::QuickLookSelectNext
        | Message::QuickLookSelectPrevious
        | Message::TogglePropertiesPanel
        | Message::PreviewDebounced(..)
        | Message::PreviewLoaded(..)
        | Message::DismissNotification(..)
        | Message::PruneExpiredNotifications
        | Message::SkipError(..)
        | Message::AbortJob(..)
        | Message::SetPreviewPosition(..)
        | Message::SetPropertiesPosition(..)
        | Message::FolderStatsLoaded(..)
        | Message::ToggleDualPane
        | Message::SetActivePane(..)
        | Message::DismissResponsiveSidebar
        | Message::DismissResponsiveRightPanel
        | Message::CopyToOtherPane
        | Message::MoveToOtherPane
        | Message::OpenPatternPrompt
        | Message::OpenCommandPalette
        | Message::CloseCommandPalette
        | Message::CommandPaletteInputChanged(..)
        | Message::CommandPaletteMoveNext
        | Message::CommandPaletteMovePrevious
        | Message::ExecuteCommandPaletteSelection
        | Message::ExecuteCommandPaletteIndex(..)
        | Message::SaveLayoutConfig
        | Message::FlushLayoutConfig(..)
        | Message::LayoutConfigLoaded(..)
        | Message::LayoutConfigSaved(..) => workspace::handle(state, message),

        Message::CopySelected
        | Message::CutSelected
        | Message::Paste
        | Message::DeleteSelected
        | Message::Undo
        | Message::ConfirmRemoteUndo
        | Message::Redo
        | Message::OpenSelected
        | Message::CreateFolder
        | Message::Rename(..)
        | Message::BatchRenameSelected
        | Message::BatchRenameModeChanged(..)
        | Message::BatchRenamePatternChanged(..)
        | Message::BatchRenameReplacementChanged(..)
        | Message::BatchRenameStartChanged(..)
        | Message::BatchRenameNumberFirstChanged(..)
        | Message::BatchRenameSeparatorChanged(..)
        | Message::BatchRenamePaddingChanged(..)
        | Message::BatchRenameDateFormatChanged(..)
        | Message::PerformBatchRename
        | Message::RenameCompleted { .. }
        | Message::BatchRenameCompleted { .. }
        | Message::PerformCreateFolder(..)
        | Message::CreateFolderCompleted { .. }
        | Message::PerformDelete
        | Message::OpenObjectCompleted(..)
        | Message::DeleteCompleted { .. }
        | Message::RecordUndoOp { .. }
        | Message::UndoCompleted { .. }
        | Message::RedoCompleted { .. }
        | Message::RsyncBatchCompleted(..)
        | Message::DriveTransferReceiptsCompleted(..)
        | Message::PendingItemCompleted(..)
        | Message::ConflictCheckCompleted(..)
        | Message::SetDeleteUseTrash(..)
        | Message::OpenItemContextMenu { .. }
        | Message::OpenSidebarContextMenu { .. }
        | Message::OpenTabContextMenu { .. }
        | Message::CloseContextMenu
        | Message::ItemActionOpen
        | Message::ItemActionCopy
        | Message::ItemActionCut
        | Message::ItemActionRename
        | Message::ItemActionDelete
        | Message::SidebarContextOpen
        | Message::SidebarContextOpenInNewWindow => file_actions::handle(state, message),

        Message::Dialog(message) => dialogs::handle_dialog(state, message),
        Message::Conflict(message) => dialogs::handle_conflict(state, message),
        Message::Job(message) => jobs::handle(state, message),

        Message::ThumbnailReady(key, thumb) => {
            state.thumbnail_inflight.remove(&key);
            state.thumbnail_inflight_backends.remove(&key);
            if state.thumbnail_canceled.remove(&key) || !thumbnail_cache_key_is_current(state, &key)
            {
                generate_thumbnails(state)
            } else {
                insert_thumbnail_cache(state, key, thumb);
                generate_thumbnails(state)
            }
        }
        Message::ThumbnailFailed(key) => {
            state.thumbnail_inflight.remove(&key);
            state.thumbnail_inflight_backends.remove(&key);
            state.thumbnail_canceled.remove(&key);
            generate_thumbnails(state)
        }
        Message::ThumbnailUnsupported(key) => {
            state.thumbnail_inflight.remove(&key);
            state.thumbnail_inflight_backends.remove(&key);
            if state.thumbnail_canceled.remove(&key) || !thumbnail_cache_key_is_current(state, &key)
            {
                generate_thumbnails(state)
            } else {
                state.thumbnail_unsupported.insert(key);
                generate_thumbnails(state)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::DirectoryMessage;
    use crate::runtime::{
        install_cancel_after_destination_write, install_post_resolution_pause, remove_pause_hook,
        TransferFailure, TransferWriteOutcome,
    };
    use crate::state::DirectoryTarget;
    use crate::test_support::{local_entry, synthetic_remote_entry};

    use iris_core_domain::types::transfer::{JobId, TaskState};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::state::{
        PendingFileItem, PendingFileOperation, PendingUndoAction, ThumbnailCacheKey,
    };
    use crate::undo::{UndoItem, UndoOpKind, UndoableOp};

    #[test]
    fn right_pane_back_and_forward_preserve_history() {
        let mut state = AppState::default();
        state.active_pane = 1;
        {
            let pane = state.pane_mut(1);
            pane.navigation_history = ["/a", "/b", "/c"]
                .map(|path| DirectoryTarget::Path(path.into()))
                .to_vec();
            pane.history_index = 3;
            pane.current_path = "/c".into();
        }

        for (message, expected_path, expected_index) in [
            (NavigationMessage::Back, "/b", 2),
            (NavigationMessage::Back, "/a", 1),
            (NavigationMessage::Forward, "/b", 2),
            (NavigationMessage::Forward, "/c", 3),
        ] {
            let _ = update(&mut state, Message::Navigation(message));
            let pane = state.pane(1);
            assert_eq!(pane.current_path, expected_path);
            assert_eq!(pane.history_index, expected_index);
            assert_eq!(
                pane.navigation_history,
                ["/a", "/b", "/c"].map(|path| DirectoryTarget::Path(path.into()))
            );
        }

        let _ = update(&mut state, Message::Navigation(NavigationMessage::Back));
        let _ = update(
            &mut state,
            Message::Pane(1, PaneMessage::NavigateToPath("/d".into())),
        );
        assert_eq!(state.pane(1).current_path, "/d");
        assert_eq!(
            state.pane(1).navigation_history,
            ["/a", "/b", "/d"].map(|path| DirectoryTarget::Path(path.into()))
        );
        assert_eq!(state.pane(1).history_index, 3);
    }

    #[test]
    fn reset_pane_directory_state_clears_filter_and_selection() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(1);
            pane.entries = vec![local_entry("/tmp/alpha.txt", false)];
            pane.set_filter_query("alpha".to_string());
            pane.select_single(0);
            pane.load_state = PaneLoadState::Failed {
                message: "stale".to_string(),
            };
        }

        reset_pane_directory_state(&mut state, 1);

        let pane = state.pane(1);
        assert!(pane.entries.is_empty());
        assert!(pane.filter_query.is_empty());
        assert!(pane.selected_indices.is_empty());
        assert!(pane.selection_anchor_key.is_none());
        assert!(pane.focused_index.is_none());
        assert_eq!(pane.load_state, PaneLoadState::Idle);
    }

    #[test]
    fn activate_pane_and_run_dispatches_global_actions_to_the_clicked_pane() {
        let mut state = AppState::default();
        state.dual_pane_enabled = true;
        state.active_pane = 0;
        state.pane_mut(0).set_filter_query("alpha".to_string());
        state.pane_mut(1).set_filter_query("bravo".to_string());

        let _ = update(
            &mut state,
            Message::ActivatePaneAndRun {
                pane: 1,
                message: Box::new(Message::ClearFilter),
            },
        );

        assert_eq!(state.active_pane, 1);
        assert_eq!(state.pane(0).filter_query, "alpha");
        assert!(state.pane(1).filter_query.is_empty());
    }

    #[test]
    fn unchanged_directory_poll_marks_full_load_complete() {
        let mut state = AppState::default();
        let path = state.pane(0).current_path.clone();
        let entries = vec![local_entry("/tmp/alpha.txt", false)];
        {
            let pane = state.pane_mut(0);
            pane.entries = entries.clone();
            pane.load_state = PaneLoadState::LoadingMore;
        }

        let _ = update(
            &mut state,
            DirectoryMessage::Polled {
                target: path.into(),
                entries,
            }
            .into(),
        );

        assert_eq!(state.pane(0).load_state, PaneLoadState::Loaded);
    }

    #[test]
    fn directory_load_failure_replaces_loading_with_retryable_failed_state() {
        let mut state = AppState::default();
        state.pane_mut(0).current_path = "/tmp/missing".to_string();
        state.pane_mut(0).load_state = PaneLoadState::LoadingInitial;

        let _ = update(
            &mut state,
            DirectoryMessage::LoadFailed {
                target: "/tmp/missing".to_string().into(),
                error: "not found".to_string(),
            }
            .into(),
        );

        assert_eq!(state.pane(0).load_state.error_message(), Some("not found"));
        assert!(!state.pane(0).load_state.is_loading());
    }

    #[test]
    fn stale_directory_poll_is_ignored() {
        let mut state = AppState::default();
        state.pane_mut(0).current_path = "/tmp/current".to_string();

        let _ = update(
            &mut state,
            DirectoryMessage::Polled {
                target: "/tmp/old".to_string().into(),
                entries: vec![local_entry("/tmp/old/alpha.txt", false)],
            }
            .into(),
        );

        assert!(state.pane(0).entries.is_empty());
        assert_eq!(state.pane(0).load_state, PaneLoadState::Idle);
    }

    #[test]
    fn directory_poll_restores_selection_focus_and_range_anchor_for_same_name_objects() {
        let mut state = AppState::default();
        let target = state.pane(0).directory_target();
        let path = "remote:/current/same.txt";
        let mut selected = synthetic_remote_entry(path, "selected");
        let other = synthetic_remote_entry(path, "other");
        state
            .pane_mut(0)
            .replace_entries(vec![selected.clone(), other.clone()]);
        state.pane_mut(0).select_single(0);

        // A reorder alone does not replace the list or disturb selection.
        let _ = update(
            &mut state,
            DirectoryMessage::Polled {
                target: target.clone(),
                entries: vec![other.clone(), selected.clone()],
            }
            .into(),
        );
        assert_eq!(state.pane(0).selected_indices, [0].into_iter().collect());
        assert_eq!(
            state.pane(0).entry_object_key(0),
            Some(&selected.object_ref.key)
        );

        // A real change forces replacement with the selected object behind its alias.
        selected.size = Some(42);
        let _ = update(
            &mut state,
            DirectoryMessage::Polled {
                target,
                entries: vec![other, selected.clone()],
            }
            .into(),
        );

        let pane = state.pane_mut(0);
        assert_eq!(pane.selected_indices, [1].into_iter().collect());
        assert_eq!(pane.focused_index, Some(1));
        assert_eq!(pane.entry_object_key(1), Some(&selected.object_ref.key));
        assert_eq!(pane.selection_anchor_index(), Some(1));

        pane.focused_index = Some(0);
        pane.select_range_to(1, false);
        assert_eq!(pane.selected_indices, [1].into_iter().collect());
    }

    #[test]
    fn stale_pane_directory_load_is_ignored() {
        let mut state = AppState::default();
        state.pane_mut(1).current_path = "/tmp/current".to_string();

        let _ = update(
            &mut state,
            Message::Pane(
                1,
                PaneMessage::DirectoryLoaded {
                    target: "/tmp/old".to_string().into(),
                    entries: vec![local_entry("/tmp/old/alpha.txt", false)],
                },
            ),
        );

        assert!(state.pane(1).entries.is_empty());
        assert_eq!(state.pane(1).load_state, PaneLoadState::Idle);
    }

    #[test]
    fn directory_batch_load_appends_entries_and_marks_done() {
        let mut state = AppState::default();
        let path = "/tmp/current".to_string();
        state.pane_mut(0).current_path = path.clone();

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::DirectoryHeadLoaded {
                    target: path.clone().into(),
                    entries: vec![local_entry("/tmp/current/beta.txt", false)],
                },
            ),
        );
        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::DirectoryBatchLoaded {
                    target: path.into(),
                    entries: vec![local_entry("/tmp/current/alpha.txt", false)],
                    done: true,
                },
            ),
        );

        assert_eq!(
            state
                .pane(0)
                .visible_entries()
                .map(|(_, entry)| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha.txt", "beta.txt"]
        );
        assert_eq!(state.pane(0).load_state, PaneLoadState::Loaded);
    }

    #[test]
    fn stale_directory_batch_load_is_ignored() {
        let mut state = AppState::default();
        state.pane_mut(0).current_path = "/tmp/current".to_string();
        state.pane_mut(0).load_state = PaneLoadState::LoadingInitial;

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::DirectoryBatchLoaded {
                    target: "/tmp/old".to_string().into(),
                    entries: vec![local_entry("/tmp/old/alpha.txt", false)],
                    done: true,
                },
            ),
        );

        assert!(state.pane(0).entries.is_empty());
        assert_eq!(state.pane(0).load_state, PaneLoadState::LoadingInitial);
    }

    #[test]
    fn thumbnail_completion_clears_inflight_backend_metadata() {
        let mut state = AppState::default();
        let entry = local_entry("/tmp/photo.jpg", false);
        let key = ThumbnailCacheKey::from_entry(&entry);
        state.thumbnail_inflight.insert(key.clone());
        state
            .thumbnail_inflight_backends
            .insert(key.clone(), "local".to_string());

        let _ = update(&mut state, Message::ThumbnailFailed(key.clone()));

        assert!(!state.thumbnail_inflight.contains(&key));
        assert!(!state.thumbnail_inflight_backends.contains_key(&key));
    }

    #[test]
    fn rename_message_starts_inline_rename_for_focused_row() {
        let mut state = AppState::default();
        state
            .pane_mut(0)
            .replace_entries(vec![local_entry("/tmp/old.txt", false)]);

        let _ = update(&mut state, Message::Rename(0));

        let pane = state.pane(0);
        let rename = pane.inline_rename.as_ref().expect("inline rename");
        assert_eq!(rename.original_name, "old.txt");
        assert_eq!(rename.input_value, "old.txt");
        assert_eq!(rename.target.display_path, "/tmp/old.txt");
        assert!(pane.selected_indices.contains(&0));
        assert_eq!(pane.focused_index, Some(0));
        assert!(state.active_dialog.is_none());
    }

    #[test]
    fn inline_rename_validation_error_stays_inline() {
        let mut state = AppState::default();
        state
            .pane_mut(0)
            .replace_entries(vec![local_entry("/tmp/old.txt", false)]);

        let _ = update(&mut state, Message::Rename(0));
        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::InlineRenameInputChanged {
                    index: 0,
                    value: String::new(),
                },
            ),
        );
        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::CommitInlineRename(0)),
        );

        let rename = state
            .pane(0)
            .inline_rename
            .as_ref()
            .expect("inline rename remains open");
        assert_eq!(rename.input_value, "");
        assert!(rename.error_message.is_some());
    }

    fn running_transfer(state: &mut AppState, item_count: usize, max_in_flight: usize) -> JobId {
        static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(8_000_000);
        let job_id = JobId(NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed));
        let items = (0..item_count)
            .map(|index| PendingFileItem {
                source: local_entry(&format!("/src/{index}"), false).object_ref,
                destination_path: format!("/dst/{index}"),
                installed_path: None,
                undoable: true,
            })
            .collect();
        let mut pending =
            PendingFileOperation::new(job_id.clone(), items, false, None, max_in_flight);
        pending.persisted = true;
        pending.rsync_failed = true;
        pending.remember_resolution = Some(ConflictResolution::Overwrite);
        state.pending_operation = Some(pending);
        state.jobs.push(JobDisplayInfo {
            id: job_id.clone(),
            description: String::new(),
            state: JobState::Running,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(item_count as u64),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
        job_id
    }

    fn item_done() -> Result<crate::messages::PendingItemResult, TransferFailure> {
        Ok(crate::messages::PendingItemResult {
            bytes_completed: 10,
            files_completed: 1,
            applied: true,
            installed_path: None,
            undoable: true,
            exact_move: None,
        })
    }

    #[test]
    fn each_finished_transfer_starts_the_next_file() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 5, 2);

        let _ = process_pending_operation(&mut state);
        let pending = state.pending_operation.as_ref().expect("pending");
        assert_eq!((pending.in_flight, pending.current_index), (2, 2));

        let _ = update(
            &mut state,
            Message::PendingItemCompleted(job_id, 1, 0, item_done()),
        );

        let pending = state.pending_operation.as_ref().expect("pending");
        assert_eq!((pending.in_flight, pending.current_index), (2, 3));
    }

    #[test]
    fn stale_transfer_completion_does_not_cancel_the_resumed_job() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 1);
        let _ = process_pending_operation(&mut state);

        let task = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id.clone(),
                0,
                0,
                Err(crate::runtime::STALE_TRANSFER_DISPATCH.into()),
            ),
        );

        assert_eq!(task.units(), 0);
        assert_eq!(state.jobs[0].state, JobState::Running);
        let pending = state.pending_operation.as_ref().expect("pending");
        assert_eq!(pending.job_id, job_id);
        assert_eq!(pending.in_flight, 1);

        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id,
                0,
                0,
                Err(TransferFailure::Canceled(TransferWriteOutcome::NoWrite)),
            ),
        );

        assert_eq!(state.jobs[0].state, JobState::Canceled);
        assert!(state.pending_operation.is_none());
    }

    fn assert_completion_ignored_after_resume(
        result: Result<crate::messages::PendingItemResult, TransferFailure>,
    ) {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 1);
        let runtime = app_runtime();
        runtime.track_running_job_for_test(job_id.clone(), 2);
        let dispatch_generation = runtime.cancel_generation(&job_id);
        let _ = process_pending_operation(&mut state);

        runtime.cancel_job(&job_id);
        state.jobs[0].state = JobState::Canceled;
        let completion =
            Message::PendingItemCompleted(job_id.clone(), 0, dispatch_generation, result);
        runtime.resume_job(&job_id);
        state.jobs[0].state = JobState::Running;
        assert_ne!(runtime.cancel_generation(&job_id), dispatch_generation);

        let task = update(&mut state, completion);

        assert_eq!(task.units(), 0);
        let job = &state.jobs[0];
        assert_eq!(job.state, JobState::Running);
        assert_eq!(job.progress.files_completed, 0);
        assert_eq!(job.progress.bytes_completed, 0);
        assert_eq!(job.progress.bytes_total, None);
        let pending = state.pending_operation.as_ref().expect("resumed operation");
        assert_eq!(pending.job_id, job_id);
        assert_eq!((pending.in_flight, pending.current_index), (1, 1));
    }

    #[test]
    fn queued_cancellation_does_not_cancel_the_resumed_job() {
        assert_completion_ignored_after_resume(Err(TransferFailure::Canceled(
            TransferWriteOutcome::NoWrite,
        )));
    }

    #[test]
    fn queued_success_does_not_advance_the_resumed_job() {
        assert_completion_ignored_after_resume(item_done());
    }

    #[test]
    fn first_transfer_failure_keeps_its_launch_locale() {
        use crate::i18n::{initialize, tr};
        use crate::state::NotificationAction;

        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 1, 1);
        state
            .pending_operation
            .as_mut()
            .unwrap()
            .remember_resolution = None;

        initialize(Some("ja-JP"));
        let launch_title = tr("file-operation-failed-title");
        let stat_error = tr("backend-error-permission");
        // Construct (but never poll) the conflict check and the first transfer it dispatches.
        drop(process_pending_operation(&mut state));
        drop(update(
            &mut state,
            Message::ConflictCheckCompleted(job_id.clone(), 0, Ok(None)),
        ));
        assert_eq!(state.pending_operation.as_ref().unwrap().in_flight, 1);
        let dispatch_generation = app_runtime().cancel_generation(&job_id);

        initialize(Some("en-US"));
        assert_ne!(tr("file-operation-failed-title"), launch_title);
        drop(update(
            &mut state,
            Message::PendingItemCompleted(
                job_id.clone(),
                0,
                dispatch_generation,
                Err(TransferFailure::Error(stat_error.clone())),
            ),
        ));
        initialize(None);

        assert_eq!(state.jobs[0].state, JobState::Failed);
        assert_eq!(state.notifications.len(), 1);
        let notice = &state.notifications[0];
        assert_eq!(notice.severity, NotificationSeverity::Error);
        assert_eq!(notice.title, launch_title);
        assert_eq!(notice.message, stat_error);
        assert!(matches!(
            notice.actions.as_slice(),
            [NotificationAction::Retry(retry), NotificationAction::SkipAndContinue(skip), NotificationAction::AbortAll(abort)]
                if retry == &job_id && skip == &job_id && abort == &job_id
        ));
    }

    #[test]
    fn skip_after_a_failure_skips_the_failed_file_not_the_next_one() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 4, 2);
        let _ = process_pending_operation(&mut state);

        let _ = update(
            &mut state,
            Message::PendingItemCompleted(job_id.clone(), 0, 0, Err("disk full".into())),
        );
        // The other file in flight finishes, but nothing new starts while a decision is pending.
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(job_id.clone(), 1, 0, item_done()),
        );
        let pending = state.pending_operation.as_ref().expect("pending");
        assert_eq!(pending.failed, vec![0]);
        assert_eq!((pending.in_flight, pending.current_index), (0, 2));
        assert_eq!(state.notifications.len(), 1);

        let _ = update(&mut state, Message::SkipError(job_id));

        let pending = state.pending_operation.as_ref().expect("pending");
        assert!(pending.failed.is_empty());
        assert!(pending.skipped.contains(&0), "the failed file was skipped");
        // Files 2 and 3 start; none of them was skipped in place of file 0.
        assert_eq!((pending.in_flight, pending.current_index), (2, 4));
        assert!(
            state.notifications.is_empty(),
            "the decision is no longer offered"
        );
    }

    #[test]
    fn retry_after_a_failure_starts_the_failed_file_again_first() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 3, 1);
        let _ = process_pending_operation(&mut state);
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(job_id.clone(), 0, 0, Err("timeout".into())),
        );

        let _ = update(
            &mut state,
            crate::messages::JobMessage::Retry(job_id.clone()).into(),
        );

        let pending = state.pending_operation.as_ref().expect("pending");
        assert!(pending.failed.is_empty() && pending.retry.is_empty());
        assert!(
            pending.skipped.is_empty(),
            "the retried file was not skipped"
        );
        assert_eq!((pending.in_flight, pending.current_index), (1, 1));
        assert_eq!(
            state
                .jobs
                .iter()
                .find(|job| job.id == job_id)
                .map(|job| job.state.clone()),
            Some(JobState::Running)
        );
    }

    #[test]
    fn dismissing_the_conflict_question_stops_the_transfer() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 1);
        if let Some(pending) = &mut state.pending_operation {
            pending.remember_resolution = None;
        }
        let _ = process_pending_operation(&mut state);
        state.active_dialog = Some(DialogState::Conflict {
            source: local_entry("/src/0", false).object_ref,
            destination_path: "/dst/0".to_string(),
            source_size: 1,
            destination_size: 2,
            source_mtime: None,
            destination_mtime: None,
            remember_choice: false,
        });

        let _ = update(&mut state, crate::messages::DialogMessage::Close.into());

        assert!(state.pending_operation.is_none());
        assert_eq!(
            state
                .jobs
                .iter()
                .find(|job| job.id == job_id)
                .map(|job| job.state.clone()),
            Some(JobState::Canceled)
        );
    }

    #[test]
    fn skip_after_a_failed_conflict_check_moves_past_that_file() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 1);
        if let Some(pending) = &mut state.pending_operation {
            pending.remember_resolution = None;
        }
        let _ = process_pending_operation(&mut state);

        let _ = update(
            &mut state,
            Message::ConflictCheckCompleted(job_id.clone(), 0, Err("unreachable".to_string())),
        );
        let _ = update(&mut state, Message::SkipError(job_id.clone()));

        // The next conflict check is for file 1, not file 0 again.
        let pending = state.pending_operation.as_ref().expect("pending");
        assert_eq!(pending.next_index(), Some(1));
        assert_eq!(pending.in_flight, 0);
        assert!(pending.conflict_check_pending);
    }

    #[test]
    fn toggling_hidden_files_reloads_both_panes() {
        let mut state = AppState::default();
        state.dual_pane_enabled = true;
        state.pane_mut(0).current_path = "/tmp/left".to_string();
        state.pane_mut(1).current_path = "/tmp/right".to_string();
        state.pane_mut(0).load_state = PaneLoadState::Loaded;
        state.pane_mut(1).load_state = PaneLoadState::Loaded;

        let _ = update(&mut state, Message::ToggleHiddenFiles);

        assert!(state.show_hidden_files);
        assert!(state.pane(0).load_state.is_loading());
        assert!(state.pane(1).load_state.is_loading());
    }

    #[test]
    fn inline_rename_rejects_parent_directory_name() {
        let mut state = AppState::default();
        state
            .pane_mut(0)
            .replace_entries(vec![local_entry("/tmp/old.txt", false)]);

        let _ = update(&mut state, Message::Rename(0));
        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::InlineRenameInputChanged {
                    index: 0,
                    value: "..".to_string(),
                },
            ),
        );
        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::CommitInlineRename(0)),
        );

        let rename = state
            .pane(0)
            .inline_rename
            .as_ref()
            .expect("inline rename remains open");
        assert_eq!(
            rename.error_message.as_deref(),
            Some(tr("rename-reserved-name-error").as_str())
        );
    }

    #[test]
    fn create_folder_with_invalid_name_keeps_the_dialog_open() {
        let mut state = AppState::default();
        state.active_dialog = Some(DialogState::CreateFolder {
            input_value: "a/b".to_string(),
        });

        let _ = update(&mut state, Message::PerformCreateFolder("a/b".to_string()));

        assert!(matches!(
            state.active_dialog,
            Some(DialogState::CreateFolder { .. })
        ));
    }

    #[test]
    fn escape_cancels_inline_rename_before_selection_clear() {
        let mut state = AppState::default();
        state
            .pane_mut(0)
            .replace_entries(vec![local_entry("/tmp/old.txt", false)]);
        let _ = update(&mut state, Message::Rename(0));

        let _ = update(
            &mut state,
            Message::KeyPressed(
                iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                iced::keyboard::Modifiers::default(),
            ),
        );

        assert!(state.pane(0).inline_rename.is_none());
        assert!(state.pane(0).selected_indices.contains(&0));
    }

    #[test]
    fn tab_drag_drop_reorders_tabs_and_preserves_active_identity() {
        let mut state = AppState::default();
        state.pane_mut(0).current_path = "/tmp/a".to_string();
        state.open_tab(0);
        state.pane_mut(0).current_path = "/tmp/b".to_string();
        state.open_tab(0);
        state.pane_mut(0).current_path = "/tmp/c".to_string();

        let _ = update(
            &mut state,
            crate::messages::TabMessage::BeginDrag { pane: 0, tab: 0 }.into(),
        );
        let _ = update(
            &mut state,
            crate::messages::TabMessage::DragOver { pane: 0, tab: 2 }.into(),
        );
        let _ = update(&mut state, crate::messages::TabMessage::Drop.into());

        assert!(state.tab_drag_state.is_none());
        assert_eq!(state.pane_tabs(0).active_index(), 1);
        assert_eq!(state.pane(0).current_path, "/tmp/c");
        assert_eq!(state.pane_tabs(0).tabs()[2].current_path, "/tmp/a");
    }

    #[test]
    fn append_filter_token_preserves_text_and_applies_structured_filter() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.entries = vec![
                local_entry("/tmp/photo.jpg", false),
                local_entry("/tmp/report.pdf", false),
            ];
            pane.set_filter_query("photo".to_string());
        }

        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::AppendFilterToken("kind:image".to_string())),
        );

        let pane = state.pane(0);
        assert_eq!(pane.filter_query, "photo kind:image");
        assert_eq!(pane.filter_model.text, "photo");
        assert_eq!(
            pane.filter_model.kinds,
            vec![iris_search::segment::IndexedKind::Image]
        );
        assert_eq!(pane.visible_indices(), &[0]);
    }

    #[test]
    fn date_range_picker_replaces_existing_date_tokens() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.set_filter_query("photo after:2023-01-01 kind:image".to_string());
            pane.filter_date_start_input = "2024-02-03".to_string();
            pane.filter_date_end_input = "2024-02-05".to_string();
        }

        let _ = update(&mut state, Message::Pane(0, PaneMessage::ApplyDateRange));

        let pane = state.pane(0);
        assert_eq!(
            pane.filter_query,
            "text:photo kind:image after:2024-02-03 before:2024-02-05"
        );
        assert_eq!(pane.filter_model.text, "photo");
        assert!(pane.filter_model.date.is_some());
    }

    #[test]
    fn date_range_picker_clear_removes_date_without_losing_other_filters() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.set_filter_query(
                "photo after:2024-02-03 before:2024-02-05 kind:image".to_string(),
            );
            pane.filter_date_start_input = "2024-02-03".to_string();
            pane.filter_date_end_input = "2024-02-05".to_string();
        }

        let _ = update(&mut state, Message::Pane(0, PaneMessage::ClearDateRange));

        let pane = state.pane(0);
        assert_eq!(pane.filter_query, "text:photo kind:image");
        assert!(pane.filter_model.date.is_none());
        assert!(pane.filter_date_start_input.is_empty());
        assert!(pane.filter_date_end_input.is_empty());
    }

    #[test]
    fn invalid_date_range_picker_input_keeps_existing_filter() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.set_filter_query("photo kind:image".to_string());
            pane.filter_date_start_input = "2024-02-30".to_string();
        }

        let _ = update(&mut state, Message::Pane(0, PaneMessage::ApplyDateRange));

        assert_eq!(state.pane(0).filter_query, "photo kind:image");
        assert!(state.pane(0).filter_model.date.is_none());
    }

    #[test]
    fn date_range_calendar_clicks_populate_inputs() {
        let mut state = AppState::default();

        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::SelectDateRangeDay("2024-04-20".to_string())),
        );
        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::SelectDateRangeDay("2024-04-10".to_string())),
        );

        let pane = state.pane(0);
        assert_eq!(pane.filter_date_start_input, "2024-04-10");
        assert_eq!(pane.filter_date_end_input, "2024-04-20");
    }

    #[test]
    fn date_range_calendar_month_navigation_changes_anchor() {
        let mut state = AppState::default();
        state.pane_mut(0).filter_date_anchor =
            Some(chrono::NaiveDate::from_ymd_opt(2024, 4, 15).unwrap());

        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::PreviousDateRangeMonth),
        );
        assert_eq!(
            state.pane(0).filter_date_anchor,
            Some(chrono::NaiveDate::from_ymd_opt(2024, 3, 1).unwrap())
        );

        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::NextDateRangeMonth),
        );
        assert_eq!(
            state.pane(0).filter_date_anchor,
            Some(chrono::NaiveDate::from_ymd_opt(2024, 4, 1).unwrap())
        );
    }

    #[test]
    fn gps_bounds_picker_replaces_existing_gps_filter() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.set_filter_query("photo gps:present kind:image".to_string());
            pane.filter_gps_min_lat_input = "35.0".to_string();
            pane.filter_gps_max_lat_input = "36.0".to_string();
            pane.filter_gps_min_lon_input = "138.5".to_string();
            pane.filter_gps_max_lon_input = "140.0".to_string();
        }

        let _ = update(&mut state, Message::Pane(0, PaneMessage::ApplyGpsBounds));

        let pane = state.pane(0);
        assert_eq!(
            pane.filter_query,
            "text:photo kind:image gps:35,36,138.5,140"
        );
        assert!(matches!(
            pane.filter_model.gps,
            iris_search::filter::GpsFilter::Bounds(_)
        ));
    }

    #[test]
    fn gps_map_selection_updates_inputs_and_filter() {
        let mut state = AppState::default();
        state
            .pane_mut(0)
            .set_filter_query("photo kind:image".to_string());

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::ApplyGpsBoundsFromMap {
                    min_lat: 35.125,
                    max_lat: 36.25,
                    min_lon: 138.5,
                    max_lon: 140.75,
                },
            ),
        );

        let pane = state.pane(0);
        assert_eq!(pane.filter_gps_min_lat_input, "35.125");
        assert_eq!(pane.filter_gps_max_lat_input, "36.25");
        assert_eq!(pane.filter_gps_min_lon_input, "138.5");
        assert_eq!(pane.filter_gps_max_lon_input, "140.75");
        assert_eq!(
            pane.filter_query,
            "text:photo kind:image gps:35.125,36.25,138.5,140.75"
        );
        assert!(matches!(
            pane.filter_model.gps,
            iris_search::filter::GpsFilter::Bounds(_)
        ));
    }

    #[test]
    fn recursive_filter_gps_points_ignore_stale_runs() {
        let mut state = AppState::default();
        let run_id = state.pane_mut(0).begin_recursive_filter().0;

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::RecursiveFilterGpsPoints {
                    run_id: run_id + 1,
                    points: vec![(1.0, 2.0)],
                },
            ),
        );
        assert!(state.pane(0).filter_gps_points.is_empty());

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::RecursiveFilterGpsPoints {
                    run_id,
                    points: vec![(35.5, 139.5)],
                },
            ),
        );
        assert_eq!(state.pane(0).filter_gps_points, vec![(35.5, 139.5)]);
    }

    #[test]
    fn gps_bounds_picker_clear_removes_gps_without_losing_other_filters() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.set_filter_query("photo gps:35,36,138.5,140 kind:image".to_string());
            pane.filter_gps_min_lat_input = "35.0".to_string();
            pane.filter_gps_max_lat_input = "36.0".to_string();
            pane.filter_gps_min_lon_input = "138.5".to_string();
            pane.filter_gps_max_lon_input = "140.0".to_string();
        }

        let _ = update(&mut state, Message::Pane(0, PaneMessage::ClearGpsBounds));

        let pane = state.pane(0);
        assert_eq!(pane.filter_query, "text:photo kind:image");
        assert_eq!(pane.filter_model.gps, iris_search::filter::GpsFilter::Any);
        assert!(pane.filter_gps_min_lat_input.is_empty());
        assert!(pane.filter_gps_max_lat_input.is_empty());
        assert!(pane.filter_gps_min_lon_input.is_empty());
        assert!(pane.filter_gps_max_lon_input.is_empty());
    }

    #[test]
    fn invalid_gps_bounds_picker_input_keeps_existing_filter() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.set_filter_query("photo kind:image".to_string());
            pane.filter_gps_min_lat_input = "91".to_string();
            pane.filter_gps_max_lat_input = "92".to_string();
            pane.filter_gps_min_lon_input = "138.5".to_string();
            pane.filter_gps_max_lon_input = "140.0".to_string();
        }

        let _ = update(&mut state, Message::Pane(0, PaneMessage::ApplyGpsBounds));

        assert_eq!(state.pane(0).filter_query, "photo kind:image");
        assert_eq!(
            state.pane(0).filter_model.gps,
            iris_search::filter::GpsFilter::Any
        );
    }

    #[test]
    fn successful_single_file_messages_record_undo_ops() {
        let mut state = AppState::default();

        let _ = update(
            &mut state,
            Message::RecordUndoOp {
                kind: UndoOpKind::Rename,
                items: vec![UndoItem {
                    source_path: PathBuf::from("/tmp/old.txt"),
                    destination_path: PathBuf::from("/tmp/new.txt"),
                    size: None,
                    mtime: None,
                    trashed_path: None,
                    trash_id: None,
                    normalized_path: None,
                    deletion_instance: None,
                    drive_overwrite: None,
                    drive_transfer_move: None,
                    exact_move: None,
                }],
            },
        );
        let rename = state.undo_journal.pop_undo().unwrap();
        assert_eq!(rename.kind, UndoOpKind::Rename);
        assert_eq!(rename.items[0].source_path, PathBuf::from("/tmp/old.txt"));
        assert_eq!(
            rename.items[0].destination_path,
            PathBuf::from("/tmp/new.txt")
        );

        let _ = update(
            &mut state,
            Message::RecordUndoOp {
                kind: UndoOpKind::CreateFolder,
                items: vec![UndoItem {
                    source_path: PathBuf::from("/tmp/new-folder"),
                    destination_path: PathBuf::from("/tmp/new-folder"),
                    size: None,
                    mtime: None,
                    trashed_path: None,
                    trash_id: None,
                    normalized_path: None,
                    deletion_instance: None,
                    drive_overwrite: None,
                    drive_transfer_move: None,
                    exact_move: None,
                }],
            },
        );
        let create = state.undo_journal.pop_undo().unwrap();
        assert_eq!(create.kind, UndoOpKind::CreateFolder);
        assert_eq!(
            create.items[0].source_path,
            PathBuf::from("/tmp/new-folder")
        );

        let _ = update(
            &mut state,
            Message::RecordUndoOp {
                kind: UndoOpKind::TrashDelete,
                items: vec![UndoItem {
                    source_path: PathBuf::from("/tmp/deleted.txt"),
                    destination_path: PathBuf::from("/tmp/deleted.txt"),
                    size: None,
                    mtime: None,
                    trashed_path: None,
                    trash_id: None,
                    normalized_path: None,
                    deletion_instance: None,
                    drive_overwrite: None,
                    drive_transfer_move: None,
                    exact_move: None,
                }],
            },
        );
        let delete = state.undo_journal.pop_undo().unwrap();
        assert_eq!(delete.kind, UndoOpKind::TrashDelete);
        assert_eq!(
            delete.items[0].source_path,
            PathBuf::from("/tmp/deleted.txt")
        );
    }

    #[test]
    fn failed_single_file_messages_do_not_record_undo_ops() {
        let mut state = AppState::default();

        let _ = update(
            &mut state,
            Message::RenameCompleted {
                original_path: PathBuf::from("/tmp/old.txt"),
                renamed_path: PathBuf::from("/tmp/new.txt"),
                failure_title: tr("notification-rename-failed-title"),
                result: Err("failed".to_string()),
            },
        );

        assert!(!state.undo_journal.can_undo());
    }

    #[tokio::test]
    async fn exact_drive_completions_journal_verified_paths_and_parents() {
        use iris_core_domain::types::object::{BackendId, ObjectKey, ObjectRef, StableId};
        use iris_core_domain::types::operation::{ExactMove, MoveEndpoint};

        for is_move in [false, true] {
            let mut state = AppState::default();
            let endpoint = |parent: &str, path: &str, name: &str| MoveEndpoint {
                object: ObjectRef {
                    key: ObjectKey {
                        backend_id: BackendId("google-drive:journal-test".into()),
                        stable_id: StableId("selected-id".into()),
                    },
                    parent_stable_id: Some(StableId(parent.into())),
                    display_path: path.into(),
                    context: None,
                    local_path_is_lossy: false,
                },
                name: name.into(),
            };
            let receipt = Box::new(ExactMove {
                before: endpoint("parent", "/before/Old%2FName.svg", "Old/Name"),
                after: endpoint(
                    if is_move { "other" } else { "parent" },
                    "/after/New%25Name.svg",
                    "New%Name",
                ),
            });
            let completion = if is_move {
                let job_id = JobId(802_443);
                let mut pending = PendingFileOperation::new(
                    job_id.clone(),
                    vec![PendingFileItem {
                        source: receipt.before.object.clone(),
                        destination_path: "/requested".into(),
                        installed_path: None,
                        undoable: true,
                    }],
                    true,
                    Some(PendingUndoAction::RecordTransfer),
                    1,
                );
                pending.current_index = 1;
                pending.in_flight = 1;
                pending.persisted = true;
                state.pending_operation = Some(pending);
                let generation = app_runtime().cancel_generation(&job_id);
                Message::PendingItemCompleted(
                    job_id,
                    0,
                    generation,
                    Ok(crate::messages::PendingItemResult {
                        bytes_completed: 0,
                        files_completed: 1,
                        applied: true,
                        installed_path: Some(receipt.after.object.display_path.clone()),
                        undoable: true,
                        exact_move: Some(receipt.clone()),
                    }),
                )
            } else {
                Message::RenameCompleted {
                    original_path: PathBuf::from("/old"),
                    renamed_path: PathBuf::from("/requested"),
                    failure_title: String::new(),
                    result: Ok(Some(receipt.clone())),
                }
            };
            let task = update(&mut state, completion);
            drain_completion_tasks(task, &mut state).await;
            let op = state.undo_journal.peek_undo().unwrap();
            assert_eq!(
                op.kind,
                if is_move {
                    UndoOpKind::DriveMove
                } else {
                    UndoOpKind::Rename
                }
            );
            let [item] = op.items.as_slice() else {
                panic!("expected one undo item");
            };
            assert_eq!(item.exact_move.as_ref(), Some(&receipt));
            assert_eq!(
                item.source_path,
                PathBuf::from(&receipt.before.object.display_path)
            );
            assert_eq!(
                item.destination_path,
                PathBuf::from(&receipt.after.object.display_path)
            );
        }
    }

    #[test]
    fn remote_copy_undo_requires_confirmation_without_popping_stack() {
        let mut state = AppState::default();
        let op = UndoableOp {
            kind: UndoOpKind::Copy,
            items: vec![UndoItem {
                source_path: PathBuf::from("/tmp/source.txt"),
                destination_path: PathBuf::from("/__iris_remote__/s3:test/copied.txt"),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };
        state.undo_journal.record(op);

        let _ = update(&mut state, Message::Undo);

        assert_eq!(state.undo_journal.undo_len(), 1);
        assert!(matches!(
            state.active_dialog,
            Some(DialogState::RemoteUndoConfirmation { item_count: 1, .. })
        ));
    }

    #[test]
    fn disabled_remote_copy_undo_warns_without_popping_stack() {
        let mut state = AppState::default();
        state.remote_copy_undo_enabled = false;
        let op = UndoableOp {
            kind: UndoOpKind::Copy,
            items: vec![UndoItem {
                source_path: PathBuf::from("/tmp/source.txt"),
                destination_path: PathBuf::from("/__iris_remote__/s3:test/copied.txt"),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };
        state.undo_journal.record(op);

        let _ = update(&mut state, Message::Undo);

        assert_eq!(state.undo_journal.undo_len(), 1);
        assert!(state.active_dialog.is_none());
        assert_eq!(state.notifications.len(), 1);
    }

    #[test]
    fn undo_completed_success_shows_notification() {
        let mut state = AppState::default();
        let op = UndoableOp {
            kind: UndoOpKind::Move,
            items: vec![UndoItem {
                source_path: PathBuf::from("/tmp/a"),
                destination_path: PathBuf::from("/tmp/b"),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };

        let _ = update(
            &mut state,
            Message::UndoCompleted {
                op,
                redo_op: None,
                failure_title: tr("notification-undo-failed-title"),
                result: Ok(()),
            },
        );

        assert_eq!(state.notifications.len(), 1);
        assert_eq!(state.notifications[0].severity, NotificationSeverity::Info);
    }

    #[test]
    fn failed_undo_keeps_operation_available_for_retry() {
        let mut state = AppState::default();
        let op = UndoableOp {
            kind: UndoOpKind::Copy,
            items: vec![UndoItem {
                source_path: PathBuf::from("/tmp/source.txt"),
                destination_path: PathBuf::from("/tmp/copy.txt"),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };

        let _ = update(
            &mut state,
            Message::UndoCompleted {
                op: op.clone(),
                redo_op: Some(op.clone()),
                failure_title: tr("notification-undo-failed-title"),
                result: Err("delete failed".to_string()),
            },
        );

        assert_eq!(state.undo_journal.pop_undo(), Some(op));
        assert!(!state.undo_journal.can_redo());
    }

    #[test]
    fn failed_redo_keeps_operation_available_for_retry() {
        let mut state = AppState::default();
        let op = UndoableOp {
            kind: UndoOpKind::CreateFolder,
            items: vec![UndoItem {
                source_path: PathBuf::from("/tmp/parent"),
                destination_path: PathBuf::from("/tmp/parent/new"),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };

        let _ = update(
            &mut state,
            Message::RedoCompleted {
                op: op.clone(),
                undo_op: None,
                failure_title: tr("notification-redo-failed-title"),
                result: Err("create failed".to_string()),
            },
        );

        assert_eq!(state.undo_journal.pop_redo(), Some(op));
    }

    fn replay_transfer_with_second_item(
        push_redo: bool,
        second_applied: bool,
        second_undoable: bool,
    ) -> AppState {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 2);
        let op = UndoableOp {
            kind: UndoOpKind::Move,
            items: (0..2)
                .map(|index| UndoItem {
                    source_path: PathBuf::from(format!("/src/{index}")),
                    destination_path: PathBuf::from(format!("/dst/{index}")),
                    size: None,
                    mtime: None,
                    trashed_path: None,
                    trash_id: None,
                    normalized_path: None,
                    deletion_instance: None,
                    drive_overwrite: None,
                    drive_transfer_move: None,
                    exact_move: None,
                })
                .collect(),
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };
        let action = if push_redo {
            PendingUndoAction::PushRedo(op)
        } else {
            PendingUndoAction::RecordOp(op)
        };
        state
            .pending_operation
            .as_mut()
            .expect("pending")
            .undo_action = Some(action);

        let _ = process_pending_operation(&mut state);
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id.clone(),
                0,
                0,
                Ok(crate::messages::PendingItemResult {
                    bytes_completed: 10,
                    files_completed: 1,
                    applied: true,
                    installed_path: Some("/dst/0 (2)".to_string()),
                    undoable: true,
                    exact_move: None,
                }),
            ),
        );
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id,
                1,
                0,
                Ok(crate::messages::PendingItemResult {
                    bytes_completed: 10,
                    files_completed: u64::from(second_applied),
                    applied: second_applied,
                    installed_path: second_applied.then(|| "/dst/1 (2)".to_string()),
                    undoable: second_undoable,
                    exact_move: None,
                }),
            ),
        );
        state
    }

    #[test]
    fn skipped_undo_replay_item_remains_undoable() {
        let mut state = replay_transfer_with_second_item(true, false, true);

        let redo = state.undo_journal.pop_redo().expect("redo entry");
        assert_eq!(redo.items[0].source_path, PathBuf::from("/dst/0 (2)"));
        let undo = state.undo_journal.pop_undo().expect("undo entry");
        assert_eq!(undo.items.len(), 1);
        assert_eq!(undo.items[0].source_path, PathBuf::from("/src/1"));
    }

    #[test]
    fn skipped_redo_replay_item_remains_redoable() {
        let mut state = replay_transfer_with_second_item(false, false, true);

        let undo = state.undo_journal.pop_undo().expect("undo entry");
        assert_eq!(undo.items[0].destination_path, PathBuf::from("/dst/0 (2)"));
        let redo = state.undo_journal.pop_redo().expect("redo entry");
        assert_eq!(redo.items.len(), 1);
        assert_eq!(redo.items[0].source_path, PathBuf::from("/src/1"));
    }

    #[test]
    fn applied_but_not_undoable_replay_item_is_dropped_from_both_stacks() {
        let mut undo_replay = replay_transfer_with_second_item(true, true, false);
        assert!(!undo_replay.undo_journal.can_undo());
        let redo = undo_replay.undo_journal.pop_redo().expect("redo entry");
        assert_eq!(redo.items.len(), 1);
        assert_eq!(redo.items[0].source_path, PathBuf::from("/dst/0 (2)"));

        let mut redo_replay = replay_transfer_with_second_item(false, true, false);
        assert!(!redo_replay.undo_journal.can_redo());
        let undo = redo_replay.undo_journal.pop_undo().expect("undo entry");
        assert_eq!(undo.items.len(), 1);
        assert_eq!(undo.items[0].destination_path, PathBuf::from("/dst/0 (2)"));
    }

    #[test]
    fn pending_completion_moves_transfer_ops_to_expected_stack() {
        let mut state = AppState::default();
        let job_id = JobId(99);
        let op = UndoableOp {
            kind: UndoOpKind::Move,
            items: vec![UndoItem {
                source_path: PathBuf::from("/tmp/a"),
                destination_path: PathBuf::from("/tmp/b"),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };
        let mut pending = PendingFileOperation::new(
            job_id,
            Vec::new(),
            true,
            Some(PendingUndoAction::PushRedo(op.clone())),
            4,
        );
        pending.persisted = true;
        state.pending_operation = Some(pending);

        let _ = process_pending_operation(&mut state);

        assert!(state.undo_journal.can_redo());
        assert_eq!(state.undo_journal.pop_redo().unwrap(), op);
    }

    fn replay_transfer_with_installed_path(
        action: PendingUndoAction,
        installed_path: &str,
    ) -> AppState {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 1, 1);
        state
            .pending_operation
            .as_mut()
            .expect("pending")
            .undo_action = Some(action);

        let _ = process_pending_operation(&mut state);
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id,
                0,
                0,
                Ok(crate::messages::PendingItemResult {
                    bytes_completed: 10,
                    files_completed: 1,
                    applied: true,
                    installed_path: Some(installed_path.to_string()),
                    undoable: true,
                    exact_move: None,
                }),
            ),
        );
        state
    }

    #[test]
    fn undo_replay_records_installed_path_in_redo() {
        let requested = PathBuf::from("/dst/0");
        let installed = PathBuf::from("/dst/0 (2)");
        let original_source = PathBuf::from("/src/0");
        let op = UndoableOp {
            kind: UndoOpKind::Move,
            items: vec![UndoItem {
                source_path: requested,
                destination_path: original_source.clone(),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };

        let mut state = replay_transfer_with_installed_path(
            PendingUndoAction::PushRedo(op),
            installed.to_str().unwrap(),
        );

        let redo = state.undo_journal.pop_redo().expect("redo entry");
        assert_eq!(redo.items[0].source_path, installed);
        assert_eq!(redo.items[0].destination_path, original_source);
    }

    #[test]
    fn redo_replay_records_installed_path_in_undo() {
        let requested = PathBuf::from("/dst/0");
        let installed = PathBuf::from("/dst/0 (2)");
        let op = UndoableOp {
            kind: UndoOpKind::Move,
            items: vec![UndoItem {
                source_path: PathBuf::from("/src/0"),
                destination_path: requested,
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        };

        let mut state = replay_transfer_with_installed_path(
            PendingUndoAction::RecordOp(op),
            installed.to_str().unwrap(),
        );

        let undo = state.undo_journal.pop_undo().expect("undo entry");
        assert_eq!(undo.items[0].destination_path, installed);
        assert_eq!(undo.items[0].source_path, PathBuf::from("/src/0"));
    }

    fn replay_that_fails_before_writing(op: UndoableOp, push_redo: bool) -> (AppState, JobId) {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 1, 1);
        state.pending_operation.as_mut().unwrap().undo_action = Some(if push_redo {
            PendingUndoAction::PushRedo(op)
        } else {
            PendingUndoAction::RecordOp(op)
        });
        let _ = process_pending_operation(&mut state);
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(job_id.clone(), 0, 0, Err("disk full".into())),
        );
        assert!(state.pending_operation.as_ref().is_some_and(|pending| {
            pending.failed == [0]
                && pending
                    .items
                    .iter()
                    .all(|item| item.installed_path.is_none())
        }));
        (state, job_id)
    }

    fn replay_op() -> UndoableOp {
        UndoableOp {
            kind: UndoOpKind::Move,
            items: vec![UndoItem {
                source_path: PathBuf::from("/src/0"),
                destination_path: PathBuf::from("/dst/0"),
                size: None,
                mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
            }],
            performed_at: std::time::SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn aborting_failed_undo_replay_keeps_it_undoable() {
        let op = replay_op();
        let (mut state, job_id) = replay_that_fails_before_writing(op.clone(), true);

        let _ = update(&mut state, Message::AbortJob(job_id));

        assert!(state.pending_operation.is_none());
        assert_eq!(state.undo_journal.pop_undo(), Some(op));
        assert!(!state.undo_journal.can_redo());
    }

    #[test]
    fn aborting_failed_redo_replay_keeps_it_redoable() {
        let op = replay_op();
        let (mut state, job_id) = replay_that_fails_before_writing(op.clone(), false);

        let _ = update(&mut state, Message::AbortJob(job_id));

        assert!(state.pending_operation.is_none());
        assert_eq!(state.undo_journal.pop_redo(), Some(op));
        assert!(!state.undo_journal.can_undo());
    }

    #[test]
    fn canceling_failed_undo_replay_keeps_it_undoable() {
        let op = replay_op();
        let (mut state, job_id) = replay_that_fails_before_writing(op.clone(), true);

        let _ = update(
            &mut state,
            Message::Job(crate::messages::JobMessage::Cancel(job_id)),
        );

        assert!(state.pending_operation.is_none());
        assert_eq!(state.undo_journal.pop_undo(), Some(op));
    }

    fn runtime_cancel_of_unwritten_replay(op: UndoableOp, push_redo: bool) -> AppState {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 1, 1);
        state.pending_operation.as_mut().unwrap().undo_action = Some(if push_redo {
            PendingUndoAction::PushRedo(op)
        } else {
            PendingUndoAction::RecordOp(op)
        });
        let _ = process_pending_operation(&mut state);
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id,
                0,
                0,
                Err(TransferFailure::Canceled(TransferWriteOutcome::NoWrite)),
            ),
        );
        state
    }

    fn two_item_replay_op() -> UndoableOp {
        let mut op = replay_op();
        let first = op.items[0].clone();
        op.items.push(UndoItem {
            source_path: PathBuf::from("/src/1"),
            destination_path: PathBuf::from("/dst/1"),
            ..first
        });
        op
    }

    #[test]
    fn abort_keeps_replay_while_a_transfer_outcome_is_unknown() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 2);
        state.pending_operation.as_mut().unwrap().undo_action =
            Some(PendingUndoAction::PushRedo(two_item_replay_op()));
        let _ = process_pending_operation(&mut state);
        assert_eq!(state.pending_operation.as_ref().unwrap().in_flight, 2);

        let _ = update(&mut state, Message::AbortJob(job_id));

        assert!(state.pending_operation.is_none());
        assert!(!state.undo_journal.can_undo());
        assert!(!state.undo_journal.can_redo());
    }

    #[test]
    fn runtime_cancel_keeps_replay_while_a_sibling_outcome_is_unknown() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 2);
        state.pending_operation.as_mut().unwrap().undo_action =
            Some(PendingUndoAction::PushRedo(two_item_replay_op()));
        let _ = process_pending_operation(&mut state);
        assert_eq!(state.pending_operation.as_ref().unwrap().in_flight, 2);

        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id,
                0,
                0,
                Err(TransferFailure::Canceled(TransferWriteOutcome::NoWrite)),
            ),
        );

        assert!(state.pending_operation.is_none());
        assert!(!state.undo_journal.can_undo());
        assert!(!state.undo_journal.can_redo());
    }

    #[test]
    fn runtime_cancel_of_unwritten_undo_replay_keeps_it_undoable() {
        let op = replay_op();
        let mut state = runtime_cancel_of_unwritten_replay(op.clone(), true);

        assert!(state.pending_operation.is_none());
        assert_eq!(state.undo_journal.pop_undo(), Some(op));
        assert!(!state.undo_journal.can_redo());
    }

    #[test]
    fn runtime_cancel_of_unwritten_redo_replay_keeps_it_redoable() {
        let op = replay_op();
        let mut state = runtime_cancel_of_unwritten_replay(op.clone(), false);

        assert!(state.pending_operation.is_none());
        assert_eq!(state.undo_journal.pop_redo(), Some(op));
        assert!(!state.undo_journal.can_undo());
    }

    fn runtime_cancel_of_may_have_written_replay(op: UndoableOp, push_redo: bool) -> AppState {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 1, 1);
        state.pending_operation.as_mut().unwrap().undo_action = Some(if push_redo {
            PendingUndoAction::PushRedo(op)
        } else {
            PendingUndoAction::RecordOp(op)
        });
        let _ = process_pending_operation(&mut state);
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id,
                0,
                0,
                Err(TransferFailure::Canceled(
                    TransferWriteOutcome::MayHaveWritten,
                )),
            ),
        );
        state
    }

    #[test]
    fn runtime_cancel_of_may_have_written_undo_replay_leaves_replay_stacks_empty() {
        let state = runtime_cancel_of_may_have_written_replay(replay_op(), true);

        assert!(state.pending_operation.is_none());
        assert!(!state.undo_journal.can_undo());
        assert!(!state.undo_journal.can_redo());
    }

    #[test]
    fn runtime_cancel_of_may_have_written_redo_replay_leaves_replay_stacks_empty() {
        let state = runtime_cancel_of_may_have_written_replay(replay_op(), false);

        assert!(state.pending_operation.is_none());
        assert!(!state.undo_journal.can_undo());
        assert!(!state.undo_journal.can_redo());
    }

    /// A replay item is popped before its transfer starts. Even if a real transfer installed
    /// the destination and its completion was only delivered after Abort, the journal entry
    /// must not be resurrected by the abort or by the late success.
    #[tokio::test]
    async fn applied_transfer_completion_withheld_until_abort_leaves_replay_stacks_empty() {
        let temp = tempfile::tempdir().expect("temp directory");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("destination.txt");
        std::fs::write(&source, b"real payload").unwrap();

        let mut state = AppState::default();
        let _ = next_job(&mut state, 3_000_000);
        let (job_id, completion) = start_one_item_copy(
            &mut state,
            &source,
            &destination,
            false,
            Some(PendingUndoAction::PushRedo(replay_op())),
        )
        .await;
        assert_eq!(std::fs::read(&destination).unwrap(), b"real payload");
        assert!(matches!(completion, Message::PendingItemCompleted(..)));

        let _ = update(&mut state, Message::AbortJob(job_id));
        let _ = update(&mut state, completion);

        assert!(state.pending_operation.is_none());
        assert!(!state.undo_journal.can_undo());
        assert!(!state.undo_journal.can_redo());
    }

    /// The runtime observes cancellation only after the real destination write. The completion
    /// carries that evidence, so settling the item must not restore the popped replay entry.
    #[tokio::test]
    async fn cancellation_after_destination_write_does_not_restore_replay() {
        let temp = tempfile::tempdir().expect("temp directory");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("destination.txt");
        std::fs::write(&source, b"real payload").unwrap();

        let mut state = AppState::default();
        let _ = next_job(&mut state, 4_000_000);
        let planned_job_id = file_ops::next_job_id(&state);
        install_cancel_after_destination_write(&planned_job_id);
        let (job_id, completion) = start_one_item_copy(
            &mut state,
            &source,
            &destination,
            false,
            Some(PendingUndoAction::RecordOp(replay_op())),
        )
        .await;
        assert_eq!(job_id, planned_job_id);
        assert_eq!(std::fs::read(&destination).unwrap(), b"real payload");
        assert!(
            matches!(
                &completion,
                Message::PendingItemCompleted(
                    _,
                    _,
                    _,
                    Err(TransferFailure::Canceled(
                        TransferWriteOutcome::Applied { .. }
                    ))
                )
            ),
            "the runtime must report the write it made: {completion:?}"
        );

        let _ = update(&mut state, completion);

        assert!(state.pending_operation.is_none());
        assert_eq!(state.jobs[1].state, JobState::Canceled);
        assert!(!state.undo_journal.can_undo());
        assert!(!state.undo_journal.can_redo());
    }

    /// Cancellation observed between destination resolution and installation is ambiguous:
    /// the runtime must report MayHaveWritten, and no popped replay entry may be restored.
    #[tokio::test]
    async fn may_have_written_at_destination_resolution_clears_replay() {
        let temp = tempfile::tempdir().expect("temp directory");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("destination.txt");
        std::fs::write(&source, b"real payload").unwrap();

        let mut state = AppState::default();
        let _ = next_job(&mut state, 5_000_000);
        let planned_job_id = file_ops::next_job_id(&state);
        let hook = install_post_resolution_pause(&planned_job_id);

        let ((job_id, completion), ()) = tokio::join!(
            start_one_item_copy(
                &mut state,
                &source,
                &destination,
                false,
                Some(PendingUndoAction::RecordOp(replay_op())),
            ),
            async {
                tokio::time::timeout(std::time::Duration::from_secs(10), hook.entered.notified())
                    .await
                    .expect("post-resolution hook was reached");
                crate::runtime::app_runtime().cancel_job(&planned_job_id);
                hook.release.notify_one();
            }
        );
        remove_pause_hook(&planned_job_id);

        assert_eq!(job_id, planned_job_id);
        assert!(!destination.exists());
        match &completion {
            Message::PendingItemCompleted(_, _, _, Err(TransferFailure::Canceled(outcome))) => {
                assert_eq!(*outcome, TransferWriteOutcome::MayHaveWritten);
            }
            other => panic!("unexpected completion: {other:?}"),
        }

        // Mirror the UI job-state transition carried by the Cancel message, which cannot be
        // dispatched while `start_one_item_copy` holds the state borrow.
        state
            .jobs
            .iter_mut()
            .find(|job| job.id == job_id)
            .expect("canceled job")
            .state = JobState::Canceled;
        let _ = update(&mut state, completion);

        assert!(state.pending_operation.is_none());
        assert!(!state.undo_journal.can_undo());
        assert!(!state.undo_journal.can_redo());
    }

    /// A cancellation settlement without an explicit no-write proof is not a no-write proof.
    #[test]
    fn cancellation_settlement_without_write_proof_does_not_restore_replay() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 1, 1);
        state.pending_operation.as_mut().unwrap().undo_action =
            Some(PendingUndoAction::PushRedo(replay_op()));
        let _ = process_pending_operation(&mut state);

        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id,
                0,
                0,
                Err(TransferFailure::Error("transfer canceled".into())),
            ),
        );

        assert!(state.pending_operation.is_none());
        assert!(!state.undo_journal.can_undo());
        assert!(!state.undo_journal.can_redo());
    }

    /// Aborting after a Skip and an unwritten failure must keep the whole replay entry: no
    /// destination was written, so every item stays retryable, skipped or failed alike.
    #[test]
    fn abort_after_skip_and_failure_without_writes_keeps_whole_replay() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 1);
        state.pending_operation.as_mut().unwrap().undo_action =
            Some(PendingUndoAction::PushRedo(two_item_replay_op()));
        let _ = process_pending_operation(&mut state);
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(job_id.clone(), 0, 0, Err("disk full".into())),
        );
        let _ = update(&mut state, Message::SkipError(job_id.clone()));
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(job_id.clone(), 1, 0, Err("disk full".into())),
        );
        let _ = update(&mut state, Message::AbortJob(job_id));

        assert!(state.pending_operation.is_none());
        let restored = state
            .undo_journal
            .pop_undo()
            .expect("whole replay restored");
        assert_eq!(
            restored.items.len(),
            2,
            "the skipped and failed items both stay retryable"
        );
        assert!(!state.undo_journal.can_redo());
    }

    /// A half-finished undo replay keeps its confirmed install redoable; the sibling whose
    /// outcome is unknown is not guessed into either journal.
    #[test]
    fn aborting_partly_applied_undo_replay_journals_only_confirmed_install() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 2);
        state.pending_operation.as_mut().unwrap().undo_action =
            Some(PendingUndoAction::PushRedo(two_item_replay_op()));
        let _ = process_pending_operation(&mut state);
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id.clone(),
                0,
                0,
                Ok(crate::messages::PendingItemResult {
                    bytes_completed: 10,
                    files_completed: 1,
                    applied: true,
                    installed_path: Some("/dst/0".into()),
                    undoable: true,
                    exact_move: None,
                }),
            ),
        );
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(job_id.clone(), 1, 0, Err("disk full".into())),
        );

        let _ = update(&mut state, Message::AbortJob(job_id));

        assert!(state.pending_operation.is_none());
        let redo = state.undo_journal.pop_redo().expect("confirmed install");
        assert_eq!(
            redo.items.len(),
            1,
            "the unknown item must not be journaled"
        );
        assert_eq!(redo.items[0].source_path, PathBuf::from("/dst/0"));
        assert!(!state.undo_journal.can_undo());
    }

    #[test]
    fn aborting_partly_applied_redo_replay_journals_only_confirmed_install() {
        let mut state = AppState::default();
        let job_id = running_transfer(&mut state, 2, 2);
        state.pending_operation.as_mut().unwrap().undo_action =
            Some(PendingUndoAction::RecordOp(two_item_replay_op()));
        let _ = process_pending_operation(&mut state);
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(
                job_id.clone(),
                0,
                0,
                Ok(crate::messages::PendingItemResult {
                    bytes_completed: 10,
                    files_completed: 1,
                    applied: true,
                    installed_path: Some("/dst/0".into()),
                    undoable: true,
                    exact_move: None,
                }),
            ),
        );
        let _ = update(
            &mut state,
            Message::PendingItemCompleted(job_id.clone(), 1, 0, Err("disk full".into())),
        );

        let _ = update(&mut state, Message::AbortJob(job_id));

        assert!(state.pending_operation.is_none());
        let undo = state.undo_journal.pop_undo().expect("confirmed install");
        assert_eq!(
            undo.items.len(),
            1,
            "the unknown item must not be journaled"
        );
        assert_eq!(undo.items[0].destination_path, PathBuf::from("/dst/0"));
        assert!(!state.undo_journal.can_redo());
    }

    #[test]
    fn recursive_filter_batches_ignore_stale_runs() {
        let mut state = AppState::default();
        let (run_id, _) = state.pane_mut(0).begin_recursive_filter();
        let stale = run_id.wrapping_add(1);

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::RecursiveFilterBatch {
                    run_id: stale,
                    entries: vec![local_entry("/tmp/stale.txt", false)],
                    scanned: 1,
                    matched: 1,
                    done: true,
                },
            ),
        );

        assert!(state.pane(0).entries.is_empty());
        assert!(state.pane(0).filter_recursive_running);

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::RecursiveFilterBatch {
                    run_id,
                    entries: vec![local_entry("/tmp/live.txt", false)],
                    scanned: 2,
                    matched: 1,
                    done: true,
                },
            ),
        );

        let pane = state.pane(0);
        assert_eq!(pane.entries.len(), 1);
        assert_eq!(pane.entries[0].name, "live.txt");
        assert_eq!(pane.filter_recursive_scanned, 2);
        assert_eq!(pane.filter_recursive_matched, 1);
        assert!(!pane.filter_recursive_running);
        assert_eq!(pane.load_state, PaneLoadState::Loaded);
    }

    #[test]
    fn recursive_filter_hits_reuse_normal_selection_and_preview_paths() {
        let mut state = AppState::default();
        state.preview_panel_visible = true;
        state.active_pane = 0;
        let (run_id, _) = state.pane_mut(0).begin_recursive_filter();
        let hit = local_entry("/tmp/root/nested/report.pdf", false);
        let expected_ref = hit.object_ref.clone();

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::RecursiveFilterBatch {
                    run_id,
                    entries: vec![hit],
                    scanned: 10,
                    matched: 1,
                    done: true,
                },
            ),
        );
        let _ = update(&mut state, Message::Pane(0, PaneMessage::SelectItem(0)));

        let selected_refs = state.pane(0).selected_object_refs();
        assert_eq!(selected_refs.len(), 1);
        assert_eq!(selected_refs[0].key, expected_ref.key);
        assert_eq!(
            selected_refs[0].parent_stable_id,
            expected_ref.parent_stable_id
        );
        assert_eq!(selected_refs[0].display_path, expected_ref.display_path);
        assert_eq!(state.preview_target_key.as_ref(), Some(&expected_ref.key));
        assert!(state.preview_loading);
    }

    #[tokio::test]
    async fn preview_loads_exact_same_name_object_and_ignores_stale_results() {
        let mut state = AppState::default();
        state.preview_panel_visible = true;
        let path = "remote:/current/same.mp4";
        let first = synthetic_remote_entry(path, "first");
        let second = synthetic_remote_entry(path, "second");
        let first_key = first.object_ref.key.clone();
        let second_key = second.object_ref.key.clone();
        let first_thumb = iced::widget::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
        let second_thumb = iced::widget::image::Handle::from_rgba(1, 1, vec![255, 0, 0, 255]);
        for (entry, handle) in [(&first, &first_thumb), (&second, &second_thumb)] {
            insert_thumbnail_cache(
                &mut state,
                ThumbnailCacheKey::from_entry(entry),
                crate::messages::ThumbnailData {
                    handle: handle.clone(),
                    memory_len: 4,
                },
            );
        }
        state.pane_mut(0).replace_entries(vec![first, second]);
        let _ = update(&mut state, Message::Pane(0, PaneMessage::SelectItem(0)));
        let old_version = state.preview_request_version;
        let _ = update(&mut state, Message::Pane(0, PaneMessage::SelectItem(1)));
        let version = state.preview_request_version;
        assert_ne!(version, old_version);
        assert_eq!(state.preview_target_key.as_ref(), Some(&second_key));

        // The version and full key independently guard completion.
        for (version, key) in [(old_version, second_key), (version, first_key)] {
            let _ = update(&mut state, Message::PreviewLoaded(version, key, None));
            assert!(state.preview_loading);
            assert!(!state.preview_failed);
        }

        // The real load uses the cache for video, so no backend or IO is needed.
        let load = update(&mut state, Message::PreviewDebounced(version));
        let mut messages = collect_task_messages(load).await;
        assert_eq!(messages.len(), 1);
        let _ = update(&mut state, messages.pop().unwrap());
        assert!(!state.preview_loading);
        assert!(matches!(state.preview_data,
            Some(crate::state::PreviewData::Video { thumbnail: Some(handle), .. }) if handle == second_thumb
        ));
    }

    #[test]
    fn quick_look_toggle_opens_and_requests_preview() {
        let mut state = AppState::default();
        state.active_pane = 0;
        {
            let pane = state.pane_mut(0);
            pane.entries = vec![local_entry("/tmp/report.pdf", false)];
            pane.sort_entries();
            pane.select_single(0);
        }

        let _ = update(&mut state, Message::ToggleQuickLook);

        assert!(state.quick_look_open);
        assert_eq!(
            state.preview_target_key.as_ref(),
            state.pane(0).entry_object_key(0)
        );
        assert!(state.preview_loading);
    }

    #[test]
    fn quick_look_close_clears_private_preview_state() {
        let mut state = AppState::default();
        state.quick_look_open = true;
        state.preview_target_key = Some(local_entry("/tmp/report.pdf", false).object_ref.key);
        state.preview_loading = true;

        let _ = update(&mut state, Message::CloseQuickLook);

        assert!(!state.quick_look_open);
        assert!(state.preview_target_key.is_none());
        assert!(!state.preview_loading);
    }

    #[test]
    fn quick_look_next_moves_single_selection_and_refreshes_preview() {
        let mut state = AppState::default();
        state.quick_look_open = true;
        state.keyboard_modifiers = iced::keyboard::Modifiers::SHIFT;
        {
            let pane = state.pane_mut(0);
            pane.entries = vec![
                local_entry("/tmp/alpha.txt", false),
                local_entry("/tmp/bravo.txt", false),
            ];
            pane.sort_entries();
            pane.select_single(0);
        }

        let _ = update(&mut state, Message::QuickLookSelectNext);

        let pane = state.pane(0);
        assert_eq!(pane.focused_index, Some(1));
        assert_eq!(pane.selected_indices, [1].into_iter().collect());
        assert_eq!(state.preview_target_key.as_ref(), pane.entry_object_key(1));
        assert!(state.preview_loading);
    }

    #[test]
    fn command_palette_pattern_replaces_only_visible_matches() {
        let mut state = AppState::default();
        let pane = state.active_pane_mut();
        pane.replace_entries(vec![
            local_entry("/tmp/[a]+é.txt", false),
            local_entry("/tmp/[a]+é.TXT", true),
            local_entry("/tmp/[a]+🌸.txt", true),
            local_entry("/tmp/[a]+\n.\n.txt", true),
            local_entry("/tmp/x[a]+é.txt", true),
        ]);
        pane.set_filter_query("kind:folder".into());
        let first = pane
            .visible_indices()
            .iter()
            .copied()
            .find(|i| [2, 3].contains(i))
            .unwrap();
        pane.select_single(1);
        let _ = update(&mut state, Message::OpenCommandPalette);
        let _ = update(
            &mut state,
            Message::CommandPaletteInputChanged("select_by_pattern".into()),
        );
        let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);
        for pattern in ["", "[a]+??.txt"] {
            let _ = update(
                &mut state,
                Message::CommandPaletteInputChanged(pattern.into()),
            );
            let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);
            assert!(state.pattern_prompt.as_ref().unwrap().error.is_some());
            assert_eq!(state.active_pane().selected_indices, [1].into());
        }
        let _ = update(
            &mut state,
            Message::CommandPaletteInputChanged("[a]+?*.txt".into()),
        );
        let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);
        assert!(!state.command_palette_open);
        let pane = state.active_pane();
        assert_eq!(pane.selected_indices, [2, 3].into());
        assert_eq!(pane.focused_index, Some(first));
        assert_eq!(pane.selection_anchor_index(), Some(first));
        assert_eq!(pane.filter_query, "kind:folder");
    }

    #[test]
    fn command_palette_pattern_rejects_changed_folder_and_cancels() {
        let mut state = AppState::default();
        let _ = update(&mut state, Message::OpenPatternPrompt);
        let pane = state.active_pane_mut();
        pane.current_path = "/other".into();
        pane.replace_entries(vec![
            local_entry("/other/a", false),
            local_entry("/other/b", false),
        ]);
        pane.select_single(1);
        let _ = update(&mut state, Message::CommandPaletteInputChanged("*".into()));
        let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);
        assert_eq!(
            state.pattern_prompt.as_ref().unwrap().error,
            Some("pattern-folder-changed")
        );
        let _ = update(&mut state, Message::CloseCommandPalette);
        assert!(state.pattern_prompt.is_none());
        assert_eq!(state.active_pane().selected_indices, [1].into());
    }

    #[test]
    fn command_palette_input_resets_selection() {
        let mut state = AppState::default();
        state.command_palette_open = true;
        state.command_palette_selected = 3;

        let _ = update(
            &mut state,
            Message::CommandPaletteInputChanged("quick".to_string()),
        );

        assert_eq!(state.command_palette_query, "quick");
        assert_eq!(state.command_palette_selected, 0);
    }

    #[test]
    fn command_palette_execute_dispatches_selected_command_and_closes() {
        let mut state = AppState::default();
        state.command_palette_open = true;
        state.command_palette_query = "quick".to_string();

        let _ = update(&mut state, Message::ExecuteCommandPaletteSelection);

        assert!(!state.command_palette_open);
        assert!(state.command_palette_query.is_empty());
        assert!(state.quick_look_open);
    }

    #[test]
    fn edit_path_starts_path_bar_editing() {
        let mut state = AppState::default();
        state.active_pane = 0;
        state.pane_mut(0).current_path = "/tmp".to_string();

        let _ = update(&mut state, NavigationMessage::EditPath { pane: 0 }.into());

        let pane = state.pane(0);
        assert!(pane.path_editing);
        assert_eq!(pane.path_input, "/tmp");
    }

    #[test]
    fn edit_path_targets_requested_pane() {
        let mut state = AppState::default();
        state.active_pane = 0;
        state.pane_mut(0).path_editing = true;
        state.pane_mut(0).path_input = "/tmp/old".to_string();
        state.pane_mut(0).path_suggestions = vec![crate::state::PathSuggestion {
            label: "/tmp/old-child".to_string(),
            value: "/tmp/old-child".to_string(),
        }];
        state.pane_mut(0).path_suggestion_selected = Some(0);
        state.pane_mut(1).current_path = "/var".to_string();

        let _ = update(&mut state, NavigationMessage::EditPath { pane: 1 }.into());

        assert_eq!(state.active_pane, 1);
        assert!(!state.pane(0).path_editing);
        assert!(state.pane(0).path_input.is_empty());
        assert!(state.pane(0).path_suggestions.is_empty());
        assert_eq!(state.pane(0).path_suggestion_selected, None);
        assert!(state.pane(1).path_editing);
        assert_eq!(state.pane(1).path_input, "/var");
    }

    #[test]
    fn path_bar_commit_resolves_relative_path_through_navigation() {
        let mut state = AppState::default();
        state.active_pane = 0;
        {
            let pane = state.pane_mut(0);
            pane.current_path = "/tmp".to_string();
            pane.path_editing = true;
            pane.path_input = "iris-path-bar-child".to_string();
        }

        let _ = update(&mut state, Message::Pane(0, PaneMessage::CommitPathEdit));

        let pane = state.pane(0);
        assert!(!pane.path_editing);
        assert!(pane.path_input.is_empty());
        assert_eq!(pane.current_path, "/tmp/iris-path-bar-child");
    }

    #[test]
    fn path_bar_input_builds_directory_suggestions() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.current_path = "/tmp".to_string();
            pane.path_editing = true;
            pane.entries = vec![
                local_entry("/tmp/iris-alpha", true),
                local_entry("/tmp/iris-beta", true),
                local_entry("/tmp/iris-note.txt", false),
            ];
        }

        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::PathInputChanged("iris".to_string())),
        );

        let pane = state.pane(0);
        let values = pane
            .path_suggestions
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>();
        assert!(values.starts_with(&["iris-alpha", "iris-beta"]));
        assert!(!values.contains(&"iris-note.txt"));
        assert_eq!(pane.path_suggestion_selected, None);
    }

    #[test]
    fn path_bar_suggestion_selection_and_acceptance_updates_input() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.current_path = "/tmp".to_string();
            pane.path_editing = true;
            pane.entries = vec![
                local_entry("/tmp/iris-alpha", true),
                local_entry("/tmp/iris-beta", true),
            ];
        }
        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::PathInputChanged("iris".to_string())),
        );
        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::PathSuggestionNext),
        );
        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::PathSuggestionNext),
        );
        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::AcceptPathSuggestion),
        );

        let pane = state.pane(0);
        assert_eq!(pane.path_input, "iris-beta");
        assert_eq!(
            pane.path_suggestions
                .iter()
                .map(|suggestion| suggestion.value.as_str())
                .collect::<Vec<_>>(),
            vec!["iris-beta"]
        );
    }

    #[test]
    fn item_context_menu_opens_at_mouse_position_and_selects_target() {
        let mut state = AppState::default();
        state.active_pane = 0;
        state.mouse_position = Some(iced::Point::new(42.0, 84.0));
        {
            let pane = state.pane_mut(0);
            pane.entries = vec![
                local_entry("/tmp/alpha.txt", false),
                local_entry("/tmp/beta.txt", false),
            ];
        }

        let _ = update(
            &mut state,
            Message::OpenItemContextMenu { pane: 0, index: 1 },
        );

        let menu = state.context_menu.as_ref().expect("context menu");
        assert_eq!(menu.target_name, "beta.txt");
        assert_eq!(menu.position, iced::Point::new(42.0, 84.0));
        assert!(matches!(
            menu.kind,
            crate::state::ContextMenuKind::Item { pane: 0, index: 1 }
        ));
        assert_eq!(state.pane(0).selected_indices, [1].into_iter().collect());
    }

    #[test]
    fn item_context_menu_rename_uses_menu_target_and_closes() {
        let mut state = AppState::default();
        {
            let pane = state.pane_mut(0);
            pane.entries = vec![
                local_entry("/tmp/alpha.txt", false),
                local_entry("/tmp/beta.txt", false),
            ];
        }
        let _ = update(
            &mut state,
            Message::OpenItemContextMenu { pane: 0, index: 1 },
        );

        let _ = update(&mut state, Message::ItemActionRename);

        assert!(state.context_menu.is_none());
        assert_eq!(
            state
                .pane(0)
                .inline_rename
                .as_ref()
                .map(|rename| rename.original_name.as_str()),
            Some("beta.txt")
        );
    }

    #[test]
    fn sidebar_context_menu_opens_at_mouse_position_and_marks_removable() {
        let mut state = AppState::default();
        state.mouse_position = Some(iced::Point::new(12.0, 34.0));
        state.sidebar_groups = vec![SidebarGroup {
            name: "Favorites".to_string(),
            collapsed: false,
            kind: crate::state::SidebarGroupKind::Favorites,
            items: vec![SidebarItem {
                name: "Projects".to_string(),
                path: "/work/projects".to_string(),
                badge: "*".to_string(),
                badge_color: [0.2, 0.3, 0.4, 1.0],
                ejectable: false,
            }],
        }];

        let _ = update(
            &mut state,
            Message::OpenSidebarContextMenu { group: 0, item: 0 },
        );

        let menu = state.context_menu.as_ref().expect("context menu");
        assert_eq!(menu.target_name, "Projects");
        assert_eq!(menu.position, iced::Point::new(12.0, 34.0));
        assert!(matches!(
            menu.kind,
            crate::state::ContextMenuKind::SidebarItem {
                group: 0,
                item: 0,
                removable: true,
            }
        ));
    }

    #[test]
    fn sidebar_context_open_navigates_menu_target_and_closes() {
        let mut state = AppState::default();
        state.active_pane = 1;
        state.sidebar_groups = vec![SidebarGroup {
            name: "Places".to_string(),
            collapsed: false,
            kind: crate::state::SidebarGroupKind::Places,
            items: vec![SidebarItem {
                name: "Archive".to_string(),
                path: "/remote/archive".to_string(),
                badge: "A".to_string(),
                badge_color: [0.4, 0.5, 0.6, 1.0],
                ejectable: false,
            }],
        }];
        state.context_menu = Some(crate::state::ContextMenuState {
            kind: crate::state::ContextMenuKind::SidebarItem {
                group: 0,
                item: 0,
                removable: false,
            },
            target_name: "Archive".to_string(),
            position: iced::Point::ORIGIN,
        });

        let _ = update(&mut state, Message::SidebarContextOpen);

        assert!(state.context_menu.is_none());
        assert_eq!(state.pane(1).current_path, "/remote/archive");
    }

    #[test]
    fn tab_context_menu_records_available_actions_for_target_tab() {
        let mut state = AppState::default();
        state.mouse_position = Some(iced::Point::new(88.0, 16.0));
        state.pane_mut(0).current_path = "/tmp/alpha".to_string();
        state.open_tab(0);
        state.pane_mut(0).current_path = "/tmp/beta".to_string();
        state.open_tab(0);
        state.pane_mut(0).current_path = "/tmp/gamma".to_string();

        let _ = update(&mut state, Message::OpenTabContextMenu { pane: 0, tab: 1 });

        let menu = state.context_menu.as_ref().expect("context menu");
        assert_eq!(menu.target_name, "beta");
        assert_eq!(menu.position, iced::Point::new(88.0, 16.0));
        assert!(matches!(
            menu.kind,
            crate::state::ContextMenuKind::Tab {
                pane: 0,
                tab: 1,
                can_close: true,
                can_move_left: true,
                can_move_right: true,
            }
        ));
    }

    #[test]
    fn tab_context_action_closes_menu_before_forwarding() {
        let mut state = AppState::default();
        state.pane_mut(0).current_path = "/tmp/alpha".to_string();
        state.open_tab(0);
        state.pane_mut(0).current_path = "/tmp/beta".to_string();
        state.context_menu = Some(crate::state::ContextMenuState {
            kind: crate::state::ContextMenuKind::Tab {
                pane: 0,
                tab: 0,
                can_close: true,
                can_move_left: false,
                can_move_right: true,
            },
            target_name: "alpha".to_string(),
            position: iced::Point::ORIGIN,
        });

        let _ = update(
            &mut state,
            crate::messages::TabMessage::Duplicate { pane: 0, tab: 0 }.into(),
        );

        assert!(state.context_menu.is_none());
        assert_eq!(state.pane_tabs(0).tabs().len(), 3);
    }

    #[test]
    fn shift_focus_uses_target_pane_selection_anchor() {
        let mut state = AppState::default();
        state.keyboard_modifiers = iced::keyboard::Modifiers::SHIFT;
        {
            let pane = state.pane_mut(0);
            pane.entries = vec![
                local_entry("/left/alpha.txt", false),
                local_entry("/left/bravo.txt", false),
                local_entry("/left/charlie.txt", false),
            ];
            pane.sort_entries();
            pane.select_single(2);
        }
        {
            let pane = state.pane_mut(1);
            pane.entries = vec![
                local_entry("/right/alpha.txt", false),
                local_entry("/right/bravo.txt", false),
                local_entry("/right/charlie.txt", false),
            ];
            pane.sort_entries();
            pane.select_single(0);
        }

        let _ = update(&mut state, Message::Pane(1, PaneMessage::FocusNext));

        let pane = state.pane(1);
        assert_eq!(pane.focused_index, Some(1));
        assert_eq!(pane.selected_indices, [0, 1].into_iter().collect());
        assert_eq!(pane.selection_anchor_key.as_ref(), pane.entry_object_key(0));
    }

    #[test]
    fn shift_focus_ignores_anchor_hidden_by_filter() {
        let mut state = AppState::default();
        state.keyboard_modifiers = iced::keyboard::Modifiers::SHIFT;
        {
            let pane = state.pane_mut(0);
            pane.replace_entries(vec![
                local_entry("/tmp/file.txt", false),
                local_entry("/tmp/a", true),
                local_entry("/tmp/b", true),
                local_entry("/tmp/c", true),
            ]);
            pane.select_single(0);
            pane.set_filter_query("kind:folder".into());
            assert_eq!(pane.focused_index, Some(1));
        }

        let _ = update(&mut state, Message::Pane(0, PaneMessage::FocusNext));

        let pane = state.pane(0);
        assert_eq!(pane.focused_index, Some(2));
        assert_eq!(pane.selected_indices, [1, 2].into_iter().collect());
    }

    #[test]
    fn cancel_recursive_filter_cancels_token_and_invalidates_run() {
        let mut state = AppState::default();
        let (run_id, token) = state.pane_mut(0).begin_recursive_filter();

        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::CancelRecursiveFilter),
        );

        let pane = state.pane(0);
        assert!(token.is_cancelled());
        assert_ne!(pane.filter_run_id, run_id);
        assert!(!pane.filter_recursive_running);
        assert!(pane.filter_cancellation_token.is_none());
    }

    #[test]
    fn shortcut_recording_updates_overrides_from_keypress() {
        let mut state = AppState::default();
        let _ = update(&mut state, SettingsMessage::Open.into());
        let _ = update(
            &mut state,
            SettingsMessage::BeginShortcutRecording("copy".to_string()).into(),
        );

        let _ = update(
            &mut state,
            Message::KeyPressed(
                iced::keyboard::Key::Character("y".into()),
                iced::keyboard::Modifiers::SHIFT,
            ),
        );

        assert!(state.shortcut_recording_action.is_none());
        assert_eq!(state.shortcut_overrides.len(), 1);
        assert_eq!(state.shortcut_overrides[0].action, "copy");
        assert_eq!(state.shortcut_overrides[0].combo, "Shift+Y");
    }

    #[test]
    fn locale_choice_updates_translations_immediately() {
        let mut state = AppState::default();

        let _ = update(
            &mut state,
            SettingsMessage::SetLocaleChoice(crate::config::LocaleChoice::Japanese).into(),
        );
        assert_ne!(crate::i18n::tr("settings-title"), "Settings");

        let _ = update(
            &mut state,
            SettingsMessage::SetLocaleChoice(crate::config::LocaleChoice::English).into(),
        );
        assert_eq!(crate::i18n::tr("settings-title"), "Settings");
    }

    #[test]
    fn map_tile_fetch_setting_updates_state_and_dialog() {
        let mut state = AppState::default();
        let _ = update(&mut state, SettingsMessage::Open.into());

        let _ = update(
            &mut state,
            SettingsMessage::SetMapTileFetchEnabled(true).into(),
        );

        assert!(state.map_tile_fetch_enabled);
        match &state.active_dialog {
            Some(crate::state::DialogState::Settings {
                map_tile_fetch_enabled,
                ..
            }) => assert!(*map_tile_fetch_enabled),
            _ => panic!("settings dialog should be open"),
        }
    }

    #[test]
    fn notification_timeout_setting_updates_state_and_dialog() {
        let mut state = AppState::default();
        let _ = update(&mut state, SettingsMessage::Open.into());

        let _ = update(
            &mut state,
            SettingsMessage::SetNotificationTimeoutInput("12".to_string()).into(),
        );

        assert_eq!(state.notification_timeout_secs, 12);
        match &state.active_dialog {
            Some(crate::state::DialogState::Settings {
                notification_timeout_input,
                ..
            }) => assert_eq!(notification_timeout_input, "12"),
            _ => panic!("settings dialog should be open"),
        }
    }

    #[test]
    fn invalid_notification_timeout_input_keeps_existing_setting() {
        let mut state = AppState::default();
        state.notification_timeout_secs = 7;
        let _ = update(&mut state, SettingsMessage::Open.into());

        let _ = update(
            &mut state,
            SettingsMessage::SetNotificationTimeoutInput("999".to_string()).into(),
        );

        assert_eq!(state.notification_timeout_secs, 7);
        match &state.active_dialog {
            Some(crate::state::DialogState::Settings {
                notification_timeout_input,
                ..
            }) => assert_eq!(notification_timeout_input, "999"),
            _ => panic!("settings dialog should be open"),
        }
    }

    #[test]
    fn smb_native_connection_fields_update_dialog_form() {
        let mut state = AppState::default();
        let _ = update(&mut state, SettingsMessage::Open.into());

        let _ = update(
            &mut state,
            crate::messages::ConnectionMessage::NetworkSmbPortChanged("1445".to_string()).into(),
        );
        let _ = update(
            &mut state,
            crate::messages::ConnectionMessage::NetworkSmbDomainChanged("WORKGROUP".to_string())
                .into(),
        );
        let _ = update(
            &mut state,
            crate::messages::ConnectionMessage::NetworkSmbPasswordChanged("secret".to_string())
                .into(),
        );

        match &state.active_dialog {
            Some(crate::state::DialogState::Settings { network_form, .. }) => {
                assert_eq!(network_form.smb_port_input, "1445");
                assert_eq!(network_form.smb_domain, "WORKGROUP");
                assert_eq!(network_form.smb_password, "secret");
            }
            _ => panic!("settings dialog should be open"),
        }
    }

    #[test]
    fn invalid_smb_port_blocks_network_connect() {
        let mut state = AppState::default();
        state.active_dialog = Some(crate::state::DialogState::ConnectNetwork {
            form: crate::state::NetworkConnectFormState {
                server: "nas.local".to_string(),
                share_path: "photo".to_string(),
                smb_port_input: "0".to_string(),
                ..crate::state::NetworkConnectFormState::default()
            },
        });

        let _ = update(
            &mut state,
            crate::messages::ConnectionMessage::PerformConnectNetwork.into(),
        );

        match &state.active_dialog {
            Some(crate::state::DialogState::ConnectNetwork { form }) => {
                assert!(form.error_message.is_some());
            }
            _ => panic!("network dialog should remain open"),
        }
    }

    #[test]
    fn incomplete_smb_credentials_block_network_connect() {
        let mut state = AppState::default();
        state.active_dialog = Some(crate::state::DialogState::ConnectNetwork {
            form: crate::state::NetworkConnectFormState {
                server: "nas.local".to_string(),
                share_path: "photo".to_string(),
                username: "iris".to_string(),
                ..crate::state::NetworkConnectFormState::default()
            },
        });

        let _ = update(
            &mut state,
            crate::messages::ConnectionMessage::PerformConnectNetwork.into(),
        );

        match &state.active_dialog {
            Some(crate::state::DialogState::ConnectNetwork { form }) => {
                assert!(form.error_message.is_some());
            }
            _ => panic!("network dialog should remain open"),
        }
    }

    #[test]
    fn gps_visible_tiles_do_not_fetch_when_setting_disabled() {
        let mut state = AppState::default();
        state.pane_mut(0).filter_gps_picker_open = true;

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::GpsMapVisibleTiles(vec![crate::views::filter::map_panel::TileCoord {
                    z: 8,
                    x: 227,
                    y: 100,
                }]),
            ),
        );

        assert!(state.pane(0).filter_map_tiles_loading.is_empty());
        assert!(state.pane(0).filter_map_tiles.is_empty());
    }

    #[test]
    fn gps_loaded_tile_is_stored_as_handle() {
        let mut state = AppState::default();
        let tile = crate::views::filter::map_panel::TileCoord {
            z: 8,
            x: 227,
            y: 100,
        };
        state.pane_mut(0).filter_map_tiles_loading.insert(tile);

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::GpsMapTileLoaded {
                    tile,
                    result: Ok(vec![137, 80, 78, 71]),
                },
            ),
        );

        assert!(!state.pane(0).filter_map_tiles_loading.contains(&tile));
        assert!(state.pane(0).filter_map_tiles.contains_key(&tile));
    }

    #[test]
    fn gps_failed_tile_is_not_rescheduled_immediately() {
        let mut state = AppState::default();
        let tile = crate::views::filter::map_panel::TileCoord {
            z: 8,
            x: 227,
            y: 100,
        };
        state.map_tile_fetch_enabled = true;
        state.pane_mut(0).filter_gps_picker_open = true;
        state.pane_mut(0).filter_map_tiles_loading.insert(tile);

        let _ = update(
            &mut state,
            Message::Pane(
                0,
                PaneMessage::GpsMapTileLoaded {
                    tile,
                    result: Err("network unavailable".to_string()),
                },
            ),
        );
        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::GpsMapVisibleTiles(vec![tile])),
        );

        assert!(!state.pane(0).filter_map_tiles_loading.contains(&tile));
        assert!(state.pane(0).filter_map_tiles_failed.contains_key(&tile));
    }

    #[test]
    fn gps_failed_tile_is_retried_after_backoff() {
        let mut state = AppState::default();
        let tile = crate::views::filter::map_panel::TileCoord {
            z: 8,
            x: 227,
            y: 100,
        };
        state.map_tile_fetch_enabled = true;
        state.pane_mut(0).filter_gps_picker_open = true;
        state.pane_mut(0).filter_map_tiles_failed.insert(
            tile,
            std::time::Instant::now()
                - crate::update::pane::MAP_TILE_RETRY_BACKOFF
                - std::time::Duration::from_secs(1),
        );

        let _ = update(
            &mut state,
            Message::Pane(0, PaneMessage::GpsMapVisibleTiles(vec![tile])),
        );

        assert!(state.pane(0).filter_map_tiles_loading.contains(&tile));
        assert!(!state.pane(0).filter_map_tiles_failed.contains_key(&tile));
    }

    /// Drives only the messages of the transfer completion path; unrelated refresh and
    /// directory tasks are deliberately left unrun so the test stays deterministic.
    async fn drain_completion_tasks(task: Task<Message>, state: &mut AppState) {
        use iced::futures::StreamExt;

        let mut tasks = vec![task];
        while let Some(task) = tasks.pop() {
            let Some(mut stream) = iced_runtime::task::into_stream(task) else {
                continue;
            };
            while let Some(action) = stream.next().await {
                let iced_runtime::Action::Output(message) = action else {
                    continue;
                };
                match message {
                    Message::Job(crate::messages::JobMessage::Persisted(_))
                    | Message::ConflictCheckCompleted(..)
                    | Message::PendingItemCompleted(..)
                    | Message::RecordUndoOp { .. } => tasks.push(update(state, message)),
                    _ => {}
                }
            }
        }
    }

    /// Collects a task's output messages so a test can dispatch the one it is exercising.
    async fn collect_task_messages(task: Task<Message>) -> Vec<Message> {
        use iced::futures::StreamExt;

        let Some(mut stream) = iced_runtime::task::into_stream(task) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        while let Some(action) = stream.next().await {
            let iced_runtime::Action::Output(message) = action else {
                continue;
            };
            messages.push(message);
        }
        messages
    }

    /// A batch cannot tell whether a directory source created its destination or merged
    /// into an existing folder, so a fresh copy of directories must fall back to the
    /// per-item path, which establishes creation ownership for Undo.
    #[tokio::test]
    async fn fresh_directory_batch_falls_back_to_per_item_transfers() {
        static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_610_000);
        let mut state = AppState::default();
        let job_id = JobId(NEXT_TEST_JOB.fetch_add(1, Ordering::Relaxed));
        state.jobs.push(JobDisplayInfo {
            id: job_id.clone(),
            description: String::new(),
            state: JobState::Running,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(2),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });

        let temp = tempfile::tempdir().expect("temp directory");
        let source_dir = temp.path().join("album");
        let destination_dir = temp.path().join("out");
        std::fs::create_dir(&source_dir).expect("source directory");
        std::fs::create_dir(&destination_dir).expect("destination directory");
        let source = local_entry(&source_dir.to_string_lossy(), true).object_ref;
        let items = (0..2)
            .map(|index| PendingFileItem {
                source: source.clone(),
                destination_path: destination_dir
                    .join(format!("copy-{index}"))
                    .to_string_lossy()
                    .into_owned(),
                installed_path: None,
                undoable: true,
            })
            .collect();
        // No undo action: this is a fresh copy, not an Undo/Redo replay.
        let mut pending = PendingFileOperation::new(job_id.clone(), items, false, None, 2);
        pending.persisted = true;
        pending.remember_resolution = Some(ConflictResolution::Overwrite);
        state.pending_operation = Some(pending);

        let task = process_pending_operation(&mut state);
        let messages = collect_task_messages(task).await;
        let [Message::RsyncBatchCompleted(batch_job, 2, generation, Ok(result))] =
            messages.as_slice()
        else {
            panic!("expected one declined batch completion: {messages:?}");
        };
        assert_eq!(batch_job, &job_id);
        assert_eq!(
            *generation,
            app_runtime().cancel_generation(&job_id),
            "the batch captures the dispatch generation"
        );
        assert_eq!(result.files_completed, 0, "no aggregate batch ownership");
        assert_eq!(std::fs::read_dir(&destination_dir).unwrap().count(), 0);

        // The sentinel completion rewinds the batch and starts each directory as its own
        // item, where installation and creation are checked separately.
        let task = update(&mut state, messages.into_iter().next().unwrap());
        let pending = state.pending_operation.as_ref().expect("pending operation");
        assert!(pending.rsync_failed);
        assert_eq!((pending.in_flight, pending.current_index), (2, 2));
        drop(task);
    }

    /// A batch task dispatched before cancellation must not update the resumed job, just as a
    /// single-item transfer with an older cancel generation is ignored.
    #[tokio::test]
    async fn stale_rsync_batch_completion_does_not_credit_a_resumed_job() {
        static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_620_000);
        let mut state = AppState::default();
        let job_id = JobId(NEXT_TEST_JOB.fetch_add(1, Ordering::Relaxed));
        state.jobs.push(JobDisplayInfo {
            id: job_id.clone(),
            description: String::new(),
            state: JobState::Running,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(2),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });

        let temp = tempfile::tempdir().expect("temp directory");
        let source_dir = temp.path().join("src");
        let destination_dir = temp.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination_dir).unwrap();
        let items = ["first.txt", "second.txt"]
            .into_iter()
            .map(|name| {
                let source = source_dir.join(name);
                std::fs::write(&source, name.as_bytes()).unwrap();
                PendingFileItem {
                    source: local_entry(source.to_str().unwrap(), false).object_ref,
                    destination_path: destination_dir.join(name).to_str().unwrap().to_owned(),
                    installed_path: None,
                    undoable: true,
                }
            })
            .collect();
        let mut pending = PendingFileOperation::new(job_id.clone(), items, false, None, 2);
        pending.persisted = true;
        pending.remember_resolution = Some(ConflictResolution::Overwrite);
        state.pending_operation = Some(pending);

        let runtime = app_runtime();
        runtime.track_running_job_for_test(job_id.clone(), 2);
        let dispatch_generation = runtime.cancel_generation(&job_id);
        let task = process_pending_operation(&mut state);
        let messages = collect_task_messages(task).await;
        let [Message::RsyncBatchCompleted(batch_job, 2, captured_generation, Ok(_))] =
            messages.as_slice()
        else {
            panic!("expected one batch completion: {messages:?}");
        };
        assert_eq!(batch_job, &job_id);
        assert_eq!(*captured_generation, dispatch_generation);
        assert_eq!(state.pending_operation.as_ref().unwrap().current_index, 2);

        runtime.cancel_job(&job_id);
        runtime.resume_job(&job_id);
        assert_ne!(runtime.cancel_generation(&job_id), dispatch_generation);

        let task = update(&mut state, messages.into_iter().next().unwrap());
        assert_eq!(task.units(), 0, "a stale batch completion starts no work");
        assert_eq!(state.jobs[0].progress.files_completed, 0);
        assert_eq!(state.jobs[0].progress.bytes_completed, 0);
        let pending = state.pending_operation.as_ref().expect("pending operation");
        assert_eq!(pending.current_index, 2, "the batch was not rewound");
        assert_eq!(
            pending.in_flight, 1,
            "the resumed dispatch still owns the batch"
        );
    }

    /// A successful batch installs every item at the path it requested: its branch never
    /// renames and never skips an undoable job. The completion itself carries no per-file
    /// paths, so Undo must recover them from the pending items.
    #[tokio::test]
    async fn successful_rsync_batch_undo_covers_every_destination() {
        static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_600_000);
        let mut state = AppState::default();
        state.jobs.push(JobDisplayInfo {
            id: JobId(NEXT_TEST_JOB.fetch_add(1, Ordering::Relaxed)),
            description: String::new(),
            state: JobState::Running,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(2),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
        let job_id = state.jobs[0].id.clone();

        let temp = tempfile::tempdir().expect("temp directory");
        let source_dir = temp.path().join("src");
        let destination_dir = temp.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination_dir).unwrap();
        let sources: Vec<_> = ["first.txt", "second.txt"]
            .into_iter()
            .map(|name| {
                let source = source_dir.join(name);
                std::fs::write(&source, name.as_bytes()).unwrap();
                source
            })
            .collect();
        let destinations: Vec<_> = sources
            .iter()
            .map(|source| destination_dir.join(source.file_name().unwrap()))
            .collect();
        for (source, destination) in sources.iter().zip(&destinations) {
            std::fs::copy(source, destination).unwrap();
        }

        let items = sources
            .iter()
            .zip(&destinations)
            .map(|(source, destination)| PendingFileItem {
                source: local_entry(source.to_str().unwrap(), false).object_ref,
                destination_path: destination.to_str().unwrap().to_owned(),
                installed_path: None,
                undoable: true,
            })
            .collect();
        let mut pending = PendingFileOperation::new(
            job_id.clone(),
            items,
            false,
            Some(PendingUndoAction::RecordTransfer),
            4,
        );
        pending.persisted = true;
        pending.remember_resolution = Some(ConflictResolution::Overwrite);
        // Dispatch of a two-item batch advances past every item and holds its one task.
        pending.current_index = 2;
        pending.in_flight = 1;
        state.pending_operation = Some(pending);

        // The aggregate completion has no per-item path and is not itself undoable; the
        // handler must recover ownership from the batch's pending state.
        let dispatch_generation = app_runtime().cancel_generation(&job_id);
        let task = update(
            &mut state,
            Message::RsyncBatchCompleted(
                job_id,
                2,
                dispatch_generation,
                Ok(crate::messages::PendingItemResult {
                    bytes_completed: 22,
                    files_completed: 2,
                    applied: true,
                    installed_path: None,
                    undoable: false,
                    exact_move: None,
                }),
            ),
        );
        drain_completion_tasks(task, &mut state).await;

        assert!(state.pending_operation.is_none(), "the job completed");
        let undo = state.undo_journal.peek_undo().expect("an undo record");
        assert_eq!(undo.kind, UndoOpKind::Copy);
        assert_eq!(undo.items.len(), 2, "every batch item is undoable");
        let undo_sources: Vec<_> = undo
            .items
            .iter()
            .map(|item| item.source_path.clone())
            .collect();
        let undo_destinations: Vec<_> = undo
            .items
            .iter()
            .map(|item| item.destination_path.clone())
            .collect();
        assert_eq!(undo_sources, sources);
        assert_eq!(undo_destinations, destinations);
    }

    #[tokio::test]
    async fn skipped_conflict_destination_stays_out_of_undo() {
        static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_200_000);
        let mut state = AppState::default();
        state.jobs.push(JobDisplayInfo {
            id: JobId(NEXT_TEST_JOB.fetch_add(2, Ordering::Relaxed)),
            description: String::new(),
            state: JobState::Completed,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: None,
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });

        let temp = tempfile::tempdir().expect("temp directory");
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let empty_source = src.join("empty.txt");
        let colliding_source = src.join("colliding.txt");
        let empty_destination = dst.join("empty.txt");
        let colliding_destination = dst.join("colliding.txt");
        let sentinel = b"keep this destination";
        std::fs::write(&empty_source, b"").unwrap();
        std::fs::write(&colliding_source, b"replacement").unwrap();
        std::fs::write(&colliding_destination, sentinel).unwrap();

        let items = [
            (&empty_source, &empty_destination),
            (&colliding_source, &colliding_destination),
        ]
        .into_iter()
        .map(|(source, destination)| PendingFileItem {
            source: local_entry(source.to_str().unwrap(), false).object_ref,
            destination_path: destination.to_str().unwrap().to_owned(),
            installed_path: None,
            undoable: true,
        })
        .collect();
        let start = start_pending_file_operation_with_undo_action(
            &mut state,
            items,
            false,
            Some(PendingUndoAction::RecordTransfer),
        );
        let job_id = state
            .pending_operation
            .as_ref()
            .expect("pending job")
            .job_id
            .clone();
        // SkipAll is remembered as the same per-item resolution as a single Skip choice.
        if let Some(pending) = &mut state.pending_operation {
            pending.remember_resolution = Some(ConflictResolution::Skip);
        }
        drain_completion_tasks(start, &mut state).await;

        assert!(empty_destination.exists(), "the empty file was copied");
        assert_eq!(std::fs::read(&empty_destination).unwrap(), b"");
        assert_eq!(std::fs::read(&colliding_destination).unwrap(), sentinel);
        assert!(state.pending_operation.is_none(), "the job completed");

        let undo = state.undo_journal.peek_undo().expect("an undo record");
        assert_eq!(undo.kind, UndoOpKind::Copy);
        assert_eq!(undo.items.len(), 1, "only the applied copy is undoable");
        assert_eq!(undo.items[0].source_path, empty_source);
        assert_eq!(undo.items[0].destination_path, empty_destination);
        let runtime = app_runtime();
        assert_eq!(
            runtime.persisted_task_state(&job_id, 0),
            Some(TaskState::Completed)
        );
        assert_eq!(
            runtime.persisted_task_state(&job_id, 1),
            Some(TaskState::Skipped)
        );
    }

    #[tokio::test]
    async fn renamed_conflict_destination_is_journaled_and_undone() {
        let mut state = AppState::default();
        let temp = tempfile::tempdir().expect("temp directory");
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let source = src.join("report.txt");
        let requested = dst.join("report.txt");
        let renamed = dst.join("report (1).txt");
        let payload = b"original report";
        let sentinel = b"pre-existing report";
        std::fs::write(&source, payload).unwrap();
        std::fs::write(&requested, sentinel).unwrap();

        let start = start_pending_file_operation_with_undo_action(
            &mut state,
            vec![PendingFileItem {
                source: local_entry(source.to_str().unwrap(), false).object_ref,
                destination_path: requested.to_str().unwrap().to_owned(),
                installed_path: None,
                undoable: true,
            }],
            true,
            Some(PendingUndoAction::RecordTransfer),
        );
        let mut conflict_check = Task::none();
        for message in collect_task_messages(start).await {
            if matches!(
                message,
                Message::Job(crate::messages::JobMessage::Persisted(_))
            ) {
                conflict_check = update(&mut state, message);
            }
        }
        let mut checked = false;
        for message in collect_task_messages(conflict_check).await {
            if matches!(message, Message::ConflictCheckCompleted(..)) {
                checked = true;
                let _ = update(&mut state, message);
            }
        }
        assert!(
            checked,
            "the occupied destination is checked before transfer"
        );
        assert!(
            state.active_dialog.is_some(),
            "the conflict is offered to the user"
        );

        // The user picks Rename: the runtime installs a numbered sibling, never the occupied path.
        let transfer = file_ops::apply_conflict_resolution(&mut state, ConflictResolution::Rename);
        drain_completion_tasks(transfer, &mut state).await;

        assert!(!source.exists(), "the source was moved");
        assert_eq!(std::fs::read(&requested).unwrap(), sentinel.to_vec());
        assert_eq!(std::fs::read(&renamed).unwrap(), payload.to_vec());
        assert!(state.pending_operation.is_none(), "the move completed");

        let undo = state.undo_journal.peek_undo().expect("an undo record");
        assert_eq!(undo.kind, UndoOpKind::Move);
        assert_eq!(undo.items.len(), 1);
        assert_eq!(undo.items[0].source_path, source);
        assert_eq!(
            undo.items[0].destination_path, renamed,
            "Undo must name the file the transfer actually installed"
        );

        let undo_task = update(&mut state, Message::Undo);
        drain_completion_tasks(undo_task, &mut state).await;

        assert_eq!(std::fs::read(&source).unwrap(), payload.to_vec());
        assert_eq!(std::fs::read(&requested).unwrap(), sentinel.to_vec());
        assert!(!renamed.exists(), "the renamed sibling was moved back");
    }

    #[tokio::test]
    async fn restarted_multi_item_copy_undo_targets_installed_conflict_sibling() {
        static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_400_000);
        let mut state = AppState::default();
        let base = JobId(NEXT_TEST_JOB.fetch_add(2, Ordering::Relaxed));
        state.jobs.push(JobDisplayInfo {
            id: base,
            description: String::new(),
            state: JobState::Running,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(2),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });

        let temp = tempfile::tempdir().expect("temp directory");
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let first_source = src.join("first.txt");
        let second_source = src.join("second.txt");
        let requested = dst.join("first.txt");
        let renamed = dst.join("first (1).txt");
        let second_destination = dst.join("second.txt");
        let first_payload = b"first source";
        let second_payload = b"second source";
        let sentinel = b"pre-existing conflict";
        std::fs::write(&first_source, first_payload).unwrap();
        std::fs::write(&second_source, second_payload).unwrap();
        std::fs::write(&requested, sentinel).unwrap();

        let start = start_pending_file_operation_with_undo_action(
            &mut state,
            vec![
                PendingFileItem {
                    source: local_entry(first_source.to_str().unwrap(), false).object_ref,
                    destination_path: requested.to_str().unwrap().to_owned(),
                    installed_path: None,
                    undoable: true,
                },
                PendingFileItem {
                    source: local_entry(second_source.to_str().unwrap(), false).object_ref,
                    destination_path: second_destination.to_str().unwrap().to_owned(),
                    installed_path: None,
                    undoable: true,
                },
            ],
            false,
            Some(PendingUndoAction::RecordTransfer),
        );
        let job_id = state
            .pending_operation
            .as_ref()
            .expect("pending job")
            .job_id
            .clone();
        if let Some(pending) = &mut state.pending_operation {
            pending.max_in_flight = 1;
        }

        let persisted = collect_task_messages(start)
            .await
            .into_iter()
            .find(|message| {
                matches!(
                    message,
                    Message::Job(crate::messages::JobMessage::Persisted(_))
                )
            })
            .expect("persisted job");
        let conflict_check = update(&mut state, persisted);
        let checked = collect_task_messages(conflict_check)
            .await
            .into_iter()
            .find(|message| matches!(message, Message::ConflictCheckCompleted(..)))
            .expect("first item's conflict check");
        let _ = update(&mut state, checked);
        assert!(state.active_dialog.is_some(), "the conflict is offered");

        // Keep Both/Rename installs a numbered sibling for the first item.
        let transfer = file_ops::apply_conflict_resolution(&mut state, ConflictResolution::Rename);
        assert!(collect_task_messages(transfer)
            .await
            .into_iter()
            .any(|message| matches!(message, Message::PendingItemCompleted(..))));
        // The completion message is deliberately not dispatched: a restart must
        // restore the remaining item from the job store instead of this UI state.
        assert_eq!(state.pending_operation.as_ref().unwrap().current_index, 1);

        let runtime = app_runtime();
        assert_eq!(
            runtime.persisted_task_state(&job_id, 0),
            Some(TaskState::Completed)
        );
        assert_eq!(
            runtime.persisted_task_installed_path(&job_id, 0),
            Some(renamed.to_str().unwrap().to_owned()),
            "the installed sibling is persisted with task completion"
        );
        assert_eq!(std::fs::read(&requested).unwrap(), sentinel);
        assert_eq!(std::fs::read(&renamed).unwrap(), first_payload);

        // Fresh UI state: Resume restores the operation through the job store's
        // real reader, and the remaining item finishes there.
        let mut state = AppState::default();
        state.jobs.push(JobDisplayInfo {
            id: job_id.clone(),
            description: String::new(),
            state: JobState::Paused,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(2),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
        let resumed = update(
            &mut state,
            Message::Job(crate::messages::JobMessage::Resume(job_id.clone())),
        );
        {
            let pending = state
                .pending_operation
                .as_ref()
                .expect("restored pending operation");
            assert_eq!(pending.current_index, 1);
            assert_eq!(
                pending.items[0].installed_path.as_deref(),
                Some(renamed.to_str().unwrap())
            );
            assert_eq!(pending.items[1].installed_path, None);
        }
        drain_completion_tasks(resumed, &mut state).await;

        assert!(state.pending_operation.is_none(), "the job completed");
        assert_eq!(std::fs::read(&second_destination).unwrap(), second_payload);
        let undo = state.undo_journal.peek_undo().expect("an undo record");
        assert_eq!(undo.kind, UndoOpKind::Copy);
        assert_eq!(undo.items.len(), 2);
        assert_eq!(undo.items[0].source_path, first_source);
        assert_eq!(undo.items[0].destination_path, renamed);
        assert_ne!(undo.items[0].destination_path, requested);
        assert_eq!(undo.items[1].destination_path, second_destination);
        assert_eq!(
            std::fs::read(&requested).unwrap(),
            sentinel,
            "the pre-existing conflict file stays untouched"
        );
    }

    /// Drives one single-item copy up to its completion message. No rsync batch shortcut is
    /// involved: there is only one item. The caller decides whether to dispatch the completion.
    async fn start_one_item_copy(
        state: &mut AppState,
        source: &std::path::Path,
        destination: &std::path::Path,
        expect_conflict: bool,
        undo_action: Option<PendingUndoAction>,
    ) -> (JobId, Message) {
        let start = start_pending_file_operation_with_undo_action(
            state,
            vec![PendingFileItem {
                source: local_entry(source.to_str().unwrap(), true).object_ref,
                destination_path: destination.to_str().unwrap().to_owned(),
                installed_path: None,
                undoable: true,
            }],
            false,
            undo_action,
        );
        let job_id = state
            .pending_operation
            .as_ref()
            .expect("pending job")
            .job_id
            .clone();
        let persisted = collect_task_messages(start)
            .await
            .into_iter()
            .find(|message| {
                matches!(
                    message,
                    Message::Job(crate::messages::JobMessage::Persisted(_))
                )
            })
            .expect("persisted job");
        let checked = collect_task_messages(update(state, persisted))
            .await
            .into_iter()
            .find(|message| matches!(message, Message::ConflictCheckCompleted(..)))
            .expect("conflict check");
        let transfer = update(state, checked);
        assert_eq!(state.active_dialog.is_some(), expect_conflict);
        let task = if expect_conflict {
            // Overwrite merges the children into the directory that was already there.
            file_ops::apply_conflict_resolution(state, ConflictResolution::Overwrite)
        } else {
            transfer
        };
        let completion = collect_task_messages(task)
            .await
            .into_iter()
            .find(|message| matches!(message, Message::PendingItemCompleted(..)))
            .expect("item completion");
        (job_id, completion)
    }

    async fn copy_one_item(
        state: &mut AppState,
        source: &std::path::Path,
        destination: &std::path::Path,
        expect_conflict: bool,
    ) -> JobId {
        let (job_id, completion) = start_one_item_copy(
            state,
            source,
            destination,
            expect_conflict,
            Some(PendingUndoAction::RecordTransfer),
        )
        .await;
        drain_completion_tasks(update(state, completion), state).await;
        job_id
    }

    fn next_job(state: &mut AppState, base: u64) -> JobId {
        static NEXT_TEST_JOB: AtomicU64 = AtomicU64::new(9_600_000);
        let job_id = JobId(NEXT_TEST_JOB.fetch_add(1, Ordering::Relaxed) + base);
        state.jobs.push(JobDisplayInfo {
            id: job_id.clone(),
            description: String::new(),
            state: JobState::Running,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
        job_id
    }

    /// A folder copied into an existing same-name folder merges into a directory Iris did
    /// not create. The whole directory must not enter the Undo journal: Undo would delete a
    /// pre-existing sentinel along with the transferred child.
    #[tokio::test]
    async fn merged_directory_copy_stays_out_of_undo() {
        let temp = tempfile::tempdir().expect("temp directory");
        let source = temp.path().join("source");
        let merged = temp.path().join("merged");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&merged).unwrap();
        std::fs::write(source.join("new.txt"), b"new payload").unwrap();
        std::fs::write(merged.join("sentinel.txt"), b"keep this file").unwrap();

        let mut state = AppState::default();
        let _ = next_job(&mut state, 0);
        let job_id = copy_one_item(&mut state, &source, &merged, true).await;

        assert!(state.pending_operation.is_none(), "the copy completed");
        assert_eq!(
            std::fs::read(merged.join("new.txt")).unwrap(),
            b"new payload"
        );
        assert_eq!(
            std::fs::read(merged.join("sentinel.txt")).unwrap(),
            b"keep this file"
        );
        assert!(
            state
                .undo_journal
                .peek_undo()
                .is_none_or(|op| op.items.iter().all(|item| item.destination_path != merged)),
            "a merged folder is not owned by Iris and must not become an Undo target"
        );
        assert_eq!(
            app_runtime().persisted_task_installed_path(&job_id, 0),
            None,
            "without ownership there is no installed path to restore for Undo"
        );

        // A directory Iris creates is still owned by the transfer and stays undoable.
        let created = temp.path().join("created");
        let mut state = AppState::default();
        let _ = next_job(&mut state, 1_000_000);
        copy_one_item(&mut state, &source, &created, false).await;

        assert!(created.join("new.txt").exists());
        let undo = state.undo_journal.peek_undo().expect("created folder undo");
        assert_eq!(undo.kind, UndoOpKind::Copy);
        assert_eq!(undo.items.len(), 1);
        assert_eq!(undo.items[0].destination_path, created);
    }

    /// The ownership decision survives a restart: a completed merge is restored without an
    /// installed path, so it is excluded from the replayed Undo journal too.
    #[tokio::test]
    async fn restarted_merged_directory_copy_stays_out_of_undo() {
        let temp = tempfile::tempdir().expect("temp directory");
        let source = temp.path().join("source");
        let merged = temp.path().join("merged");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&merged).unwrap();
        std::fs::write(source.join("new.txt"), b"new payload").unwrap();
        std::fs::write(merged.join("sentinel.txt"), b"keep this file").unwrap();

        let mut state = AppState::default();
        let _ = next_job(&mut state, 2_000_000);
        let (job_id, completion) = start_one_item_copy(
            &mut state,
            &source,
            &merged,
            true,
            Some(PendingUndoAction::RecordTransfer),
        )
        .await;
        // Leave the completion undispatched: the next session restores from the job store.
        assert!(matches!(completion, Message::PendingItemCompleted(..)));
        assert_eq!(
            app_runtime().persisted_task_installed_path(&job_id, 0),
            None
        );

        let mut state = AppState::default();
        state.jobs.push(JobDisplayInfo {
            id: job_id.clone(),
            description: String::new(),
            state: JobState::Paused,
            progress: ProgressInfo {
                bytes_completed: 0,
                bytes_total: None,
                files_completed: 0,
                files_total: Some(1),
            },
            speed_samples: std::collections::VecDeque::new(),
            speed_bps: None,
        });
        let resumed = update(
            &mut state,
            Message::Job(crate::messages::JobMessage::Resume(job_id)),
        );
        drain_completion_tasks(resumed, &mut state).await;

        assert!(
            state.pending_operation.is_none(),
            "the resumed job completed"
        );
        assert!(
            state
                .undo_journal
                .peek_undo()
                .is_none_or(|op| op.items.iter().all(|item| item.destination_path != merged)),
            "a restored merge must not become an Undo target"
        );
        assert_eq!(
            std::fs::read(merged.join("sentinel.txt")).unwrap(),
            b"keep this file"
        );
    }
}

#[cfg(test)]
mod help_document_tests {
    use super::{
        help_document_for_locale, write_help_document, HELP_DOCUMENT_EN, HELP_DOCUMENT_JA,
        HELP_GUIDES_EN, HELP_GUIDES_JA,
    };
    use crate::i18n::{capture_locale, initialize, tr_with_locale};

    #[test]
    fn help_document_includes_every_local_guide_without_source_tree_links() {
        initialize(Some("en-US"));
        let english_locale = capture_locale();
        let english = help_document_for_locale(english_locale);
        initialize(Some("ja-JP"));
        let japanese_locale = capture_locale();
        let japanese = help_document_for_locale(japanese_locale);

        assert!(english.contains("Iris is a cross-platform file manager"));
        assert!(japanese.contains("\n# Iris\n"));
        for (document, source) in [(&english, HELP_DOCUMENT_EN), (&japanese, HELP_DOCUMENT_JA)] {
            let source_header = source.lines().next().expect("README has a language header");
            let header_suffix = source_header
                .split_once(')')
                .expect("language header contains a link")
                .1;
            assert!(document
                .lines()
                .next()
                .unwrap_or_default()
                .ends_with(header_suffix));
        }
        let linked_paragraph = HELP_DOCUMENT_JA
            .lines()
            .find(|line| line.contains("docs/google-drive-ja.md"))
            .expect("README contains the Google Drive guide paragraph");
        let paragraph_prefix = linked_paragraph
            .split('[')
            .next()
            .expect("paragraph has a link");
        assert!(japanese.contains(paragraph_prefix));
        assert_ne!(english, japanese);
        for (title_key, guide) in HELP_GUIDES_EN {
            assert!(english.contains(&tr_with_locale(english_locale, title_key, &[])));
            assert!(english.contains(guide.trim()));
        }
        for (title_key, guide) in HELP_GUIDES_JA {
            assert!(japanese.contains(&tr_with_locale(japanese_locale, title_key, &[])));
            assert!(japanese.contains(guide.trim()));
        }
        for document in [&english, &japanese] {
            for stale_link in ["](docs/", "](packaging/", "](README"] {
                assert!(
                    !document.contains(stale_link),
                    "installed Help must not point into the absent source tree: {stale_link}"
                );
            }
        }
        for (document, locale) in [(&english, english_locale), (&japanese, japanese_locale)] {
            for key in ["help-link-google-drive", "help-bundled-guides-note"] {
                assert!(document.contains(&tr_with_locale(locale, key, &[])));
            }
        }
        initialize(None);
    }

    #[test]
    fn changing_the_help_locale_rewrites_one_generated_file() {
        initialize(Some("ja-JP"));
        let japanese = help_document_for_locale(capture_locale());
        let temp = tempfile::tempdir().expect("temporary help directory");
        let path = temp.path().join("help").join("Iris-Help.txt");
        write_help_document(&path, &japanese).expect("write Japanese help");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read Japanese help"),
            japanese
        );

        initialize(Some("en-US"));
        let english = help_document_for_locale(capture_locale());
        write_help_document(&path, &english).expect("write English help");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read English help"),
            english
        );
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap())
                .expect("read help directory")
                .count(),
            1,
            "language changes refresh the same help file"
        );
        initialize(None);
    }
}
