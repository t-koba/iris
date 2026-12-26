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

// A dropped transfer future cannot await mounted filesystem cleanup. Keep
// every guard needed to identify the private entry with its cleanup owner.
struct PendingCleanup<T: Send + 'static>(Option<T>);

impl<T: Send> PendingCleanup<T> {
    fn take(mut self) -> T {
        self.0.take().expect("live transfer resource")
    }
}

impl<T: Send> Drop for PendingCleanup<T> {
    fn drop(&mut self) {
        if let Some(resource) = self.0.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || drop(resource));
            }
        }
    }
}
