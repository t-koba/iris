pub mod adapter;
pub mod capabilities;
pub mod reflink;
pub mod stable_id;

#[cfg(all(test, windows))]
mod windows_handle_tests;
