use crate::types::object::StableId;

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
    /// Exact identity confirmed by the backend, when available.
    pub stable_id: Option<StableId>,
}

impl From<OperationTicket> for WriteOutcome {
    fn from(ticket: OperationTicket) -> Self {
        Self {
            ticket,
            stable_id: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum OperationKind {
    Copy,
    Move,
    Delete,
}
