//! Runs one job: resolve, start, wait for exit, and report to Healthchecks.

use std::time::{Duration, Instant};

use tokio::sync::watch;
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

use super::discover;
use super::dispatch::{Launch, RunningGuard};
use crate::docker_api::{self, ObservedState};
use crate::healthchecks::{self, Signal};
use crate::identity::{self, short_id};
use crate::plan::{DiscoveredJob, Scope};

/// Shared handles every run task needs.
#[derive(Clone)]
pub(super) struct RunContext {
    pub(super) docker: bollard::Docker,
    pub(super) scope: Scope,
    pub(super) healthchecks: healthchecks::Client,
    pub(super) job_timeout: Duration,
    pub(super) shutdown: watch::Receiver<bool>,
}

/// Sends the pings of one run. Without a check UUID every call is a no-op.
struct Report<'a> {
    healthchecks: &'a healthchecks::Client,
    check: Option<Uuid>,
    run_id: Uuid,
    name: String,
    schedule: String,
}

impl Report<'_> {
    /// Sends a ping when a UUID is configured. Transport failures are logged and do not stop the job.
    async fn send(&self, signal: Signal, body: &str) {
        let Some(check) = self.check.as_ref() else {
            return;
        };
        match self
            .healthchecks
            .send(check, signal, &self.run_id, body)
            .await
        {
            Ok(()) => debug!(
                healthchecks = %healthchecks::redact_uuid(check),
                ?signal,
                "Healthchecks report sent"
            ),
            Err(error) => error!(
                healthchecks = %healthchecks::redact_uuid(check),
                error = %error,
                "Healthchecks report failed"
            ),
        }
    }

    /// Signals that the run is starting.
    async fn start(&self) {
        self.send(Signal::Start, &format!("Start {}\n", self.name))
            .await;
    }

    /// Signals a failure that has no exit code.
    async fn fail(&self, detail: &str) {
        let body = healthchecks::report_body(&self.name, &self.schedule, None, detail, "");
        self.send(Signal::Fail, &body).await;
    }

    /// Signals the end of a run that produced an exit code.
    async fn finish(&self, exit_code: i64, detail: &str, logs: &str) {
        let body =
            healthchecks::report_body(&self.name, &self.schedule, Some(exit_code), detail, logs);
        self.send(exit_signal(exit_code), &body).await;
    }
}

/// Resolves the current container, starts it, waits for exit, and sends Healthchecks pings.
pub(super) async fn execute(ctx: RunContext, launch: Launch, _guard: RunningGuard) {
    if *ctx.shutdown.borrow() {
        return;
    }
    let run_id = Uuid::new_v4();
    let started_at = Instant::now();
    let early = Report {
        healthchecks: &ctx.healthchecks,
        check: launch.hcio_uuid,
        run_id,
        name: launch.container_name.clone(),
        schedule: launch.schedule_expr.clone(),
    };
    let resolved = match find_job(&ctx.docker, &ctx.scope, &launch.key).await {
        Ok(Some(job)) => job,
        Ok(None) => {
            error!(job = %launch.key, "Container is no longer in the project");
            early.fail("Container not found").await;
            return;
        }
        Err(error) => {
            error!(job = %launch.key, error = %error, "Failed to resolve container");
            early.fail(&format!("Docker API: {error}")).await;
            return;
        }
    };

    let report = Report {
        check: resolved.hcio_uuid.or(launch.hcio_uuid),
        name: resolved.container_name,
        schedule: resolved.schedule_expr,
        ..early
    };
    let name = report.name.as_str();
    let before = match docker_api::observe(&ctx.docker, &resolved.container_id).await {
        Ok(state) => state,
        Err(error) => {
            error!(job = %launch.key, error = %error, "Failed to read container state");
            report.fail(&format!("Docker API: {error}")).await;
            return;
        }
    };
    if before.running || before.paused || before.restarting {
        warn!(
            job = %launch.key,
            container = %name,
            "Container is already running and will not be started again"
        );
        return;
    }

    report.start().await;

    let (container_id, before, started_now) = match start_current(
        &ctx.docker,
        &ctx.scope,
        &launch.key,
        resolved.container_id,
    )
    .await
    {
        Ok(StartOutcome::Started {
            container_id,
            before,
        }) => (container_id, before, true),
        Ok(StartOutcome::AlreadyActive {
            container_id,
            before,
        }) => (container_id, before, false),
        Err(error) => {
            error!(job = %launch.key, container = %name, error = %error, "Container start failed");
            report.fail(&format!("Start failed: {error}")).await;
            return;
        }
    };

    if started_now {
        info!(
            job = %launch.key,
            container = %name,
            id = %short_id(&container_id),
            "Container started"
        );
    } else {
        info!(
            job = %launch.key,
            container = %name,
            id = %short_id(&container_id),
            "Container is already running, waiting for it to finish"
        );
    }

    let outcome = wait_for_completion(
        &ctx.docker,
        &container_id,
        &before,
        ctx.job_timeout,
        ctx.shutdown.clone(),
    )
    .await;
    match outcome {
        Ok(exit_code) => {
            let logs = match docker_api::tail_logs(&ctx.docker, &container_id).await {
                Ok(logs) => logs,
                Err(error) => {
                    warn!(job = %launch.key, error = %error, "Failed to read logs");
                    String::new()
                }
            };
            let elapsed = started_at.elapsed().as_secs();
            if exit_code == 0 {
                info!(job = %launch.key, exit_code, elapsed_seconds = elapsed, "Run succeeded");
            } else {
                error!(job = %launch.key, exit_code, elapsed_seconds = elapsed, "Run failed");
            }
            report
                .finish(exit_code, &format!("Duration: {elapsed}s"), &logs)
                .await;
        }
        Err(WaitError::Timeout) => {
            let seconds = ctx.job_timeout.as_secs();
            error!(job = %launch.key, timeout_seconds = seconds, "Timeout, the container keeps running");
            report
                .fail(&format!(
                    "Timeout after {seconds}s, container was not stopped"
                ))
                .await;
        }
        Err(WaitError::Cancelled) => {
            info!(job = %launch.key, "Monitoring stopped, the container keeps running");
        }
        Err(WaitError::Docker(error)) => {
            error!(job = %launch.key, error = %error, "Failed to wait for the container to exit");
            report.fail(&format!("Docker API: {error}")).await;
        }
    }
}

/// Finds the current container for a stable job key.
async fn find_job(
    docker: &bollard::Docker,
    scope: &Scope,
    key: &str,
) -> Result<Option<DiscoveredJob>, bollard::errors::Error> {
    let (jobs, _) = discover(docker, scope).await?;
    Ok(jobs.into_iter().find(|job| job.key == key))
}

/// Result of attempting to start the container that currently carries a job key.
enum StartOutcome {
    Started {
        container_id: String,
        before: ObservedState,
    },
    AlreadyActive {
        container_id: String,
        before: ObservedState,
    },
}

/// Why the container could not be started.
#[derive(Debug, thiserror::Error)]
enum StartError {
    #[error("{}", identity::one_line(&.0.to_string()))]
    Docker(bollard::errors::Error),
    #[error("Container no longer found")]
    NotFound,
    #[error("Container could not be started after resolving a new ID")]
    Exhausted,
}

/// Starts the container and retries once with a freshly resolved ID after a 404.
///
/// The returned state is the inspect result from immediately before the successful
/// start, so a recreated container is not compared with the previous container.
async fn start_current(
    docker: &bollard::Docker,
    scope: &Scope,
    key: &str,
    mut container_id: String,
) -> Result<StartOutcome, StartError> {
    for attempt in 0..2 {
        let before = docker_api::observe(docker, &container_id)
            .await
            .map_err(StartError::Docker)?;
        if before.running || before.paused || before.restarting {
            info!(id = %short_id(&container_id), "Container was already started");
            return Ok(StartOutcome::AlreadyActive {
                container_id,
                before,
            });
        }
        let started = docker_api::start(docker, &container_id).await;
        match started {
            Ok(()) => {
                return Ok(StartOutcome::Started {
                    container_id,
                    before,
                });
            }
            Err(error) if docker_api::status_code(&error) == Some(304) => {
                return Ok(StartOutcome::AlreadyActive {
                    container_id,
                    before,
                });
            }
            Err(error) if docker_api::status_code(&error) == Some(404) && attempt == 0 => {
                info!(job = %key, "Container ID disappeared, looking up the container again");
                let resolved = find_job(docker, scope, key).await;
                match resolved {
                    Ok(Some(job)) => container_id = job.container_id,
                    Ok(None) => return Err(StartError::NotFound),
                    Err(resolve_error) => return Err(StartError::Docker(resolve_error)),
                }
            }
            Err(error) => return Err(StartError::Docker(error)),
        }
    }
    Err(StartError::Exhausted)
}

/// Why waiting for a container to exit did not produce an exit code.
enum WaitError {
    Timeout,
    Cancelled,
    Docker(bollard::errors::Error),
}

/// Polls until the container started by this run has exited, Docker restarted it, or the timeout elapsed.
///
/// Polling is used instead of the Docker wait API so a socket proxy cannot cut off a long-lived connection.
async fn wait_for_completion(
    docker: &bollard::Docker,
    id: &str,
    before: &ObservedState,
    timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<i64, WaitError> {
    let deadline = Instant::now() + timeout;
    let mut saw_running = false;
    loop {
        if *shutdown.borrow() {
            return Err(WaitError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(WaitError::Timeout);
        }
        let state = docker_api::observe(docker, id)
            .await
            .map_err(WaitError::Docker)?;
        trace!(
            id = %short_id(id),
            running = state.running,
            exit_code = state.exit_code,
            "Container state"
        );
        if state.restart_count > before.restart_count {
            warn!(
                id = %short_id(id),
                "Docker restarted the container. Set restart: \"no\" for cron jobs."
            );
            return Ok(state.exit_code.unwrap_or(-1));
        }
        let started_changed =
            changed_timestamp(before.started_at.as_deref(), state.started_at.as_deref());
        let finished_changed =
            changed_timestamp(before.finished_at.as_deref(), state.finished_at.as_deref());
        if state.running || state.restarting {
            saw_running = true;
        } else if saw_running || started_changed || finished_changed {
            return Ok(state.exit_code.unwrap_or(-1));
        }

        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return Err(WaitError::Cancelled);
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
}

/// Returns whether Docker replaced the zero or previous timestamp with a real one.
fn changed_timestamp(before: Option<&str>, after: Option<&str>) -> bool {
    match after {
        Some(after) if is_real_timestamp(after) => before != Some(after),
        _ => false,
    }
}

/// Returns whether a Docker timestamp is set. The zero value `0001-01-01` is treated as unset.
fn is_real_timestamp(value: &str) -> bool {
    !value.is_empty() && !value.starts_with("0001-01-01")
}

/// Maps a process exit code to a Healthchecks signal. Codes outside 0..=255 are failures.
fn exit_signal(exit_code: i64) -> Signal {
    if (0..=255).contains(&exit_code) {
        Signal::Exit(exit_code as u8)
    } else {
        Signal::Fail
    }
}
