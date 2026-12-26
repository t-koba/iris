pub mod adapter;
pub mod capabilities;
pub mod move_pin;
pub mod stable_id;
mod staged_write;
pub use staged_write::StagingError;

#[cfg(all(test, windows))]
mod windows_handle_tests;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod verified_move;
