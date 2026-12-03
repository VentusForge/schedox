//! Environment configuration for the Schedox process.

use std::collections::HashMap;
use std::time::Duration;

use chrono_tz::Tz;
use thiserror::Error;
use tracing_subscriber::filter::LevelFilter;

pub const DEFAULT_HEALTHCHECKS_BASE_URL: &str = "https://healthchecks.io";
const DEFAULT_LOG_LEVEL: &str = "info";
const DEFAULT_SCAN_INTERVAL: &str = "15s";
const DEFAULT_JOB_TIMEOUT: &str = "1h";
const DEFAULT_DOCKER_HOST: &str = "unix:///var/run/docker.sock";
const DEFAULT_TIMEZONE: &str = "UTC";
const DEFAULT_MAX_PARALLEL: usize = 32;

const SCAN_MIN: Duration = Duration::from_secs(1);
const SCAN_MAX: Duration = Duration::from_secs(60 * 60);
const TIMEOUT_MIN: Duration = Duration::from_secs(1);
const TIMEOUT_MAX: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const PARALLEL_MAX: usize = 256;

/// Runtime settings read from environment variables.
#[derive(Debug, Clone)]
pub struct Config {
    pub log_level: LevelFilter,
    pub log_level_name: String,
    pub healthchecks_base_url: String,
    pub docker_host: String,
    pub scan_interval: Duration,
    pub job_timeout: Duration,
    pub timezone: Tz,
    pub timezone_name: String,
    pub max_parallel: usize,
    pub compose_project: Option<String>,
    pub container_id: Option<String>,
}

/// A rejected environment value.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("LOG_LEVEL must be one of trace, debug, info, warn, error, fatal")]
    LogLevel,
    #[error(
        "HEALTHCHECKS_BASE_URL must be an http or https URL without credentials, for example https://healthchecks.io or https://hc.example.com"
    )]
    HealthchecksUrl,
    #[error(
        "HEALTHCHECKS_BASE_URL uses plain http://. Set ALLOW_INSECURE_HTTP=true to allow unencrypted Healthchecks connections"
    )]
    InsecureHttp,
    #[error("ALLOW_INSECURE_HTTP must be a boolean: true, false, 1, 0, yes, no, on or off")]
    AllowInsecureHttp,
    #[error(
        "DOCKER_HOST must start with unix://, tcp:// or http://, for example unix:///var/run/docker.sock or tcp://socket-proxy:2375"
    )]
    DockerHost,
    #[error("{name} must be a duration, for example 15s, 5m or 1h")]
    Duration { name: &'static str },
    #[error("{name} must be between {min} and {max}")]
    DurationRange {
        name: &'static str,
        min: &'static str,
        max: &'static str,
    },
    #[error("MAX_PARALLEL must be an integer from 1 to {PARALLEL_MAX}")]
    MaxParallel,
    #[error("TZ is not a known time zone, for example UTC or Europe/Berlin")]
    Timezone,
    #[error("COMPOSE_PROJECT_NAME may only contain letters, digits, hyphens and underscores")]
    ProjectName,
    #[error("SCHEDOX_CONTAINER_ID must be a Docker container ID of 12 to 64 hex characters")]
    ContainerId,
}

impl Config {
    /// Reads the process environment.
    ///
    /// Empty values are treated as unset and fall back to the built-in defaults.
    pub fn from_env() -> Result<Self, ConfigError> {
        let values = std::env::vars().collect::<HashMap<_, _>>();
        Self::from_map(&values)
    }

    /// Builds a configuration from an explicit key-value map.
    ///
    /// Used by tests and by [`Self::from_env`]. Unknown keys are ignored.
    pub fn from_map(values: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let log_level_name = optional(values, "LOG_LEVEL")
            .unwrap_or(DEFAULT_LOG_LEVEL)
            .to_ascii_lowercase();
        let log_level = parse_log_level(&log_level_name).ok_or(ConfigError::LogLevel)?;

        let allow_insecure_http = match optional(values, "ALLOW_INSECURE_HTTP") {
            None => false,
            Some(raw) => parse_bool(raw).ok_or(ConfigError::AllowInsecureHttp)?,
        };
        let healthchecks_base_url = validate_base_url(
            optional(values, "HEALTHCHECKS_BASE_URL").unwrap_or(DEFAULT_HEALTHCHECKS_BASE_URL),
            allow_insecure_http,
        )?;
        let docker_host =
            validate_docker_host(optional(values, "DOCKER_HOST").unwrap_or(DEFAULT_DOCKER_HOST))?;

        let scan_interval = parse_bounded_duration(
            "SCAN_INTERVAL",
            optional(values, "SCAN_INTERVAL").unwrap_or(DEFAULT_SCAN_INTERVAL),
            SCAN_MIN,
            SCAN_MAX,
            "1s",
            "1h",
        )?;
        let job_timeout = parse_bounded_duration(
            "JOB_TIMEOUT",
            optional(values, "JOB_TIMEOUT").unwrap_or(DEFAULT_JOB_TIMEOUT),
            TIMEOUT_MIN,
            TIMEOUT_MAX,
            "1s",
            "7d",
        )?;

        let timezone_name = optional(values, "TZ")
            .unwrap_or(DEFAULT_TIMEZONE)
            .to_string();
        let timezone: Tz = timezone_name.parse().map_err(|_| ConfigError::Timezone)?;

        let max_parallel = match optional(values, "MAX_PARALLEL") {
            None => DEFAULT_MAX_PARALLEL,
            Some(raw) => raw.parse::<usize>().map_err(|_| ConfigError::MaxParallel)?,
        };
        if !(1..=PARALLEL_MAX).contains(&max_parallel) {
            return Err(ConfigError::MaxParallel);
        }

        let compose_project = match optional(values, "COMPOSE_PROJECT_NAME") {
            Some(name) if valid_project_name(name) => Some(name.to_string()),
            Some(_) => return Err(ConfigError::ProjectName),
            None => None,
        };
        let container_id = match optional(values, "SCHEDOX_CONTAINER_ID") {
            Some(id) if crate::identity::is_container_id(id) => Some(id.to_ascii_lowercase()),
            Some(_) => return Err(ConfigError::ContainerId),
            None => None,
        };

        Ok(Self {
            log_level,
            log_level_name,
            healthchecks_base_url,
            docker_host,
            scan_interval,
            job_timeout,
            timezone,
            timezone_name,
            max_parallel,
            compose_project,
            container_id,
        })
    }
}

/// Returns whether `name` is a safe Compose project name.
///
/// The name must start with a letter or digit and may otherwise contain
/// ASCII letters, digits, `-`, and `_`. This keeps the value usable as a
/// Docker label filter.
pub fn valid_project_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    (1..=63).contains(&name.len())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Returns a trimmed environment value, treating an empty string as absent.
fn optional<'a>(values: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    values
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

/// Parses `trace`, `debug`, `info`, `warn`, `error`, or `fatal`.
///
/// `fatal` uses the error filter because the tracing crate has no separate fatal level.
pub fn parse_log_level(value: &str) -> Option<LevelFilter> {
    match value {
        "trace" => Some(LevelFilter::TRACE),
        "debug" => Some(LevelFilter::DEBUG),
        "info" => Some(LevelFilter::INFO),
        "warn" => Some(LevelFilter::WARN),
        "error" | "fatal" => Some(LevelFilter::ERROR),
        _ => None,
    }
}

/// Parses a boolean: `true`/`false`, `1`/`0`, `yes`/`no`, or `on`/`off` (case-insensitive).
fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Accepts an `https` instance root, or `http` only when `allow_http` is set.
///
/// Rejects userinfo and strips a trailing slash.
fn validate_base_url(raw: &str, allow_http: bool) -> Result<String, ConfigError> {
    let value = raw.trim().trim_end_matches('/').to_string();
    if value.len() > 200 || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ConfigError::HealthchecksUrl);
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err(ConfigError::HealthchecksUrl);
    };
    if scheme.eq_ignore_ascii_case("http") {
        if !allow_http {
            return Err(ConfigError::InsecureHttp);
        }
    } else if !scheme.eq_ignore_ascii_case("https") {
        return Err(ConfigError::HealthchecksUrl);
    }
    if rest.is_empty() || rest.starts_with('/') || rest.contains('@') || rest.contains("://") {
        return Err(ConfigError::HealthchecksUrl);
    }
    Ok(value)
}

/// Accepts a Docker API address with a `unix`, `tcp`, or `http` scheme.
fn validate_docker_host(raw: &str) -> Result<String, ConfigError> {
    let value = raw.trim().to_string();
    if value.len() > 300 || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ConfigError::DockerHost);
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err(ConfigError::DockerHost);
    };
    if !matches!(scheme, "unix" | "tcp" | "http") || rest.is_empty() || rest.contains('@') {
        return Err(ConfigError::DockerHost);
    }
    Ok(value)
}

/// Parses a duration and rejects values outside the inclusive bounds.
fn parse_bounded_duration(
    name: &'static str,
    raw: &str,
    min: Duration,
    max: Duration,
    min_label: &'static str,
    max_label: &'static str,
) -> Result<Duration, ConfigError> {
    let duration = parse_duration(raw).ok_or(ConfigError::Duration { name })?;
    if duration < min || duration > max {
        return Err(ConfigError::DurationRange {
            name,
            min: min_label,
            max: max_label,
        });
    }
    Ok(duration)
}

/// Parses a whole number of seconds, or a number with an `s`, `m`, or `h` suffix.
fn parse_duration(raw: &str) -> Option<Duration> {
    let raw = raw.trim();
    let (number, factor) = if let Some(number) = raw.strip_suffix('h') {
        (number, 3600u64)
    } else if let Some(number) = raw.strip_suffix('m') {
        (number, 60)
    } else if let Some(number) = raw.strip_suffix('s') {
        (number, 1)
    } else {
        (raw, 1)
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: u64 = number.parse().ok()?;
    value.checked_mul(factor).map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn defaults_are_healthchecks_io_and_info() {
        let config = Config::from_map(&HashMap::new()).unwrap();
        assert_eq!(config.healthchecks_base_url, "https://healthchecks.io");
        assert_eq!(config.log_level, LevelFilter::INFO);
        assert_eq!(config.docker_host, "unix:///var/run/docker.sock");
        assert_eq!(config.scan_interval, Duration::from_secs(15));
        assert_eq!(config.job_timeout, Duration::from_secs(3600));
        assert_eq!(config.timezone_name, "UTC");
        assert_eq!(config.max_parallel, 32);
    }

    #[test]
    fn fatal_is_accepted_and_filters_like_error() {
        let config = Config::from_map(&map(&[("LOG_LEVEL", "fatal")])).unwrap();
        assert_eq!(config.log_level, LevelFilter::ERROR);
        assert_eq!(config.log_level_name, "fatal");
    }

    #[test]
    fn self_hosted_base_url_and_tcp_proxy_are_accepted() {
        let config = Config::from_map(&map(&[
            ("HEALTHCHECKS_BASE_URL", "https://hc.example.com/"),
            ("DOCKER_HOST", "tcp://socket-proxy:2375"),
            ("TZ", "Europe/Berlin"),
            ("SCAN_INTERVAL", "1m"),
            ("LOG_LEVEL", "debug"),
        ]))
        .unwrap();
        assert_eq!(config.healthchecks_base_url, "https://hc.example.com");
        assert_eq!(config.docker_host, "tcp://socket-proxy:2375");
        assert_eq!(config.timezone_name, "Europe/Berlin");
        assert_eq!(config.scan_interval, Duration::from_secs(60));
        assert_eq!(config.log_level, LevelFilter::DEBUG);
    }

    #[test]
    fn http_requires_allow_insecure_http() {
        let url = ("HEALTHCHECKS_BASE_URL", "http://healthchecks:8000/");
        assert_eq!(
            Config::from_map(&map(&[url])).unwrap_err(),
            ConfigError::InsecureHttp
        );
        assert_eq!(
            Config::from_map(&map(&[url, ("ALLOW_INSECURE_HTTP", "false")])).unwrap_err(),
            ConfigError::InsecureHttp
        );
        for value in ["true", "1", "YES", "on"] {
            let config = Config::from_map(&map(&[url, ("ALLOW_INSECURE_HTTP", value)])).unwrap();
            assert_eq!(config.healthchecks_base_url, "http://healthchecks:8000");
        }
        assert_eq!(
            Config::from_map(&map(&[("ALLOW_INSECURE_HTTP", "maybe")])).unwrap_err(),
            ConfigError::AllowInsecureHttp
        );
    }

    #[test]
    fn rejects_redirecting_credentials_and_unknown_schemes() {
        assert!(
            Config::from_map(&map(&[(
                "HEALTHCHECKS_BASE_URL",
                "https://user:secret@healthchecks.io"
            )]))
            .is_err()
        );
        assert!(Config::from_map(&map(&[("DOCKER_HOST", "ssh://docker.example")])).is_err());
        assert!(Config::from_map(&map(&[("LOG_LEVEL", "verbose")])).is_err());
        assert!(Config::from_map(&map(&[("TZ", "Not/AZone")])).is_err());
        assert!(Config::from_map(&map(&[("COMPOSE_PROJECT_NAME", "../other")])).is_err());
    }
}
