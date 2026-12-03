//! Schedule bookkeeping: tracked jobs, reconciliation, and time helpers.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::DateTime;
use chrono_tz::Tz;
use croner::Cron;
use tracing::{debug, error, info};
use uuid::Uuid;

use crate::identity::short_id;
use crate::plan::DiscoveredJob;

/// A registered job. The container ID is refreshed when Compose recreates the container.
pub(super) struct TrackedJob {
    pub(super) container_id: String,
    pub(super) container_name: String,
    pub(super) schedule_expr: String,
    pub(super) cron: Cron,
    pub(super) hcio_uuid: Option<Uuid>,
    pub(super) next_run: DateTime<Tz>,
}

/// Updates the schedule map. A changed container ID keeps the existing next run.
pub(super) fn reconcile(
    jobs: &mut HashMap<String, TrackedJob>,
    discovered: Vec<DiscoveredJob>,
    now: DateTime<Tz>,
) {
    let mut seen = HashSet::new();
    for job in discovered {
        seen.insert(job.key.clone());
        match jobs.get_mut(&job.key) {
            Some(existing) => {
                if existing.container_id != job.container_id {
                    info!(
                        job = %job.key,
                        previous_id = %short_id(&existing.container_id),
                        new_id = %short_id(&job.container_id),
                        "Container ID changed, schedule is kept"
                    );
                    existing.container_id = job.container_id;
                }
                existing.container_name = job.container_name;
                if existing.hcio_uuid != job.hcio_uuid {
                    debug!(job = %job.key, "Healthchecks UUID updated");
                    existing.hcio_uuid = job.hcio_uuid;
                }
                if existing.schedule_expr != job.schedule_expr {
                    match next_occurrence(&job.cron, now) {
                        Some(next_run) => {
                            info!(
                                job = %job.key,
                                schedule = %job.schedule_expr,
                                next_run = %format_moment(next_run),
                                "Schedule updated"
                            );
                            existing.schedule_expr = job.schedule_expr;
                            existing.cron = job.cron;
                            existing.next_run = next_run;
                        }
                        None => {
                            error!(job = %job.key, "The new schedule has no next run")
                        }
                    }
                }
            }
            None => match next_occurrence(&job.cron, now) {
                Some(next_run) => {
                    info!(
                        job = %job.key,
                        container = %job.container_name,
                        schedule = %job.schedule_expr,
                        next_run = %format_moment(next_run),
                        healthchecks = job.hcio_uuid.is_some(),
                        "Cron job registered"
                    );
                    jobs.insert(
                        job.key,
                        TrackedJob {
                            container_id: job.container_id,
                            container_name: job.container_name,
                            schedule_expr: job.schedule_expr,
                            cron: job.cron,
                            hcio_uuid: job.hcio_uuid,
                            next_run,
                        },
                    );
                }
                None => error!(job = %job.key, "Cron expression has no next run"),
            },
        }
    }

    jobs.retain(|key, _| {
        if seen.contains(key) {
            true
        } else {
            info!(job = %key, "Cron job removed");
            false
        }
    });
}

/// Returns the current time in the configured cron timezone.
pub(super) fn now_in(timezone: &Tz) -> DateTime<Tz> {
    chrono::Utc::now().with_timezone(timezone)
}

/// Returns the next cron occurrence strictly after `after`.
pub(super) fn next_occurrence(cron: &Cron, after: DateTime<Tz>) -> Option<DateTime<Tz>> {
    cron.find_next_occurrence(&after, false).ok()
}

/// Returns a far-future run time when a cron expression has no next occurrence.
pub(super) fn fallback_next(now: DateTime<Tz>) -> DateTime<Tz> {
    now + chrono::Duration::hours(24)
}

/// Returns the earliest scheduled run across all jobs.
pub(super) fn earliest_run(jobs: &HashMap<String, TrackedJob>) -> Option<DateTime<Tz>> {
    jobs.values().map(|job| job.next_run).min()
}

/// How long the loop should sleep before the next scan or the next due job.
///
/// Deferred jobs wake the loop after one second instead of waiting for the scan interval.
pub(super) fn wake_delay(
    now_instant: Instant,
    next_scan: Instant,
    next_job: Option<DateTime<Tz>>,
    now: DateTime<Tz>,
    deferred: bool,
) -> Duration {
    if deferred {
        return Duration::from_secs(1);
    }
    let until_scan = next_scan.saturating_duration_since(now_instant);
    let until_job = next_job
        .map(|when| (when - now).to_std().unwrap_or(Duration::ZERO))
        .unwrap_or(until_scan);
    until_scan.min(until_job).max(Duration::from_millis(50))
}

/// Formats a cron timestamp for a log line.
pub(super) fn format_moment(moment: DateTime<Tz>) -> String {
    moment.format("%Y-%m-%d %H:%M:%S %Z").to_string()
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use chrono::TimeZone;

    use super::*;

    fn moment(hour: u32, minute: u32) -> DateTime<Tz> {
        chrono_tz::UTC
            .with_ymd_and_hms(2026, 12, 2, hour, minute, 0)
            .unwrap()
    }

    fn discovered(id: &str, schedule: &str) -> DiscoveredJob {
        DiscoveredJob {
            key: "jobs/backup/1".to_string(),
            container_id: id.to_string(),
            container_name: "jobs-backup-1".to_string(),
            schedule_expr: schedule.to_string(),
            cron: Cron::from_str(schedule).unwrap(),
            hcio_uuid: None,
        }
    }

    #[test]
    fn new_id_keeps_the_next_run() {
        let mut jobs = HashMap::new();
        reconcile(
            &mut jobs,
            vec![discovered(&"a".repeat(64), "0 3 * * *")],
            moment(1, 0),
        );
        let next = jobs["jobs/backup/1"].next_run;
        assert_eq!(next, moment(3, 0));

        reconcile(
            &mut jobs,
            vec![discovered(&"b".repeat(64), "0 3 * * *")],
            moment(1, 30),
        );
        let updated = &jobs["jobs/backup/1"];
        assert_eq!(updated.container_id, "b".repeat(64));
        assert_eq!(updated.next_run, next);
    }

    #[test]
    fn new_job_does_not_start_immediately_in_the_past() {
        let mut jobs = HashMap::new();
        reconcile(
            &mut jobs,
            vec![discovered(&"a".repeat(64), "0 3 * * *")],
            moment(4, 0),
        );
        assert_eq!(
            jobs["jobs/backup/1"].next_run,
            chrono_tz::UTC
                .with_ymd_and_hms(2026, 12, 3, 3, 0, 0)
                .unwrap()
        );
    }

    #[test]
    fn cron_at_three_am() {
        let cron = Cron::from_str("0 3 * * *").unwrap();
        let after = moment(2, 0);
        assert_eq!(next_occurrence(&cron, after), Some(moment(3, 0)));
        assert_eq!(
            next_occurrence(&cron, moment(3, 0)),
            Some(
                chrono_tz::UTC
                    .with_ymd_and_hms(2026, 12, 3, 3, 0, 0)
                    .unwrap()
            )
        );
    }
}
