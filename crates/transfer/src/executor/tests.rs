//! Test modules for transfer execution, grouped by user-visible behavior.
use super::*;
use async_trait::async_trait;
use iris_backends::localfs::adapter::LocalFsAdapter;
use iris_core_domain::backend_adapter::{PinnedMoveChecksumEvidence, PinnedObjectChecksum};
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::{BackendError, NetworkErrorDetail};
#[cfg(windows)]
use iris_core_domain::types::list::{ListCursor, ListPage};
use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
use iris_core_domain::types::multipart::{MultipartPart, MultipartUploadSession};
use iris_core_domain::types::object::{BackendId, ObjectContext, ObjectKey, StableId};
use iris_core_domain::types::operation::{OperationKind, OperationTicket, TicketId, WriteOutcome};
use iris_core_domain::types::options::{DeleteMode, MoveOptions};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::session::BackendSession;
use iris_core_domain::types::transfer::JobState;
use iris_jobstore::repository::{PersistedChunkState, PersistedJob, PersistedMultipartUpload};
use std::io::Cursor;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tokio::fs;
use tokio::io::AsyncReadExt;

#[path = "tests/move_safety.rs"]
mod move_safety;
#[path = "tests/recovery.rs"]
mod recovery;
#[path = "tests/relay_copy.rs"]
mod relay_copy;
#[path = "tests/support.rs"]
mod support;
