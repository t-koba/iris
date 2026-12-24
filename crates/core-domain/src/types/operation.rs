use crate::types::object::{ObjectRef, StableId};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TicketId(pub u64);

/// Ticket for tracking operations that do not complete immediately, such as server-side copy.
#[derive(Clone, Debug)]
pub struct OperationTicket {
    pub id: TicketId,
    pub kind: OperationKind,
}

/// Result of a completed streamed write.
#[derive(Clone, Debug)]
pub struct WriteOutcome {
    pub ticket: OperationTicket,
    /// Exact object reference returned by the commit, when the backend can establish it.
    /// This may differ from the requested destination after conflict resolution.
    pub destination: Option<ObjectRef>,
    /// Exact identity confirmed by the backend, when available.
    pub stable_id: Option<StableId>,
    /// Strong ETag of the committed revision, from the write response itself.
    pub etag: Option<String>,
}

impl From<OperationTicket> for WriteOutcome {
    fn from(ticket: OperationTicket) -> Self {
        Self {
            ticket,
            destination: None,
            stable_id: None,
            etag: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum OperationKind {
    Copy,
    Move,
    Delete,
}

/// Verified endpoints of a synchronous, stable-ID-preserving move. The backend name can
/// differ from the displayed basename (for example, an export extension).
#[derive(Clone, Debug)]
pub struct ExactMove {
    pub before: MoveEndpoint,
    pub after: MoveEndpoint,
}

#[derive(Clone, Debug)]
pub struct MoveEndpoint {
    pub object: ObjectRef,
    pub name: String,
}

impl PartialEq for MoveEndpoint {
    fn eq(&self, other: &Self) -> bool {
        self.object.key == other.object.key
            && self.object.parent_stable_id == other.object.parent_stable_id
            && self.object.display_path == other.object.display_path
            && self.object.local_path_is_lossy == other.object.local_path_is_lossy
            && self.name == other.name
    }
}

impl Eq for MoveEndpoint {}

impl PartialEq for ExactMove {
    fn eq(&self, other: &Self) -> bool {
        self.before == other.before && self.after == other.after
    }
}

impl Eq for ExactMove {}
