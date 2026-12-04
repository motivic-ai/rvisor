use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt;
use std::path::Path;

/// One line (`some` or `full`) of Linux PSI (`memory.pressure` / `cpu.pressure`) telemetry.
///
/// Averages are represented in integer basis points (`12.34` -> `1234`) to eliminate
/// floating-point representation ambiguity.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PsiLine {
    pub avg10_bps: u32,
    pub avg60_bps: u32,
    pub avg300_bps: u32,
    pub total_us: u64,
}

/// Parsed Linux PSI (`memory.pressure` / `cpu.pressure`) metrics.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PsiMetrics {
    pub some: PsiLine,
    pub full: Option<PsiLine>,
}

/// Point-in-time memory, CPU time, and PSI stall telemetry read from a cgroup v2 directory.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CgroupTelemetrySample {
    pub current_memory_bytes: Option<u64>,
    /// Lifetime memory high-water mark from a fresh open of `memory.peak`.
    ///
    /// On Linux 6.12+ a write to `memory.peak` resets the watermark only for
    /// subsequent reads through that same file descriptor; a fresh open always
    /// reads the cgroup's lifetime peak. Use [`CgroupSeriesFds`] for per-interval peaks.
    pub lifetime_peak_bytes: Option<u64>,
    pub cpu_usage_usec: Option<u64>,
    pub memory_psi: Option<PsiMetrics>,
    pub cpu_psi: Option<PsiMetrics>,
}

/// Memory and CPU time sample read through held cgroup v2 file descriptors.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CgroupSeriesSample {
    pub current_memory_bytes: Option<u64>,
    /// Peak memory since the previous sample on this descriptor, or `None` when
    /// `memory.peak` could not be opened read-write (older kernels or missing file).
    pub interval_peak_bytes: Option<u64>,
    pub cpu_usage_usec: Option<u64>,
}

/// Held cgroup v2 descriptors for sampling one live attempt's series without
/// per-sample path resolution or open/close syscalls.
///
/// Holds `memory.current` (read-only), `cpu.stat` (read-only), and optionally
/// `memory.peak` (read-write, so Linux 6.12+ `"1"` writes reset the watermark
/// for subsequent reads through this descriptor). When either `memory.current`
/// or `cpu.stat` cannot be opened, [`Self::open`] returns `None` and holds no
/// descriptors. When only `memory.peak` cannot be opened read-write,
/// `memory_peak` is `None` and the attempt has no kernel interval peak.
#[derive(Debug)]
pub struct CgroupSeriesFds {
    memory_current: File,
    memory_peak: Option<File>,
    cpu_stat: File,
}

/// Stack buffer size for reading `memory.current`, `memory.peak`, and `cpu.stat`
/// in a single `pread` syscall.
pub const SERIES_READ_BUF_LEN: usize = 1024;

impl CgroupSeriesFds {
    /// Open per-attempt series descriptors inside `cgroup_dir`.
    ///
    /// Returns `None` (holding no descriptors) if either `memory.current` or
    /// `cpu.stat` cannot be opened. A missing or read-only `memory.peak` alone
    /// succeeds with [`Self::has_exact_peak`] returning `false`.
    pub fn open(cgroup_dir: &Path) -> Option<Self> {
        let memory_current = File::open(cgroup_dir.join("memory.current")).ok()?;
        let cpu_stat = File::open(cgroup_dir.join("cpu.stat")).ok()?;
        let memory_peak = OpenOptions::new()
            .read(true)
            .write(true)
            .open(cgroup_dir.join("memory.peak"))
            .ok();
        Some(Self {
            memory_current,
            memory_peak,
            cpu_stat,
        })
    }

    /// Returns `true` when `memory.peak` is open read-write for exact kernel
    /// interval peaks.
    pub fn has_exact_peak(&self) -> bool {
        self.memory_peak.is_some()
    }

    /// Number of currently open descriptors held (2 or 3).
    pub fn open_fd_count(&self) -> usize {
        2 + usize::from(self.memory_peak.is_some())
    }

    /// Sample `memory.current`, `memory.peak`, and `cpu.stat` at offset 0 into a
    /// stack buffer.
    ///
    /// When `reset_peak` is `true` and `memory.peak` is held, writes `"1"`
    /// through the same descriptor after reading so subsequent reads observe
    /// only the peak since this sample.
    pub fn sample_with_buf(
        &self,
        reset_peak: bool,
        buf: &mut [u8; SERIES_READ_BUF_LEN],
    ) -> CgroupSeriesSample {
        let current_memory_bytes = read_u64_at_zero(&self.memory_current, buf);
        let interval_peak_bytes = self.memory_peak.as_ref().and_then(|f| {
            let peak = read_u64_at_zero(f, buf)?;
            if reset_peak
                && let Err(err) = write_all_at_zero(f, b"1")
                && matches!(
                    err.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::InvalidInput
                )
            {
                return None;
            }
            Some(peak)
        });
        let cpu_usage_usec = read_cpu_stat_at_zero(&self.cpu_stat, buf);
        CgroupSeriesSample {
            current_memory_bytes,
            interval_peak_bytes,
            cpu_usage_usec,
        }
    }

    /// Convenience wrapper around [`Self::sample_with_buf`] using a local stack buffer.
    pub fn sample(&self, reset_peak: bool) -> CgroupSeriesSample {
        let mut buf = [0u8; SERIES_READ_BUF_LEN];
        self.sample_with_buf(reset_peak, &mut buf)
    }
}

fn read_at_zero(file: &File, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match file.read_at(buf, 0) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn write_all_at_zero(file: &File, data: &[u8]) -> io::Result<()> {
    let mut offset = 0usize;
    while offset < data.len() {
        match file.write_at(&data[offset..], offset as u64) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "zero-length write to cgroup file",
                ));
            }
            Ok(n) => offset += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn read_u64_at_zero(file: &File, buf: &mut [u8; SERIES_READ_BUF_LEN]) -> Option<u64> {
    let n = read_at_zero(file, &mut buf[..64]).ok()?;
    let raw = std::str::from_utf8(&buf[..n]).ok()?;
    raw.trim().parse::<u64>().ok()
}

fn read_cpu_stat_at_zero(file: &File, buf: &mut [u8; SERIES_READ_BUF_LEN]) -> Option<u64> {
    let n = read_at_zero(file, buf).ok()?;
    let raw = std::str::from_utf8(&buf[..n]).ok()?;
    parse_cpu_stat_usage_usec(raw).ok().flatten()
}

fn parse_percent_to_bps(raw: &str) -> io::Result<u32> {
    let invalid = || {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid PSI percentage `{raw}`"),
        )
    };
    if raw.is_empty() {
        return Err(invalid());
    }
    let (whole_str, frac_bps) = match raw.split_once('.') {
        Some((w, f)) => {
            if w.is_empty()
                || f.is_empty()
                || f.len() > 2
                || !w.bytes().all(|b| b.is_ascii_digit())
                || !f.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(invalid());
            }
            let f_val = f.parse::<u32>().map_err(|_| invalid())?;
            let scaled = if f.len() == 1 { f_val * 10 } else { f_val };
            (w, scaled)
        }
        None => {
            if !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            (raw, 0)
        }
    };
    let whole = whole_str.parse::<u32>().map_err(|_| invalid())?;
    whole
        .checked_mul(100)
        .and_then(|v| v.checked_add(frac_bps))
        .ok_or_else(invalid)
}

fn parse_psi_line_fields<'a>(tokens: impl Iterator<Item = &'a str>) -> io::Result<PsiLine> {
    let mut avg10_bps = None;
    let mut avg60_bps = None;
    let mut avg300_bps = None;
    let mut total_us = None;

    for tok in tokens {
        let Some((key, val)) = tok.split_once('=') else {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("malformed PSI field `{tok}`"),
            ));
        };
        match key {
            "avg10" => {
                if avg10_bps.is_some() {
                    return Err(io::Error::new(ErrorKind::InvalidData, "duplicate avg10"));
                }
                avg10_bps = Some(parse_percent_to_bps(val)?);
            }
            "avg60" => {
                if avg60_bps.is_some() {
                    return Err(io::Error::new(ErrorKind::InvalidData, "duplicate avg60"));
                }
                avg60_bps = Some(parse_percent_to_bps(val)?);
            }
            "avg300" => {
                if avg300_bps.is_some() {
                    return Err(io::Error::new(ErrorKind::InvalidData, "duplicate avg300"));
                }
                avg300_bps = Some(parse_percent_to_bps(val)?);
            }
            "total" => {
                if total_us.is_some() {
                    return Err(io::Error::new(ErrorKind::InvalidData, "duplicate total"));
                }
                let parsed = val.parse::<u64>().map_err(|_| {
                    io::Error::new(ErrorKind::InvalidData, format!("invalid PSI total `{val}`"))
                })?;
                total_us = Some(parsed);
            }
            other => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("unknown PSI field `{other}`"),
                ));
            }
        }
    }

    Ok(PsiLine {
        avg10_bps: avg10_bps
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing avg10 in PSI line"))?,
        avg60_bps: avg60_bps
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing avg60 in PSI line"))?,
        avg300_bps: avg300_bps
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing avg300 in PSI line"))?,
        total_us: total_us
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing total in PSI line"))?,
    })
}

/// Parse Linux `/sys/fs/cgroup/.../{memory,cpu}.pressure` contents into [`PsiMetrics`].
pub fn parse_psi_pressure(input: &str) -> Result<PsiMetrics, io::Error> {
    let mut some: Option<PsiLine> = None;
    let mut full: Option<PsiLine> = None;

    for raw_line in input.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let kind = parts
            .next()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "empty PSI line"))?;
        match kind {
            "some" => {
                if some.is_some() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "duplicate `some` line in PSI pressure",
                    ));
                }
                some = Some(parse_psi_line_fields(parts)?);
            }
            "full" => {
                if full.is_some() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "duplicate `full` line in PSI pressure",
                    ));
                }
                full = Some(parse_psi_line_fields(parts)?);
            }
            other => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("unexpected PSI line prefix `{other}`"),
                ));
            }
        }
    }

    let some = some.ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidData,
            "missing `some` line in PSI pressure",
        )
    })?;
    Ok(PsiMetrics { some, full })
}

fn read_optional_u64_file(path: &Path) -> io::Result<Option<u64>> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let trimmed = raw.trim();
            let parsed = trimmed.parse::<u64>().map_err(|err| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    format!("invalid u64 `{trimmed}` in `{}`: {err}", path.display()),
                )
            })?;
            Ok(Some(parsed))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Parse the `usage_usec <decimal u64>` line from Linux cgroup v2 `cpu.stat`.
///
/// Returns `Ok(None)` when the `usage_usec` line is absent, and `Err(InvalidData)`
/// when a `usage_usec` line is malformed, duplicated, or overflows `u64`.
pub fn parse_cpu_stat_usage_usec(input: &str) -> io::Result<Option<u64>> {
    let mut usage: Option<u64> = None;
    for raw_line in input.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.split_whitespace().next().unwrap_or("");
        if key != "usage_usec" {
            continue;
        }
        if usage.is_some() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "duplicate `usage_usec` line in cpu.stat",
            ));
        }
        let val = raw_line.strip_prefix("usage_usec ").ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("malformed `usage_usec` line `{raw_line}` in cpu.stat"),
            )
        })?;
        if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("malformed `usage_usec` value `{val}` in cpu.stat"),
            ));
        }
        let parsed = val.parse::<u64>().map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid `usage_usec` value `{val}` in cpu.stat: {err}"),
            )
        })?;
        usage = Some(parsed);
    }
    Ok(usage)
}

fn read_optional_cpu_stat_usage_usec(path: &Path) -> io::Result<Option<u64>> {
    match fs::read_to_string(path) {
        Ok(raw) => parse_cpu_stat_usage_usec(&raw),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_optional_psi_file(path: &Path) -> io::Result<Option<PsiMetrics>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(parse_psi_pressure(&raw)?)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Read `memory.current`, `memory.peak`, `cpu.stat` (`usage_usec`), `memory.pressure`,
/// and `cpu.pressure` from `cgroup_dir` via fresh path opens.
///
/// On Linux 6.12+ a write to `memory.peak` resets the watermark only for later reads
/// through the same file descriptor; a fresh open always reads the cgroup's lifetime
/// peak (`lifetime_peak_bytes`). Use [`CgroupSeriesFds`] for per-interval peaks.
pub fn read_cgroup_telemetry(cgroup_dir: &Path) -> io::Result<CgroupTelemetrySample> {
    if !cgroup_dir.is_dir() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!(
                "cgroup directory `{}` does not exist or is not a directory",
                cgroup_dir.display()
            ),
        ));
    }

    let current_memory_bytes = read_optional_u64_file(&cgroup_dir.join("memory.current"))?;
    let lifetime_peak_bytes = read_optional_u64_file(&cgroup_dir.join("memory.peak"))?;
    let cpu_usage_usec = read_optional_cpu_stat_usage_usec(&cgroup_dir.join("cpu.stat"))?;
    let memory_psi = read_optional_psi_file(&cgroup_dir.join("memory.pressure"))?;
    let cpu_psi = read_optional_psi_file(&cgroup_dir.join("cpu.pressure"))?;

    Ok(CgroupTelemetrySample {
        current_memory_bytes,
        lifetime_peak_bytes,
        cpu_usage_usec,
        memory_psi,
        cpu_psi,
    })
}
