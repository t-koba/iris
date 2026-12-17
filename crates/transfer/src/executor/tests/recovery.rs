//! Recovery tests for range copies, multipart uploads, and server-side moves.
use super::support::*;
use super::*;

#[path = "recovery/multipart.rs"]
mod multipart;
#[path = "recovery/range.rs"]
mod range;
#[path = "recovery/server_move.rs"]
mod server_move;
