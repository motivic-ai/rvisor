use std::time::Duration;

use super::args::CliExit;

/// Parse a human-readable duration such as `500ms`, `30s`, `5m`, `1h`, or `1.5s`.
///
/// Rejects empty strings, zero/negative values, NaN/infinite values, and bare unitless numbers.
pub(crate) fn parse_duration(raw: &str, flag: &str) -> Result<Duration, CliExit> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliExit::usage(format!(
            "invalid value for {flag}: empty duration (expected e.g. 500ms, 30s, 5m, 1h)"
        )));
    }
    let (num_str, mult_ms): (&str, f64) = if let Some(s) = trimmed.strip_suffix("ms") {
        (s, 1.0)
    } else if let Some(s) = trimmed.strip_suffix('s') {
        (s, 1_000.0)
    } else if let Some(s) = trimmed.strip_suffix('m') {
        (s, 60_000.0)
    } else if let Some(s) = trimmed.strip_suffix('h') {
        (s, 3_600_000.0)
    } else {
        return Err(CliExit::usage(format!(
            "invalid duration `{raw}` for {flag}: expected suffix `ms`, `s`, `m`, or `h` (e.g. 500ms, 30s, 5m, 1h)"
        )));
    };
    let val: f64 = num_str.trim().parse().map_err(|_| {
        CliExit::usage(format!(
            "invalid duration `{raw}` for {flag}: expected a positive number with unit `ms`, `s`, `m`, or `h`"
        ))
    })?;
    if !val.is_finite() || val <= 0.0 {
        return Err(CliExit::usage(format!(
            "invalid duration `{raw}` for {flag}: must be > 0"
        )));
    }
    let ms = (val * mult_ms).round();
    if !ms.is_finite() || ms < 1.0 || ms > u64::MAX as f64 {
        return Err(CliExit::usage(format!(
            "invalid duration `{raw}` for {flag}: out of range"
        )));
    }
    Ok(Duration::from_millis(ms as u64))
}

/// Parse a human-readable duration into milliseconds (`>= 1`).
pub(crate) fn parse_duration_ms(raw: &str, flag: &str) -> Result<u64, CliExit> {
    let dur = parse_duration(raw, flag)?;
    u64::try_from(dur.as_millis())
        .map_err(|_| CliExit::usage(format!("duration `{raw}` for {flag} is too large")))
}

/// Parse a CPU specification into millicores (`cpu_millis`):
/// - `"250m"` -> `250`
/// - `"0.5"` -> `500`
/// - `"2"` -> `2000`
pub(crate) fn parse_cpu_millis(raw: &str, flag: &str) -> Result<u32, CliExit> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliExit::usage(format!(
            "invalid value for {flag}: expected cores (e.g. 0.5, 2) or millicores (e.g. 250m)"
        )));
    }
    if let Some(m) = trimmed.strip_suffix('m') {
        let millis: u32 = m.trim().parse().map_err(|_| {
            CliExit::usage(format!(
                "invalid value `{raw}` for {flag}: expected positive millicores like `250m`"
            ))
        })?;
        if millis == 0 {
            return Err(CliExit::usage(format!("{flag} must be > 0")));
        }
        return Ok(millis);
    }
    let cores: f64 = trimmed.parse().map_err(|_| {
        CliExit::usage(format!(
            "invalid value `{raw}` for {flag}: expected cores (e.g. 0.5, 2) or millicores (e.g. 250m)"
        ))
    })?;
    if !cores.is_finite() || cores <= 0.0 {
        return Err(CliExit::usage(format!("{flag} must be > 0")));
    }
    let millis = (cores * 1_000.0).round();
    if !millis.is_finite() || millis < 1.0 || millis > f64::from(u32::MAX) {
        return Err(CliExit::usage(format!(
            "invalid value `{raw}` for {flag}: out of range"
        )));
    }
    Ok(millis as u32)
}

/// Parse a memory or disk size into MiB:
/// - `"256Mi"` / `"256M"` / `"256m"` / `"256"` -> `256`
/// - `"1Gi"` / `"1G"` / `"1g"` -> `1024`
/// - `"1.5Gi"` -> `1536`
pub(crate) fn parse_size_mib(raw: &str, flag: &str) -> Result<u32, CliExit> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliExit::usage(format!(
            "invalid value for {flag}: expected size like 256Mi, 1Gi, or 512M"
        )));
    }
    let lower = trimmed.to_ascii_lowercase();
    let (num_str, mult_mib): (&str, f64) = if let Some(s) = lower.strip_suffix("gib") {
        (s, 1024.0)
    } else if let Some(s) = lower.strip_suffix("gi") {
        (s, 1024.0)
    } else if let Some(s) = lower.strip_suffix("gb") {
        (s, 1024.0)
    } else if let Some(s) = lower.strip_suffix('g') {
        (s, 1024.0)
    } else if let Some(s) = lower.strip_suffix("mib") {
        (s, 1.0)
    } else if let Some(s) = lower.strip_suffix("mi") {
        (s, 1.0)
    } else if let Some(s) = lower.strip_suffix("mb") {
        (s, 1.0)
    } else if let Some(s) = lower.strip_suffix('m') {
        (s, 1.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let val: f64 = num_str.trim().parse().map_err(|_| {
        CliExit::usage(format!(
            "invalid value `{raw}` for {flag}: expected size like 256Mi, 1Gi, or 512M"
        ))
    })?;
    if !val.is_finite() || val <= 0.0 {
        return Err(CliExit::usage(format!("{flag} must be > 0")));
    }
    let mib = (val * mult_mib).round();
    if !mib.is_finite() || mib < 1.0 || mib > f64::from(u32::MAX) {
        return Err(CliExit::usage(format!(
            "invalid value `{raw}` for {flag}: out of range"
        )));
    }
    Ok(mib as u32)
}
