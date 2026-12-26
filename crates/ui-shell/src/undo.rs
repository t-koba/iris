use iris_core_domain::types::object::{ObjectKey, StableId};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::SystemTime;

const DEFAULT_UNDO_LIMIT: usize = 100;

/// Evidence from the individual install. A persisted path alone is not a receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InstallReceipt {
    Remote(iris_core_domain::types::operation::CopyUndoGuard),
    Local {
        id: StableId,
        kind: std::fs::FileType,
        size: u64,
        modified: SystemTime,
        #[cfg(unix)]
        changed: (i64, i64),
    },
}

impl InstallReceipt {
    // Undoing a later rename restores the file but not its Unix ctime. Compare
    // rename-stable evidence for Move only; Copy deletion needs the full snapshot.
    pub(crate) fn validate_move(&self, path: &std::path::Path) -> Result<(), String> {
        match self.move_key() {
            Some(expected)
                if Self::snapshot(path).as_ref().and_then(Self::move_key) == Some(expected) =>
            {
                Ok(())
            }
            _ => Err(format!("{} changed since the operation", path.display())),
        }
    }

    fn move_key(&self) -> Option<(&StableId, std::fs::FileType, u64, SystemTime)> {
        match self {
            Self::Local {
                id,
                kind,
                size,
                modified,
                ..
            } => Some((id, *kind, *size, *modified)),
            Self::Remote(_) => None,
        }
    }

    pub(crate) fn validate_local(&self, path: &std::path::Path) -> Result<(), String> {
        match self {
            Self::Local { .. } if Self::snapshot(path).as_ref() == Some(self) => Ok(()),
            _ => Err(format!("{} changed since the operation", path.display())),
        }
    }

    pub(crate) fn local(path: &std::path::Path, link: bool) -> Option<Self> {
        let receipt = Self::snapshot(path)?;
        match &receipt {
            Self::Local { kind, .. }
                if (link && kind.is_symlink()) || (!link && kind.is_file()) =>
            {
                Some(receipt)
            }
            _ => None,
        }
    }

    pub(crate) fn moved(path: &std::path::Path, expected: &StableId) -> Option<Self> {
        Self::snapshot(path).filter(|r| matches!(r, Self::Local{id,..} if id == expected))
    }

    fn snapshot(path: &std::path::Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path).ok()?;
        // Windows native ID lookup follows links; never take the target's ID.
        if !(meta.is_file() || meta.is_dir() || (cfg!(unix) && meta.is_symlink())) {
            return None;
        }
        Some(Self::Local {
            id: iris_backends::localfs::stable_id::get_stable_id_from_metadata(path, &meta).ok()?,
            kind: meta.file_type(),
            size: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoOpKind {
    Copy,
    DriveOverwrite,
    DriveMoveOverwrite,
    Move,
    DriveMove,
    DriveTransferMove,
    Rename,
    CreateFolder,
    CreateDriveFolder {
        key: ObjectKey,
        parent: Option<StableId>,
    },
    TrashDelete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoItem {
    pub source_path: PathBuf,
    pub destination_path: PathBuf,
    /// Installed destination metadata used to protect Undo from later changes.
    pub size: Option<u64>,
    pub mtime: Option<SystemTime>,
    /// Source metadata used to protect Redo independently of destination timestamps.
    pub(crate) source_size: Option<u64>,
    pub(crate) source_mtime: Option<SystemTime>,
    pub trashed_path: Option<PathBuf>,
    pub trash_id: Option<std::ffi::OsString>,
    /// Backend path for exact Trash identity checks, separate from the UI path.
    pub normalized_path: Option<PathBuf>,
    /// Nonce binding the undo entry to one specific system Trash deletion.
    pub deletion_instance: Option<String>,
    pub(crate) exact_move: Option<Box<iris_core_domain::types::operation::ExactMove>>,
    pub(crate) install_receipt: Option<crate::undo::InstallReceipt>,
    pub(crate) drive_transfer_move: Option<crate::runtime::drive_transfer_move::DriveTransferMove>,
    pub(crate) drive_overwrite: Option<crate::runtime::drive_overwrite::DriveOverwrite>,
}

impl UndoItem {
    pub(crate) fn installed(
        source_path: PathBuf,
        destination_path: PathBuf,
        exact_move: Option<Box<iris_core_domain::types::operation::ExactMove>>,
    ) -> Self {
        let (source_path, destination_path) =
            exact_move
                .as_ref()
                .map_or((source_path, destination_path), |receipt| {
                    (
                        PathBuf::from(&receipt.before.object.display_path),
                        PathBuf::from(&receipt.after.object.display_path),
                    )
                });
        Self {
            source_path,
            destination_path,
            exact_move,
            install_receipt: None,
            size: None,
            mtime: None,
            source_size: None,
            source_mtime: None,
            trashed_path: None,
            trash_id: None,
            normalized_path: None,
            deletion_instance: None,
            drive_overwrite: None,
            drive_transfer_move: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoableOp {
    pub kind: UndoOpKind,
    pub items: Vec<UndoItem>,
    pub performed_at: SystemTime,
}

#[derive(Clone, Debug)]
pub struct UndoJournal {
    undo_stack: VecDeque<UndoableOp>,
    redo_stack: VecDeque<UndoableOp>,
    limit: usize,
}

impl Default for UndoJournal {
    fn default() -> Self {
        Self::with_limit(DEFAULT_UNDO_LIMIT)
    }
}

impl UndoJournal {
    pub fn with_limit(limit: usize) -> Self {
        Self {
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            limit: limit.max(1),
        }
    }

    pub fn record(&mut self, op: UndoableOp) {
        self.undo_stack.push_back(op);
        while self.undo_stack.len() > self.limit {
            self.undo_stack.pop_front();
        }
        self.redo_stack.clear();
    }

    pub fn pop_undo(&mut self) -> Option<UndoableOp> {
        self.undo_stack.pop_back()
    }

    pub fn peek_undo(&self) -> Option<&UndoableOp> {
        self.undo_stack.back()
    }

    pub fn push_redo(&mut self, op: UndoableOp) {
        self.redo_stack.push_back(op);
        while self.redo_stack.len() > self.limit {
            self.redo_stack.pop_front();
        }
    }

    pub fn push_undo_from_redo(&mut self, op: UndoableOp) {
        self.undo_stack.push_back(op);
        while self.undo_stack.len() > self.limit {
            self.undo_stack.pop_front();
        }
    }

    pub fn pop_redo(&mut self) -> Option<UndoableOp> {
        self.redo_stack.pop_back()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn undo_len(&self) -> usize {
        self.undo_stack.len()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_enforces_limit_and_drops_oldest() {
        let mut journal = UndoJournal::with_limit(2);
        journal.record(test_op("a"));
        journal.record(test_op("b"));
        journal.record(test_op("c"));

        assert_eq!(
            journal.pop_undo().unwrap().items[0].source_path,
            PathBuf::from("c")
        );
        assert_eq!(
            journal.pop_undo().unwrap().items[0].source_path,
            PathBuf::from("b")
        );
        assert!(journal.pop_undo().is_none());
    }

    #[test]
    fn recording_new_operation_clears_redo_stack() {
        let mut journal = UndoJournal::default();
        journal.record(test_op("a"));
        let op = journal.pop_undo().unwrap();
        journal.push_redo(op);
        assert!(journal.can_redo());

        journal.record(test_op("b"));

        assert!(!journal.can_redo());
        assert_eq!(
            journal.pop_undo().unwrap().items[0].source_path,
            PathBuf::from("b")
        );
        assert!(journal.pop_undo().is_none());
    }

    #[test]
    fn redo_push_preserves_remaining_redo_stack() {
        let mut journal = UndoJournal::default();
        journal.push_redo(test_op("a"));
        journal.push_redo(test_op("b"));

        let op = journal.pop_redo().unwrap();
        journal.push_undo_from_redo(op);

        assert!(journal.can_undo());
        assert!(journal.can_redo());
        assert_eq!(
            journal.pop_redo().unwrap().items[0].source_path,
            PathBuf::from("a")
        );
    }

    fn test_op(path: &str) -> UndoableOp {
        UndoableOp {
            kind: UndoOpKind::Move,
            items: vec![UndoItem {
                source_path: PathBuf::from(path),
                destination_path: PathBuf::from(format!("{path}.dst")),
                size: None,
                mtime: None,
                source_size: None,
                source_mtime: None,
                trashed_path: None,
                trash_id: None,
                normalized_path: None,
                deletion_instance: None,
                drive_overwrite: None,
                drive_transfer_move: None,
                exact_move: None,
                install_receipt: None,
            }],
            performed_at: SystemTime::UNIX_EPOCH,
        }
    }
}
