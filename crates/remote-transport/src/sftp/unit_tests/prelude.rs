//! Shared imports for SFTP unit tests.
//!
//! Centralises the broad test-only imports so child modules avoid duplicated
//! `use` lists and never need `#![allow(unused_imports)]`. Production access
//! comes through the re-exported `sftp` scope; per-module `use` lines cover
//! only what that module actually needs.

pub(super) use super::super::super::*;
pub(super) use crate::RemoteTransportKind;
pub(super) use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, Status, Version};
pub(super) use russh_sftp::server::StatusReply;
pub(super) use tokio::sync::Mutex as TokioMutex;
