//! Label names and parsing for cron containers.

use std::collections::HashMap;
use std::str::FromStr;

use croner::Cron;
use uuid::Uuid;

pub const ENABLED: &str = "schedox.enabled";
pub const SCHEDULE: &str = "schedox.schedule";
pub const HCIO_UUID: &str = "schedox.hcio_uuid";
pub const COMPOSE_PROJECT: &str = "com.docker.compose.project";
pub const COMPOSE_SERVICE: &str = "com.docker.compose.service";
pub const COMPOSE_NUMBER: &str = "com.docker.compose.container-number";
pub const COMPOSE_ONEOFF: &str = "com.docker.compose.oneoff";

/// Why a container's labels do not describe a valid job.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LabelError {
    #[error("Label {SCHEDULE} is missing")]
    MissingSchedule,
    #[error("Label {SCHEDULE} contains invalid characters")]
    InvalidCharacters,
    #[error("Invalid cron expression: {0}")]
    InvalidCron(String),
    #[error("Container has no stable name for the schedule")]
    NoStableName,
}

/// Schedule and optional Healthchecks UUID read from container labels.
pub struct ParsedLabels {
    pub schedule_expr: String,
    pub cron: Cron,
    pub hcio_uuid: Option<Uuid>,
    pub uuid_warning: Option<String>,
}

/// Returns whether `schedox.enabled` is exactly `true`.
pub fn is_enabled(labels: &HashMap<String, String>) -> bool {
    labels
        .get(ENABLED)
        .is_some_and(|value| value.trim() == "true")
}

/// Returns whether Compose marked the container as a one-off `compose run` container.
pub fn is_oneoff(labels: &HashMap<String, String>) -> bool {
    labels
        .get(COMPOSE_ONEOFF)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

/// Parses the cron expression and the optional Healthchecks UUID.
///
/// A missing or invalid schedule is an error. An invalid UUID is returned as a
/// warning so the job can still run without a ping.
pub fn parse_labels(labels: &HashMap<String, String>) -> Result<ParsedLabels, LabelError> {
    let Some(raw) = labels
        .get(SCHEDULE)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Err(LabelError::MissingSchedule);
    };
    if raw.len() > 128 || raw.chars().any(|c| c.is_control()) {
        return Err(LabelError::InvalidCharacters);
    }
    let cron = Cron::from_str(raw).map_err(|error| LabelError::InvalidCron(error.to_string()))?;

    let (hcio_uuid, uuid_warning) = match labels
        .get(HCIO_UUID)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None => (None, None),
        Some(value) => match Uuid::parse_str(value) {
            Ok(uuid) => (Some(uuid), None),
            Err(_) => (
                None,
                Some(format!("Label {HCIO_UUID} is not a UUID and is ignored")),
            ),
        },
    };

    Ok(ParsedLabels {
        schedule_expr: raw.to_string(),
        cron,
        hcio_uuid,
        uuid_warning,
    })
}

/// Builds an identity that survives container recreation.
///
/// Compose service name and replica number are preferred. The container name
/// is the fallback. The container ID is intentionally not part of the key.
pub fn stable_key(
    project: &str,
    labels: &HashMap<String, String>,
    container_name: &str,
) -> Result<String, LabelError> {
    if let Some(service) = labels.get(COMPOSE_SERVICE).and_then(|value| token(value)) {
        let number = labels
            .get(COMPOSE_NUMBER)
            .and_then(|value| token(value))
            .unwrap_or_else(|| "1".to_string());
        if !number.is_empty()
            && number.len() <= 6
            && number.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Ok(format!("{project}/{service}/{number}"));
        }
    }
    token(container_name)
        .map(|name| format!("{project}/name/{name}"))
        .ok_or(LabelError::NoStableName)
}

/// Keeps a short Docker name made of ASCII letters, digits, `.`, `_`, and `-`.
fn token(value: &str) -> Option<String> {
    let value = value.trim().trim_start_matches('/');
    if value.is_empty() || value.len() > 128 {
        return None;
    }
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        Some(value.to_string())
    } else {
        None
    }
}

/// Docker list filters for enabled containers in one Compose project.
pub fn label_filters(project: &str) -> Vec<String> {
    vec![
        format!("{ENABLED}=true"),
        format!("{COMPOSE_PROJECT}={project}"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn parses_schedule_and_canonicalizes_uuid() {
        let parsed = parse_labels(&labels(&[
            (SCHEDULE, " 0 3 * * * "),
            (HCIO_UUID, "{550E8400-E29B-41D4-A716-446655440000}"),
        ]))
        .unwrap();
        assert_eq!(parsed.schedule_expr, "0 3 * * *");
        assert_eq!(
            parsed.hcio_uuid.unwrap().to_string(),
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert!(parsed.uuid_warning.is_none());
    }

    #[test]
    fn invalid_uuid_does_not_drop_the_schedule() {
        let parsed = parse_labels(&labels(&[
            (SCHEDULE, "0 3 * * *"),
            (HCIO_UUID, "https://evil.example/ping"),
        ]))
        .unwrap();
        assert!(parsed.hcio_uuid.is_none());
        assert!(parsed.uuid_warning.is_some());
    }

    #[test]
    fn stable_key_ignores_container_id() {
        let values = labels(&[(COMPOSE_SERVICE, "backup"), (COMPOSE_NUMBER, "1")]);
        assert_eq!(
            stable_key("jobs", &values, "jobs-backup-1").unwrap(),
            "jobs/backup/1"
        );
    }

    #[test]
    fn enabled_is_exactly_true() {
        assert!(is_enabled(&labels(&[(ENABLED, "true")])));
        assert!(!is_enabled(&labels(&[(ENABLED, "True")])));
        assert!(!is_enabled(&labels(&[(ENABLED, "1")])));
    }

    #[test]
    fn schedule_errors_are_typed() {
        assert_eq!(
            parse_labels(&labels(&[])).err(),
            Some(LabelError::MissingSchedule)
        );
        assert_eq!(
            parse_labels(&labels(&[(SCHEDULE, "0 3\n* * *")])).err(),
            Some(LabelError::InvalidCharacters)
        );
        assert!(matches!(
            parse_labels(&labels(&[(SCHEDULE, "not a cron")])),
            Err(LabelError::InvalidCron(_))
        ));
    }
}
