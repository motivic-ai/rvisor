//! Sanitization of host filesystem paths in startup failure diagnostics (#2576).
//!
//! Full raw error strings (including host journal, cache, and blob paths) are
//! always written to worker stderr for host operators. Before returning a
//! startup error over the wire in `SpawnReadyEvent` / `ReadyOutcome::Failed`,
//! host paths are redacted while preserving actionable non-path diagnostics.

use std::path::Path;

const REDACTED_PATH: &str = "<redacted>";

/// Redact configured host directory prefixes (`journal_dir`, `blob_dir`,
/// `cache_dir`, etc.) and any remaining absolute Unix filesystem paths from
/// `raw` while preserving actionable non-path diagnostic text.
pub(crate) fn sanitize_startup_error(raw: &str, host_prefixes: &[&Path]) -> String {
    let mut normalized_prefixes: Vec<String> = host_prefixes
        .iter()
        .filter_map(|p| {
            let s = p.to_str()?;
            let trimmed = s.trim_end_matches('/');
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        })
        .collect();
    // Match longest prefixes first so nested paths are consumed as one token.
    normalized_prefixes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    normalized_prefixes.dedup();

    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &raw[i..];

        // 1. Check explicit host prefixes (even if a relative prefix is passed in tests).
        if let Some(prefix_len) = matching_prefix_len(rest, &normalized_prefixes) {
            let token_end = scan_path_token_end(bytes, i + prefix_len);
            out.push_str(REDACTED_PATH);
            i = token_end;
            continue;
        }

        // 2. Check for any remaining absolute Unix filesystem path (`/foo` or `/foo/bar`).
        if bytes[i] == b'/' && is_abs_path_start(bytes, i) {
            let token_end = scan_path_token_end(bytes, i + 1);
            out.push_str(REDACTED_PATH);
            i = token_end;
            continue;
        }

        let ch = rest.chars().next().expect("i < bytes.len()");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn matching_prefix_len(rest: &str, prefixes: &[String]) -> Option<usize> {
    for prefix in prefixes {
        if let Some(after) = rest.strip_prefix(prefix.as_str()) {
            let boundary_ok = match after.as_bytes().first().copied() {
                None => true,
                Some(b'/') => true,
                Some(b) => b.is_ascii_whitespace() || is_path_delimiter(b),
            };
            if boundary_ok {
                return Some(prefix.len());
            }
        }
    }
    None
}

fn is_abs_path_start(bytes: &[u8], slash_idx: usize) -> bool {
    let prev_ok = if slash_idx == 0 {
        true
    } else {
        let prev = bytes[slash_idx - 1];
        prev.is_ascii_whitespace()
            || matches!(prev, b'\'' | b'"' | b'`' | b'(' | b'[' | b'{' | b'=' | b'<')
    };
    if !prev_ok {
        return false;
    }
    match bytes.get(slash_idx + 1).copied() {
        Some(next) => next.is_ascii_alphanumeric() || matches!(next, b'_' | b'.' | b'-'),
        None => false,
    }
}

fn is_path_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'\'' | b'"' | b'`' | b',' | b';' | b')' | b']' | b'}' | b'>' | b':'
    )
}

fn scan_path_token_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            break;
        }
        if matches!(
            b,
            b'\'' | b'"' | b'`' | b',' | b';' | b')' | b']' | b'}' | b'>'
        ) {
            break;
        }
        if b == b':' && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) {
            break;
        }
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::sanitize_startup_error;

    #[test]
    fn scrubs_journal_blob_and_cache_dir_paths_while_keeping_diagnostics() {
        let journal_dir = Path::new("/var/lib/rvisor/worker/journal");
        let blob_dir = Path::new("/var/lib/rvisor/blobs");
        let cache_dir = Path::new("/var/cache/rvisor/vivid");
        let prefixes = [journal_dir, blob_dir, cache_dir];

        let journal_err =
            "failed to create job directory /var/lib/rvisor/worker/journal/job-1-42: File exists";
        let sanitized = sanitize_startup_error(journal_err, &prefixes);
        assert_eq!(
            sanitized,
            "failed to create job directory <redacted>: File exists"
        );
        assert!(!sanitized.contains("/var/lib/rvisor"));

        let cache_err = "hard link /var/cache/rvisor/vivid/abc123.erofs to /var/lib/rvisor/worker/journal/job-1-42/lower.erofs: Permission denied";
        let sanitized = sanitize_startup_error(cache_err, &prefixes);
        assert_eq!(
            sanitized,
            "hard link <redacted> to <redacted>: Permission denied"
        );
        assert!(!sanitized.contains("vivid"));
        assert!(!sanitized.contains("journal"));

        let blob_err = "failed to open /var/lib/rvisor/blobs/i/deadbeef: No such file or directory";
        let sanitized = sanitize_startup_error(blob_err, &prefixes);
        assert_eq!(
            sanitized,
            "failed to open <redacted>: No such file or directory"
        );
        assert!(!sanitized.contains("blobs"));
    }

    #[test]
    fn scrubs_other_absolute_host_paths_including_quoted_warden_bin() {
        let raw =
            "failed to spawn warden `/usr/local/bin/rvisor-warden`: No such file or directory";
        let sanitized = sanitize_startup_error(raw, &[]);
        assert_eq!(
            sanitized,
            "failed to spawn warden `<redacted>`: No such file or directory"
        );

        let sock_err =
            "timed out connecting to warden socket /tmp/rvisor-123/s-1-2.sock: Connection refused";
        let sanitized = sanitize_startup_error(sock_err, &[]);
        assert_eq!(
            sanitized,
            "timed out connecting to warden socket <redacted>: Connection refused"
        );
    }

    #[test]
    fn preserves_actionable_non_path_messages_and_relative_blob_keys() {
        let cases = [
            "spec blob i/0123456789abcdef not found in blob store",
            "cold-boot spec sets net_policy, but this worker has no network switch (--net)",
            "invalid network policy: bad CIDR",
            "warden exited before ready (Failed)",
            "warden did not become ready before the create deadline",
            "start refused",
            "worker self-fenced before warden launch",
            "failed to fetch http://127.0.0.1:8080/blob: connection reset",
        ];
        for msg in cases {
            assert_eq!(sanitize_startup_error(msg, &[]), msg);
        }
    }
}
