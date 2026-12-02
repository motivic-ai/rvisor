//! Zero-dependency CRC-32 checksum and fast keyed hash utilities.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Default minimum interval between emitted slow-write diagnostic lines.
pub const SLOW_WRITE_LOG_INTERVAL: Duration = Duration::from_secs(1);

/// Decision returned by [`SlowWriteGate::check`] when a diagnostic line should be emitted.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SlowWriteEmit {
    /// Number of slow events suppressed since the previous emitted line.
    pub suppressed: u64,
}

/// Pure rate-limiting gate for slow-write diagnostic lines.
///
/// Emits at most one line per `interval` (default [`SLOW_WRITE_LOG_INTERVAL`]),
/// counting slow events suppressed in the meantime so the next emitted line
/// reports how many were omitted.
#[derive(Clone, Debug)]
pub struct SlowWriteGate {
    bound: Duration,
    interval: Duration,
    last_emitted: Option<Instant>,
    suppressed: u64,
}

impl SlowWriteGate {
    /// Construct a gate with the given slowness `bound` and the default 1 s interval.
    pub const fn new(bound: Duration) -> Self {
        Self::with_interval(bound, SLOW_WRITE_LOG_INTERVAL)
    }

    /// Construct a gate with custom `bound` and rate-limit `interval`.
    pub const fn with_interval(bound: Duration, interval: Duration) -> Self {
        Self {
            bound,
            interval,
            last_emitted: None,
            suppressed: 0,
        }
    }

    /// Configured slowness bound.
    pub const fn bound(&self) -> Duration {
        self.bound
    }

    #[cfg(test)]
    pub(crate) fn set_bound(&mut self, bound: Duration) {
        self.bound = bound;
    }

    #[cfg(test)]
    pub(crate) fn set_interval(&mut self, interval: Duration) {
        self.interval = interval;
    }

    /// Evaluate an event that took `elapsed` and finished at `now`.
    ///
    /// Returns `Some(SlowWriteEmit { suppressed })` if a diagnostic line should
    /// be printed now, or `None` if `elapsed <= bound` or the event was
    /// suppressed by the rate limit.
    pub fn check(&mut self, elapsed: Duration, now: Instant) -> Option<SlowWriteEmit> {
        if elapsed <= self.bound {
            return None;
        }
        if let Some(last) = self.last_emitted
            && now.saturating_duration_since(last) < self.interval
        {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        let suppressed = self.suppressed;
        self.suppressed = 0;
        self.last_emitted = Some(now);
        Some(SlowWriteEmit { suppressed })
    }
}

/// Format a slow log-write diagnostic line for a log client (`rvisor-infra-scheduler`
/// or `rvisor-infra-api`).
pub fn format_slow_log_call_line(
    prefix: &str,
    call: &str,
    elapsed: Duration,
    suppressed: u64,
) -> String {
    let ms = elapsed.as_millis();
    if suppressed == 0 {
        format!("{prefix}: slow log write {call}: {ms} ms")
    } else {
        format!("{prefix}: slow log write {call}: {ms} ms (suppressed={suppressed})")
    }
}

/// Where a [`SlowWriteTimer`] sends a line.
pub type SlowWriteSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Times a log client's write calls and reports the slow ones as
/// `<prefix>: slow log write <call>: <ms> ms`, rate-limited by a [`SlowWriteGate`], to stderr
/// unless it was given a sink.
pub struct SlowWriteTimer {
    prefix: &'static str,
    bound: Duration,
    gate: Mutex<SlowWriteGate>,
    sink: Option<SlowWriteSink>,
}

impl SlowWriteTimer {
    /// A timer that prints to stderr at most once per [`SLOW_WRITE_LOG_INTERVAL`].
    pub const fn new(prefix: &'static str, bound: Duration) -> Self {
        Self {
            prefix,
            bound,
            gate: Mutex::new(SlowWriteGate::new(bound)),
            sink: None,
        }
    }

    /// This timer with its lines going to `sink` instead of stderr.
    #[must_use]
    pub fn with_sink(mut self, sink: SlowWriteSink) -> Self {
        self.sink = Some(sink);
        self
    }

    /// This timer reporting through `gate`, whose bound becomes the timer's.
    #[must_use]
    pub fn with_gate(mut self, gate: SlowWriteGate) -> Self {
        self.bound = gate.bound();
        self.gate = Mutex::new(gate);
        self
    }

    /// The duration above which a write is reported.
    pub const fn bound(&self) -> Duration {
        self.bound
    }

    /// Run `f` as the write named `call`.
    pub fn time<T>(&self, call: &str, f: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let out = f();
        let now = Instant::now();
        self.record(call, now.saturating_duration_since(start), now);
        out
    }

    /// Report a write named `call` that took `elapsed` and finished at `now`, if it was slow.
    pub fn record(&self, call: &str, elapsed: Duration, now: Instant) {
        if elapsed <= self.bound {
            return;
        }
        let emit = {
            self.gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .check(elapsed, now)
        };
        let Some(emit) = emit else { return };
        let line = format_slow_log_call_line(self.prefix, call, elapsed, emit.suppressed);
        match &self.sink {
            Some(sink) => sink(&line),
            None => eprintln!("{line}"),
        }
    }
}

/// Slice-by-8 IEEE 802.3 CRC-32 lookup tables (polynomial `0xEDB8_8320`).
const CRC32_TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            if c & 1 != 0 {
                c = 0xEDB8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            k += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut t = 1usize;
    while t < 8 {
        let mut j = 0usize;
        while j < 256 {
            let prev = tables[t - 1][j];
            tables[t][j] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            j += 1;
        }
        t += 1;
    }
    tables
};

/// Compute standard IEEE 802.3 CRC-32 over `data`.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// Alias for [`crc32`] computing standard IEEE 802.3 CRC-32 over `data`.
pub(crate) fn crc32_ieee(data: &[u8]) -> u32 {
    crc32(data)
}

/// Update an existing IEEE 802.3 CRC-32 checksum with `data`.
pub(crate) fn crc32_update(initial: u32, data: &[u8]) -> u32 {
    let mut crc = !initial;
    let (chunks, remainder) = data.as_chunks::<8>();
    for &chunk in chunks {
        let lo = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ crc;
        let hi = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        crc = CRC32_TABLES[7][(lo & 0xFF) as usize]
            ^ CRC32_TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[4][((lo >> 24) & 0xFF) as usize]
            ^ CRC32_TABLES[3][(hi & 0xFF) as usize]
            ^ CRC32_TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[0][((hi >> 24) & 0xFF) as usize];
    }
    for &b in remainder {
        crc = (crc >> 8) ^ CRC32_TABLES[0][((crc ^ b as u32) & 0xFF) as usize];
    }
    !crc
}

/// Fast per-instance keyed `BuildHasher` tailored to fixed-size keys (`u64`, `[u8; 16]`).
///
/// Draws two independent random 64-bit seeds from `std::collections::hash_map::RandomState`
/// at map construction time so no fixed input can force a zero multiplicand across seeds,
/// then mixes fixed-width words with 128-bit multiply-fold (wyhash-style).
#[derive(Clone, Copy, Debug)]
pub struct FastBuildHasher {
    seed0: u64,
    seed1: u64,
}

impl Default for FastBuildHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl FastBuildHasher {
    /// Construct a new hasher builder seeded from two independent `RandomState` instances.
    pub fn new() -> Self {
        let rs0 = RandomState::new();
        let rs1 = RandomState::new();
        let seed0 = rs0.hash_one(0x9E37_79B9_7F4A_7C15u64);
        let seed1 = rs1.hash_one(0xBF58_476D_1CE4_E5B9u64);
        Self { seed0, seed1 }
    }
}

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher {
            state: self.seed0,
            seed1: self.seed1,
        }
    }
}

/// Fast 64-bit multiply-fold hasher for fixed-width integer and byte-array keys.
#[derive(Clone, Copy, Debug)]
pub struct FastHasher {
    state: u64,
    seed1: u64,
}

const K1: u64 = 0xA076_1D64_78BD_642F;
const K2: u64 = 0xE703_7ED1_A0B4_28DB;

#[inline]
fn wymix(a: u64, b: u64) -> u64 {
    let r = (a as u128).wrapping_mul(b as u128);
    (r as u64) ^ ((r >> 64) as u64)
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.state
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        match bytes.len() {
            16 => {
                let lo = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
                let hi = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                self.state = wymix(self.state ^ lo ^ K1, self.seed1 ^ hi ^ K2);
            }
            8 => {
                let v = u64::from_le_bytes(bytes.try_into().unwrap());
                self.state = wymix(self.state ^ v ^ K1, (self.seed1 ^ K2) | 1);
            }
            _ => {
                let mut acc = self.state ^ (bytes.len() as u64).wrapping_mul(K2);
                let mix1 = (self.seed1 ^ K1) | 1;
                let mix2 = (self.seed1 ^ K2) | 1;
                let (chunks, rem) = bytes.as_chunks::<8>();
                for &c in chunks {
                    let v = u64::from_le_bytes(c);
                    acc = wymix(acc ^ v, mix1);
                }
                if !rem.is_empty() {
                    let mut tail = [0u8; 8];
                    tail[..rem.len()].copy_from_slice(rem);
                    let v = u64::from_le_bytes(tail);
                    acc = wymix(acc ^ v, mix2);
                }
                self.state = wymix(acc, mix2);
            }
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.state = wymix(self.state ^ i, (self.seed1 ^ K1) | 1);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.state = wymix(self.state ^ (i as u64), (self.seed1 ^ K1) | 1);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.state = wymix(self.state ^ (i as u64), (self.seed1 ^ K1) | 1);
    }
}

/// Deterministic, cross-process stable 64-bit hash (FNV-1a + finalizer) for shard routing.
pub(crate) fn stable_route_hash(tenant_id: u64, request_id: &[u8; 16]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in tenant_id.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    for &b in request_id {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    // SplitMix64 finalizer for uniform modulo distribution.
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_ieee_test_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
        // Incremental matches one-shot across unaligned chunk boundaries.
        let c1 = crc32_update(0, b"12345");
        let c2 = crc32_update(c1, b"6789");
        assert_eq!(c2, 0xCBF4_3926);
    }

    #[test]
    fn fast_hasher_does_not_collide_to_zero_on_k2_upper_bytes() {
        let mut req_a = [0u8; 16];
        req_a[0..8].copy_from_slice(&1u64.to_le_bytes());
        req_a[8..16].copy_from_slice(&K2.to_le_bytes());

        let mut req_b = [0u8; 16];
        req_b[0..8].copy_from_slice(&2u64.to_le_bytes());
        req_b[8..16].copy_from_slice(&K2.to_le_bytes());

        let mut distinct_a = std::collections::HashSet::new();
        for _ in 0..32 {
            let bh = FastBuildHasher::new();
            let ha = bh.hash_one(req_a);
            let hb = bh.hash_one(req_b);
            assert_ne!(
                ha, hb,
                "16-byte keys with hi == K2 must not collide under random seeds"
            );
            assert!(
                ha != 0 || hb != 0,
                "16-byte keys with hi == K2 must not both collapse to 0"
            );
            distinct_a.insert(ha);
        }
        assert!(
            distinct_a.len() > 1,
            "hashes across independent FastBuildHasher instances must vary"
        );
    }

    #[test]
    fn fast_hasher_mixes_all_lengths_without_universal_zero_collision() {
        let bh1 = FastBuildHasher::new();
        let bh2 = FastBuildHasher::new();
        assert_ne!(bh1.hash_one(K1), bh1.hash_one(K2));
        assert_ne!(bh1.hash_one([0x11u8; 8]), bh1.hash_one([0x22u8; 8]));
        assert_ne!(
            bh1.hash_one(b"abc".as_slice()),
            bh1.hash_one(b"abd".as_slice())
        );
        assert_ne!(bh1.hash_one([0x33u8; 24]), bh1.hash_one([0x44u8; 24]));
        assert_ne!(
            bh1.hash_one(K1.to_le_bytes()),
            bh2.hash_one(K1.to_le_bytes())
        );
    }

    #[test]
    fn slow_write_gate_rate_limits_and_counts_suppressed() {
        let mut gate = SlowWriteGate::new(Duration::from_millis(100));
        let t0 = Instant::now();

        // Fast event (including exact bound) never prints.
        assert_eq!(gate.check(Duration::from_millis(50), t0), None);
        assert_eq!(gate.check(Duration::from_millis(100), t0), None);

        // First slow event prints with suppressed == 0.
        assert_eq!(
            gate.check(Duration::from_millis(101), t0),
            Some(SlowWriteEmit { suppressed: 0 })
        );

        // Second and third slow events within 1 s are suppressed and counted.
        assert_eq!(
            gate.check(Duration::from_millis(200), t0 + Duration::from_millis(200)),
            None
        );
        assert_eq!(
            gate.check(Duration::from_millis(250), t0 + Duration::from_millis(999)),
            None
        );

        // A fast event after the interval never prints and preserves suppressed count.
        assert_eq!(
            gate.check(Duration::from_millis(10), t0 + Duration::from_millis(1100)),
            None
        );

        // Next slow event after >= 1 s prints with the exact suppressed count and resets it.
        assert_eq!(
            gate.check(Duration::from_millis(180), t0 + Duration::from_millis(1200)),
            Some(SlowWriteEmit { suppressed: 2 })
        );

        // Next slow event after another >= 1 s prints with suppressed == 0.
        assert_eq!(
            gate.check(Duration::from_millis(150), t0 + Duration::from_millis(2200)),
            Some(SlowWriteEmit { suppressed: 0 })
        );
    }

    #[test]
    fn slow_write_timer_reports_through_its_gate_to_its_sink() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = |lines: &Arc<Mutex<Vec<String>>>| -> SlowWriteSink {
            let lines = Arc::clone(lines);
            Arc::new(move |line: &str| lines.lock().unwrap().push(line.to_owned()))
        };
        let timer = SlowWriteTimer::new("rvisor-infra-api", Duration::from_millis(250))
            .with_sink(sink(&lines));
        assert_eq!(timer.bound(), Duration::from_millis(250));
        let t0 = Instant::now();
        timer.record("append_create", Duration::from_millis(250), t0);
        timer.record("append_create", Duration::from_millis(310), t0);
        timer.record(
            "append_exit",
            Duration::from_millis(400),
            t0 + Duration::from_millis(200),
        );
        timer.record(
            "append_exit",
            Duration::from_millis(401),
            t0 + Duration::from_millis(999),
        );
        timer.record(
            "append_exit",
            Duration::from_millis(405),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(
            *lines.lock().unwrap(),
            [
                "rvisor-infra-api: slow log write append_create: 310 ms",
                "rvisor-infra-api: slow log write append_exit: 405 ms (suppressed=2)",
            ]
        );

        lines.lock().unwrap().clear();
        let no_bound = SlowWriteTimer::new("client", Duration::ZERO).with_sink(sink(&lines));
        let out = no_bound.time("write", || {
            std::thread::sleep(Duration::from_millis(20));
            7
        });
        assert_eq!(out, 7);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        // The line reports the time the call took, which the sleep bounds from below.
        let ms = lines[0]
            .strip_prefix("client: slow log write write: ")
            .and_then(|rest| rest.strip_suffix(" ms"))
            .and_then(|ms| ms.parse::<u64>().ok());
        assert!(ms.is_some_and(|ms| ms >= 20), "{lines:?}");
    }

    #[test]
    fn format_slow_log_call_line_handles_suppressed_count() {
        assert_eq!(
            format_slow_log_call_line(
                "rvisor-infra-api",
                "append_create",
                Duration::from_millis(312),
                0
            ),
            "rvisor-infra-api: slow log write append_create: 312 ms"
        );
        assert_eq!(
            format_slow_log_call_line(
                "rvisor-infra-scheduler",
                "append_placements",
                Duration::from_millis(450),
                3
            ),
            "rvisor-infra-scheduler: slow log write append_placements: 450 ms (suppressed=3)"
        );
    }
}
