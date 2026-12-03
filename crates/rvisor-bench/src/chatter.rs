//! Paced, self-describing log stream generator (`rvisor-bench chatter`).
//!
//! Each line has the form `<seq> <offset> <mono_ns> <unix_ms> <body> <crc>\n`,
//! where `<crc>` is eight lowercase hex digits of the IEEE CRC-32 over the bytes
//! preceding the space before `<crc>`. Signal handling uses `SA_RESTART`, so
//! when stdout is blocked, the summary is written once the pipe drains or closes.

use std::fmt::Write as _;
use std::io::{self, ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ChatterBody {
    Build,
    Traceback,
    Json,
    Progress,
    #[default]
    Mixed,
}

impl ChatterBody {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "build" => Ok(Self::Build),
            "traceback" => Ok(Self::Traceback),
            "json" => Ok(Self::Json),
            "progress" => Ok(Self::Progress),
            "mixed" => Ok(Self::Mixed),
            other => Err(format!(
                "invalid --body `{other}`: expected build, traceback, json, progress, or mixed"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Traceback => "traceback",
            Self::Json => "json",
            Self::Progress => "progress",
            Self::Mixed => "mixed",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatterConfig {
    pub bytes_per_sec: u64,
    pub seconds: Option<f64>,
    pub bytes: Option<u64>,
    pub body: ChatterBody,
    pub seed: u64,
}

impl Default for ChatterConfig {
    fn default() -> Self {
        Self {
            bytes_per_sec: 0,
            seconds: None,
            bytes: None,
            body: ChatterBody::Mixed,
            seed: 1,
        }
    }
}

fn parse_seconds_duration(secs: f64) -> Result<Duration, String> {
    if !secs.is_finite() || secs <= 0.0 {
        return Err(format!("--seconds must be finite and > 0, got {secs}"));
    }
    Duration::try_from_secs_f64(secs).map_err(|e| format!("--seconds out of range `{secs}`: {e}"))
}

impl ChatterConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.bytes_per_sec == 0 {
            return Err("--bytes-per-sec must be greater than 0".to_owned());
        }
        if let Some(secs) = self.seconds {
            parse_seconds_duration(secs)?;
        }
        if let Some(bytes) = self.bytes
            && bytes == 0
        {
            return Err("--bytes must be greater than 0".to_owned());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub struct ChatterSummary {
    pub lines: u64,
    pub bytes: u64,
    pub seconds: f64,
    pub late_writes: u64,
    pub total_lateness_ms: f64,
    pub max_lateness_ms: f64,
}

impl ChatterSummary {
    pub fn format_json(&self) -> String {
        format!(
            "{{\"lines\":{},\"bytes\":{},\"seconds\":{:.6},\"late_writes\":{},\"total_lateness_ms\":{:.3},\"max_lateness_ms\":{:.3}}}",
            self.lines,
            self.bytes,
            self.seconds,
            self.late_writes,
            self.total_lateness_ms,
            self.max_lateness_ms
        )
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn mix(seed: u64, seq: u64, salt: u64) -> u64 {
    splitmix64(
        seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ seq.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ salt,
    )
}

fn pick<'a>(items: &'a [&'a str], h: u64) -> &'a str {
    items[(h as usize) % items.len()]
}

const CRATES: &[&str] = &[
    "rvisor-kernel-mm",
    "rvisor-kernel-fs",
    "rvisor-kernel-net",
    "rvisor-infra-api",
    "rvisor-infra-log",
    "rvisor-worker",
    "rvisor-warden",
    "rvisor-protocol",
    "rvisor-blob",
    "rvisor-sdk",
];

const SRC_FILES: &[&str] = &[
    "scheduler.rs",
    "page_cache.rs",
    "epoll.rs",
    "tcp_state.rs",
    "wal_segment.rs",
    "dispatch.rs",
    "snapshot.rs",
    "journal.rs",
];

const IDENTS: &[&str] = &[
    "entry_offset",
    "pending_ack",
    "slot_idx",
    "frame_len",
    "retry_budget",
    "lease_epoch",
    "cursor_pos",
    "chunk_crc",
];

const PY_PKGS: &[&str] = &["worker", "ingest", "api", "storage", "planner", "codec"];
const PY_MODS: &[&str] = &[
    "stream", "client", "reader", "batch", "handler", "retry", "index",
];
const PY_FUNCS: &[&str] = &[
    "read_chunk",
    "flush_batch",
    "dispatch_event",
    "decode_frame",
    "apply_delta",
    "poll_socket",
    "commit_offset",
];
const PY_STMTS: &[&str] = &[
    "chunk = self._reader.read_at(offset, limit)",
    "return self._client.post_json(path, payload, timeout=deadline)",
    "frame = Frame.decode(buf[pos:end], strict=True)",
    "self._state.advance(seq, offset, received_unix_ms)",
    "rows = [parse_record(line) for line in raw.splitlines() if line]",
    "await self._sink.write_all(encoded, flush=force_sync)",
];
const PY_EXCS: &[&str] = &[
    "ConnectionResetError",
    "TimeoutError",
    "ValueError",
    "KeyError",
    "RuntimeError",
    "OSError",
];
const PY_DETAILS: &[&str] = &[
    "peer closed stream before final frame header arrived",
    "deadline exceeded waiting for shard quorum acknowledgement",
    "unexpected byte offset discontinuity in contiguous log segment",
    "buffer high-water mark reached while draining backpressured reader",
    "invalid UTF-8 sequence encountered while scanning log chunk",
];

const SERVICES: &[&str] = &["api", "scheduler", "worker", "log-shard", "edge", "pager"];
const LEVELS: &[&str] = &["DEBUG", "INFO", "WARN", "ERROR"];
const JSON_MSGS: &[&str] = &[
    "accepted sandbox log tail subscription",
    "flushed ring segment to object store",
    "completed batch checkpoint with zero dropped frames",
    "slow consumer detected; applying read-side backpressure",
    "rotated active log chunk at segment boundary",
    "reconnected follower stream after transient reset",
];

const PROG_VERBS: &[&str] = &[
    "Downloading",
    "Unpacking",
    "Verifying",
    "Syncing",
    "Hashing",
];

pub fn write_body(out: &mut String, seed: u64, seq: u64, kind: ChatterBody) {
    let effective = match kind {
        ChatterBody::Mixed => match mix(seed, seq / 16, 0x1111) % 4 {
            0 => ChatterBody::Build,
            1 => ChatterBody::Traceback,
            2 => ChatterBody::Json,
            _ => ChatterBody::Progress,
        },
        other => other,
    };
    let h0 = mix(seed, seq, 0x2222);
    let h1 = mix(seed, seq, 0x3333);
    let h2 = mix(seed, seq, 0x4444);

    match effective {
        ChatterBody::Build => match h0 % 4 {
            0 => {
                let cr = pick(CRATES, h1);
                let _ = write!(
                    out,
                    "Compiling {cr} v0.{}.{} (/workspace/crates/{cr})",
                    (h2 % 9) + 1,
                    (h2 >> 8) % 30
                );
            }
            1 => {
                let cr = pick(CRATES, h1);
                let file = pick(SRC_FILES, h1 >> 12);
                let ident = pick(IDENTS, h2);
                let _ = write!(
                    out,
                    "warning[W{:03}]: unused variable `{ident}` in crates/{cr}/src/{file}:{}:{}",
                    (h0 >> 8) % 500,
                    (h2 >> 8) % 900 + 10,
                    (h2 >> 20) % 60 + 1
                );
            }
            2 => {
                let cr = pick(CRATES, h1);
                let file = pick(SRC_FILES, h1 >> 12);
                let _ = write!(
                    out,
                    "cc -O2 -Wall -Wextra -I/workspace/include -I/workspace/crates/{cr}/include -c src/{file} -o target/obj/{:08x}.o",
                    (h2 as u32)
                );
                if (h0 >> 16).is_multiple_of(2) {
                    let _ = write!(
                        out,
                        " -DRVISOR_EPOCH={} -DMAX_RING_SLOTS={}",
                        (h1 >> 24) % 1000,
                        64 << ((h2 >> 32) % 5)
                    );
                }
            }
            _ => {
                let _ = write!(
                    out,
                    "Finished dev [unoptimized] target(s) in {}.{:02}s",
                    (h1 % 12),
                    (h2 % 100)
                );
            }
        },
        ChatterBody::Traceback => {
            let group = seq / 8;
            let pos = seq % 8;
            let gh = mix(seed, group, 0x5555);
            match pos {
                0 => out.push_str("Traceback (most recent call last):"),
                1 | 3 | 5 => {
                    let fh = mix(seed, group.wrapping_mul(17) ^ pos, 0x6666);
                    let _ = write!(
                        out,
                        "  File \"/srv/app/{}/{}.py\", line {}, in {}",
                        pick(PY_PKGS, fh),
                        pick(PY_MODS, fh >> 8),
                        (fh >> 16) % 750 + 12,
                        pick(PY_FUNCS, fh >> 28)
                    );
                }
                2 | 4 | 6 => {
                    let fh = mix(seed, group.wrapping_mul(17) ^ (pos - 1), 0x7777);
                    let _ = write!(out, "    {}", pick(PY_STMTS, fh));
                }
                _ => {
                    let _ = write!(out, "{}: {}", pick(PY_EXCS, gh), pick(PY_DETAILS, gh >> 12));
                    if (gh >> 24).is_multiple_of(2) {
                        let _ = write!(
                            out,
                            " (job=j_{:08x} shard={} attempt={})",
                            (gh >> 32) as u32,
                            (gh >> 4) % 16,
                            (gh >> 8) % 4 + 1
                        );
                    }
                }
            }
        }
        ChatterBody::Json => {
            let secs = (seq.wrapping_add(h0 % 3600)) % 86_400;
            let hh = secs / 3600;
            let mm = (secs % 3600) / 60;
            let ss = secs % 60;
            let status = match h1 % 5 {
                0 => 200,
                1 => 201,
                2 => 204,
                3 => 429,
                _ => 503,
            };
            let _ = write!(
                out,
                "{{\"ts\":\"2026-12-01T{hh:02}:{mm:02}:{ss:02}.{:03}Z\",\"level\":\"{}\",\"svc\":\"{}\",\"req\":\"{:012x}\",\"status\":{status},\"ms\":{}.{},\"msg\":\"{}\"",
                h0 % 1000,
                pick(LEVELS, h0 >> 10),
                pick(SERVICES, h1 >> 8),
                h2 & 0xffff_ffff_ffff,
                (h1 >> 20) % 250,
                (h1 >> 30) % 10,
                pick(JSON_MSGS, h2 >> 16)
            );
            if (h0 >> 20).is_multiple_of(2) {
                let _ = write!(
                    out,
                    ",\"worker\":\"w-{:02}\",\"bytes\":{}",
                    (h1 >> 40) % 32,
                    ((h2 >> 28) % 65_536) + 64
                );
            }
            out.push('}');
        }
        ChatterBody::Progress => match h0 % 4 {
            0 => {
                let pct = ((seq.wrapping_mul(7) + (h1 % 13)) % 101) as usize;
                let filled = pct / 10;
                let mut bar = [b'.'; 10];
                for slot in bar.iter_mut().take(filled) {
                    *slot = b'#';
                }
                let bar_str = std::str::from_utf8(&bar).unwrap_or("..........");
                let _ = write!(
                    out,
                    "[{pct:3}%] {} {} [{bar_str}] {}.{} / {}.0 MiB ({}.{} MiB/s)",
                    pick(PROG_VERBS, h1),
                    pick(CRATES, h2),
                    pct / 2,
                    (h1 >> 8) % 10,
                    50,
                    (h2 >> 12) % 90 + 5,
                    (h2 >> 20) % 10
                );
            }
            1 => {
                let _ = write!(
                    out,
                    "step {}/400 | loss=0.{:04} | lr=1.{}e-4 | tok/s={}",
                    (seq % 400) + 1,
                    (h1 % 9000) + 500,
                    (h2 % 9) + 1,
                    (h2 >> 12) % 40_000 + 8_000
                );
            }
            2 => {
                let _ = write!(
                    out,
                    "pulling sha256:{:016x} ... {:3}%",
                    h1,
                    (seq.wrapping_mul(11) + (h2 % 7)) % 101
                );
            }
            _ => {
                let _ = write!(
                    out,
                    "checking {} ({}/{}): ok ({} ms)",
                    pick(CRATES, h1),
                    (seq % 64) + 1,
                    64,
                    (h2 % 85) + 1
                );
            }
        },
        ChatterBody::Mixed => unreachable!(),
    }
}

pub fn generate_body(seed: u64, seq: u64, kind: ChatterBody) -> String {
    let mut out = String::with_capacity(160);
    write_body(&mut out, seed, seq, kind);
    out
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc = CRC32_TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

pub fn format_line(
    out: &mut String,
    seq: u64,
    offset: u64,
    mono_ns: u128,
    unix_ms: u128,
    seed: u64,
    kind: ChatterBody,
) {
    out.clear();
    let _ = write!(out, "{seq} {offset} {mono_ns} {unix_ms} ");
    write_body(out, seed, seq, kind);
    let crc = crc32_ieee(out.as_bytes());
    let _ = writeln!(out, " {crc:08x}");
}

#[cfg(unix)]
struct SignalGuard {
    ids: Vec<signal_hook::SigId>,
}

#[cfg(unix)]
impl SignalGuard {
    fn install(stop: &Arc<AtomicBool>) -> Self {
        let mut ids = Vec::new();
        for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            if let Ok(id) = signal_hook::flag::register(sig, Arc::clone(stop)) {
                ids.push(id);
            }
        }
        Self { ids }
    }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

fn sleep_until(start: Instant, target: Duration, stop: &AtomicBool) -> bool {
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let now = start.elapsed();
        if now >= target {
            return true;
        }
        let rem = target - now;
        // Chunk sleeps so SIGTERM exits promptly even at very low byte rates.
        thread::sleep(rem.min(Duration::from_millis(20)));
    }
}

fn write_line_once<W: Write>(
    out: &mut W,
    buf: &[u8],
    stop: &AtomicBool,
) -> io::Result<(usize, bool)> {
    let mut written = 0;
    while written < buf.len() {
        match out.write(&buf[written..]) {
            Ok(0) => return Ok((written, true)),
            Ok(n) => written += n,
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok((written, true)),
            Err(e) if e.kind() == ErrorKind::Interrupted => {
                if stop.load(Ordering::Acquire) {
                    return Ok((written, true));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok((written, false))
}

pub fn run_chatter_to_writer<W: Write>(
    cfg: &ChatterConfig,
    out: &mut W,
    stop: &AtomicBool,
) -> io::Result<ChatterSummary> {
    cfg.validate()
        .map_err(|msg| io::Error::new(ErrorKind::InvalidInput, msg))?;

    let start = Instant::now();
    let max_duration = cfg
        .seconds
        .map(parse_seconds_duration)
        .transpose()
        .map_err(|msg| io::Error::new(ErrorKind::InvalidInput, msg))?;
    let late_threshold = Duration::from_millis(10);

    let mut seq: u64 = 0;
    let mut offset: u64 = 0;
    let mut lines: u64 = 0;
    let mut late_writes: u64 = 0;
    let mut total_lateness = Duration::ZERO;
    let mut max_lateness = Duration::ZERO;
    let mut line_buf = String::with_capacity(512);

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if let Some(max_bytes) = cfg.bytes
            && offset >= max_bytes
        {
            break;
        }

        let due_ns = (offset as u128).saturating_mul(1_000_000_000) / u128::from(cfg.bytes_per_sec);
        let due = Duration::new(
            (due_ns / 1_000_000_000) as u64,
            (due_ns % 1_000_000_000) as u32,
        );

        if let Some(limit) = max_duration
            && due >= limit
        {
            sleep_until(start, limit, stop);
            break;
        }

        if !sleep_until(start, due, stop) {
            break;
        }

        let now = start.elapsed();
        if let Some(limit) = max_duration
            && now >= limit
        {
            break;
        }

        let lateness = now.saturating_sub(due);
        if lateness > late_threshold {
            late_writes += 1;
        }
        total_lateness += lateness;
        if lateness > max_lateness {
            max_lateness = lateness;
        }

        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();

        format_line(
            &mut line_buf,
            seq,
            offset,
            now.as_nanos(),
            unix_ms,
            cfg.seed,
            cfg.body,
        );

        let (written, closed) = write_line_once(out, line_buf.as_bytes(), stop)?;
        offset += written as u64;
        if written == line_buf.len() {
            lines += 1;
            seq += 1;
        }
        if closed {
            break;
        }
    }

    let elapsed = start.elapsed();
    Ok(ChatterSummary {
        lines,
        bytes: offset,
        seconds: elapsed.as_secs_f64(),
        late_writes,
        total_lateness_ms: total_lateness.as_secs_f64() * 1000.0,
        max_lateness_ms: max_lateness.as_secs_f64() * 1000.0,
    })
}

pub fn run_chatter(cfg: &ChatterConfig) -> io::Result<ChatterSummary> {
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    let _sig_guard = SignalGuard::install(&stop);

    // StdoutLock wraps LineWriter; writing a complete `\n`-terminated slice passes straight through.
    let stdout = io::stdout();
    let mut locked = stdout.lock();
    run_chatter_to_writer(cfg, &mut locked, &stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_KINDS: [ChatterBody; 5] = [
        ChatterBody::Build,
        ChatterBody::Traceback,
        ChatterBody::Json,
        ChatterBody::Progress,
        ChatterBody::Mixed,
    ];

    #[test]
    fn chatter_generator_deterministic_and_offset_matches_running_length() {
        for kind in ALL_KINDS {
            let mut offset: u64 = 0;
            let mut line = String::with_capacity(512);
            let mut min_body = usize::MAX;
            let mut max_body = 0usize;

            for seq in 0..10_000u64 {
                let body_a = generate_body(42, seq, kind);
                let body_b = generate_body(42, seq, kind);
                assert_eq!(body_a, body_b, "non-deterministic for {kind:?} seq={seq}");
                assert!(!body_a.is_empty(), "empty body for {kind:?} seq={seq}");
                assert!(
                    body_a.bytes().all(|b| (0x20..=0x7E).contains(&b)),
                    "non-printable or newline byte in {kind:?} seq={seq}: {body_a:?}"
                );
                min_body = min_body.min(body_a.len());
                max_body = max_body.max(body_a.len());

                format_line(
                    &mut line,
                    seq,
                    offset,
                    u128::from(seq) * 1000,
                    1_700_000_000_000,
                    42,
                    kind,
                );
                assert!(line.ends_with('\n'));
                assert_eq!(line.bytes().filter(|&b| b == b'\n').count(), 1);

                let stripped = &line[..line.len() - 1];
                let (payload, crc_hex) = stripped.rsplit_once(' ').expect("trailing crc");
                assert_eq!(crc_hex.len(), 8);
                assert!(
                    crc_hex
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                );
                assert_eq!(crc_hex, format!("{:08x}", crc32_ieee(payload.as_bytes())));

                let mut parts = payload.splitn(5, ' ');
                let parsed_seq: u64 = parts.next().unwrap().parse().unwrap();
                let parsed_off: u64 = parts.next().unwrap().parse().unwrap();
                let _mono: u128 = parts.next().unwrap().parse().unwrap();
                let _unix: u128 = parts.next().unwrap().parse().unwrap();
                let parsed_body = parts.next().unwrap();

                assert_eq!(parsed_seq, seq);
                assert_eq!(parsed_off, offset);
                assert_eq!(parsed_body, body_a);

                offset += line.len() as u64;
            }

            assert!(
                min_body >= 20 && max_body <= 300,
                "unexpected body length range for {kind:?}: {min_body}..={max_body}"
            );
        }
    }

    #[test]
    fn crc32_ieee_matches_standard_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32_ieee(b""), 0x0000_0000);
    }

    #[test]
    fn chatter_config_rejects_out_of_range_seconds() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e20, f64::MAX] {
            let cfg = ChatterConfig {
                bytes_per_sec: 1000,
                seconds: Some(bad),
                ..ChatterConfig::default()
            };
            assert!(cfg.validate().is_err(), "expected error for seconds={bad}");
        }
    }

    #[test]
    fn chatter_different_seeds_differ() {
        let a: Vec<String> = (0..32)
            .map(|seq| generate_body(1, seq, ChatterBody::Mixed))
            .collect();
        let b: Vec<String> = (0..32)
            .map(|seq| generate_body(2, seq, ChatterBody::Mixed))
            .collect();
        assert_ne!(a, b);
    }

    #[test]
    fn chatter_broken_pipe_exits_cleanly() {
        struct FailAfter {
            limit: usize,
            written: usize,
        }
        impl Write for FailAfter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.written >= self.limit {
                    return Err(io::Error::new(ErrorKind::BrokenPipe, "closed"));
                }
                self.written += buf.len();
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let cfg = ChatterConfig {
            bytes_per_sec: 100_000_000,
            seconds: None,
            bytes: Some(1_000_000),
            body: ChatterBody::Mixed,
            seed: 3,
        };
        let mut sink = FailAfter {
            limit: 512,
            written: 0,
        };
        let stop = AtomicBool::new(false);
        let summary = run_chatter_to_writer(&cfg, &mut sink, &stop).expect("clean broken pipe");
        assert!(summary.lines > 0);
        assert_eq!(summary.bytes, sink.written as u64);
    }

    #[test]
    fn chatter_open_loop_records_lateness_after_blocked_write() {
        struct SlowFirstWrite {
            calls: usize,
            written: usize,
        }
        impl Write for SlowFirstWrite {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.calls += 1;
                if self.calls == 1 {
                    thread::sleep(Duration::from_millis(25));
                }
                self.written += buf.len();
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let cfg = ChatterConfig {
            bytes_per_sec: 1_000_000,
            seconds: None,
            bytes: Some(2048),
            body: ChatterBody::Json,
            seed: 5,
        };
        let mut sink = SlowFirstWrite {
            calls: 0,
            written: 0,
        };
        let stop = AtomicBool::new(false);
        let summary = run_chatter_to_writer(&cfg, &mut sink, &stop).expect("chatter run");
        assert!(summary.late_writes >= 1);
        assert!(summary.max_lateness_ms >= 10.0);
        assert!(summary.total_lateness_ms >= summary.max_lateness_ms);
    }
}
