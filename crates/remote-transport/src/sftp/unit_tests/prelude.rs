//! Shared imports for SFTP unit tests.
//!
//! Centralises the broad test-only imports so child modules avoid duplicated
//! `use` lists and never need `#![allow(unused_imports)]`. Production access
//! comes through the re-exported `sftp` scope; per-module `use` lines cover
//! only what that module actually needs.

#[cfg(any(unix, windows))]
pub(super) use super::super::super::connection::authenticate_with_agent_client;
#[cfg(windows)]
pub(super) use super::super::super::connection::connect_agent_named_pipe;
pub(super) use super::super::super::connection::{
    default_private_key_paths, install_test_lease_factory, key_passphrase,
    rekey_server_key_matches, sftp_pool_key, ssh_client_config, ConnectedSftp, KnownHostsHandler,
    SftpHandlerError, DEFAULT_KEY_CANDIDATES,
};
#[cfg(windows)]
pub(super) use super::super::super::connection::{AGENT_CONNECT_TIMEOUT, OPENSSH_AGENT_PIPE};
pub(super) use super::super::super::*;
pub(super) use crate::{RemoteTransportKind, SshAuthKind};
pub(super) use russh::keys::Algorithm;
pub(super) use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, Packet, Status, Version};
pub(super) use russh_sftp::server::StatusReply;
pub(super) use std::collections::{HashMap, VecDeque};
pub(super) use std::sync::Mutex;
pub(super) use std::time::Duration;
pub(super) use tokio::sync::Mutex as TokioMutex;
