//! Detection and comparison of Docker container IDs.

/// Returns whether `value` is a 12- to 64-character hexadecimal container ID.
pub fn is_container_id(value: &str) -> bool {
    let len = value.len();
    (12..=64).contains(&len) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Why the Schedox container ID could not be determined.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IdentityError {
    #[error("SCHEDOX_CONTAINER_ID must be a Docker container ID of 12 to 64 hex characters")]
    InvalidOverride,
    #[error(
        "Could not detect the Schedox container ID. Run Schedox as a container or set SCHEDOX_CONTAINER_ID."
    )]
    NotDetected,
}

/// Resolves the Schedox container ID.
///
/// An explicit override wins. Otherwise the ID is read from cgroup or mount
/// metadata, with the container hostname as the last fallback.
pub fn detect_container_id(override_id: Option<&str>) -> Result<String, IdentityError> {
    if let Some(id) = override_id {
        if is_container_id(id) {
            return Ok(id.to_ascii_lowercase());
        }
        return Err(IdentityError::InvalidOverride);
    }

    for path in [
        "/proc/self/cgroup",
        "/proc/self/mountinfo",
        "/proc/1/cgroup",
        "/proc/1/mountinfo",
    ] {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Some(id) = extract_container_id(&text)
        {
            return Ok(id);
        }
    }

    if let Ok(hostname) = std::env::var("HOSTNAME")
        && is_container_id(hostname.trim())
    {
        return Ok(hostname.trim().to_ascii_lowercase());
    }

    Err(IdentityError::NotDetected)
}

/// Extracts a 64-character container ID from cgroup or mountinfo text.
///
/// Only known markers are accepted. Arbitrary 64-digit hex runs are ignored on
/// purpose: in mountinfo they are usually overlay2 layer IDs, not container IDs.
pub fn extract_container_id(text: &str) -> Option<String> {
    const MARKERS: &[&str] = &["docker-", "/docker/", "containerd-", "/containers/"];
    for marker in MARKERS {
        let mut rest = text;
        while let Some(index) = rest.find(marker) {
            let after = &rest[index + marker.len()..];
            if let Some(id) = take_exact_hex(after, 64) {
                return Some(id);
            }
            rest = &rest[index + marker.len()..];
        }
    }
    None
}

/// Returns `len` leading hex digits when they are not part of a longer hex run.
fn take_exact_hex(text: &str, len: usize) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() < len || !bytes[..len].iter().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    if bytes.len() > len && bytes[len].is_ascii_hexdigit() {
        return None;
    }
    Some(text[..len].to_ascii_lowercase())
}

/// Returns whether two IDs name the same container.
///
/// A short ID of at least 12 hex digits may be a prefix of the full 64-digit ID.
pub fn same_container(left: &str, right: &str) -> bool {
    let (short, long) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    short.len() >= 12
        && long.len() <= 64
        && short.bytes().all(|byte| byte.is_ascii_hexdigit())
        && long.bytes().all(|byte| byte.is_ascii_hexdigit())
        && long.is_char_boundary(short.len())
        && long.as_bytes()[..short.len()].eq_ignore_ascii_case(short.as_bytes())
}

/// Returns at most the first 12 characters, for log output.
pub fn short_id(id: &str) -> &str {
    let end = id.len().min(12);
    if id.is_char_boundary(end) {
        &id[..end]
    } else {
        id
    }
}

/// Collapses control characters and limits the string to 200 characters.
pub fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(200)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn reads_docker_cgroup_and_mountinfo() {
        let cgroup = format!("0::/system.slice/docker-{ID}.scope");
        assert_eq!(extract_container_id(&cgroup).as_deref(), Some(ID));

        let layer = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let mount = format!(
            "1 0 0:36 / / rw - overlay overlay upperdir=/var/lib/docker/overlay2/{layer}/diff\n\
             2 1 8:1 /var/lib/docker/containers/{ID}/hostname /etc/hostname rw - ext4 /dev/sda1 rw"
        );
        assert_eq!(extract_container_id(&mount).as_deref(), Some(ID));

        let v1 = format!("12:memory:/docker/{ID}");
        assert_eq!(extract_container_id(&v1).as_deref(), Some(ID));
    }

    #[test]
    fn ignores_shorter_hex_runs() {
        assert_eq!(extract_container_id("id=0123456789ab"), None);
    }

    #[test]
    fn ignores_overlay_layer_ids() {
        let mount =
            format!("1 0 0:36 / / rw - overlay overlay workdir=/var/lib/docker/overlay2/{ID}/work");
        assert_eq!(extract_container_id(&mount), None);
    }

    #[test]
    fn short_and_full_ids_match() {
        assert!(same_container(&ID[..12], ID));
        assert!(same_container(ID, ID));
        assert!(!same_container("0123456789aa", ID));
        let other = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        assert!(!same_container(ID, other));
    }

    #[test]
    fn invalid_override_is_rejected() {
        assert_eq!(
            detect_container_id(Some("not-an-id")),
            Err(IdentityError::InvalidOverride)
        );
        assert_eq!(detect_container_id(Some(ID)).as_deref(), Ok(ID));
    }
}
