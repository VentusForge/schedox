//! Starts due jobs as tasks and enforces the parallel-run limit.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono_tz::Tz;
use tracing::warn;
use uuid::Uuid;

use super::execute::{RunContext, execute};
use super::tracking::{TrackedJob, fallback_next, next_occurrence, now_in};

/// Values copied into a run task so it does not borrow the schedule map.
pub(super) struct Launch {
    pub(super) key: String,
    pub(super) container_name: String,
    pub(super) schedule_expr: String,
    pub(super) hcio_uuid: Option<Uuid>,
}

/// Whether a job may start now.
enum Slot {
    Free,
    AlreadyRunning,
    AtCapacity,
}

/// The set of job keys that currently have a run task.
#[derive(Clone, Default)]
pub(super) struct RunningSet(Arc<Mutex<HashSet<String>>>);

impl RunningSet {
    /// Locks the set. A poisoned lock is recovered because the set stays consistent.
    fn lock(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Reports whether `key` may start under the parallel limit.
    fn slot(&self, key: &str, max_parallel: usize) -> Slot {
        let active = self.lock();
        if active.contains(key) {
            Slot::AlreadyRunning
        } else if active.len() >= max_parallel {
            Slot::AtCapacity
        } else {
            Slot::Free
        }
    }

    /// Marks `key` as running until the returned guard is dropped.
    fn acquire(&self, key: &str) -> RunningGuard {
        self.lock().insert(key.to_string());
        RunningGuard {
            running: self.clone(),
            key: key.to_string(),
        }
    }
}

/// Removes the job from the in-flight set when its task ends, including on panic.
pub(super) struct RunningGuard {
    running: RunningSet,
    key: String,
}

impl Drop for RunningGuard {
    /// Releases the parallel-run slot held by this job.
    fn drop(&mut self) {
        self.running.lock().remove(&self.key);
    }
}

/// Spawns jobs whose next run is due.
///
/// Returns whether a job was deferred because the parallel limit was reached.
/// A job that is already running is skipped and moved to its following occurrence.
pub(super) fn dispatch_due(
    jobs: &mut HashMap<String, TrackedJob>,
    running: &RunningSet,
    ctx: &RunContext,
    max_parallel: usize,
    timezone: Tz,
) -> bool {
    let now = now_in(&timezone);
    let mut deferred = false;
    let due: Vec<String> = jobs
        .iter()
        .filter(|(_, job)| job.next_run <= now)
        .map(|(key, _)| key.clone())
        .collect();

    for key in due {
        let Some(job) = jobs.get_mut(&key) else {
            continue;
        };
        match running.slot(&key, max_parallel) {
            Slot::AlreadyRunning => {
                warn!(job = %key, "Previous run is still active, skipping this occurrence");
                job.next_run =
                    next_occurrence(&job.cron, now).unwrap_or_else(|| fallback_next(now));
                continue;
            }
            Slot::AtCapacity => {
                warn!(job = %key, max_parallel, "Parallel limit reached, run will be retried");
                deferred = true;
                continue;
            }
            Slot::Free => {}
        }

        let launch = Launch {
            key: key.clone(),
            container_name: job.container_name.clone(),
            schedule_expr: job.schedule_expr.clone(),
            hcio_uuid: job.hcio_uuid,
        };
        job.next_run = next_occurrence(&job.cron, now).unwrap_or_else(|| fallback_next(now));

        let guard = running.acquire(&key);
        tokio::spawn(execute(ctx.clone(), launch, guard));
    }
    deferred
}
