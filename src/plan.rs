//! Decides which containers in a Compose project become cron jobs.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::labels::{self, ParsedLabels};

/// The Compose project, networks, and container ID of this instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    pub project: String,
    pub networks: BTreeSet<String>,
    pub self_id: String,
}

/// A container reduced to the fields needed for scheduling decisions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerView {
    pub id: String,
    pub name: String,
    pub labels: HashMap<String, String>,
    pub networks: BTreeSet<String>,
}

/// One cron target. `key` stays stable when Compose replaces `container_id`.
#[derive(Clone, Debug)]
pub struct DiscoveredJob {
    pub key: String,
    pub container_id: String,
    pub container_name: String,
    pub schedule_expr: String,
    pub cron: croner::Cron,
    pub hcio_uuid: Option<uuid::Uuid>,
}

/// Selects the containers this instance is allowed to start.
///
/// Containers that share a stable key are collapsed to one job. The returned
/// warnings are safe to log; containers outside the project are omitted quietly.
pub fn select_jobs(
    scope: &Scope,
    containers: Vec<ContainerView>,
) -> (Vec<DiscoveredJob>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut chosen: BTreeMap<String, DiscoveredJob> = BTreeMap::new();

    for container in containers {
        match plan(scope, &container) {
            Ok((job, uuid_warning)) => {
                if let Some(warning) = uuid_warning {
                    warnings.push(format!("{}: {warning}", container.name));
                }
                match chosen.get(&job.key) {
                    Some(existing) if job.container_id < existing.container_id => {
                        warnings.push(format!(
                            "Multiple containers for {}: using {}",
                            job.key,
                            crate::identity::short_id(&job.container_id)
                        ));
                        chosen.insert(job.key.clone(), job);
                    }
                    Some(_) => warnings.push(format!(
                        "Multiple containers for {}: ignoring duplicate container",
                        job.key
                    )),
                    None => {
                        chosen.insert(job.key.clone(), job);
                    }
                }
            }
            Err(PlanSkip::Silent) => {}
            Err(PlanSkip::Warn(message)) => warnings.push(message),
        }
    }

    (chosen.into_values().collect(), warnings)
}

/// Why a container is not scheduled. Silent skips are expected and are not logged.
enum PlanSkip {
    Silent,
    Warn(String),
}

/// Accepts a container only when it is enabled, in this project, and on a shared network.
fn plan(
    scope: &Scope,
    container: &ContainerView,
) -> Result<(DiscoveredJob, Option<String>), PlanSkip> {
    if !labels::is_enabled(&container.labels) || labels::is_oneoff(&container.labels) {
        return Err(PlanSkip::Silent);
    }
    if crate::identity::same_container(&scope.self_id, &container.id) {
        return Err(PlanSkip::Silent);
    }
    if !crate::identity::is_container_id(&container.id) {
        return Err(PlanSkip::Warn(format!(
            "{} has no usable container ID",
            container.name
        )));
    }

    match container
        .labels
        .get(labels::COMPOSE_PROJECT)
        .map(|value| value.trim())
    {
        Some(project) if project == scope.project => {}
        Some(_) => return Err(PlanSkip::Silent),
        None => {
            return Err(PlanSkip::Warn(format!(
                "{} has {}=true but no Compose project",
                container.name,
                labels::ENABLED
            )));
        }
    }

    if !container
        .networks
        .iter()
        .any(|network| scope.networks.contains(network))
    {
        return Err(PlanSkip::Warn(format!(
            "{} belongs to project {} but shares no network with Schedox",
            container.name, scope.project
        )));
    }

    let ParsedLabels {
        schedule_expr,
        cron,
        hcio_uuid,
        uuid_warning,
    } = labels::parse_labels(&container.labels)
        .map_err(|message| PlanSkip::Warn(format!("{}: {message}", container.name)))?;
    let key = labels::stable_key(&scope.project, &container.labels, &container.name)
        .map_err(|message| PlanSkip::Warn(format!("{}: {message}", container.name)))?;

    Ok((
        DiscoveredJob {
            key,
            container_id: container.id.to_ascii_lowercase(),
            container_name: container.name.clone(),
            schedule_expr,
            cron,
            hcio_uuid,
        },
        uuid_warning,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::labels::{COMPOSE_PROJECT, COMPOSE_SERVICE, ENABLED, HCIO_UUID, SCHEDULE};

    const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn scope() -> Scope {
        Scope {
            project: "jobs".to_string(),
            networks: BTreeSet::from(["jobs_default".to_string()]),
            self_id: "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string(),
        }
    }

    fn view(id: &str, extra: &[(&str, &str)]) -> ContainerView {
        let mut labels = HashMap::from([
            (ENABLED.to_string(), "true".to_string()),
            (COMPOSE_PROJECT.to_string(), "jobs".to_string()),
            (COMPOSE_SERVICE.to_string(), "backup".to_string()),
            (SCHEDULE.to_string(), "0 3 * * *".to_string()),
        ]);
        for (key, value) in extra {
            labels.insert((*key).to_string(), (*value).to_string());
        }
        ContainerView {
            id: id.to_string(),
            name: "jobs-backup-1".to_string(),
            labels,
            networks: BTreeSet::from(["jobs_default".to_string()]),
        }
    }

    #[test]
    fn new_container_id_keeps_the_same_job() {
        let (jobs, warnings) = select_jobs(&scope(), vec![view(OLD, &[]), view(NEW, &[])]);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("Multiple containers"))
        );
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].key, "jobs/backup/1");
        assert_eq!(jobs[0].container_id, OLD);
    }

    #[test]
    fn other_project_and_foreign_network_are_excluded() {
        let mut other = view(NEW, &[]);
        other
            .labels
            .insert(COMPOSE_PROJECT.to_string(), "other".to_string());
        let mut isolated = view(OLD, &[]);
        isolated.networks = BTreeSet::from(["jobs_backend".to_string()]);
        isolated.name = "jobs-isolated-1".to_string();
        isolated
            .labels
            .insert(COMPOSE_SERVICE.to_string(), "isolated".to_string());

        let (jobs, warnings) = select_jobs(&scope(), vec![other, isolated]);
        assert!(jobs.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("shares no network"));
    }

    #[test]
    fn invalid_uuid_does_not_prevent_the_job() {
        let (jobs, warnings) = select_jobs(&scope(), vec![view(NEW, &[(HCIO_UUID, "not-a-uuid")])]);
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].hcio_uuid.is_none());
        assert!(warnings[0].contains(HCIO_UUID));
    }
}
