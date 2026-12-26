use crate::method_selector::recommended_workers_for_backend;
use iris_core_domain::event::{DomainEvent, EventBus};
use iris_core_domain::types::progress::ProgressInfo;
use iris_core_domain::types::transfer::{JobId, JobState};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tracing::info;

/// Concurrency limits, optionally per backend.
pub struct ConcurrencyLimits {
    pub default_max: usize,
    pub per_backend: HashMap<String, usize>,
}

impl Default for ConcurrencyLimits {
    fn default() -> Self {
        Self {
            default_max: 4,
            per_backend: HashMap::new(),
        }
    }
}

struct ManagedJob {
    state: JobState,
    cancel_generation: u64,
    backend_types: Vec<String>,
    progress: ProgressInfo,
}

pub struct JobManager {
    jobs: Mutex<HashMap<u64, ManagedJob>>,
    event_bus: Arc<EventBus>,
    limits: ConcurrencyLimits,
}

impl JobManager {
    pub fn new(event_bus: Arc<EventBus>, limits: ConcurrencyLimits) -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            event_bus,
            limits,
        }
    }

    pub fn track_job(
        &self,
        id: JobId,
        state: JobState,
        total_files: u64,
        total_bytes: Option<u64>,
        backend_types: Vec<String>,
    ) {
        let job = ManagedJob {
            state,
            cancel_generation: 0,
            backend_types,
            progress: job_progress(total_files, total_bytes),
        };

        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.0, job);
    }

    pub fn update_state(&self, job_id: &JobId, new_state: JobState) {
        if new_state == JobState::Canceled {
            self.cancel_job(job_id);
            return;
        }
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.get_mut(&job_id.0) {
            self.set_state(job_id, job, new_state);
        }
    }

    fn set_state(&self, job_id: &JobId, job: &mut ManagedJob, new_state: JobState) {
        job.state = new_state.clone();
        self.event_bus.publish(DomainEvent::JobStateChanged {
            job_id: job_id.clone(),
            new_state,
        });
    }

    pub fn pause_job(&self, job_id: &JobId) {
        self.update_state(job_id, JobState::Paused);
        info!("paused job {}", job_id.0);
    }

    pub fn resume_job(&self, job_id: &JobId) {
        self.update_state(job_id, JobState::Running);
        info!("resumed job {}", job_id.0);
    }

    pub fn cancel_job(&self, job_id: &JobId) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.get_mut(&job_id.0) {
            job.cancel_generation += 1;
            self.set_state(job_id, job, JobState::Canceled);
        }
        info!("canceled job {}", job_id.0);
    }

    pub fn update_progress(&self, job_id: &JobId, bytes_completed: u64, item_total: Option<u64>) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.get_mut(&job_id.0) {
            job.progress.bytes_completed = bytes_completed;
            if job.progress.files_total == Some(1) {
                job.progress.bytes_total = item_total;
            }

            self.event_bus.publish(DomainEvent::JobProgress {
                job_id: job_id.clone(),
                progress: job.progress.clone(),
            });
        }
    }

    pub fn get_state(&self, job_id: &JobId) -> Option<JobState> {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.get(&job_id.0).map(|j| j.state.clone())
    }

    /// The in-memory cancellation generation is zero for new, restored, or unknown jobs.
    pub fn cancel_generation(&self, job_id: &JobId) -> u64 {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.get(&job_id.0).map_or(0, |job| job.cancel_generation)
    }

    /// A paused job needs admission accounting only once its endpoints resolve.
    pub fn set_backend_types(&self, id: &JobId, backend_types: Vec<String>) {
        if let Some(job) = self
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&id.0)
        {
            job.backend_types = backend_types;
        }
    }

    pub fn can_start_job(&self, backend_type: &str) -> bool {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let running_count = jobs
            .values()
            .filter(|j| {
                j.state == JobState::Running
                    && j.backend_types.iter().any(|kind| kind == backend_type)
            })
            .count();

        let limit = self
            .limits
            .per_backend
            .get(backend_type)
            .copied()
            .unwrap_or(self.limits.default_max);
        let limit = recommended_workers_for_backend(backend_type, limit);

        running_count < limit
    }
}

fn job_progress(total_files: u64, total_bytes: Option<u64>) -> ProgressInfo {
    ProgressInfo {
        bytes_completed: 0,
        bytes_total: total_bytes,
        files_completed: 0,
        files_total: Some(total_files),
    }
}
