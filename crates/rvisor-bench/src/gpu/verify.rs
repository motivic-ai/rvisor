use super::*;

/// Verify `nvidia-smi` output for correctness and (in sandbox mode) virtual GPU isolation.
///
/// Accepts either CSV output (`nvidia-smi --query-gpu=uuid,pci.bus_id --format=csv,noheader`
/// or `--query-gpu=index,name,uuid,pci.bus_id --format=csv,noheader`) or `nvidia-smi -L`
/// output (`GPU 0: ... (UUID: GPU-...)`).
///
/// Fail-closed: if `forbidden_host_uuid` is supplied and appears anywhere in `stdout`
/// (case-insensitive), returns `Err`.
pub fn verify_nvidia_smi_output(
    stdout: &str,
    expected_guest_uuid: Option<&str>,
    forbidden_host_uuid: Option<&str>,
    expect_single_gpu: bool,
) -> Result<(), String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return Err("nvidia-smi produced empty output".to_owned());
    }

    let lower_all = stdout.to_ascii_lowercase();
    if let Some(host_uuid) = forbidden_host_uuid {
        let host_uuid = host_uuid.trim();
        if !host_uuid.is_empty() && lower_all.contains(&host_uuid.to_ascii_lowercase()) {
            return Err(format!(
                "host GPU UUID leaked into nvidia-smi output: {host_uuid}"
            ));
        }
    }

    let gpu_lines: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| line.to_ascii_uppercase().contains("GPU-"))
        .collect();

    if gpu_lines.is_empty() {
        return Err(format!(
            "nvidia-smi output contained no GPU UUID line (got {} line(s))",
            lines.len()
        ));
    }

    if expect_single_gpu && gpu_lines.len() != 1 {
        return Err(format!(
            "expected exactly 1 GPU line in nvidia-smi output, got {}",
            gpu_lines.len()
        ));
    }

    if let Some(expected) = expected_guest_uuid {
        let expected = expected.trim();
        if !expected.is_empty() {
            let expected_lower = expected.to_ascii_lowercase();
            let found = gpu_lines
                .iter()
                .any(|l| l.to_ascii_lowercase().contains(&expected_lower));
            if !found {
                return Err(format!(
                    "expected virtual GPU UUID `{expected}` not found in nvidia-smi output"
                ));
            }
        }
    }

    Ok(())
}

/// Verify `cuda_plain` or `cuda_uvm` probe output.
///
/// Accepts lines reporting `mismatches=0` (and rejects any non-zero `mismatches=<n>` or
/// any `FAIL` line). Also accepts explicit `PASS` lines when no `mismatches=` token is present.
pub fn verify_cuda_probe_output(stdout: &str) -> Result<(), String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return Err("CUDA probe produced empty output".to_owned());
    }

    for line in &lines {
        if has_token(line, "FAIL") {
            return Err(format!("CUDA probe failed: {line}"));
        }
    }

    let mut saw_mismatches = false;
    for line in &lines {
        if let Some(val) = extract_kv_u64(line, "mismatches=") {
            saw_mismatches = true;
            if val != 0 {
                return Err(format!("CUDA probe reported mismatches={val}: {line}"));
            }
        }
    }
    if saw_mismatches {
        return Ok(());
    }

    if lines
        .iter()
        .any(|l| has_token(l, "PASS") || l.contains(": OK"))
    {
        return Ok(());
    }

    Err(format!(
        "CUDA probe output missing `mismatches=0` or `PASS` marker: {}",
        lines.last().copied().unwrap_or("")
    ))
}

/// Verify `torch_work.py` output.
///
/// Matches `crates/rvisor-warden-gpu/tools/native_gpu_probe/torch_work.py` (`torch_work: OK ...`
/// or `torch_work: FAIL ...`) as well as generic `mismatches=0` / `PASS` / `ok=1` markers.
pub fn verify_torch_output(stdout: &str) -> Result<(), String> {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return Err("torch workload produced empty output".to_owned());
    }

    for line in &lines {
        if has_token(line, "FAIL") {
            return Err(format!("torch workload failed: {line}"));
        }
    }

    let mut saw_mismatches = false;
    for line in &lines {
        if let Some(val) = extract_kv_u64(line, "mismatches=") {
            saw_mismatches = true;
            if val != 0 {
                return Err(format!("torch workload reported mismatches={val}: {line}"));
            }
        }
    }
    if saw_mismatches {
        return Ok(());
    }

    for line in &lines {
        if line.starts_with("torch_work: OK")
            || has_token(line, "PASS")
            || extract_kv_u64(line, "ok=") == Some(1)
        {
            return Ok(());
        }
    }

    Err(format!(
        "torch workload output missing `torch_work: OK`, `PASS`, `ok=1`, or `mismatches=0`: {}",
        lines.last().copied().unwrap_or("")
    ))
}

pub fn verify_ckpt_cycle_output(stdout: &str) -> Result<(), String> {
    let mut last_line: Option<&str> = None;
    let mut explicit_fail: Option<&str> = None;
    let mut first_err: Option<String> = None;
    let mut ok_line: Option<&str> = None;

    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        last_line = Some(line);
        if line.starts_with("ckpt_cycle: FAIL") {
            explicit_fail = Some(line);
        } else if first_err.is_none() && has_token(line, "FAIL") {
            first_err = Some(format!("ckpt_cycle failed: {line}"));
        } else if first_err.is_none()
            && let Some(val) = extract_kv_u64(line, "mismatches=")
            && val != 0
        {
            first_err = Some(format!("ckpt_cycle reported mismatches={val}: {line}"));
        }
        if line.starts_with("ckpt_cycle: OK ") {
            ok_line = Some(line);
        }
    }

    let Some(last_line) = last_line else {
        return Err("ckpt_cycle produced empty output".to_owned());
    };
    if let Some(fail_line) = explicit_fail {
        return Err(fail_line.to_owned());
    }
    if let Some(err) = first_err {
        return Err(err);
    }

    let Some(ok_line) = ok_line else {
        return Err(format!(
            "ckpt_cycle output missing `ckpt_cycle: OK` line: {last_line}"
        ));
    };

    let Some(quiesce_ms) = extract_kv_f64(ok_line, "quiesce_ms=") else {
        return Err(format!("ckpt_cycle OK line missing quiesce_ms: {ok_line}"));
    };
    let Some(resume_ms) = extract_kv_f64(ok_line, "resume_ms=") else {
        return Err(format!("ckpt_cycle OK line missing resume_ms: {ok_line}"));
    };
    if quiesce_ms < 0.0 || resume_ms < 0.0 {
        return Err(format!("ckpt_cycle OK line has negative timing: {ok_line}"));
    }
    match extract_unique_kv_u64(ok_line, "mismatches=") {
        Ok(Some(0)) => Ok(()),
        Ok(Some(n)) => Err(format!("ckpt_cycle reported mismatches={n}: {ok_line}")),
        Ok(None) => Err(format!(
            "ckpt_cycle OK line missing mismatches=0: {ok_line}"
        )),
        Err(e) => Err(format!("ckpt_cycle OK line invalid: {e}")),
    }
}

pub(super) fn extract_ckpt_cycle_fail_line(stdout: &str) -> Option<&str> {
    stdout
        .lines()
        .map(str::trim)
        .rev()
        .find(|l| l.starts_with("ckpt_cycle: FAIL"))
}

/// Parse total device-ioctl time in milliseconds from `NVTRACE_STATS` / `RVISOR_NV_STATS`
/// summary lines or inline telemetry.
///
/// Matches `nvtrace.c` and `native_gpu_scoreboard.sh`:
/// `nvstat 1 pid=1234 mode=native ioctls=413 ioctl_ns=100500000 samples=413 dropped=0`
/// Sums `ioctl_ns=` across all `nvstat` lines (in case multiple processes wrote stats),
/// or falls back to standalone `device_ioctl_ms=`, `ioctl_ms=`, `ioctl_us=`, or `ioctl_ns=`.
pub fn parse_device_ioctl_ms(stderr_and_stdout: &str) -> Option<f64> {
    let mut nvstat_ns: u64 = 0;
    let mut saw_nvstat = false;

    for line in stderr_and_stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("nvstat ")
            && let Some(ns) = extract_kv_u64(trimmed, "ioctl_ns=")
        {
            nvstat_ns = nvstat_ns.saturating_add(ns);
            saw_nvstat = true;
        }
    }
    if saw_nvstat {
        return Some(nvstat_ns as f64 / 1_000_000.0);
    }

    // Fallback for single-line summary formats (e.g. `device_ioctl_ms=12.34`, `ioctl_us=12340`).
    for line in stderr_and_stdout.lines() {
        let trimmed = line.trim();
        if let Some(ms) = extract_kv_f64(trimmed, "device_ioctl_ms=") {
            return Some(ms);
        }
        if let Some(ms) = extract_kv_f64(trimmed, "ioctl_ms=") {
            return Some(ms);
        }
        if let Some(us) = extract_kv_f64(trimmed, "ioctl_us=") {
            return Some(us / 1_000.0);
        }
        if let Some(ns) = extract_kv_u64(trimmed, "ioctl_ns=") {
            return Some(ns as f64 / 1_000_000.0);
        }
    }

    None
}

pub(super) fn has_token(line: &str, token: &str) -> bool {
    line.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|t| t == token)
}

pub(super) fn extract_kv_u64(line: &str, key: &str) -> Option<u64> {
    for tok in line.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(key) {
            let digits = rest.trim_end_matches(|c: char| !c.is_ascii_digit());
            if !digits.is_empty()
                && let Ok(v) = digits.parse::<u64>()
            {
                return Some(v);
            }
        }
    }
    None
}

pub(super) fn extract_unique_kv_u64(line: &str, key: &str) -> Result<Option<u64>, String> {
    let mut found = None;
    for tok in line.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(key) {
            if found.is_some() {
                return Err(format!("duplicate `{key}` token in `{line}`"));
            }
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid `{key}` token `{tok}` in `{line}`"));
            }
            let v = rest
                .parse::<u64>()
                .map_err(|e| format!("invalid `{key}` token `{tok}` in `{line}`: {e}"))?;
            found = Some(v);
        }
    }
    Ok(found)
}

pub(super) fn extract_kv_f64(line: &str, key: &str) -> Option<f64> {
    for tok in line.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(key) {
            let num = rest
                .trim_end_matches(|c: char| !matches!(c, '0'..='9' | '.' | '-' | '+' | 'e' | 'E'));
            if !num.is_empty()
                && let Ok(v) = num.parse::<f64>()
                && v.is_finite()
            {
                return Some(v);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Runner: self-test & live host
// ---------------------------------------------------------------------------
