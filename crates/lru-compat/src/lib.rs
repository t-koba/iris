//! Compatibility facade for dependents that still require the `lru` 0.16 API.
//!
//! Iris carries no copy of the vulnerable `lru` 0.16 implementation: this
//! crate re-exports maintained lru 0.18.5, which includes the `pop_lru`
//! use-after-free fix. The facade carries the 0.16.4 version that unmodified
//! `cryoglyph` 0.1.0 requires, so the registry crate keeps its upstream source
//! while text rendering uses the fixed cache implementation.

pub use lru_fixed::*;
