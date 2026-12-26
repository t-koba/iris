mod cache;
mod layout;
mod navigation;
mod selection;
mod settings;
mod tasks;

use crate::config::{PaneTabConfig, SavedSftpLocation, ShortcutOverride, ThemeChoice};
use crate::input::dnd::{DndState, ExternalDrop};
use crate::remote_transport::RemoteTransportMapping;
use crate::undo::UndoJournal;
use iced::keyboard::Modifiers;
use iris_core_domain::types::object::ObjectKey;
use iris_thumb_preview::scheduler::ThumbnailScheduler;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use cache::{
    memory_budget_limit_input_from_bytes, parse_memory_budget_limit_input_mib,
    parse_thumbnail_cache_limit_input_mib, thumbnail_cache_limit_input_from_bytes, CachedThumbnail,
    EntryCacheStamp, FolderStats, PreviewData, QueuedThumbnailRequest, StorageUsage,
    ThumbnailCacheKey, ThumbnailCacheLru, DEFAULT_MEMORY_BUDGET_LIMIT_BYTES,
    DEFAULT_THUMBNAIL_CACHE_LIMIT_BYTES,
};
pub use layout::{
    ListColumnKind, ListColumnSpec, PreviewPosition, PropertiesPosition, ResizeState, ResizeTarget,
    SortKey, SortOrder, ViewMode,
};
pub(crate) use navigation::list_entry_kind;
pub use navigation::{
    local_breadcrumbs, BreadcrumbSegment, DirectoryTarget, EntryIndex, PaneLoadState, PaneState,
    PathSuggestion,
};
pub use selection::SelectionSummary;
pub use settings::CloudOAuthAttempt;
pub(crate) use settings::SharePointPicker;
pub use settings::{
    normalize_notification_timeout_secs, notification_timeout_input_from_secs,
    parse_notification_timeout_input_secs, parse_smb_port_input, CacheEncryptionPolicy,
    CloudConnectFormState, CloudProvider, NetworkConnectFormState, NetworkProtocol,
    SettingsSection, SftpLocationForm, SftpSecret, SidebarDropTarget, SidebarGroup,
    SidebarGroupKind, SidebarItem, WebDavInput, DEFAULT_NOTIFICATION_TIMEOUT_SECS,
    MAX_NOTIFICATION_TIMEOUT_SECS,
};
pub use tasks::{
    BatchRenameDialogState, BatchRenameEntry, BatchRenameMode, BatchRenamePreviewItem,
    ClipboardContent, ConflictPrompt, ContextMenuKind, ContextMenuState, DialogState,
    JobDisplayInfo, Notification, NotificationAction, NotificationSeverity, PendingFileItem,
    PendingFileOperation, PendingUndoAction,
};

pub(crate) struct PatternPrompt {
    pub tab: Arc<()>,
    pub folder: DirectoryTarget,
    pub error: Option<&'static str>,
}

pub(crate) struct PendingSftpOpen {
    pub id: String,
    pub pane: usize,
    pub tab_identity: Arc<()>,
    pub current_path: String,
    pub generation: Arc<tokio_util::sync::CancellationToken>,
}

pub struct PaneTabs {
    tabs: Vec<PaneState>,
    tab_identities: Vec<Arc<()>>,
    active: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabDragState {
    pub pane: usize,
    pub from: usize,
    pub target: usize,
}

impl Default for PaneTabs {
    fn default() -> Self {
        Self {
            tabs: vec![PaneState::default()],
            tab_identities: vec![Arc::new(())],
            active: 0,
        }
    }
}

impl PaneTabs {
    pub fn active(&self) -> &PaneState {
        &self.tabs[self.active]
    }

    pub fn active_mut(&mut self) -> &mut PaneState {
        &mut self.tabs[self.active]
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub(crate) fn active_tab_identity(&self) -> Arc<()> {
        Arc::clone(&self.tab_identities[self.active])
    }

    pub fn tabs(&self) -> &[PaneState] {
        &self.tabs
    }
}

pub(crate) enum MoveInspection {
    Closed,
    Loading(Arc<()>),
    Record {
        record: Arc<MoveRecord>,
        token: Arc<()>,
        check: MoveCheck,
    },
    Empty,
    Unavailable,
}

impl MoveInspection {
    // Cancel prompts but preserve dispatched work and its report.
    pub(crate) fn hide(&mut self) {
        match self {
            Self::Record {
                check: MoveCheck::Running(_),
                ..
            } => (),
            Self::Record {
                check: MoveCheck::Outcome(..),
                token,
                ..
            } => *token = Arc::new(()),
            _ => *self = Self::Closed,
        }
    }
}

use crate::messages::MoveOperation;

pub(crate) enum MoveCheck {
    Confirming(MoveOperation),
    Running(MoveOperation),
    Outcome(MoveOperation, bool),
    Unchecked,
    Checking,
    Checked(Option<iris_transfer::move_recovery::VerifiedLocation>),
}

pub struct MoveRecord {
    pub(crate) selected: iris_jobstore::repository::MoveRecovery,
    pub(crate) original: String,
    pub(crate) recovery: String,
    pub(crate) has_next: bool,
}

impl std::fmt::Debug for MoveRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MoveRecord(<private>)")
    }
}

/// In-memory backup of a superseded live failed operation, tagged with the
/// replacement job that stashed it. The tag keeps a stale delayed
/// `RetainedReplacementPersisted` callback from consuming a newer retry's
/// backup.
#[derive(Clone, Debug)]
pub struct RetainedRetryBackup {
    pub replacement_job_id: iris_core_domain::types::transfer::JobId,
    pub saved: Box<PendingFileOperation>,
}

/// Registered before the task can run. Removing the entry cancels pending I/O.
pub struct ThumbnailJob {
    pub backend: String,
    pub token: Arc<tokio_util::sync::CancellationToken>,
}

impl ThumbnailJob {
    pub fn new(backend: String) -> Self {
        Self {
            backend,
            token: Arc::default(),
        }
    }
}

impl Drop for ThumbnailJob {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

pub struct AppState {
    panes: [PaneTabs; 2],
    pub active_pane: usize,

    pub keyboard_modifiers: Modifiers,
    pub dnd_state: DndState,
    pub(crate) dnd_hint: crate::input::dnd::DndHint,
    pub tab_drag_state: Option<TabDragState>,
    pub preparing_drop: bool,
    pub pending_external_drop: Option<ExternalDrop>,
    pub pending_external_drop_token: u64,

    pub window_width: f32,
    pub window_height: f32,
    pub window_x: Option<f32>,
    pub window_y: Option<f32>,
    pub cache_encryption_policy: CacheEncryptionPolicy,
    pub map_tile_fetch_enabled: bool,
    pub show_hidden_files: bool,
    pub theme_choice: ThemeChoice,
    pub system_theme: iced::Theme,
    pub locale: Option<String>,
    pub shortcut_overrides: Vec<ShortcutOverride>,
    pub shortcut_recording_action: Option<String>,
    pub(crate) pattern_prompt: Option<PatternPrompt>,
    pub command_palette_open: bool,
    pub command_palette_query: String,
    pub command_palette_selected: usize,
    pub remote_copy_undo_enabled: bool,

    pub thumbnail_cache: HashMap<ThumbnailCacheKey, CachedThumbnail>,
    pub thumbnail_cache_lru: ThumbnailCacheLru,
    pub thumbnail_cache_bytes: usize,
    pub thumbnail_cache_limit_bytes: usize,
    pub memory_budget_limit_bytes: usize,
    pub thumbnail_generation_queue: VecDeque<ThumbnailCacheKey>,
    pub thumbnail_generation_queued: HashSet<ThumbnailCacheKey>,
    pub thumbnail_generation_requests: HashMap<ThumbnailCacheKey, QueuedThumbnailRequest>,
    pub thumbnail_schedulers: HashMap<String, ThumbnailScheduler>,
    pub thumbnail_inflight: HashMap<ThumbnailCacheKey, ThumbnailJob>,
    pub thumbnail_unsupported: HashSet<ThumbnailCacheKey>,

    pub sidebar_visible: bool,
    pub preview_panel_visible: bool,
    pub properties_panel_visible: bool,
    pub quick_look_open: bool,
    pub responsive_sidebar_dismissed: bool,
    pub responsive_right_panel_dismissed: bool,

    pub sidebar_width: f32,
    pub right_panel_width: f32,
    pub preview_panel_height: f32,
    pub properties_split_ratio: f32,
    pub properties_position: PropertiesPosition,
    pub resize_state: Option<ResizeState>,
    pub mouse_position: Option<iced::Point>,
    pub last_config_save: Option<Instant>,
    pub config_save_generation: u64,
    /// Set by the first layout load; later loads (the file changed on disk, for instance by
    /// another Iris window) keep this window's tabs and position.
    pub layout_restored: bool,
    /// Started for a folder given on the command line ("Open in New Window").
    pub launched_with_path: bool,
    pub preview_position: PreviewPosition,

    pub dual_pane_enabled: bool,
    pub pane_split_ratio: f32,

    pub sidebar_groups: Vec<SidebarGroup>,
    pub sidebar_renaming_group: Option<usize>,
    pub sidebar_rename_input: String,
    pub sidebar_jobs_visible: bool,
    pub sidebar_dragging_item: Option<(usize, usize)>,
    pub sidebar_dragging_group: Option<usize>,
    pub sidebar_drop_target: Option<SidebarDropTarget>,

    pub clipboard: Option<ClipboardContent>,

    pub active_dialog: Option<DialogState>,
    pub context_menu: Option<ContextMenuState>,

    // An unanswered clear can outlive the inspector, including canceled loads.
    pub(crate) move_flush_required: bool,
    pub(crate) move_inspection: MoveInspection,
    pub(crate) restoring_jobs: bool,
    pub(crate) resuming_job: Option<iris_core_domain::types::transfer::JobId>,
    pub jobs: Vec<JobDisplayInfo>,

    pub pending_operation: Option<PendingFileOperation>,
    #[cfg(windows)]
    pub(crate) move_connection: Option<(
        iris_core_domain::types::transfer::JobId,
        crate::runtime::MoveConnection,
    )>,
    /// Unconfirmed selection tail. Only its current job can advance it.
    #[cfg(windows)]
    pub(crate) mapped_move_tail: Option<(
        iris_core_domain::types::transfer::JobId,
        std::vec::IntoIter<PendingFileItem>,
    )>,
    /// Windows-only retained Move preparation in flight (proposal not yet reviewed).
    /// Blocks other mutations like `pending_operation` until the consent resolves.
    #[cfg(windows)]
    pub retained_move_preparing: Option<iris_core_domain::types::transfer::JobId>,
    /// In-memory backup of the superseded live failed operation, stashed by the
    /// retained-retry confirm path before it installs the replacement pending
    /// operation, tagged with the replacement job that stashed it. Restored
    /// only when the owning replacement persist fails
    /// (`RetainedReplacementPersisted` with `persisted_ok == false`, a
    /// matching `supersedes` and a matching tag); cleared on the owning
    /// successful persist and overwritten by the next superseding confirm.
    /// A foreign (stale) callback leaves the backup untouched. Unconditional
    /// so Linux restores work.
    pub retained_retry_backup: Option<RetainedRetryBackup>,
    /// A standalone replay owns file mutations until UndoCompleted or RedoCompleted.
    pub(crate) replay_in_progress: bool,
    pub undo_journal: UndoJournal,

    pub notifications: Vec<Notification>,
    pub next_notification_id: u64,
    pub notification_timeout_secs: u64,
    pub pdf_text_search: crate::config::PdfTextSearchSettings,
    pub batch_rename_max_padding: u16,
    pub direct_thumbnail: iris_thumb_preview::pipeline::DirectThumbnailLimits,

    pub preview_data: Option<PreviewData>,
    pub preview_target_key: Option<ObjectKey>,
    pub preview_target_stamp: Option<EntryCacheStamp>,
    pub(crate) preview_task: Option<iced::task::Handle>,
    pub preview_request_version: u64,
    pub preview_loading: bool,
    pub preview_failed: bool,

    pub focused_folder_stats: Option<FolderStats>,
    pub folder_scan: Option<Arc<ThumbnailCacheKey>>,

    pub(crate) saved_sftp_locations: Vec<SavedSftpLocation>,
    pub(crate) sftp_mutation_pending: bool,
    pub(crate) pending_sftp_open: Option<PendingSftpOpen>,
    pub remote_transport_mappings: Vec<RemoteTransportMapping>,
    pub mapping_busy: bool,
    pub remote_transport_edit_buffer: Option<RemoteTransportMapping>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            panes: [PaneTabs::default(), PaneTabs::default()],
            active_pane: 0,
            keyboard_modifiers: Modifiers::default(),
            dnd_state: DndState::default(),
            dnd_hint: Default::default(),
            tab_drag_state: None,
            preparing_drop: false,
            pending_external_drop: None,
            pending_external_drop_token: 0,
            window_width: 1280.0,
            window_height: 800.0,
            window_x: None,
            window_y: None,
            cache_encryption_policy: CacheEncryptionPolicy::Auto,
            map_tile_fetch_enabled: false,
            show_hidden_files: false,
            theme_choice: ThemeChoice::System,
            // iced reports the real system mode after the runtime starts.
            system_theme: iced::Theme::Dark,
            locale: None,
            shortcut_overrides: Vec::new(),
            shortcut_recording_action: None,
            pattern_prompt: None,
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_selected: 0,
            remote_copy_undo_enabled: true,
            thumbnail_cache: HashMap::new(),
            thumbnail_cache_lru: ThumbnailCacheLru::default(),
            thumbnail_cache_bytes: 0,
            thumbnail_cache_limit_bytes: DEFAULT_THUMBNAIL_CACHE_LIMIT_BYTES,
            memory_budget_limit_bytes: DEFAULT_MEMORY_BUDGET_LIMIT_BYTES,
            thumbnail_generation_queue: VecDeque::new(),
            thumbnail_generation_queued: HashSet::new(),
            thumbnail_generation_requests: HashMap::new(),
            thumbnail_schedulers: HashMap::new(),
            thumbnail_inflight: HashMap::new(),
            thumbnail_unsupported: HashSet::new(),
            sidebar_visible: true,
            preview_panel_visible: false,
            properties_panel_visible: false,
            quick_look_open: false,
            responsive_sidebar_dismissed: false,
            responsive_right_panel_dismissed: false,
            sidebar_width: 200.0,
            right_panel_width: 280.0,
            preview_panel_height: 300.0,
            properties_split_ratio: 0.5,
            properties_position: PropertiesPosition::BelowPreview,
            resize_state: None,
            mouse_position: None,
            last_config_save: None,
            config_save_generation: 0,
            layout_restored: false,
            launched_with_path: false,
            preview_position: PreviewPosition::Right,
            dual_pane_enabled: false,
            pane_split_ratio: 0.5,
            sidebar_groups: Vec::new(),
            sidebar_renaming_group: None,
            sidebar_rename_input: String::new(),
            sidebar_jobs_visible: false,
            sidebar_dragging_item: None,
            sidebar_dragging_group: None,
            sidebar_drop_target: None,
            clipboard: None,
            active_dialog: None,
            context_menu: None,
            move_flush_required: false,
            move_inspection: MoveInspection::Closed,
            restoring_jobs: false,
            resuming_job: None,
            jobs: Vec::new(),
            pending_operation: None,
            #[cfg(windows)]
            mapped_move_tail: None,
            #[cfg(windows)]
            move_connection: None,
            #[cfg(windows)]
            retained_move_preparing: None,
            retained_retry_backup: None,
            replay_in_progress: false,
            undo_journal: UndoJournal::default(),
            notifications: Vec::new(),
            next_notification_id: 1,
            notification_timeout_secs: DEFAULT_NOTIFICATION_TIMEOUT_SECS,
            pdf_text_search: crate::config::PdfTextSearchSettings::default(),
            batch_rename_max_padding: crate::config::default_batch_rename_max_padding(),
            direct_thumbnail: iris_thumb_preview::pipeline::DirectThumbnailLimits::default(),
            preview_data: None,
            preview_target_key: None,
            preview_target_stamp: None,
            preview_task: None,
            preview_request_version: 0,
            preview_loading: false,
            preview_failed: false,
            focused_folder_stats: None,
            folder_scan: None,
            saved_sftp_locations: Vec::new(),
            sftp_mutation_pending: false,
            pending_sftp_open: None,
            remote_transport_mappings: Vec::new(),
            mapping_busy: false,
            remote_transport_edit_buffer: None,
        }
    }
}

pub fn theme_from_mode(mode: iced::theme::Mode) -> iced::Theme {
    match mode {
        iced::theme::Mode::Light => iced::Theme::Light,
        iced::theme::Mode::Dark | iced::theme::Mode::None => iced::Theme::Dark,
    }
}

impl AppState {
    /// Only the current transfer can resume or retry while it owns the pending slot.
    pub(crate) fn file_operation_busy(
        &self,
        resuming: Option<&iris_core_domain::types::transfer::JobId>,
    ) -> bool {
        #[cfg(windows)]
        if self.retained_move_preparing.is_some()
            || matches!(
                self.active_dialog,
                Some(DialogState::RetainedMoveConfirm { .. })
            )
        {
            return true;
        }
        self.preparing_drop
            || self.restoring_jobs
            || self.resuming_job.is_some()
            || self.replay_in_progress
            || self
                .pending_operation
                .as_ref()
                .is_some_and(|pending| Some(&pending.job_id) != resuming)
    }

    pub fn active_pane(&self) -> &PaneState {
        self.panes[self.active_pane].active()
    }

    pub fn active_pane_mut(&mut self) -> &mut PaneState {
        self.panes[self.active_pane].active_mut()
    }

    pub fn pane(&self, idx: usize) -> &PaneState {
        self.panes[idx].active()
    }

    pub fn pane_checked(&self, idx: usize) -> Option<&PaneState> {
        self.panes.get(idx).map(PaneTabs::active)
    }

    pub fn pane_mut(&mut self, idx: usize) -> &mut PaneState {
        self.panes[idx].active_mut()
    }

    pub fn pane_tabs(&self, idx: usize) -> &PaneTabs {
        &self.panes[idx]
    }

    pub fn active_panes(&self) -> [&PaneState; 2] {
        [self.pane(0), self.pane(1)]
    }

    /// Every tab of both panes as `(pane index, is the pane's active tab, tab)`.
    pub fn all_tabs_mut(&mut self) -> impl Iterator<Item = (usize, bool, &mut PaneState)> {
        self.panes
            .iter_mut()
            .enumerate()
            .flat_map(|(pane_idx, tabs)| {
                let active = tabs.active;
                tabs.tabs
                    .iter_mut()
                    .enumerate()
                    .map(move |(tab_idx, tab)| (pane_idx, tab_idx == active, tab))
            })
    }

    pub fn open_tab(&mut self, pane_idx: usize) -> usize {
        let current = self.panes[pane_idx].active();
        let mut tab = PaneState {
            view_mode: current.view_mode.clone(),
            sort_key: current.sort_key,
            sort_order: current.sort_order,
            list_columns: current.list_columns.clone(),
            ..PaneState::default()
        };
        let target = current.directory_target();
        if !target.display_path().is_empty() {
            tab.set_directory_target(target.clone());
            tab.push_to_history(target);
        }

        let tabs = &mut self.panes[pane_idx];
        let insert_at = tabs.active + 1;
        tabs.tabs.insert(insert_at, tab);
        tabs.tab_identities.insert(insert_at, Arc::new(()));
        tabs.active = insert_at;
        insert_at
    }

    pub fn close_tab(&mut self, pane_idx: usize, tab_idx: usize) -> bool {
        let tabs = &mut self.panes[pane_idx];
        if tabs.tabs.len() <= 1 || tab_idx >= tabs.tabs.len() {
            return false;
        }

        tabs.tabs.remove(tab_idx);
        tabs.tab_identities.remove(tab_idx);
        if tabs.active > tab_idx {
            tabs.active -= 1;
        } else if tabs.active >= tabs.tabs.len() {
            tabs.active = tabs.tabs.len() - 1;
        }
        true
    }

    pub fn switch_tab(&mut self, pane_idx: usize, tab_idx: usize) -> bool {
        let tabs = &mut self.panes[pane_idx];
        if tab_idx >= tabs.tabs.len() || tabs.active == tab_idx {
            return false;
        }
        tabs.active = tab_idx;
        true
    }

    pub fn switch_to_next_tab(&mut self, pane_idx: usize) -> bool {
        let tabs = &mut self.panes[pane_idx];
        if tabs.tabs.len() <= 1 {
            return false;
        }
        tabs.active = (tabs.active + 1) % tabs.tabs.len();
        true
    }

    pub fn move_tab(&mut self, pane_idx: usize, from: usize, to: usize) -> bool {
        let tabs = &mut self.panes[pane_idx];
        if from >= tabs.tabs.len() || to >= tabs.tabs.len() || from == to {
            return false;
        }

        let tab = tabs.tabs.remove(from);
        tabs.tabs.insert(to, tab);
        let identity = tabs.tab_identities.remove(from);
        tabs.tab_identities.insert(to, identity);
        if tabs.active == from {
            tabs.active = to;
        } else if from < tabs.active && to >= tabs.active {
            tabs.active -= 1;
        } else if from > tabs.active && to <= tabs.active {
            tabs.active += 1;
        }
        true
    }

    /// Changes whenever a tab is opened, closed, moved, switched or navigated.
    pub fn tab_layout_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for tabs in &self.panes {
            tabs.active.hash(&mut hasher);
            tabs.tabs.len().hash(&mut hasher);
            for tab in &tabs.tabs {
                tab.current_path.hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    pub(crate) fn can_open_saved_sftp(&self) -> bool {
        self.layout_restored && !self.sftp_mutation_pending && self.pending_sftp_open.is_none()
    }

    pub(crate) fn sftp_open_context_matches(&self, pending: &PendingSftpOpen) -> bool {
        let tabs = self.pane_tabs(pending.pane);
        Arc::ptr_eq(&tabs.active_tab_identity(), &pending.tab_identity)
            && tabs.active().current_path == pending.current_path
    }

    pub fn pane_tab_configs(&self) -> Vec<PaneTabConfig> {
        self.panes
            .iter()
            .enumerate()
            .flat_map(|(pane_idx, tabs)| {
                tabs.tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, tab)| {
                        !tab.current_path.is_empty()
                            && !crate::runtime::is_sftp_display_path(&tab.current_path)
                    })
                    .map(move |(tab_idx, tab)| PaneTabConfig {
                        pane: pane_idx,
                        path: tab.current_path.clone(),
                        active: tab_idx == tabs.active,
                    })
            })
            .collect()
    }

    pub fn restore_pane_tabs(&mut self, configs: &[PaneTabConfig]) -> bool {
        let mut restored = false;
        for pane_idx in 0..self.panes.len() {
            let pane_configs = configs
                .iter()
                .filter(|config| config.pane == pane_idx && !config.path.is_empty())
                .collect::<Vec<_>>();
            if pane_configs.is_empty() {
                continue;
            }

            let mut active = pane_configs
                .iter()
                .position(|config| config.active)
                .unwrap_or(0);
            let tabs = pane_configs
                .into_iter()
                .map(|config| {
                    let mut tab = PaneState {
                        current_path: config.path.clone(),
                        ..PaneState::default()
                    };
                    tab.push_to_history(tab.directory_target());
                    tab
                })
                .collect::<Vec<_>>();
            active = active.min(tabs.len() - 1);
            let tab_identities = (0..tabs.len()).map(|_| Arc::new(())).collect();
            self.panes[pane_idx] = PaneTabs {
                tabs,
                tab_identities,
                active,
            };
            restored = true;
        }
        restored
    }

    pub fn add_notification(
        &mut self,
        severity: NotificationSeverity,
        title: String,
        message: String,
        actions: Vec<NotificationAction>,
    ) {
        let now = Instant::now();
        let expires_at = notification_expires_at(now, self.notification_timeout_secs, &actions);
        let notification = Notification {
            id: self.next_notification_id,
            severity,
            title,
            message,
            actions,
            created_at: now,
            expires_at,
        };
        self.next_notification_id += 1;
        self.notifications.push(notification);
    }

    pub fn remove_notification(&mut self, id: u64) {
        self.notifications
            .retain(|notification| notification.id != id);
    }

    pub fn remove_expired_notifications(&mut self) {
        let now = Instant::now();
        self.notifications.retain(|notification| {
            notification
                .expires_at
                .is_none_or(|expires_at| expires_at > now)
        });
    }

    pub fn next_notification_expiry(&self) -> Option<(u64, Duration)> {
        let now = Instant::now();
        let mut next: Option<(&Notification, Instant)> = None;
        for notification in &self.notifications {
            let Some(expires_at) = notification.expires_at else {
                continue;
            };
            if next
                .as_ref()
                .is_none_or(|(_, next_expires_at)| expires_at < *next_expires_at)
            {
                next = Some((notification, expires_at));
            }
        }
        next.map(|(notification, expires_at)| {
            (notification.id, expires_at.saturating_duration_since(now))
        })
    }

    pub fn refresh_notification_expirations(&mut self) {
        let now = Instant::now();
        for notification in &mut self.notifications {
            notification.expires_at =
                notification_expires_at(now, self.notification_timeout_secs, &notification.actions);
        }
    }
}

fn notification_expires_at(
    now: Instant,
    timeout_secs: u64,
    actions: &[NotificationAction],
) -> Option<Instant> {
    if timeout_secs == 0
        || actions
            .iter()
            .any(NotificationAction::requires_user_decision)
    {
        None
    } else {
        Some(now + Duration::from_secs(timeout_secs))
    }
}

#[cfg(test)]
mod tests;
