//! Feature unification for Iris test builds.
//!
//! This crate carries no code. Its dependencies list the shared third-party
//! crates with the union of the features the workspace enables anywhere, and
//! every member that builds tests depends on it as a dev-dependency, so a targeted
//! `cargo test -p <member>` compiles each shared dependency once instead of
//! once per member-specific feature set.

#![forbid(unsafe_code)]
