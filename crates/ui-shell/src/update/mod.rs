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
mod recursive_filter;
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
    let mut task = dispatch(state, message);
    if let Some(lookup) = refresh_dnd_hint(state) {
        task = Task::batch([task, lookup]);
    }
    cancel_stale_sftp_open(state);
    #[cfg(windows)]
    gc_stale_retained_move(state);
    if saves_tabs && state.tab_layout_fingerprint() != tabs_before {
        state.tab_drag_state = None;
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
fn gc_stale_retained_move(state: &mut AppState) {
    let active = match &state.active_dialog {
        Some(crate::state::DialogState::RetainedMoveConfirm { job_id, .. }) => Some(job_id),
        _ => None,
    };
    let preparing = state.retained_move_preparing.as_ref();
    let pending = state
        .pending_operation
        .as_ref()
        .map(|pending| &pending.job_id);
    let stale = |id: &_| ![active, preparing, pending].contains(&Some(id));
    state.mapped_move_tail.take_if(|(id, _)| stale(id));
    state.move_connection.take_if(|(id, _)| stale(id));
    crate::runtime::app_runtime().gc_retained_move_proposals(active, preparing, pending);
}

fn operation_busy(state: &mut AppState) -> Task<Message> {
    state.add_notification(
        NotificationSeverity::Warning,
        tr("notification-operation-busy-title"),
        tr("notification-operation-busy-message"),
        vec![],
    );
    Task::none()
}

fn dispatch(state: &mut AppState, message: Message) -> Task<Message> {
    let mutation_is_busy = state.file_operation_busy(None)
        && matches!(
            &message,
            Message::Undo
                | Message::ConfirmRemoteUndo
                | Message::Redo
                | Message::Paste
                | Message::DeleteSelected
                | Message::Rename(..)
                | Message::BatchRenameSelected
                | Message::CreateFolder
                | Message::CopyToOtherPane
                | Message::MoveToOtherPane
        );
    if mutation_is_busy {
        return operation_busy(state);
    }

    if state.context_menu.is_some() && matches!(message, Message::Sidebar(_) | Message::Tab(_)) {
        state.context_menu = None;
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
        Message::DropPrepared(result) => finish_drop(state, result),
        Message::DragDefault(operation) => {
            state.dnd_hint.pending = false;
            if state.dnd_hint.destination.is_some() {
                state.dnd_hint.operation = operation;
            }
            Task::none()
        }
        Message::DragStart { .. }
        | Message::EntryReleased { .. }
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
        | Message::PreviewImageLoaded(..)
        | Message::PreviewVideoLoaded(..)
        | Message::PreviewPdfLoaded(..)
        | Message::DismissNotification(..)
        | Message::PruneExpiredNotifications
        | Message::MemoryBudgetPressure(..)
        | Message::NotificationChoice(..)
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
        | Message::BatchRenameDates(..)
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
        | Message::ReplayChecked { .. }
        | Message::UndoCompleted { .. }
        | Message::RedoCompleted { .. }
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
        #[cfg(windows)]
        Message::RetainedMoveReady(..) | Message::ConfirmRetainedMove(..) => {
            file_actions::handle(state, message)
        }

        Message::Dialog(message) => dialogs::handle_dialog(state, message),
        Message::Conflict(prompt, message) => dialogs::handle_conflict(state, &prompt, message),
        Message::Job(message) => jobs::handle(state, message),

        Message::ThumbnailFinished(key, token, outcome) => {
            use crate::messages::ThumbnailTaskOutcome;
            // A scroll away and back can schedule the same key before this arrives.
            if !state
                .thumbnail_inflight
                .get(&key)
                .is_some_and(|job| std::sync::Arc::ptr_eq(&job.token, &token))
            {
                return Task::none();
            }
            state.thumbnail_inflight.remove(&key);
            if !matches!(outcome, ThumbnailTaskOutcome::Failed)
                && thumbnail_cache_key_is_current(state, &key)
            {
                match outcome {
                    ThumbnailTaskOutcome::Ready(data) => insert_thumbnail_cache(state, key, data),
                    ThumbnailTaskOutcome::Unsupported => {
                        state.thumbnail_unsupported.insert(key);
                    }
                    ThumbnailTaskOutcome::Failed => {}
                }
            }
            generate_thumbnails(state)
        }
    }
}

#[cfg(test)]
mod tests;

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
