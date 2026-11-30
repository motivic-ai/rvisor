//! Per-ioctl timing, written to `$RVISOR_NV_STATS.<pid>` when the process exits.
//!
//! One call's time is the monotonic time from entering the proxy to its return, as the
//! calling thread sees it. Percentiles are nearest-rank over every sample.

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use crate::state::{Node, Spin};

type Kind = (&'static str, u64, u32);
/// `(ns in the call, ns of it in ring submissions)` per call.
type Samples = Vec<(u64, u64)>;

static SAMPLES: Spin<Option<HashMap<Kind, Samples>>> = Spin::new(None);
/// `[count, ns]` of guest-memory copies, device `mmap`s, device opens, broker starts and
/// stand-in region backings (the last inside the ioctl that asked for it).
static EXTRA: [[AtomicU64; 2]; 5] = [const { [AtomicU64::new(0), AtomicU64::new(0)] }; 5];

fn path() -> Option<&'static str> {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var("RVISOR_NV_STATS")
            .ok()
            .filter(|v| !v.is_empty())
    })
    .as_deref()
}

pub fn enabled() -> bool {
    path().is_some()
}

fn note(slot: usize, took: Duration) {
    EXTRA[slot][0].fetch_add(1, Relaxed);
    EXTRA[slot][1].fetch_add(took.as_nanos() as u64, Relaxed);
}

pub fn note_copy(took: Duration) {
    note(0, took);
}

pub fn note_mmap(took: Duration) {
    note(1, took);
}

pub fn note_open(took: Duration) {
    note(2, took);
}

pub fn note_start(took: Duration) {
    note(3, took);
}

pub fn note_standin(took: Duration) {
    note(4, took);
}

pub fn record(node: Node, request: u64, sub: u32, ns: u64, ring_ns: u64) {
    if !enabled() {
        return;
    }
    let nr = if node == Node::Uvm {
        request
    } else {
        request & 0xFF
    };
    let mut samples = SAMPLES.lock();
    let kinds = samples.get_or_insert_with(HashMap::new);
    kinds
        .entry((node.name(), nr, sub))
        .or_default()
        .push((ns, ring_ns));
}

pub fn forked_child() {
    SAMPLES.force_unlock();
    // Leak any map that another parent thread may have been mutating at fork time
    // instead of dropping a torn HashMap in the child.
    std::mem::forget(SAMPLES.lock().take());
    for slot in &EXTRA {
        slot[0].store(0, Relaxed);
        slot[1].store(0, Relaxed);
    }
}

pub extern "C" fn write() {
    if let Some(st) = crate::state::get() {
        for line in st.denied_lines().lines() {
            crate::state::log(format_args!("denied {}", &line[2..]));
        }
    }
    let Some(path) = path() else { return };
    let mut kinds: Vec<(Kind, Vec<(u64, u64)>)> = match SAMPLES.lock().as_ref() {
        Some(kinds) => kinds.iter().map(|(k, v)| (*k, v.clone())).collect(),
        None => return,
    };
    let total = |v: &[(u64, u64)]| v.iter().map(|s| s.0).sum::<u64>();
    kinds.sort_by_key(|(k, v)| (std::cmp::Reverse(total(v)), *k));
    let extra = |slot: usize| (EXTRA[slot][0].load(Relaxed), EXTRA[slot][1].load(Relaxed));
    let mode = if crate::state::passthrough() {
        "passthrough"
    } else {
        "interposed"
    };
    let (pid, mut out) = (std::process::id(), String::new());
    let _ = writeln!(
        out,
        "nvstat 1 pid={pid} mode={mode} ioctls={} ioctl_ns={}",
        kinds.iter().map(|(_, v)| v.len()).sum::<usize>(),
        kinds.iter().map(|(_, v)| total(v)).sum::<u64>(),
    );
    for (name, slot) in [
        ("copy", 0),
        ("mmap", 1),
        ("open", 2),
        ("broker_start", 3),
        ("standin", 4),
    ] {
        let (count, ns) = extra(slot);
        let _ = writeln!(out, "X {name} count={count} total_ns={ns}");
    }
    // After the recorder's fields: the time of the ring submissions inside the calls.
    for ((node, nr, sub), v) in kinds {
        let mut call: Vec<u64> = v.iter().map(|s| s.0).collect();
        let mut ring: Vec<u64> = v.iter().map(|s| s.1).collect();
        call.sort_unstable();
        ring.sort_unstable();
        let rank = |v: &[u64], p: f64| v[((v.len() as f64 * p) as usize).min(v.len() - 1)];
        let _ = writeln!(
            out,
            "K {node} {nr:#x} {sub:#x} count={} total_ns={} p50_ns={} p99_ns={} max_ns={} \
             ring_total_ns={} ring_p50_ns={}",
            call.len(),
            call.iter().sum::<u64>(),
            rank(&call, 0.50),
            rank(&call, 0.99),
            call[call.len() - 1],
            ring.iter().sum::<u64>(),
            rank(&ring, 0.50),
        );
    }
    if let Some(st) = crate::state::get() {
        out += &st.denied_lines();
    }
    let _ = std::fs::write(format!("{path}.{pid}"), out);
}
