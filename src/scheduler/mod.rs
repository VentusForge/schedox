//! Scan loop that starts due containers and reports the result.

mod dispatch;
mod execute;
mod tracking;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::config::{Config, valid_project_name};
use crate::docker_api;
use crate::healthchecks;
use crate::identity;
use crate::labels;
use crate::plan::{self, DiscoveredJob, Scope};

use dispatch::{RunningSet, dispatch_due};
use execute::RunContext;
use tracking::{TrackedJob, earliest_run, now_in, reconcile, wake_delay};

/// Failure while connecting to Docker or determining the Schedox scope.
#[derive(Debug, Error)]
pub enum SchedulerError {
    #[error(transparent)]
    Healthchecks(#[from] healthchecks::HealthchecksError),
    #[error(transparent)]
    Identity(#[from] identity::IdentityError),
    #[error(transparent)]
    SelfInspect(#[from] docker_api::SelfInspectError),
    #[error("Stopped before the Docker API became reachable")]
    Stopped,
    #[error("Docker API {host} not reachable: {last_error}")]
    DockerUnreachable { host: String, last_error: String },
    #[error(
        "No Compose project detected. Run Schedox inside a Compose project or set COMPOSE_PROJECT_NAME."
    )]
    NoComposeProject,
    #[error(
        "Schedox is not attached to any network and therefore cannot match cron job containers."
    )]
    NoNetwork,
}

/// Connects to Docker, discovers the Compose scope, and runs jobs until shutdown.
pub async fn run(config: Config) -> Result<(), SchedulerError> {
    if config.healthchecks_base_url.starts_with("http://") {
        warn!("HEALTHCHECKS_BASE_URL uses unencrypted HTTP (ALLOW_INSECURE_HTTP is set)");
    }
    let healthchecks = healthchecks::Client::new(config.healthchecks_base_url.clone())?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        if let Err(error) = wait_for_shutdown(shutdown_tx).await {
            error!("Cannot listen for SIGTERM: {error}");
        }
    });

    let docker = connect_docker(&config, &shutdown_rx).await?;
    let scope = load_scope(&docker, &config).await?;
    let networks = scope
        .networks
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    info!(
        version = env!("CARGO_PKG_VERSION"),
        project = %scope.project,
        networks = %networks,
        docker = %config.docker_host,
        healthchecks = %config.healthchecks_base_url,
        scan_seconds = config.scan_interval.as_secs(),
        timezone = %config.timezone_name,
        log_level = %config.log_level_name,
        "Schedox started"
    );

    let ctx = RunContext {
        docker,
        scope,
        healthchecks,
        job_timeout: config.job_timeout,
        shutdown: shutdown_rx.clone(),
    };
    let running = RunningSet::default();
    let mut jobs: HashMap<String, TrackedJob> = HashMap::new();
    let mut next_scan = Instant::now();
    let mut shutdown_rx = shutdown_rx;

    loop {
        if *shutdown_rx.borrow() {
            info!("Schedox is shutting down. Containers that were already started keep running.");
            break;
        }

        if Instant::now() >= next_scan {
            match discover(&ctx.docker, &ctx.scope).await {
                Ok((discovered, warnings)) => {
                    for warning in warnings {
                        warn!("{warning}");
                    }
                    debug!(jobs = discovered.len(), "Project scanned");
                    reconcile(&mut jobs, discovered, now_in(&config.timezone));
                }
                Err(error) => error!(error = %error, "Failed to read containers"),
            }
            next_scan = Instant::now() + config.scan_interval;
        }

        let deferred = dispatch_due(
            &mut jobs,
            &running,
            &ctx,
            config.max_parallel,
            config.timezone,
        );

        let delay = wake_delay(
            Instant::now(),
            next_scan,
            earliest_run(&jobs),
            now_in(&config.timezone),
            deferred,
        );
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    info!("Schedox is shutting down. Containers that were already started keep running.");
                    break;
                }
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }

    Ok(())
}

/// Waits for Ctrl-C or SIGTERM and then signals the main loop to stop.
async fn wait_for_shutdown(shutdown: watch::Sender<bool>) -> std::io::Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    let _ = shutdown.send(true);
    Ok(())
}

/// Connects to the Docker API and retries for about 20 seconds while it starts.
async fn connect_docker(
    config: &Config,
    shutdown: &watch::Receiver<bool>,
) -> Result<bollard::Docker, SchedulerError> {
    let mut last_error = String::from("no connection attempt");
    for attempt in 1..=10 {
        if *shutdown.borrow() {
            return Err(SchedulerError::Stopped);
        }
        match bollard::Docker::connect_with_host(&config.docker_host) {
            Ok(docker) => match docker.ping().await {
                Ok(_) => return Ok(docker),
                Err(error) => last_error = error.to_string(),
            },
            Err(error) => last_error = error.to_string(),
        }
        warn!(
            attempt,
            docker = %config.docker_host,
            error = %last_error,
            "Docker API not reachable yet"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Err(SchedulerError::DockerUnreachable {
        host: config.docker_host.clone(),
        last_error,
    })
}

/// Builds the scope from the Schedox container, or from `COMPOSE_PROJECT_NAME` when set.
async fn load_scope(docker: &bollard::Docker, config: &Config) -> Result<Scope, SchedulerError> {
    let detected = identity::detect_container_id(config.container_id.as_deref())?;
    let info = docker_api::inspect_self(docker, &detected).await?;
    let project = match &config.compose_project {
        Some(project) => {
            if let Some(label) = info.labels.get(labels::COMPOSE_PROJECT)
                && label != project
            {
                warn!(
                    label,
                    env = %project,
                    "COMPOSE_PROJECT_NAME differs from the Compose label; the environment variable takes precedence"
                );
            }
            project.clone()
        }
        None => info
            .labels
            .get(labels::COMPOSE_PROJECT)
            .map(|value| value.trim().to_string())
            .filter(|value| valid_project_name(value))
            .ok_or(SchedulerError::NoComposeProject)?,
    };
    if info.networks.is_empty() {
        return Err(SchedulerError::NoNetwork);
    }
    Ok(Scope {
        project,
        networks: info.networks,
        self_id: info.id,
    })
}

/// Lists candidate containers and applies the project, network, and label rules.
async fn discover(
    docker: &bollard::Docker,
    scope: &Scope,
) -> Result<(Vec<DiscoveredJob>, Vec<String>), bollard::errors::Error> {
    let containers = docker_api::list_project(docker, &scope.project).await?;
    Ok(plan::select_jobs(scope, containers))
}
