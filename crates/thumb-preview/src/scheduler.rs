use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Visible and nearby items are fetched first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RequestPriority {
    Visible,
    /// Near the viewport (prefetch).
    Nearby,
    Background,
}

/// Thumbnail concurrency per backend type.
pub fn recommended_workers_for_backend(backend_type: &str) -> usize {
    thumbnail_governor().recommended_workers(backend_type, base_workers_for_backend(backend_type))
}

pub fn observe_thumbnail_latency(backend_type: &str, latency: Duration) -> usize {
    thumbnail_governor().observe(backend_type, latency)
}

fn base_workers_for_backend(backend_type: &str) -> usize {
    match backend_type {
        "localfs" | "s3" | "pcloud" => 8,
        // SMB/NFS latency is hidden by parallelism; header reads are cheap for the server.
        "smb" | "nfs" => 6,
        _ => 4,
    }
}

#[derive(Clone, Copy, Debug)]
struct ThumbnailGovernorState {
    ewma_latency_ms: f64,
}

#[derive(Debug)]
struct ThumbnailConcurrencyGovernor {
    alpha: f64,
    target_latency_ms: f64,
    min: usize,
    max: usize,
    states: Mutex<HashMap<String, ThumbnailGovernorState>>,
}

impl Default for ThumbnailConcurrencyGovernor {
    fn default() -> Self {
        Self {
            alpha: 0.3,
            target_latency_ms: 200.0,
            min: 1,
            max: 16,
            states: Mutex::new(HashMap::new()),
        }
    }
}

impl ThumbnailConcurrencyGovernor {
    fn observe(&self, backend_type: &str, latency: Duration) -> usize {
        let sample_latency_ms = latency.as_secs_f64().max(0.001) * 1000.0;
        let mut states = self
            .states
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let state = states
            .entry(backend_type.to_string())
            .or_insert(ThumbnailGovernorState {
                ewma_latency_ms: sample_latency_ms,
            });
        state.ewma_latency_ms =
            self.alpha * sample_latency_ms + (1.0 - self.alpha) * state.ewma_latency_ms;
        self.scaled_workers(base_workers_for_backend(backend_type), *state)
    }

    fn recommended_workers(&self, backend_type: &str, baseline: usize) -> usize {
        let states = self
            .states
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(state) = states.get(backend_type).copied() else {
            return baseline.clamp(self.min, self.max);
        };
        self.scaled_workers(baseline, state)
    }

    fn scaled_workers(&self, baseline: usize, state: ThumbnailGovernorState) -> usize {
        let latency_factor = (self.target_latency_ms / state.ewma_latency_ms).clamp(0.5, 2.0);
        ((baseline as f64 * latency_factor).round() as usize).clamp(self.min, self.max)
    }
}

fn thumbnail_governor() -> &'static ThumbnailConcurrencyGovernor {
    static GOVERNOR: OnceLock<ThumbnailConcurrencyGovernor> = OnceLock::new();
    GOVERNOR.get_or_init(ThumbnailConcurrencyGovernor::default)
}
