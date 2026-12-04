//! Placeholder-to-secret substitution for HTTP headers and opt-in request bodies.

use std::fmt;

use http::header::{self, HeaderMap, HeaderValue};

use super::types::{EgressSecretRule, PLACEHOLDER_PREFIX};

/// Error returned when a substituted header value cannot be represented as a valid
/// HTTP header value (for example, if a secret value contains `\r` or `\n`).
///
/// Never includes the secret value or substituted header bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SubstitutionError {
    /// Substituted bytes for `header_name` failed `HeaderValue::from_bytes`.
    InvalidHeaderValue { header_name: String },
}

impl fmt::Display for SubstitutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHeaderValue { header_name } => {
                write!(
                    f,
                    "substituted value for header {header_name:?} is not a valid HTTP header value"
                )
            }
        }
    }
}

impl std::error::Error for SubstitutionError {}

/// Substitute secret placeholders in `headers` for all rules with `rule.scope.headers == true`.
///
/// Skips `Host`, `Proxy-Authorization`, and `Proxy-Connection`. Returns the total number
/// of placeholder replacements performed, or [`SubstitutionError::InvalidHeaderValue`]
/// (failing closed without leaking any secret bytes) if a substituted value contains
/// invalid HTTP header bytes.
pub fn substitute_headers(
    headers: &mut HeaderMap,
    rules: &[EgressSecretRule],
) -> Result<usize, SubstitutionError> {
    let header_rules: Vec<&EgressSecretRule> = rules.iter().filter(|r| r.scope.headers).collect();
    if header_rules.is_empty() {
        return Ok(0);
    }

    let prefix = PLACEHOLDER_PREFIX.as_bytes();
    let mut total = 0usize;

    for (name, value) in headers.iter_mut() {
        if *name == header::HOST
            || *name == header::PROXY_AUTHORIZATION
            || name.as_str() == "proxy-connection"
        {
            continue;
        }
        let raw = value.as_bytes();
        if !contains_subslice(raw, prefix) {
            continue;
        }
        let (replaced, count) = replace_placeholders(raw, &header_rules);
        if count > 0 {
            let new_val = HeaderValue::from_bytes(&replaced).map_err(|_| {
                SubstitutionError::InvalidHeaderValue {
                    header_name: name.as_str().to_owned(),
                }
            })?;
            *value = new_val;
            total += count;
        }
    }

    Ok(total)
}

/// Substitute secret placeholders in `body` for all rules with `rule.scope.body == true`.
///
/// Returns `(output_bytes, replacement_count)`. Performs a single left-to-right pass so
/// substituted secret values are never re-scanned as placeholders.
pub fn substitute_body(body: &[u8], rules: &[EgressSecretRule]) -> (Vec<u8>, usize) {
    let body_rules: Vec<&EgressSecretRule> = rules.iter().filter(|r| r.scope.body).collect();
    if body_rules.is_empty() || !contains_subslice(body, PLACEHOLDER_PREFIX.as_bytes()) {
        return (body.to_vec(), 0);
    }
    replace_placeholders(body, &body_rules)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let mut pos = 0usize;
    while pos + needle.len() <= haystack.len() {
        let Some(rel) = haystack[pos..].iter().position(|&b| b == first) else {
            return false;
        };
        let idx = pos + rel;
        if haystack[idx..].starts_with(needle) {
            return true;
        }
        pos = idx + 1;
    }
    false
}

fn replace_placeholders(input: &[u8], rules: &[&EgressSecretRule]) -> (Vec<u8>, usize) {
    let prefix = PLACEHOLDER_PREFIX.as_bytes();
    if rules.is_empty() || input.len() < prefix.len() {
        return (input.to_vec(), 0);
    }

    let first = prefix[0];
    let mut out = Vec::with_capacity(input.len());
    let mut replacements = 0usize;
    let mut cursor = 0usize;
    let mut scan = 0usize;

    while scan + prefix.len() <= input.len() {
        let Some(rel) = input[scan..].iter().position(|&b| b == first) else {
            break;
        };
        let pos = scan + rel;
        if input[pos..].starts_with(prefix)
            && let Some(rule) = rules
                .iter()
                .find(|r| input[pos..].starts_with(r.placeholder.as_bytes()))
        {
            out.extend_from_slice(&input[cursor..pos]);
            out.extend_from_slice(rule.value.as_bytes());
            let next = pos + rule.placeholder.len();
            cursor = next;
            scan = next;
            replacements += 1;
            continue;
        }
        scan = pos + 1;
    }

    out.extend_from_slice(&input[cursor..]);
    (out, replacements)
}

#[cfg(test)]
#[path = "substitute_test.rs"]
mod tests;
