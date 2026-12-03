//! Healthchecks.io ping client.
//!
//! The check UUID is appended to the configured base URL. Label values cannot
//! change the host that receives the ping.

use uuid::Uuid;

/// A Healthchecks signal for one job run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Start,
    Exit(u8),
    Fail,
}

/// Builds the ping URL for one signal.
///
/// A base that already ends in `/ping` is not extended a second time. The UUID
/// is written in canonical form, so a braced or uppercase input cannot change
/// the path. Redirects are not encoded here; the client refuses to follow them.
pub fn ping_url(base: &str, check: &Uuid, signal: Signal, run_id: &Uuid) -> String {
    let root = base.trim_end_matches('/');
    let root = if root.ends_with("/ping") {
        root.to_string()
    } else {
        format!("{root}/ping")
    };
    let check = check.as_hyphenated();
    let path = match signal {
        Signal::Start => format!("{root}/{check}/start"),
        Signal::Exit(code) => format!("{root}/{check}/{code}"),
        Signal::Fail => format!("{root}/{check}/fail"),
    };
    format!("{path}?rid={run_id}")
}

/// Returns the first UUID group followed by a mask, for log output.
pub fn redact_uuid(uuid: &Uuid) -> String {
    let text = uuid.to_string();
    format!("{}-****", &text[..8])
}

/// Why a ping could not be delivered.
#[derive(Debug, thiserror::Error)]
pub enum HealthchecksError {
    #[error("HTTP client: {0}")]
    Client(reqwest::Error),
    /// A transport error with the check UUID already removed.
    #[error("{0}")]
    Transport(String),
    #[error("Healthchecks responded with HTTP {0}")]
    Status(reqwest::StatusCode),
}

/// HTTP client that posts pings to one Healthchecks base URL.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
}

impl Client {
    /// Creates a client that does not follow redirects and times out after 10 seconds.
    ///
    /// TLS certificates come from the process trust store. The container image
    /// installs `ca-certificates` for that store.
    pub fn new(base: String) -> Result<Self, HealthchecksError> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10))
            .user_agent(concat!("schedox/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(HealthchecksError::Client)?;
        Ok(Self { http, base })
    }

    /// Posts one ping. The check UUID is removed from transport errors before they are returned.
    pub async fn send(
        &self,
        check: &Uuid,
        signal: Signal,
        run_id: &Uuid,
        body: &str,
    ) -> Result<(), HealthchecksError> {
        let url = ping_url(&self.base, check, signal, run_id);
        let response = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(body.to_owned())
            .send()
            .await
            .map_err(|error| HealthchecksError::Transport(redact_http_error(&error, check)))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(HealthchecksError::Status(response.status()))
        }
    }
}

/// Removes the check UUID from a transport error so logs do not retain the secret.
fn redact_http_error(error: &reqwest::Error, check: &Uuid) -> String {
    let rendered = error.to_string();
    let canonical = check.to_string();
    rendered
        .replace(&canonical, &redact_uuid(check))
        .replace(&canonical.to_ascii_uppercase(), &redact_uuid(check))
}

/// Maximum body size accepted by Healthchecks.
const BODY_MAX: usize = 10_000;
/// Upper bound for the header block so it can never crowd out the logs entirely.
const HEADER_MAX: usize = 2_000;
const TRUNCATED_MARKER: &str = "…(truncated)\n";

/// Builds the plain-text body stored by Healthchecks, capped at 10_000 bytes.
///
/// The header is kept in full. When the logs do not fit, the oldest lines are
/// dropped, because the end of the output usually holds the cause of a failure.
pub fn report_body(
    name: &str,
    schedule: &str,
    exit_code: Option<i64>,
    detail: &str,
    logs: &str,
) -> String {
    let status = match exit_code {
        Some(code) => code.to_string(),
        None => "-".to_string(),
    };
    let header =
        format!("container: {name}\nschedule: {schedule}\nexit_code: {status}\n{detail}\n");
    let mut body = truncate_head(&header, HEADER_MAX);
    if logs.is_empty() {
        return body;
    }
    let section = "\n--- logs ---\n";
    let room = BODY_MAX.saturating_sub(body.len() + section.len());
    if room <= TRUNCATED_MARKER.len() {
        return body;
    }
    body.push_str(section);
    if logs.len() <= room {
        body.push_str(logs);
    } else {
        body.push_str(TRUNCATED_MARKER);
        body.push_str(tail_str(logs, room - TRUNCATED_MARKER.len()));
    }
    body
}

/// Keeps the first `max` bytes of `value` without splitting a UTF-8 character.
fn truncate_head(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…(truncated)", &value[..end])
}

/// Returns the last `max` bytes of `value`, starting at a UTF-8 character boundary.
fn tail_str(value: &str, max: usize) -> &str {
    let mut start = value.len().saturating_sub(max);
    while start < value.len() && !value.is_char_boundary(start) {
        start += 1;
    }
    &value[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check() -> Uuid {
        Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap()
    }

    fn run() -> Uuid {
        Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap()
    }

    #[test]
    fn hosted_and_self_hosted_urls_stay_on_the_configured_host() {
        let check = check();
        let run = run();
        assert_eq!(
            ping_url("https://healthchecks.io", &check, Signal::Start, &run),
            "https://healthchecks.io/ping/550e8400-e29b-41d4-a716-446655440000/start?rid=123e4567-e89b-12d3-a456-426614174000"
        );
        assert_eq!(
            ping_url(
                "https://hc.example.com/hc/ping",
                &check,
                Signal::Exit(0),
                &run
            ),
            "https://hc.example.com/hc/ping/550e8400-e29b-41d4-a716-446655440000/0?rid=123e4567-e89b-12d3-a456-426614174000"
        );
        assert_eq!(
            ping_url("https://hc.example.com/", &check, Signal::Fail, &run),
            "https://hc.example.com/ping/550e8400-e29b-41d4-a716-446655440000/fail?rid=123e4567-e89b-12d3-a456-426614174000"
        );
    }

    #[test]
    fn braced_uuid_cannot_escape_the_path() {
        let braced = Uuid::parse_str("{550e8400-e29b-41d4-a716-446655440000}").unwrap();
        let url = ping_url("https://healthchecks.io", &braced, Signal::Fail, &run());
        assert!(!url.contains('{'));
        assert!(!url.contains("evil"));
        assert!(
            url.starts_with("https://healthchecks.io/ping/550e8400-e29b-41d4-a716-446655440000/")
        );
    }

    #[test]
    fn short_report_is_unchanged() {
        let body = report_body("job", "0 3 * * *", Some(0), "Duration: 1s", "line\n");
        assert_eq!(
            body,
            "container: job\nschedule: 0 3 * * *\nexit_code: 0\nDuration: 1s\n\n--- logs ---\nline\n"
        );
    }

    #[test]
    fn long_logs_keep_the_newest_lines() {
        let logs: String = (0..3000).map(|n| format!("line {n}\n")).collect();
        let body = report_body("job", "* * * * *", Some(1), "Duration: 1s", &logs);
        assert!(body.len() <= BODY_MAX);
        assert!(body.starts_with("container: job\n"));
        assert!(body.contains("--- logs ---\n…(truncated)\n"));
        assert!(body.ends_with("line 2999\n"));
        assert!(!body.contains("line 0\n"));
    }

    #[test]
    fn truncation_respects_utf8_boundaries() {
        let logs = "é".repeat(8_000);
        let body = report_body("job", "* * * * *", None, "x", &logs);
        assert!(body.len() <= BODY_MAX);
        assert!(body.ends_with('é'));
    }
}
