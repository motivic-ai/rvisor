//! Shared environment-variable parsing helpers for platform configuration knobs.
//!
//! Centralizes validation for `RVISOR_SYSTRAP_STUB_POOL`, `RVISOR_SYSTRAP_PATCH`,
//! and `RVISOR_PTRACE_STUB_POOL` so boolean flags and bounded capacities behave
//! identically across backends and architectures.

/// Parse a boolean environment-variable value (`0`/`1`, `true`/`false`, `yes`/`no`,
/// `on`/`off`, ASCII case-insensitive, ignoring leading/trailing whitespace).
///
/// Returns `None` for empty or unrecognized values.
pub(crate) fn parse_bool_flag(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed == "1"
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("on")
    {
        Some(true)
    } else if trimmed == "0"
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("off")
    {
        Some(false)
    } else {
        None
    }
}

/// Parse a non-negative integer capacity, ignoring surrounding whitespace and
/// clamping valid values at `max`.
///
/// Returns `None` for empty, negative, non-numeric, or overflowing values.
pub(crate) fn parse_capped_usize(raw: &str, max: usize) -> Option<usize> {
    raw.trim().parse::<usize>().ok().map(|n| n.min(max))
}

/// Read and validate a boolean environment variable using [`parse_bool_flag`].
///
/// Unset, non-UTF-8, or unrecognized values return `None` so callers fall back to
/// their default.
pub(crate) fn env_bool_flag(name: &str) -> Option<bool> {
    std::env::var(name).ok().and_then(|v| parse_bool_flag(&v))
}

/// Read and validate a bounded `usize` environment variable using [`parse_capped_usize`].
///
/// Unset, non-UTF-8, or invalid values return `None` so callers fall back to
/// their default.
pub(crate) fn env_capped_usize(name: &str, max: usize) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|v| parse_capped_usize(&v, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bool_flag_accepts_canonical_spellings() {
        for raw in [
            "1", "true", "TRUE", "True", "yes", "YES", "on", "ON", " 1 ", "\ttrue\n",
        ] {
            assert_eq!(parse_bool_flag(raw), Some(true), "raw={raw:?}");
        }
        for raw in [
            "0", "false", "FALSE", "False", "no", "NO", "off", "OFF", " 0 ", "\toff\n",
        ] {
            assert_eq!(parse_bool_flag(raw), Some(false), "raw={raw:?}");
        }
    }

    #[test]
    fn parse_bool_flag_rejects_invalid_values() {
        for raw in [
            "", "   ", "2", "-1", "enabled", "disabled", "y", "n", "t", "f",
        ] {
            assert_eq!(parse_bool_flag(raw), None, "raw={raw:?}");
        }
    }

    #[test]
    fn parse_capped_usize_parses_clamps_and_rejects_invalid() {
        assert_eq!(parse_capped_usize("0", 8), Some(0));
        assert_eq!(parse_capped_usize(" 4 ", 8), Some(4));
        assert_eq!(parse_capped_usize("8", 8), Some(8));
        assert_eq!(parse_capped_usize("99", 8), Some(8));
        assert_eq!(parse_capped_usize("0", 0), Some(0));
        assert_eq!(parse_capped_usize("5", 0), Some(0));

        for raw in ["", "  ", "-1", "abc", "1.5", "99999999999999999999999999"] {
            assert_eq!(parse_capped_usize(raw, 8), None, "raw={raw:?}");
        }
    }
}
