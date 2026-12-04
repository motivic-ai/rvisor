use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use super::aliases::DirectoryError;

const MAX_DNS_LABEL_LEN: usize = 63;
const MAX_DNS_NAME_LEN: usize = 253;

/// Normalize and validate a single ASCII DNS label (`1..=63` bytes, `[a-z0-9-]`, no leading/trailing `-`).
pub fn normalize_dns_label(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("label must not be empty".to_owned());
    }
    if trimmed.len() > MAX_DNS_LABEL_LEN {
        return Err(format!(
            "label `{trimmed}` exceeds maximum {MAX_DNS_LABEL_LEN} ASCII bytes"
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return Err(format!("label `{trimmed}` must not start or end with `-`"));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(format!("label `{trimmed}` contains invalid DNS characters"));
    }
    Ok(lower)
}

/// Normalize and validate a lowercase ASCII SNI hostname (strips optional single trailing root `.`).
pub fn normalize_hostname(raw: &str) -> Result<String, DirectoryError> {
    let trimmed = raw.trim();
    let without_root = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if without_root.is_empty() || without_root.len() > MAX_DNS_NAME_LEN {
        return Err(DirectoryError::InvalidHostname(format!(
            "hostname `{raw}` length must be in 1..={MAX_DNS_NAME_LEN}"
        )));
    }
    // Reject any embedded whitespace BEFORE splitting on `.` (Minor 2).
    if without_root.chars().any(char::is_whitespace) {
        return Err(DirectoryError::InvalidHostname(format!(
            "hostname `{raw}` must not contain internal whitespace"
        )));
    }
    if without_root.starts_with('.') || without_root.ends_with('.') || without_root.contains("..") {
        return Err(DirectoryError::InvalidHostname(format!(
            "hostname `{raw}` has empty DNS label"
        )));
    }
    let mut normalized_labels = Vec::new();
    for label in without_root.split('.') {
        let norm = normalize_dns_label(label)
            .map_err(|msg| DirectoryError::InvalidHostname(format!("in `{raw}`: {msg}")))?;
        normalized_labels.push(norm);
    }
    Ok(normalized_labels.join("."))
}

pub(super) fn is_under_domain(host: &str, domain: &str) -> bool {
    if host.len() <= domain.len() + 1 {
        return false;
    }
    host.ends_with(domain) && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
}

pub(super) fn is_reserved_control_domain(host: &str, reserved_domains: &BTreeSet<String>) -> bool {
    if reserved_domains.contains(host) {
        return true;
    }
    for reserved in reserved_domains {
        if is_under_domain(host, reserved) {
            return true;
        }
    }
    false
}

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}
