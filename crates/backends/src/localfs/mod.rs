pub mod adapter;
pub mod capabilities;
pub mod move_pin;
pub mod reflink;
pub mod stable_id;

#[cfg(all(test, windows))]
mod windows_handle_tests;
