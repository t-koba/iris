use crate::config::{LocaleChoice, ThemeChoice};
use crate::undo::UndoableOp;

use super::layout::{PreviewPosition, PropertiesPosition};
use super::settings::{
    CacheEncryptionPolicy, CloudConnectFormState, NetworkConnectFormState, SettingsSection,
    SftpLocationForm,
};
use super::StorageUsage;
use iris_core_domain::types::object::ObjectRef;
use iris_core_domain::types::options::ConflictResolution;
use iris_core_domain::types::progress::ProgressInfo;
use iris_core_domain::types::transfer::{JobId, JobState};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug)]
pub enum ClipboardContent {
    Copy(Vec<ObjectRef>),
    Cut(Vec<ObjectRef>),
}

/// One specific review, shared with its buttons. Retries create a fresh prompt.
#[derive(Debug)]
pub struct ConflictPrompt {
    pub job_id: JobId,
    pub index: usize,
    pub source_path: String,
    pub destination_path: String,
    pub source_size: Option<u64>,
    pub destination_size: Option<u64>,
    pub source_mtime: Option<SystemTime>,
    pub destination_mtime: Option<SystemTime>,
}

#[derive(Clone, Debug)]
pub enum DialogState {
    DeleteConfirmation {
        targets: Vec<ObjectRef>,
        use_trash: bool,
        can_choose_mode: bool,
    },
    CreateFolder {
        input_value: String,
    },
    Error {
        title: String,
        message: String,
    },
    Conflict {
        prompt: std::sync::Arc<ConflictPrompt>,
        remember_choice: bool,
    },
    Settings {
        selected_section: SettingsSection,
        cache_encryption_policy: CacheEncryptionPolicy,
        map_tile_fetch_enabled: bool,
        theme_choice: ThemeChoice,
        locale_choice: LocaleChoice,
        notification_timeout_input: String,
        shortcut_overrides_json_input: String,
        shortcut_overrides_error: Option<String>,
        remote_copy_undo_enabled: bool,
        preview_position: PreviewPosition,
        properties_position: PropertiesPosition,
        thumbnail_cache_limit_input: String,
        memory_budget_limit_input: String,
        storage_usage: Option<StorageUsage>,
        network_form: NetworkConnectFormState,
        cloud_form: Box<CloudConnectFormState>,
        sftp_form: Box<SftpLocationForm>,
    },
    ConnectNetwork {
        form: NetworkConnectFormState,
    },
    ConnectCloud {
        form: CloudConnectFormState,
    },
    BatchRename {
        state: BatchRenameDialogState,
    },
    RemoteUndoConfirmation {
        op: UndoableOp,
        item_count: usize,
    },
    /// Windows-only one-time retained Move consent. Holds only Clone review
    /// strings plus the single pending item; the non-Clone proposal stays in
    /// `AppRuntime` keyed by `job_id`.
    #[cfg(windows)]
    RetainedMoveConfirm {
        job_id: JobId,
        source: String,
        destination: String,
        recovery: String,
        item: PendingFileItem,
        /// Earlier retained job this prompt replaces. The old job stays
        /// retryable until consent confirms; confirming supersedes it.
        supersedes: Option<JobId>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchRenameMode {
    NumberSequence,
    Replace,
    Regex,
    Date,
}

impl BatchRenameMode {
    pub const ALL: [Self; 4] = [Self::NumberSequence, Self::Replace, Self::Regex, Self::Date];

    pub fn i18n_key(self) -> &'static str {
        match self {
            Self::NumberSequence => "batch-rename-mode-number",
            Self::Replace => "batch-rename-mode-replace",
            Self::Regex => "batch-rename-mode-regex",
            Self::Date => "batch-rename-mode-date",
        }
    }
}

#[derive(Clone, Debug)]
pub struct BatchRenameDialogState {
    pub pane: usize,
    pub items: Vec<BatchRenameEntry>,
    pub existing_paths: Vec<PathBuf>,
    pub mode: BatchRenameMode,
    pub pattern_input: String,
    pub replacement_input: String,
    pub start_input: String,
    pub number_first: bool,
    pub separator_input: String,
    pub padding_input: String,
    pub max_padding: u16,
    pub date_request: Option<(std::sync::Arc<()>, iced::task::Handle)>,
    pub date_format_input: String,
    pub preview: Vec<BatchRenamePreviewItem>,
    pub error_message: Option<String>,
}

impl BatchRenameDialogState {
    pub fn can_apply(&self) -> bool {
        self.error_message.is_none()
            && self.preview.iter().all(|item| !item.blocking)
            && self.preview.iter().any(|item| item.status.is_none())
    }
}

#[derive(Clone, Debug)]
pub struct BatchRenameEntry {
    pub target: ObjectRef,
    pub original_name: String,
    pub original_path: PathBuf,
    pub mtime: Option<SystemTime>,
}

#[derive(Clone, Debug)]
pub struct BatchRenamePreviewItem {
    pub original_name: String,
    pub new_name: String,
    pub status: Option<String>,
    pub blocking: bool,
}

#[derive(Clone, Debug)]
pub enum ContextMenuKind {
    Item {
        pane: usize,
        index: super::EntryIndex,
    },
    SidebarItem {
        group: usize,
        item: usize,
        removable: bool,
    },
    Tab {
        pane: usize,
        tab: usize,
        can_close: bool,
        can_move_left: bool,
        can_move_right: bool,
    },
}

#[derive(Clone, Debug)]
pub struct ContextMenuState {
    pub kind: ContextMenuKind,
    pub target_name: String,
    pub position: iced::Point,
}

#[derive(Clone, Debug)]
pub struct JobDisplayInfo {
    pub id: JobId,
    pub description: String,
    pub state: JobState,
    pub progress: ProgressInfo,
    pub speed_samples: VecDeque<(Instant, u64)>,
}

impl JobDisplayInfo {
    const SPEED_WINDOW: Duration = Duration::from_secs(3);
    const MIN_SAMPLE: Duration = Duration::from_millis(400);

    pub(crate) fn sample_speed(&mut self) {
        let now = Instant::now();
        let bytes = self.progress.bytes_completed;
        let samples = &mut self.speed_samples;
        if samples
            .back()
            .is_some_and(|&(_, previous)| bytes < previous)
        {
            samples.clear();
        }
        while samples
            .front()
            .is_some_and(|&(at, _)| now.duration_since(at) > Self::SPEED_WINDOW)
        {
            samples.pop_front();
        }
        if samples
            .back()
            .is_none_or(|&(_, previous)| bytes != previous)
        {
            samples.push_back((now, bytes));
        }
    }

    pub(crate) fn speed_bps(&self) -> Option<u64> {
        let &(start, first) = self.speed_samples.front()?;
        let &(end, last) = self.speed_samples.back()?;
        let elapsed = end.duration_since(start);
        if end.elapsed() > Self::SPEED_WINDOW || elapsed < Self::MIN_SAMPLE {
            return None;
        }
        Some((last.saturating_sub(first) as f64 / elapsed.as_secs_f64()) as u64)
    }
}

#[derive(Clone, Debug)]
pub struct PendingFileItem {
    pub(crate) replay_source: Option<crate::undo::MoveSource>,
    pub source: ObjectRef,
    pub destination_path: String,
    /// The authoritative installed path after completion. `None` means there is no proof of
    /// an installed path and the item cannot be journaled for Undo.
    pub installed_path: Option<String>,
    /// Whether the completed item is owned by this operation and can be undone as a whole.
    pub undoable: bool,
}

impl PendingFileItem {
    pub(crate) fn new(source: ObjectRef, destination_path: String) -> Self {
        Self {
            source,
            destination_path,
            replay_source: None,
            installed_path: None,
            undoable: true,
        }
    }
}

/// File operation in progress (paste or drag and drop).
#[derive(Clone, Debug)]
pub struct PendingFileOperation {
    pub items: Vec<PendingFileItem>,
    /// Next item that has never been started.
    pub current_index: usize,
    pub is_move: bool,
    /// Whether the move keeps a retained source (Windows retained Move).
    /// Restored from the persisted job; ordinary operations never set this.
    pub retained_move: bool,
    pub remember_resolution: Option<ConflictResolution>,
    pub job_id: JobId,
    /// Transfer tasks whose destination outcome has not been settled yet. Conflict metadata
    /// checks are tracked separately because they never write to a destination.
    pub in_flight: usize,
    /// Only settled items, never the live aggregate that includes ongoing transfers.
    pub(crate) committed_bytes: u64,
    /// Identity of the next item's probe, retained through its conflict dialog.
    pub(crate) conflict_check: Option<std::sync::Arc<()>>,
    pub undo_action: Option<PendingUndoAction>,
    /// Items that failed and wait for Retry, Skip or Abort; nothing new starts meanwhile.
    pub failed: Vec<usize>,
    /// Failed items the user chose to retry; they start before new items.
    pub retry: Vec<usize>,
    /// Items transferred at the same time.
    pub max_in_flight: usize,
    /// The job is in the job store, so its tasks can be updated and resumed after a restart.
    pub persisted: bool,
    /// Items whose destination was left untouched (conflict Skip or a skipped failure).
    /// They must not enter the Undo record even when the rest of the job was applied.
    pub skipped: BTreeSet<usize>,
    /// Launch-locale notification titles for active conflict checks and item transfers.
    pub failure_titles: HashMap<usize, String>,
    /// Exact native moves confirmed in this session, indexed by task.
    pub(crate) exact_moves: HashMap<usize, Box<iris_core_domain::types::operation::ExactMove>>,
    pub(crate) install_receipts: HashMap<usize, crate::undo::InstallReceipt>,
    /// Applied items whose copy overwrite has a separate Drive restore receipt.
    pub(crate) drive_overwrite_receipts: BTreeSet<usize>,
    /// Exact Drive IDs shown in a conflict, kept across in-session retries.
    pub(crate) drive_targets: HashMap<usize, ObjectRef>,
    /// Verified copies with an unfinished Drive Trash, never persisted by pathname.
    pub(crate) drive_move_retries:
        HashMap<usize, crate::runtime::drive_transfer_move::DriveTransferMove>,
}

impl PendingFileOperation {
    pub fn new(
        job_id: JobId,
        items: Vec<PendingFileItem>,
        is_move: bool,
        undo_action: Option<PendingUndoAction>,
        max_in_flight: usize,
    ) -> Self {
        Self {
            items,
            current_index: 0,
            is_move,
            retained_move: false,
            remember_resolution: None,
            job_id,
            in_flight: 0,
            committed_bytes: 0,
            conflict_check: None,
            undo_action,
            failed: Vec::new(),
            retry: Vec::new(),
            max_in_flight: max_in_flight.max(1),
            persisted: false,
            skipped: BTreeSet::new(),
            failure_titles: HashMap::new(),
            exact_moves: HashMap::new(),
            install_receipts: HashMap::new(),
            drive_overwrite_receipts: BTreeSet::new(),
            drive_targets: HashMap::new(),
            drive_move_retries: HashMap::new(),
        }
    }

    pub fn mark_skipped(&mut self, index: usize) {
        self.skipped.insert(index);
    }

    /// Requested items that actually changed a destination, in their original order.
    pub fn applied_items(&self) -> impl Iterator<Item = (usize, &PendingFileItem)> {
        self.items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (!self.skipped.contains(&index)).then_some((index, item)))
    }

    /// Whether the item still needs a transfer. A restored job keeps completed
    /// and skipped tasks in its items for Undo, so they must not run again.
    fn is_runnable(&self, index: usize) -> bool {
        !self.skipped.contains(&index)
            && self
                .items
                .get(index)
                .is_some_and(|item| item.installed_path.is_none())
    }

    /// The item to start next: a retried one first, then the next new one.
    pub fn next_index(&self) -> Option<usize> {
        self.retry.last().copied().or_else(|| {
            (self.current_index..self.items.len()).find(|index| self.is_runnable(*index))
        })
    }

    /// Marks [`Self::next_index`] as started.
    pub fn take_next_index(&mut self) -> Option<usize> {
        if let Some(index) = self.retry.pop() {
            return Some(index);
        }
        while self.current_index < self.items.len() {
            let index = self.current_index;
            self.current_index += 1;
            if self.is_runnable(index) {
                return Some(index);
            }
        }
        None
    }

    /// Every runnable item has been started at least once and none waits for a retry.
    pub fn all_started(&self) -> bool {
        self.retry.is_empty()
            && (self.current_index..self.items.len()).all(|index| !self.is_runnable(index))
    }
}

#[derive(Clone, Debug)]
pub enum PendingUndoAction {
    RecordTransfer,
    RecordOp(UndoableOp),
    PushRedo(UndoableOp),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotificationSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NotificationAction {
    Dismiss,
    Retry(JobId),
    SkipAndContinue(JobId),
    AbortAll(JobId),
}

impl NotificationAction {
    /// The job a decision button acts on.
    pub fn job_id(&self) -> Option<&JobId> {
        match self {
            NotificationAction::Retry(job_id)
            | NotificationAction::SkipAndContinue(job_id)
            | NotificationAction::AbortAll(job_id) => Some(job_id),
            NotificationAction::Dismiss => None,
        }
    }

    pub fn requires_user_decision(&self) -> bool {
        self.job_id().is_some()
    }
}

#[derive(Clone, Debug)]
pub struct Notification {
    pub id: u64,
    pub severity: NotificationSeverity,
    pub title: String,
    pub message: String,
    pub actions: Vec<NotificationAction>,
    pub created_at: Instant,
    pub expires_at: Option<Instant>,
}
