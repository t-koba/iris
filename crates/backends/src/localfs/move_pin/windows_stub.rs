//! Non-Windows stubs for the NTFS move-source pin: every operation fails closed.

use super::*;
pub fn hold_recovery_file(
    _parent: &Path,
    _leaf: &Path,
    _parent_id: &StableId,
    _file_id: &StableId,
) -> Result<RecoveryFileProof, BackendError> {
    Err(BackendError::Unsupported {
        operation: "hold recovery file",
    })
}

/// Never constructed here: discarding a retained Move original is
/// Windows-only, so this stub always fails with `Unsupported` and never
/// reports `Absent` (not even for a missing parent or leaf).
pub enum RecoveryDiscard {
    Discarded(RecoveryFileProof),
    Absent,
}

pub fn discard_recovery_file(
    _parent: &Path,
    _leaf: &Path,
    _parent_id: &StableId,
    _file_id: &StableId,
) -> Result<RecoveryDiscard, BackendError> {
    Err(BackendError::Unsupported {
        operation: "discard recovery file",
    })
}

#[allow(dead_code)]
pub(crate) fn discard_recovery_file_with_seam(
    _parent: &Path,
    _leaf: &Path,
    _parent_id: &StableId,
    _file_id: &StableId,
    _seam: Option<&dyn Fn()>,
) -> Result<RecoveryDiscard, BackendError> {
    Err(BackendError::Unsupported {
        operation: "discard recovery file",
    })
}

pub fn pin_ntfs_regular_file(
    _root: &Path,
    _relative: &Path,
    _expected_stable_id: &StableId,
    _expected_root_id: Option<&StableId>,
) -> Result<(Vec<File>, Vec<File>, File), BackendError> {
    Err(BackendError::Unsupported {
        operation: "pin immutable move source",
    })
}

pub fn pin_ntfs_regular_file_with_seam(
    _root: &Path,
    _relative: &Path,
    _expected_stable_id: &StableId,
    _expected_root_id: Option<&StableId>,
    _seam: Option<&dyn Fn()>,
) -> Result<(Vec<File>, Vec<File>, File), BackendError> {
    Err(BackendError::Unsupported {
        operation: "pin immutable move source",
    })
}

pub fn pin_ntfs_regular_file_capture(
    _root: &Path,
    _relative: &Path,
    _expected_stable_id: Option<&StableId>,
    _expected_root_id: Option<&StableId>,
) -> Result<(Vec<File>, Vec<File>, File, StableId), BackendError> {
    Err(BackendError::Unsupported {
        operation: "pin immutable move source",
    })
}

pub fn create_pin(
    _key: ObjectKey,
    _stable_id: StableId,
    _ancestors: Vec<File>,
    _chain: Vec<File>,
    _file_handle: File,
) -> Arc<LocalMoveSourcePin> {
    unreachable!("local move pins are Windows-only")
}

pub fn mark_pinned_for_deletion(_pin: &LocalMoveSourcePin) -> Result<(), BackendError> {
    Err(BackendError::Unsupported {
        operation: "delete immutable move source",
    })
}
