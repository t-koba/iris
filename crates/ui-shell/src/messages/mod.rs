pub mod pane;

pub use pane::{EntryMetadataUpdate, PaneMessage};

use crate::config::{LayoutConfig, LocaleChoice, SavedSftpLocation, ThemeChoice};
use crate::input::dnd::DndTarget;
use crate::remote_transport::SshAuthKind;
use crate::runtime::{
    CloudSidebarLocation, ConflictMetadata, SharePointDiscovery, SharePointPage,
    SharePointPickerSession, TransferFailure,
};
use crate::state::PendingFileItem;
use crate::state::{
    BatchRenameMode, CacheEncryptionPolicy, CloudProvider, NetworkProtocol, PreviewData,
    PreviewPosition, ResizeTarget, SettingsSection, SftpSecret, SidebarItem, ThumbnailCacheKey,
    WebDavInput,
};
use crate::undo::{UndoItem, UndoOpKind};
use iced::keyboard;
use iced::widget::image as iced_image;
use iced::window;
use iris_backends::google_drive::oauth::DriveScope;
use iris_core_domain::types::list::ListEntry;
use iris_core_domain::types::object::ObjectKey;
use iris_core_domain::types::progress::ProgressInfo;
use iris_core_domain::types::transfer::{JobId, JobState};
use iris_jobstore::repository::JobSummary;
use iris_platform_integration::mount::MountedVolume;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct PreparedDrop {
    pub target: DndTarget,
    pub directory: PathBuf,
    pub operation: crate::input::dnd::DndOperation,
    pub items: Vec<PendingFileItem>,
    pub skipped: bool,
    pub failed: bool,
}

#[derive(Debug, Clone)]
pub enum ThumbnailTaskOutcome {
    Ready(ThumbnailData),
    Unsupported,
    Failed,
}

#[derive(Debug, Clone)]
pub struct ThumbnailData {
    pub handle: iced_image::Handle,
    pub memory_len: usize,
}

/// Completion of one pending file operation item.
#[derive(Debug, Clone)]
pub struct PendingItemResult {
    /// Fresh transfers only. Cancel may release the pending batch before this
    /// result reaches the UI, so keep the source and kind with its receipt.
    pub(crate) undo_origin: Option<(String, UndoOpKind)>,
    pub bytes_completed: u64,
    /// False when the destination was left untouched by a user Skip.
    pub applied: bool,
    /// The authoritative installed path for an applied item, including when it equals the
    /// requested destination. `None` means no install path is known.
    pub installed_path: Option<String>,
    pub(crate) exact_move: Option<Box<iris_core_domain::types::operation::ExactMove>>,
    pub(crate) install_receipt: Option<crate::undo::InstallReceipt>,
    /// Whether a separate Drive overwrite Undo receipt covers this installed item.
    pub(crate) drive_overwrite_undo_recorded: bool,
    /// Whether the applied item may enter the Undo journal as a whole.
    pub undoable: bool,
}

#[derive(Debug, Clone)]
pub enum NavigationMessage {
    Back,
    Forward,
    Up,
    EditPath { pane: usize },
    CopyTextToClipboard(String),
}

#[derive(Debug, Clone)]
pub enum DirectoryMessage {
    RefreshRequested {
        pane_idx: usize,
        path: String,
    },
    Polled {
        target: crate::state::DirectoryTarget,
        request: Option<std::sync::Arc<()>>,
        entries: Vec<ListEntry>,
    },
    LoadFailed {
        target: crate::state::DirectoryTarget,
        error: String,
    },
    MountedVolumesChanged(Vec<MountedVolume>),
    CloudBackendsLoaded(Vec<CloudSidebarLocation>),
    RestoredJobsLoaded(Result<Vec<JobSummary>, String>),
}

#[derive(Debug, Clone)]
pub enum DialogMessage {
    Close,
    InputChanged(String),
}

#[derive(Debug, Clone)]
pub enum ConflictMessage {
    Skip,
    Rename,
    Overwrite,
    SkipAll,
    OverwriteAll,
    ToggleRememberChoice,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveOperation {
    Restore,
    ClearRecord,
    DiscardRetained,
}

impl MoveOperation {
    pub(crate) fn location(self) -> iris_transfer::move_recovery::VerifiedLocation {
        use iris_transfer::move_recovery::VerifiedLocation::*;
        match self {
            Self::Restore => Retained,
            Self::DiscardRetained => Retained,
            Self::ClearRecord => Original,
        }
    }
}

#[derive(Debug, Clone)]
pub enum MoveAction {
    Close,
    Refresh,
    Next,
    Check,
    Checked(Option<iris_transfer::move_recovery::VerifiedLocation>),
    Ask(MoveOperation),
    CancelPrompt,
    Confirm(MoveOperation),
    Finished(MoveOperation, bool),
}

#[derive(Debug, Clone)]
pub enum JobMessage {
    InspectMoves,
    CloseMoves,
    SelectedMove(std::sync::Arc<()>, MoveAction),
    MoveLoaded(
        std::sync::Arc<()>,
        Result<Option<std::sync::Arc<crate::state::MoveRecord>>, ()>,
    ),
    /// The job was written to the job store and its transfers may start.
    Persisted(JobId),
    /// The job could not be stored, so its transfers must not start.
    PersistenceFailed(JobId),
    /// A confirmed retained replacement finished its store write. The old
    /// retained job is superseded only when `persisted_ok` is true, so a crash
    /// or persist failure before the replacement is stored cannot lose both.
    RetainedReplacementPersisted {
        job_id: JobId,
        supersedes: Option<JobId>,
        persisted_ok: bool,
    },
    Pause(JobId),
    Resume(JobId),
    ResumeReady(JobId, Option<Box<crate::runtime::RestoredPendingOperation>>),
    Cancel(JobId),
    Retry(JobId),
    RuntimeProgress(JobId, ProgressInfo),
    RuntimeState(JobId, JobState),
}

#[derive(Debug, Clone)]
pub enum SidebarMessage {
    ToggleVisibility,
    ToggleGroupCollapsed(usize),
    AddCurrentPathToGroup(usize),
    AddCurrentPathToFavorites,
    RemoveItem { group: usize, item: usize },
    AddGroup,
    BeginRenameGroup(usize),
    ConfirmRenameGroup(String),
    CancelRenameGroup,
    RenameInput(String),
    ToggleJobs,
    DragItem(usize, usize),
    DragGroup(usize),
    DragOver(Option<crate::state::SidebarDropTarget>),
    Drop,
    DragCancel,
    OpenInNewWindow(String),
}

#[derive(Debug, Clone)]
pub enum ConnectionMessage {
    Sftp(SftpMessage),
    SetNetworkProtocol(NetworkProtocol),
    SetCloudProvider(CloudProvider),
    NetworkServerChanged(String),
    NetworkSmbPortChanged(String),
    NetworkShareChanged(String),
    NetworkUsernameChanged(String),
    NetworkSmbDomainChanged(String),
    NetworkSmbPasswordChanged(String),
    NetworkSmbAllowGuestChanged(bool),
    CloudDisplayNameChanged(String),
    CloudS3BucketChanged(String),
    CloudS3RegionChanged(String),
    CloudS3EndpointChanged(String),
    CloudS3ConditionalWritesConfirmed(bool),
    CloudS3PrefixChanged(String),
    CloudPCloudClientIdChanged(String),
    CloudPCloudRedirectUrlChanged(String),
    CloudPCloudCallbackChanged(String),
    CloudOAuthClientIdChanged(CloudProvider, String),
    CloudDriveScopeChanged(DriveScope),
    CancelCloudOAuth,
    CloudOAuthReady(Arc<()>),
    CloudOAuthCompleted {
        id: Arc<()>,
        persistence_approved: bool,
        result: Result<Vec<CloudSidebarLocation>, &'static str>,
    },
    SharePoint(SharePointMessage),
    CloudWebDavBaseUrlChanged(WebDavInput),
    CloudWebDavUsernameChanged(WebDavInput),
    CloudWebDavPasswordChanged(WebDavInput),
    StartCloudAuthorization,
    BrowseNetworkShares,
    NetworkSharesLoaded(Result<Vec<String>, String>),
    NetworkShareSelected(String),
    PerformConnectNetwork,
    PerformConnectCloud,
    ConnectNetworkCompleted(Result<SidebarItem, String>),
    ConnectCloudCompleted(Result<Vec<CloudSidebarLocation>, String>),
    DisconnectCloudAccount(String),
    DisconnectCloudAccountCompleted {
        path: String,
        result: Result<(), String>,
        failure_title: String,
    },
    UnmountVolume(String),
    UnmountVolumeCompleted {
        result: Result<String, String>,
        failure_title: String,
    },
}

#[derive(Debug, Clone)]
pub enum SftpMessage {
    Open(String),
    CancelOpen(Arc<tokio_util::sync::CancellationToken>),
    Opened {
        generation: Arc<tokio_util::sync::CancellationToken>,
        result: Result<String, ()>,
    },
    HostChanged(String),
    PortChanged(String),
    UsernameChanged(String),
    BasePathChanged(String),
    AuthChanged(SshAuthKind),
    IdentityFileChanged(String),
    SecretChanged(SftpSecret),
    Edit(String),
    CancelEdit,
    Save,
    Remove(String),
    Saved(Result<SavedSftpLocation, ()>),
    Removed {
        id: String,
        result: Result<(), ()>,
    },
}

impl From<SftpMessage> for Message {
    fn from(message: SftpMessage) -> Self {
        ConnectionMessage::Sftp(message).into()
    }
}

#[derive(Debug, Clone)]
pub enum SharePointMessage {
    Authorized {
        id: Arc<()>,
        result: Result<Arc<SharePointPickerSession>, &'static str>,
    },
    QueryChanged(String),
    Search {
        more: bool,
    },
    SiteSelected(String),
    LoadLibraries {
        more: bool,
    },
    LibrarySelected(String),
    Discovered {
        id: Arc<()>,
        discovery: SharePointDiscovery,
        result: Result<SharePointPage, &'static str>,
    },
}

impl From<SharePointMessage> for Message {
    fn from(message: SharePointMessage) -> Self {
        ConnectionMessage::SharePoint(message).into()
    }
}

#[derive(Debug, Clone)]
pub enum SettingsMessage {
    Open,
    SelectSection(SettingsSection),
    SetThemeChoice(ThemeChoice),
    SetLocaleChoice(LocaleChoice),
    SetNotificationTimeoutInput(String),
    SetShortcutOverridesJsonInput(String),
    BeginShortcutRecording(String),
    CancelShortcutRecording,
    ClearShortcutOverride(String),
    RecordedShortcut(String),
    SetRemoteCopyUndoEnabled(bool),
    SetCacheEncryptionPolicy(CacheEncryptionPolicy),
    SetMapTileFetchEnabled(bool),
    SetThumbnailCacheLimitInput(String),
    SetMemoryBudgetLimitInput(String),
    StorageUsageCalculated(crate::state::StorageUsage),
    ClearCache,
    CacheClearCompleted(Result<(), String>),
    OpenLogFolder,
    OpenLogFolderCompleted {
        result: Result<(), String>,
        failure_title: String,
    },
}

#[derive(Debug, Clone)]
pub enum RemoteTransportMessage {
    Redetect,
    AddNew,
    Remove(String),
    ToggleEnabled(String),
    BeginEdit(String),
    CancelEdit,
    SaveEdit,
    Changed(Result<crate::config::LoadedMappings, String>),
    EditField(crate::remote_transport::EditField, String),
    EditAuth(SshAuthKind),
    EditSecret(SshAuthKind, SftpSecret),
}

#[derive(Debug, Clone)]
pub enum TabMessage {
    New { pane: usize },
    Duplicate { pane: usize, tab: usize },
    Close { pane: usize, tab: usize },
    Switch { pane: usize, tab: usize },
    SwitchNext { pane: usize },
    MoveLeft { pane: usize, tab: usize },
    MoveRight { pane: usize, tab: usize },
    BeginDrag { pane: usize, tab: usize },
    DragOver { pane: usize, tab: usize },
    Drop { pane: usize, tab: usize },
}

#[derive(Debug, Clone, Copy)]
pub enum AppMenuCommand {
    OpenSelected,
    CreateFolder,
    EditPath,
    NavigateBack,
    NavigateForward,
    NavigateUp,
    CutSelected,
    CopySelected,
    Paste,
    Undo,
    Redo,
    DeleteSelected,
    SelectAll,
    OpenSettings,
    Refresh,
    ToggleSidebar,
    TogglePreviewPanel,
    TogglePropertiesPanel,
    ToggleHiddenFiles,
    OpenHelp,
}

#[derive(Debug, Clone)]
pub enum Message {
    Pane(usize, PaneMessage),

    Navigation(NavigationMessage),

    Directory(DirectoryMessage),

    CopySelected,
    CutSelected,
    Paste,
    DeleteSelected,
    Undo,
    ConfirmRemoteUndo,
    Redo,
    OpenSelected,
    CreateFolder,
    Rename(crate::state::EntryIndex),
    BatchRenameSelected,
    BatchRenameModeChanged(BatchRenameMode),
    BatchRenameDates(
        Arc<()>,
        std::collections::HashMap<ObjectKey, std::time::SystemTime>,
    ),
    BatchRenamePatternChanged(String),
    BatchRenameReplacementChanged(String),
    BatchRenameStartChanged(String),
    BatchRenameNumberFirstChanged(bool),
    BatchRenameSeparatorChanged(String),
    BatchRenamePaddingChanged(String),
    BatchRenameDateFormatChanged(String),
    PerformBatchRename,
    PerformCreateFolder(String),
    PerformDelete,
    SetDeleteUseTrash(bool),
    OpenItemContextMenu {
        pane: usize,
        index: crate::state::EntryIndex,
    },
    OpenSidebarContextMenu {
        group: usize,
        item: usize,
    },
    OpenTabContextMenu {
        pane: usize,
        tab: usize,
    },
    CloseContextMenu,
    ItemActionOpen,
    ItemActionCopy,
    ItemActionCut,
    ItemActionRename,
    ItemActionDelete,
    SidebarContextOpen,
    SidebarContextOpenInNewWindow,

    Dialog(DialogMessage),
    Conflict(
        std::sync::Arc<crate::state::ConflictPrompt>,
        ConflictMessage,
    ),

    Job(JobMessage),

    Sidebar(SidebarMessage),

    Connection(ConnectionMessage),

    Tab(TabMessage),

    TogglePreviewPanel,
    ToggleQuickLook,
    CloseQuickLook,
    QuickLookSelectNext,
    QuickLookSelectPrevious,
    TogglePropertiesPanel,
    PreviewDebounced(u64),
    /// Carries the request version so stale async completions can be ignored.
    PreviewLoaded(u64, ObjectKey, Option<PreviewData>),
    /// A ready image for the same request, before Properties metadata arrives.
    PreviewImageLoaded(u64, ObjectKey, Option<iced_image::Handle>),
    /// A ready video thumbnail for the same request, before its duration probe.
    PreviewVideoLoaded(u64, ObjectKey, Option<iced_image::Handle>),
    /// A ready PDF first page for the same request, before its page-count probe.
    PreviewPdfLoaded(u64, ObjectKey, Option<iced_image::Handle>),
    SetPreviewPosition(PreviewPosition),
    SetPropertiesPosition(crate::state::PropertiesPosition),
    ConfigFileChanged,
    FolderStatsLoaded(
        std::sync::Weak<crate::state::ThumbnailCacheKey>,
        Option<crate::state::FolderStats>,
    ),

    ResizeStart(ResizeTarget),
    MouseMoved(iced::Point),
    ResizeEnd,

    ToggleDualPane,
    SetActivePane(usize),
    DismissResponsiveSidebar,
    DismissResponsiveRightPanel,
    ActivatePaneAndRun {
        pane: usize,
        message: Box<Message>,
    },
    CopyToOtherPane,
    MoveToOtherPane,

    Settings(SettingsMessage),

    SaveLayoutConfig,
    FlushLayoutConfig(u64),
    LayoutConfigLoaded(LayoutConfig),
    LayoutConfigSaved(Result<(), String>),

    DismissNotification(u64),
    NotificationChoice(u64, crate::state::NotificationAction),

    ThumbnailFinished(
        ThumbnailCacheKey,
        std::sync::Arc<tokio_util::sync::CancellationToken>,
        ThumbnailTaskOutcome,
    ),

    DragStart {
        pane: usize,
        index: crate::state::EntryIndex,
    },
    EntryReleased {
        pane: usize,
        index: crate::state::EntryIndex,
    },
    DragHover(DndTarget),
    DropPrepared(Result<PreparedDrop, String>),
    DragDefault(Option<crate::input::dnd::DndOperation>),
    DragLeave(DndTarget),
    DragEnd,

    KeyPressed(keyboard::Key, keyboard::Modifiers),
    ModifiersChanged(keyboard::Modifiers),
    OpenPatternPrompt,
    OpenCommandPalette,
    CloseCommandPalette,
    CommandPaletteInputChanged(String),
    CommandPaletteMoveNext,
    CommandPaletteMovePrevious,
    ExecuteCommandPaletteSelection,
    ExecuteCommandPaletteIndex(usize),

    AppMenuCommand(AppMenuCommand),
    OpenHelpCompleted(Result<(), String>),

    RemoteTransport(RemoteTransportMessage),

    RenameCompleted {
        original_path: PathBuf,
        renamed_path: PathBuf,
        failure_title: String,
        result: Result<Option<Box<iris_core_domain::types::operation::ExactMove>>, String>,
    },
    BatchRenameCompleted {
        items: Vec<UndoItem>,
        failures: Vec<String>,
        failure_title: String,
        failure_message: String,
    },
    CreateFolderCompleted {
        failure_title: String,
        result: Result<crate::runtime::CreatedFolder, String>,
    },
    DeleteCompleted {
        trashed_items: Vec<crate::undo::UndoItem>,
        failure_title: String,
        result: Result<(), String>,
    },
    RecordUndoOp {
        kind: UndoOpKind,
        items: Vec<UndoItem>,
    },
    /// On error `op` holds only retries; `redo_op` contains only confirmed successes.
    ReplayChecked {
        op: crate::undo::UndoableOp,
        undo: bool,
        result: Result<(), String>,
    },
    UndoCompleted {
        op: crate::undo::UndoableOp,
        redo_op: Option<crate::undo::UndoableOp>,
        failure_title: String,
        result: Result<(), String>,
    },
    /// On error `op` holds only retries; `undo_op` contains only confirmed successes.
    RedoCompleted {
        op: crate::undo::UndoableOp,
        undo_op: Option<crate::undo::UndoableOp>,
        failure_title: String,
        result: Result<(), String>,
    },
    OpenObjectCompleted(Result<(), String>),
    ConflictCheckCompleted(Arc<()>, Result<Option<ConflictMetadata>, String>),
    /// Windows-only retained Move preparation outcome. The trailing job is the
    /// earlier retained job the new prompt supersedes when confirmed.
    #[cfg(windows)]
    RetainedMoveReady(
        JobId,
        PendingFileItem,
        Result<Option<crate::runtime::RetainedMoveReview>, String>,
        Option<JobId>,
    ),
    #[cfg(windows)]
    ConfirmRetainedMove(JobId),
    /// Job, item index, cancellation generation at dispatch, outcome.
    PendingItemCompleted(
        JobId,
        usize,
        u64,
        Result<PendingItemResult, TransferFailure>,
    ),

    DriveTransferReceiptsCompleted(Vec<crate::undo::UndoItem>, Box<Message>),

    ToggleHiddenFiles,
    PruneExpiredNotifications,
    MemoryBudgetPressure(usize),
    SystemThemeChanged(iced::theme::Mode),
    FocusFilter,
    ClearFilter,
    Refresh,
    WindowResized(iced::Size),
    WindowEvent(window::Id, window::Event),
    CommitExternalDrop(u64),
    BeginWindowDrag,
}

impl From<NavigationMessage> for Message {
    fn from(value: NavigationMessage) -> Self {
        Self::Navigation(value)
    }
}

impl From<DirectoryMessage> for Message {
    fn from(value: DirectoryMessage) -> Self {
        Self::Directory(value)
    }
}

impl From<DialogMessage> for Message {
    fn from(value: DialogMessage) -> Self {
        Self::Dialog(value)
    }
}

impl From<JobMessage> for Message {
    fn from(value: JobMessage) -> Self {
        Self::Job(value)
    }
}

impl From<SidebarMessage> for Message {
    fn from(value: SidebarMessage) -> Self {
        Self::Sidebar(value)
    }
}

impl From<ConnectionMessage> for Message {
    fn from(value: ConnectionMessage) -> Self {
        Self::Connection(value)
    }
}

impl From<SettingsMessage> for Message {
    fn from(value: SettingsMessage) -> Self {
        Self::Settings(value)
    }
}

impl From<RemoteTransportMessage> for Message {
    fn from(value: RemoteTransportMessage) -> Self {
        Self::RemoteTransport(value)
    }
}

impl From<TabMessage> for Message {
    fn from(value: TabMessage) -> Self {
        Self::Tab(value)
    }
}
