//! Dispatcher for SFTP unit tests.
//!
//! Cohesive groups share one support module so fixtures stay in a single
//! place: connection/configuration plus pool behaviour, transfer/staging
//! plus directory safety, and SSH authentication.

mod auth;
mod connection;
mod prelude;
pub(super) mod support;
mod transfers;
