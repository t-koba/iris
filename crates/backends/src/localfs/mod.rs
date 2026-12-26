pub mod adapter;
pub mod capabilities;
pub mod move_pin;
pub mod reflink;
pub mod stable_id;
mod staged_write;
pub use staged_write::BackupRemaining;

#[cfg(all(test, windows))]
mod windows_handle_tests;
