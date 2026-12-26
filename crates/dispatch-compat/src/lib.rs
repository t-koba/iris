//! Only the main-thread call used by objc2-foundation 0.2.2 in Iris.
#![cfg(target_vendor = "apple")]
#![forbid(unsafe_code)]

use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

pub struct Queue(());

impl Queue {
    pub fn main() -> Self {
        Self(())
    }

    pub fn exec_sync<R: Send>(&self, work: impl FnOnce() -> R + Send) -> R {
        // Never unwind through the dispatch callback. Propagate the original
        // panic immediately on the waiting thread, without reusing the closure.
        match dispatch2::run_on_main(move |_| catch_unwind(AssertUnwindSafe(work))) {
            Ok(value) => value,
            Err(payload) => resume_unwind(payload),
        }
    }
}
