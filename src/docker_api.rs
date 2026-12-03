//! Docker Engine operations used to discover and start cron containers.

use std::collections::{BTreeSet, HashMap};

use bollard::Docker;
use bollard::query_parameters::{ListContainersOptionsBuilder, LogsOptionsBuilder};
use futures_util::StreamExt;

use crate::identity;
use crate::labels;
use crate::plan::ContainerView;

/// Identity, labels, and networks of the Schedox container.
pub struct SelfInfo {
    pub id: String,
    pub labels: HashMap<String, String>,
    pub networks: BTreeSet<String>,
}

/// Running state captured from a container inspect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedState {
    pub running: bool,
    pub paused: bool,
    pub restarting: bool,
    pub exit_code: Option<i64>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub restart_count: i64,
}

/// Returns the HTTP status of a Docker API error, when the daemon sent one.
pub fn status_code(error: &bollard::errors::Error) -> Option<u16> {
    match error {
        bollard::errors::Error::DockerResponseServerError { status_code, .. } => Some(*status_code),
        _ => None,
    }
}

/// Why Schedox could not inspect its own container.
#[derive(Debug, thiserror::Error)]
pub enum SelfInspectError {
    #[error("The detected container ID is invalid")]
    InvalidId,
    #[error(
        "Failed to read the Schedox container {id}: {source}. The Docker access needs read permission on containers."
    )]
    Docker {
        id: String,
        source: bollard::errors::Error,
    },
}

/// Inspects the Schedox container and returns its full ID, labels, and networks.
pub async fn inspect_self(docker: &Docker, id: &str) -> Result<SelfInfo, SelfInspectError> {
    if !identity::is_container_id(id) {
        return Err(SelfInspectError::InvalidId);
    }
    let info =
        docker
            .inspect_container(id, None)
            .await
            .map_err(|source| SelfInspectError::Docker {
                id: id.to_string(),
                source,
            })?;
    let labels = info
        .config
        .and_then(|config| config.labels)
        .unwrap_or_default();
    let networks = info
        .network_settings
        .and_then(|settings| settings.networks)
        .map(|networks| networks.into_keys().collect())
        .unwrap_or_default();
    Ok(SelfInfo {
        id: info.id.unwrap_or_else(|| id.to_ascii_lowercase()),
        labels,
        networks,
    })
}

/// Lists all containers in `project` that have the Schedox enabled label.
///
/// Stopped containers are included. Project and network checks still happen
/// after this call.
pub async fn list_project(
    docker: &Docker,
    project: &str,
) -> Result<Vec<ContainerView>, bollard::errors::Error> {
    let mut filters = HashMap::new();
    filters.insert("label".to_string(), labels::label_filters(project));
    let options = ListContainersOptionsBuilder::new()
        .all(true)
        .filters(&filters)
        .build();
    let summaries = docker.list_containers(Some(options)).await?;
    let mut views = Vec::with_capacity(summaries.len());
    for summary in summaries {
        let Some(id) = summary.id else {
            continue;
        };
        let name = summary
            .names
            .and_then(|names| names.into_iter().next())
            .map(|name| name.trim_start_matches('/').to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| identity::short_id(&id).to_string());
        let networks = summary
            .network_settings
            .and_then(|settings| settings.networks)
            .map(|networks| networks.into_keys().collect())
            .unwrap_or_default();
        views.push(ContainerView {
            id,
            name: identity::one_line(&name),
            labels: summary.labels.unwrap_or_default(),
            networks,
        });
    }
    Ok(views)
}

/// Reads the current running state, timestamps, and Docker restart count.
pub async fn observe(docker: &Docker, id: &str) -> Result<ObservedState, bollard::errors::Error> {
    let info = docker.inspect_container(id, None).await?;
    let state = info.state.unwrap_or_default();
    Ok(ObservedState {
        running: state.running.unwrap_or(false),
        paused: state.paused.unwrap_or(false),
        restarting: state.restarting.unwrap_or(false),
        exit_code: state.exit_code,
        started_at: state.started_at,
        finished_at: state.finished_at,
        restart_count: info.restart_count.unwrap_or(0),
    })
}

/// Starts an existing container. The Docker response body is discarded.
pub async fn start(docker: &Docker, id: &str) -> Result<(), bollard::errors::Error> {
    docker.start_container(id, None).await.map(|_| ())
}

/// Upper bound for the log bytes kept in memory. The newest bytes win.
const LOG_BYTES_MAX: usize = 12_000;

/// Reads the last 100 log lines, keeping at most the final 12_000 bytes, for up to 10 seconds.
pub async fn tail_logs(docker: &Docker, id: &str) -> Result<String, bollard::errors::Error> {
    let options = LogsOptionsBuilder::new()
        .stdout(true)
        .stderr(true)
        .tail("100")
        .build();
    let mut stream = docker.logs(id, Some(options));
    let mut buffer = Vec::new();
    let collect = async {
        loop {
            let next = stream.next().await;
            let Some(chunk) = next else {
                break;
            };
            match chunk {
                Ok(output) => {
                    buffer.extend_from_slice(output.as_ref());
                    if buffer.len() > LOG_BYTES_MAX {
                        let excess = buffer.len() - LOG_BYTES_MAX;
                        buffer.drain(..excess);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    };
    let finished = tokio::time::timeout(std::time::Duration::from_secs(10), collect).await;
    match finished {
        Ok(Ok(())) => Ok(String::from_utf8_lossy(&buffer).into_owned()),
        Ok(Err(error)) => Err(error),
        Err(_) => Ok(String::from_utf8_lossy(&buffer).into_owned()),
    }
}
