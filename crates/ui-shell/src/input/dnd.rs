use iced::Point;
use iris_core_domain::types::list::ListEntry;
use iris_core_domain::types::object::ObjectKey;

/// Minimum pointer movement before a press becomes a drag.
pub const DRAG_THRESHOLD_PX: f32 = 6.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DndTarget {
    /// The directory the pane is showing.
    PaneDirectory { pane: usize },
    /// A folder entry, held by identity so a listing refresh that reorders
    /// rows cannot retarget the drop to a different folder.
    Entry { pane: usize, key: ObjectKey },
}

#[derive(Clone, Debug, Default)]
pub enum DndState {
    #[default]
    Idle,
    /// Mouse is down; becomes `Dragging` once the threshold is exceeded.
    Pressed {
        /// Entries captured when the press began. A refresh during the drag
        /// must not change which files a drop acts on.
        sources: Vec<ListEntry>,
        pressed: (usize, ObjectKey),
        origin: Point,
        target: Option<DndTarget>,
    },
    Dragging {
        sources: Vec<ListEntry>,
        target: Option<DndTarget>,
    },
    /// Drag coming from another app or window.
    ExternalDragging {
        source_paths: Vec<std::path::PathBuf>,
        target: Option<DndTarget>,
    },
}

/// The OS reports one path per event. Freeze the user's intent before
/// waiting for the remaining paths, not when the debounce timer fires.
#[derive(Clone, Debug)]
pub struct ExternalDrop {
    pub paths: Vec<std::path::PathBuf>,
    pub target: DndTarget,
    pub directory: Result<Option<std::path::PathBuf>, String>,
    pub modifiers: iced::keyboard::Modifiers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DndOperation {
    /// Ctrl/Option held.
    Copy,
    /// Default.
    Move,
    /// Link / alias / shortcut.
    Link,
}

/// One volume lookup at a time. Clearing the destination while it runs
/// discards its reply without queuing work for every folder crossed.
#[derive(Default, Debug, Clone)]
pub(crate) struct DndHint {
    pub pending: bool,
    pub destination: Option<(std::path::PathBuf, usize)>,
    pub operation: Option<DndOperation>,
}

impl DndState {
    pub fn target(&self) -> Option<&DndTarget> {
        match self {
            Self::Pressed { target, .. }
            | Self::Dragging { target, .. }
            | Self::ExternalDragging { target, .. } => target.as_ref(),
            Self::Idle => None,
        }
    }

    pub fn set_target(&mut self, next_target: Option<DndTarget>) {
        match self {
            Self::Pressed { target, .. }
            | Self::Dragging { target, .. }
            | Self::ExternalDragging { target, .. } => *target = next_target,
            Self::Idle => {}
        }
    }
}
