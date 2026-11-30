//! `cgroupfs` (`/sys/fs/cgroup`, Package W5) — Linux cgroup v2 unified hierarchy
//! virtual filesystem built on F1's [`AttrTree`] and [`AttrNotifier`].
//!
//! All file formats are byte-for-byte compatible with Linux cgroup v2 and
//! `rvisor-guest`'s cgroup parsers (`memory.max`, `memory.current`, `memory.events`,
//! `memory.pressure`, `cpu.max`, `pids.max`, `pids.current`, `cgroup.controllers`,
//! `cgroup.subtree_control`, `cgroup.procs`).
//!
//! `memory.events` is backed by a lock-order-safe [`AttrNotifier`] so `poll(2)` /
//! `epoll(7)` (`POLLPRI` / `EPOLLPRI`) wakes immediately when memory events are
//! recorded via [`CgroupController::record_memory_event`].

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;

use crate::abi::PollEvents;
use crate::attr::{
    AttrContext, AttrFileStore, AttrNotifier, AttrOps, AttrReadMode, AttrTree, DeferredAttrNotify,
    ReadOnlyAttr, ReadWriteAttr,
};
use crate::fs::Filesystem;

/// Default cgroup v2 CPU period (`100_000` microseconds = 100 ms).
pub const DEFAULT_CPU_PERIOD_US: u64 = 100_000;

/// Standard cgroup v2 controllers exposed in `cgroup.controllers`.
pub const DEFAULT_CONTROLLERS: &[&str] = &["cpu", "memory", "pids"];

// ---------------------------------------------------------------------------
// Typed cgroup v2 values
// ---------------------------------------------------------------------------

/// A Linux cgroup v2 numeric limit (`"max"` or a byte/count integer).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum CgroupLimit {
    #[default]
    Max,
    Value(u64),
}

impl CgroupLimit {
    /// Parse a cgroup v2 limit payload (`"max"` or decimal `u64`, trimming surrounding whitespace).
    pub fn parse(raw: &str) -> Result<Self, Errno> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Errno::EINVAL);
        }
        if trimmed == "max" {
            return Ok(Self::Max);
        }
        if trimmed.starts_with('+') || trimmed.starts_with('-') {
            return Err(Errno::EINVAL);
        }
        trimmed
            .parse::<u64>()
            .map(Self::Value)
            .map_err(|_| Errno::EINVAL)
    }

    /// Return the bounded numeric value if finite, or `None` for `"max"`.
    #[inline]
    pub const fn as_u64(self) -> Option<u64> {
        match self {
            Self::Max => None,
            Self::Value(v) => Some(v),
        }
    }
}

impl fmt::Display for CgroupLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Max => f.write_str("max"),
            Self::Value(v) => write!(f, "{v}"),
        }
    }
}

/// Linux cgroup v2 `cpu.max` pair (`<max|quota_us> <period_us>`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CgroupCpuMax {
    pub quota_us: CgroupLimit,
    pub period_us: u64,
}

impl Default for CgroupCpuMax {
    fn default() -> Self {
        Self {
            quota_us: CgroupLimit::Max,
            period_us: DEFAULT_CPU_PERIOD_US,
        }
    }
}

impl CgroupCpuMax {
    /// Construct a finite `cpu.max` pair, rejecting `quota_us == 0` or `period_us == 0`.
    pub fn new(quota_us: CgroupLimit, period_us: u64) -> Result<Self, Errno> {
        if period_us == 0 {
            return Err(Errno::EINVAL);
        }
        if matches!(quota_us, CgroupLimit::Value(0)) {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            quota_us,
            period_us,
        })
    }

    /// Parse a `cpu.max` write payload (`"<max|quota_us>"` keeping `current_period_us`, or
    /// `"<max|quota_us> <period_us>"`), rejecting zero quota, zero period, or extra tokens.
    pub fn parse(raw: &str, current_period_us: u64) -> Result<Self, Errno> {
        let mut parts = raw.split_ascii_whitespace();
        let quota_str = parts.next().ok_or(Errno::EINVAL)?;
        let quota_us = CgroupLimit::parse(quota_str)?;
        if matches!(quota_us, CgroupLimit::Value(0)) {
            return Err(Errno::EINVAL);
        }
        let period_us = match parts.next() {
            Some(p_str) => {
                if p_str.starts_with('+') || p_str.starts_with('-') {
                    return Err(Errno::EINVAL);
                }
                let p = p_str.parse::<u64>().map_err(|_| Errno::EINVAL)?;
                if p == 0 {
                    return Err(Errno::EINVAL);
                }
                p
            }
            None => current_period_us.max(1),
        };
        if parts.next().is_some() {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            quota_us,
            period_us,
        })
    }
}

impl fmt::Display for CgroupCpuMax {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.quota_us, self.period_us)
    }
}

/// Counter keys in Linux cgroup v2 `memory.events`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MemoryEventKind {
    Low,
    High,
    Max,
    Oom,
    OomKill,
    OomGroupKill,
}

/// Snapshot of all six `memory.events` counters.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct MemoryEventsSnapshot {
    pub low: u64,
    pub high: u64,
    pub max: u64,
    pub oom: u64,
    pub oom_kill: u64,
    pub oom_group_kill: u64,
}

/// One PSI pressure line (`some` or `full`) for `memory.pressure`.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct MemoryPressureLine {
    pub avg10: f64,
    pub avg60: f64,
    pub avg300: f64,
    pub total_us: u64,
}

/// Full PSI state for `memory.pressure`.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct MemoryPressure {
    pub some: MemoryPressureLine,
    pub full: MemoryPressureLine,
}

// ---------------------------------------------------------------------------
// Configuration & Live `CgroupController`
// ---------------------------------------------------------------------------

/// Configuration for constructing a [`CgroupFs`] mount.
#[derive(Clone)]
pub struct CgroupConfig {
    /// Whether writable cgroup control files (`memory.max`, `cpu.max`, `pids.max`,
    /// `cgroup.subtree_control`, `cgroup.procs`) accept guest writes (default `true`).
    pub writable: bool,
    /// Available controllers reported in `cgroup.controllers` (default `["cpu", "memory", "pids"]`).
    pub controllers: Vec<String>,
    /// Initially enabled subtree controllers reported in `cgroup.subtree_control`.
    pub subtree_control: Vec<String>,
    /// Initial `memory.max` limit (default `CgroupLimit::Max`).
    pub memory_max: CgroupLimit,
    /// Initial `memory.current` usage in bytes (default `0`).
    pub memory_current: u64,
    /// Initial `cpu.max` quota/period (default `max 100000`).
    pub cpu_max: CgroupCpuMax,
    /// Initial `pids.max` limit (default `CgroupLimit::Max`).
    pub pids_max: CgroupLimit,
    /// Initial `pids.current` count when no `TaskTables` is attached (default `0`).
    pub pids_current: u64,
    /// Optional live [`TaskTables`] backing `cgroup.procs` and `pids.current`.
    pub tasks: Option<Arc<TaskTables>>,
}

impl Default for CgroupConfig {
    fn default() -> Self {
        Self {
            writable: true,
            controllers: DEFAULT_CONTROLLERS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            subtree_control: Vec::new(),
            memory_max: CgroupLimit::Max,
            memory_current: 0,
            cpu_max: CgroupCpuMax::default(),
            pids_max: CgroupLimit::Max,
            pids_current: 0,
            tasks: None,
        }
    }
}

struct MutableLimits {
    memory_max: CgroupLimit,
    cpu_max: CgroupCpuMax,
    pids_max: CgroupLimit,
    subtree_control: Vec<String>,
    pressure: MemoryPressure,
    explicit_procs: Vec<u32>,
}

/// Live atomic/synchronized controller shared between [`CgroupFs`] virtual files and the
/// warden/runtime (updates usage, enforces limits, bumps `memory.events`, and fires
/// `POLLPRI`/`EPOLLPRI` notifications via [`AttrNotifier`]).
pub struct CgroupController {
    writable: AtomicBool,
    controllers: Vec<String>,
    tasks: Option<Arc<TaskTables>>,
    memory_current: AtomicU64,
    pids_current_override: AtomicU64,
    use_pids_override: AtomicBool,
    ev_low: AtomicU64,
    ev_high: AtomicU64,
    ev_max: AtomicU64,
    ev_oom: AtomicU64,
    ev_oom_kill: AtomicU64,
    ev_oom_group_kill: AtomicU64,
    memory_events_notifier: Arc<AttrNotifier>,
    limits: RwLock<MutableLimits>,
}

impl CgroupController {
    /// Construct a new [`CgroupController`] from `config`.
    pub fn new(config: CgroupConfig) -> Arc<Self> {
        let controllers = if config.controllers.is_empty() {
            DEFAULT_CONTROLLERS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            config.controllers
        };
        let mut subtree = Vec::new();
        for c in &controllers {
            if config.subtree_control.iter().any(|s| s == c) {
                subtree.push(c.clone());
            }
        }
        let cpu_max = CgroupCpuMax::new(config.cpu_max.quota_us, config.cpu_max.period_us)
            .unwrap_or_default();
        let use_override = config.tasks.is_none();

        Arc::new(Self {
            writable: AtomicBool::new(config.writable),
            controllers,
            tasks: config.tasks,
            memory_current: AtomicU64::new(config.memory_current),
            pids_current_override: AtomicU64::new(config.pids_current),
            use_pids_override: AtomicBool::new(use_override),
            ev_low: AtomicU64::new(0),
            ev_high: AtomicU64::new(0),
            ev_max: AtomicU64::new(0),
            ev_oom: AtomicU64::new(0),
            ev_oom_kill: AtomicU64::new(0),
            ev_oom_group_kill: AtomicU64::new(0),
            // Initially readable (`IN`), NOT `PRI`, so `epoll(EPOLLPRI)` waits until an event fires!
            memory_events_notifier: Arc::new(AttrNotifier::new(PollEvents::IN)),
            limits: RwLock::new(MutableLimits {
                memory_max: config.memory_max,
                cpu_max,
                pids_max: config.pids_max,
                subtree_control: subtree,
                pressure: MemoryPressure::default(),
                explicit_procs: Vec::new(),
            }),
        })
    }

    #[inline]
    pub fn is_writable(&self) -> bool {
        self.writable.load(Ordering::Acquire)
    }

    pub fn set_writable(&self, writable: bool) {
        self.writable.store(writable, Ordering::Release);
    }

    #[inline]
    pub fn controllers(&self) -> &[String] {
        &self.controllers
    }

    pub fn subtree_control(&self) -> Vec<String> {
        self.limits.read().unwrap().subtree_control.clone()
    }

    /// Apply a Linux cgroup v2 `cgroup.subtree_control` write (`+cpu -memory ...`).
    pub fn apply_subtree_control(&self, raw: &str) -> Result<(), Errno> {
        let mut guard = self.limits.write().unwrap();
        let mut next = guard.subtree_control.clone();
        for tok in raw.split_ascii_whitespace() {
            let (enable, name) = if let Some(n) = tok.strip_prefix('+') {
                (true, n)
            } else if let Some(n) = tok.strip_prefix('-') {
                (false, n)
            } else {
                return Err(Errno::EINVAL);
            };
            if name.is_empty() || !self.controllers.iter().any(|c| c == name) {
                return Err(Errno::EINVAL);
            }
            if enable {
                if !next.iter().any(|c| c == name) {
                    next.push(name.to_string());
                }
            } else {
                next.retain(|c| c != name);
            }
        }
        // Keep canonical controller order.
        let ordered: Vec<String> = self
            .controllers
            .iter()
            .filter(|c| next.iter().any(|n| n == *c))
            .cloned()
            .collect();
        guard.subtree_control = ordered;
        Ok(())
    }

    // --- Memory limit & usage ---

    #[inline]
    pub fn memory_current(&self) -> u64 {
        self.memory_current.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_memory_current(&self, bytes: u64) {
        self.memory_current.store(bytes, Ordering::Release);
    }

    /// Adjust `memory.current` by signed `delta` (clamped at 0), returning the new value.
    pub fn add_memory_current(&self, delta: i64) -> u64 {
        let mut cur = self.memory_current.load(Ordering::Acquire);
        loop {
            let next = if delta >= 0 {
                cur.saturating_add(delta as u64)
            } else {
                cur.saturating_sub(delta.unsigned_abs())
            };
            match self.memory_current.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn memory_max(&self) -> CgroupLimit {
        self.limits.read().unwrap().memory_max
    }

    pub fn set_memory_max(&self, limit: CgroupLimit) {
        self.limits.write().unwrap().memory_max = limit;
    }

    /// Check whether charging `additional_bytes` stays within `memory.max`.
    /// Returns `Err(Errno::ENOMEM)` if it would exceed a finite `memory.max`.
    pub fn check_memory_limit(&self, additional_bytes: u64) -> Result<(), Errno> {
        if let CgroupLimit::Value(max) = self.memory_max() {
            let cur = self.memory_current();
            if cur.saturating_add(additional_bytes) > max {
                return Err(Errno::ENOMEM);
            }
        }
        Ok(())
    }

    // --- CPU limit ---

    pub fn cpu_max(&self) -> CgroupCpuMax {
        self.limits.read().unwrap().cpu_max
    }

    pub fn set_cpu_max(&self, cpu_max: CgroupCpuMax) -> Result<(), Errno> {
        let validated = CgroupCpuMax::new(cpu_max.quota_us, cpu_max.period_us)?;
        self.limits.write().unwrap().cpu_max = validated;
        Ok(())
    }

    /// Atomically parse and apply a `cpu.max` write payload under a single write lock so
    /// a single-token quota update never races with a concurrent period update.
    pub fn apply_cpu_max(&self, raw: &str) -> Result<CgroupCpuMax, Errno> {
        let mut guard = self.limits.write().unwrap();
        let parsed = CgroupCpuMax::parse(raw, guard.cpu_max.period_us)?;
        guard.cpu_max = parsed;
        Ok(parsed)
    }

    // --- PIDs limit & usage ---

    pub fn pids_max(&self) -> CgroupLimit {
        self.limits.read().unwrap().pids_max
    }

    pub fn set_pids_max(&self, limit: CgroupLimit) {
        self.limits.write().unwrap().pids_max = limit;
    }

    /// Live task/process count: reads `TaskTables::alive_tasks().len()` when attached
    /// (unless overridden via [`Self::set_pids_current`]).
    pub fn pids_current(&self) -> u64 {
        if !self.use_pids_override.load(Ordering::Acquire)
            && let Some(tasks) = &self.tasks
        {
            return tasks.alive_tasks().len() as u64;
        }
        self.pids_current_override.load(Ordering::Acquire)
    }

    /// Explicitly set `pids.current` (overrides `TaskTables` count until [`Self::clear_pids_override`]).
    pub fn set_pids_current(&self, count: u64) {
        self.pids_current_override.store(count, Ordering::Release);
        self.use_pids_override.store(true, Ordering::Release);
    }

    /// Revert `pids.current` to reading live `TaskTables` count (if attached).
    pub fn clear_pids_override(&self) {
        if self.tasks.is_some() {
            self.use_pids_override.store(false, Ordering::Release);
        }
    }

    /// Check whether spawning `additional` tasks stays within `pids.max`.
    /// Returns `Err(Errno::EAGAIN)` if it would exceed a finite `pids.max`.
    pub fn check_pids_limit(&self, additional: u64) -> Result<(), Errno> {
        if let CgroupLimit::Value(max) = self.pids_max() {
            let cur = self.pids_current();
            if cur.saturating_add(additional) > max {
                return Err(Errno::EAGAIN);
            }
        }
        Ok(())
    }

    /// Explicitly set PID list reported by `cgroup.procs` when no `TaskTables` is attached.
    pub fn set_explicit_procs(&self, mut pids: Vec<u32>) {
        pids.sort_unstable();
        pids.dedup();
        self.limits.write().unwrap().explicit_procs = pids;
    }

    /// Snapshot live TGIDs belonging to this cgroup (sorted ascending).
    pub fn list_procs(&self, thread: &RegisteredThread) -> Vec<u32> {
        if let Some(tasks) = &self.tasks {
            let mut pids = Vec::new();
            tasks.thread_groups_table().for_each_live(|tg| {
                if tasks.thread_group_live_tasks(tg).unwrap_or(0) > 0
                    && let Some(meta) = tasks.thread_group_meta(thread, tg)
                    && meta.tgid != 0
                {
                    pids.push(meta.tgid);
                }
            });
            pids.sort_unstable();
            pids.dedup();
            return pids;
        }
        self.limits.read().unwrap().explicit_procs.clone()
    }

    // --- `memory.events` counters & `AttrNotifier` ---

    fn counter_for(&self, kind: MemoryEventKind) -> &AtomicU64 {
        match kind {
            MemoryEventKind::Low => &self.ev_low,
            MemoryEventKind::High => &self.ev_high,
            MemoryEventKind::Max => &self.ev_max,
            MemoryEventKind::Oom => &self.ev_oom,
            MemoryEventKind::OomKill => &self.ev_oom_kill,
            MemoryEventKind::OomGroupKill => &self.ev_oom_group_kill,
        }
    }

    /// Increment `memory.events` counter `kind` and synchronously fire `POLLPRI`/`EPOLLPRI`
    /// notifications via [`AttrNotifier::notify`] (caller MUST hold zero kernel locks).
    ///
    /// Returns the new monotonic notification sequence number.
    pub fn record_memory_event(&self, kind: MemoryEventKind) -> u64 {
        self.counter_for(kind).fetch_add(1, Ordering::AcqRel);
        self.memory_events_notifier
            .notify(PollEvents::IN | PollEvents::PRI)
    }

    /// Increment `memory.events` counter `kind` by `delta` and, when `delta > 0`,
    /// synchronously fire a single `POLLPRI`/`EPOLLPRI` notification via
    /// [`AttrNotifier::notify`] (caller MUST hold zero kernel locks).
    ///
    /// Returns `Some(sequence)` when `delta > 0`, or `None` when `delta == 0`.
    pub fn record_memory_event_delta(&self, kind: MemoryEventKind, delta: u64) -> Option<u64> {
        if delta == 0 {
            return None;
        }
        let _ = self
            .counter_for(kind)
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_add(delta))
            });
        Some(
            self.memory_events_notifier
                .notify(PollEvents::IN | PollEvents::PRI),
        )
    }

    /// Lock-safe variant of [`Self::record_memory_event`] for callers holding kernel locks:
    /// bumps the counter and returns `(sequence, DeferredAttrNotify)` to dispatch after
    /// dropping all kernel locks.
    pub fn record_memory_event_deferred(&self, kind: MemoryEventKind) -> (u64, DeferredAttrNotify) {
        self.counter_for(kind).fetch_add(1, Ordering::AcqRel);
        self.memory_events_notifier
            .notify_deferred(PollEvents::IN | PollEvents::PRI)
    }

    /// Snapshot all six `memory.events` counters.
    pub fn memory_events(&self) -> MemoryEventsSnapshot {
        MemoryEventsSnapshot {
            low: self.ev_low.load(Ordering::Acquire),
            high: self.ev_high.load(Ordering::Acquire),
            max: self.ev_max.load(Ordering::Acquire),
            oom: self.ev_oom.load(Ordering::Acquire),
            oom_kill: self.ev_oom_kill.load(Ordering::Acquire),
            oom_group_kill: self.ev_oom_group_kill.load(Ordering::Acquire),
        }
    }

    /// Underlying [`AttrNotifier`] attached to `memory.events` (for `POLLPRI`/`EPOLLPRI`).
    #[inline]
    pub fn memory_events_notifier(&self) -> &Arc<AttrNotifier> {
        &self.memory_events_notifier
    }

    // --- `memory.pressure` (PSI) ---

    pub fn memory_pressure(&self) -> MemoryPressure {
        self.limits.read().unwrap().pressure
    }

    pub fn set_memory_pressure(&self, pressure: MemoryPressure) {
        self.limits.write().unwrap().pressure = pressure;
    }
}

// ---------------------------------------------------------------------------
// Custom `AttrOps` for `memory.events` (with `AttrNotifier`) and `cgroup.procs`
// ---------------------------------------------------------------------------

struct MemoryEventsAttr {
    ctrl: Arc<CgroupController>,
    /// Per-open last-seen `memory_events_notifier` sequence keyed by `AttrContext::open_id`
    /// (matches Linux `kernfs` per-open `of->event` tracking so multiple watchers each
    /// independently receive `POLLPRI`/`EPOLLPRI` until *their* offset-0 read).
    seen_seq: RwLock<HashMap<u64, u64>>,
}

impl MemoryEventsAttr {
    fn new(ctrl: Arc<CgroupController>) -> Arc<Self> {
        Arc::new(Self {
            ctrl,
            seen_seq: RwLock::new(HashMap::new()),
        })
    }
}

impl AttrOps for MemoryEventsAttr {
    fn mode(&self) -> u32 {
        0o444
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn on_open(&self, ctx: &AttrContext) -> Result<(), Errno> {
        let cur = self.ctrl.memory_events_notifier.sequence();
        self.seen_seq.write().unwrap().insert(ctx.open_id, cur);
        Ok(())
    }

    fn on_close(&self, ctx: &AttrContext) {
        self.seen_seq.write().unwrap().remove(&ctx.open_id);
    }

    fn show(&self, ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        // Sample `seq` BEFORE reading the atomic event counters so any concurrent
        // `record_memory_event` that increments after `seq` leaves `sequence() > seq`
        // and never drops a `POLLPRI`/`EPOLLPRI` wakeup.
        let seq = self.ctrl.memory_events_notifier.sequence();
        let ev = self.ctrl.memory_events();
        if ctx.offset == 0 {
            let mut map = self.seen_seq.write().unwrap();
            let entry = map.entry(ctx.open_id).or_insert(0);
            *entry = (*entry).max(seq);
        }
        let _ = writeln!(out, "low {}", ev.low);
        let _ = writeln!(out, "high {}", ev.high);
        let _ = writeln!(out, "max {}", ev.max);
        let _ = writeln!(out, "oom {}", ev.oom);
        let _ = writeln!(out, "oom_kill {}", ev.oom_kill);
        let _ = writeln!(out, "oom_group_kill {}", ev.oom_group_kill);
        Ok(())
    }

    fn poll_readiness(&self, ctx: &AttrContext) -> PollEvents {
        let cur = self.ctrl.memory_events_notifier.sequence();
        let seen = self
            .seen_seq
            .read()
            .unwrap()
            .get(&ctx.open_id)
            .copied()
            .unwrap_or(cur);
        if cur > seen {
            PollEvents::IN | PollEvents::PRI
        } else {
            PollEvents::IN
        }
    }

    fn notifier(&self) -> Option<&AttrNotifier> {
        Some(&self.ctrl.memory_events_notifier)
    }
}

struct CgroupProcsAttr {
    ctrl: Arc<CgroupController>,
    mode: u32,
}

impl AttrOps for CgroupProcsAttr {
    fn mode(&self) -> u32 {
        self.mode
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn show_with_thread(
        &self,
        thread: &RegisteredThread,
        _ctx: &AttrContext,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        for pid in self.ctrl.list_procs(thread) {
            let _ = writeln!(out, "{pid}");
        }
        Ok(())
    }

    fn store(&self, _ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        if !self.ctrl.is_writable() {
            return Err(Errno::EACCES);
        }
        let s = core::str::from_utf8(data)
            .map_err(|_| Errno::EINVAL)?
            .trim();
        if s.is_empty() || s.starts_with('+') || s.starts_with('-') {
            return Err(Errno::EINVAL);
        }
        let pid = s.parse::<u32>().map_err(|_| Errno::EINVAL)?;
        if pid == 0 {
            return Err(Errno::EINVAL);
        }
        if let Some(tasks) = &self.ctrl.tasks {
            if tasks.find_thread_group_by_pid(pid).is_none() {
                return Err(Errno::ESRCH);
            }
        } else {
            let mut guard = self.ctrl.limits.write().unwrap();
            if !guard.explicit_procs.contains(&pid) {
                guard.explicit_procs.push(pid);
                guard.explicit_procs.sort_unstable();
            }
        }
        Ok(data.len())
    }
}

// ---------------------------------------------------------------------------
// Public `CgroupFs` mountable filesystem façade
// ---------------------------------------------------------------------------

/// Mountable Linux cgroup v2 (`cgroup2`) virtual filesystem, typically mounted at
/// `/sys/fs/cgroup`.
pub struct CgroupFs {
    tree: AttrTree,
    controller: Arc<CgroupController>,
}

impl CgroupFs {
    /// Construct a new [`CgroupFs`] populated with all standard cgroup v2 root files.
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        store: Arc<AttrFileStore>,
        config: CgroupConfig,
    ) -> Result<Self, Errno> {
        let writable = config.writable;
        let rw_mode = if writable { 0o644 } else { 0o444 };
        let controller = CgroupController::new(config);
        let tree = AttrTree::new(quiescence, thread, "cgroup2", store)?;

        // 1. `cgroup.controllers` (read-only)
        {
            let ctrl = Arc::clone(&controller);
            tree.add_file(
                thread,
                b"cgroup.controllers",
                ReadOnlyAttr::new(move |_ctx, out| {
                    let line = ctrl.controllers().join(" ");
                    let _ = writeln!(out, "{line}");
                    Ok(())
                }),
            )?;
        }

        // 2. `cgroup.subtree_control` (read/write)
        {
            let ctrl_r = Arc::clone(&controller);
            let ctrl_w = Arc::clone(&controller);
            tree.add_file(
                thread,
                b"cgroup.subtree_control",
                ReadWriteAttr::new(
                    rw_mode,
                    move |_ctx, out| {
                        let enabled = ctrl_r.subtree_control();
                        let _ = writeln!(out, "{}", enabled.join(" "));
                        Ok(())
                    },
                    move |_ctx, data| {
                        if !ctrl_w.is_writable() {
                            return Err(Errno::EACCES);
                        }
                        let raw = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
                        ctrl_w.apply_subtree_control(raw)?;
                        Ok(data.len())
                    },
                ),
            )?;
        }

        // 3. `cgroup.procs`
        tree.add_file(
            thread,
            b"cgroup.procs",
            Arc::new(CgroupProcsAttr {
                ctrl: Arc::clone(&controller),
                mode: rw_mode,
            }),
        )?;

        // 4. `memory.max` (read/write with strict validation)
        {
            let ctrl_r = Arc::clone(&controller);
            let ctrl_w = Arc::clone(&controller);
            tree.add_file(
                thread,
                b"memory.max",
                ReadWriteAttr::new(
                    rw_mode,
                    move |_ctx, out| {
                        let _ = writeln!(out, "{}", ctrl_r.memory_max());
                        Ok(())
                    },
                    move |_ctx, data| {
                        if !ctrl_w.is_writable() {
                            return Err(Errno::EACCES);
                        }
                        let raw = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
                        let parsed = CgroupLimit::parse(raw)?;
                        ctrl_w.set_memory_max(parsed);
                        Ok(data.len())
                    },
                ),
            )?;
        }

        // 5. `memory.current` (read-only)
        {
            let ctrl = Arc::clone(&controller);
            tree.add_file(
                thread,
                b"memory.current",
                ReadOnlyAttr::new(move |_ctx, out| {
                    let _ = writeln!(out, "{}", ctrl.memory_current());
                    Ok(())
                }),
            )?;
        }

        // 6. `memory.events` (read-only + pollable `AttrNotifier` for `POLLPRI`/`EPOLLPRI`)
        tree.add_file(
            thread,
            b"memory.events",
            MemoryEventsAttr::new(Arc::clone(&controller)),
        )?;

        // 7. `memory.pressure` (PSI read-only)
        {
            let ctrl = Arc::clone(&controller);
            tree.add_file(
                thread,
                b"memory.pressure",
                ReadOnlyAttr::new(move |_ctx, out| {
                    let p = ctrl.memory_pressure();
                    let _ = writeln!(
                        out,
                        "some avg10={:.2} avg60={:.2} avg300={:.2} total={}",
                        p.some.avg10, p.some.avg60, p.some.avg300, p.some.total_us
                    );
                    let _ = writeln!(
                        out,
                        "full avg10={:.2} avg60={:.2} avg300={:.2} total={}",
                        p.full.avg10, p.full.avg60, p.full.avg300, p.full.total_us
                    );
                    Ok(())
                }),
            )?;
        }

        // 8. `cpu.max` (read/write with strict validation)
        {
            let ctrl_r = Arc::clone(&controller);
            let ctrl_w = Arc::clone(&controller);
            tree.add_file(
                thread,
                b"cpu.max",
                ReadWriteAttr::new(
                    rw_mode,
                    move |_ctx, out| {
                        let _ = writeln!(out, "{}", ctrl_r.cpu_max());
                        Ok(())
                    },
                    move |_ctx, data| {
                        if !ctrl_w.is_writable() {
                            return Err(Errno::EACCES);
                        }
                        let raw = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
                        let _ = ctrl_w.apply_cpu_max(raw)?;
                        Ok(data.len())
                    },
                ),
            )?;
        }

        // 9. `pids.max` (read/write with strict validation)
        {
            let ctrl_r = Arc::clone(&controller);
            let ctrl_w = Arc::clone(&controller);
            tree.add_file(
                thread,
                b"pids.max",
                ReadWriteAttr::new(
                    rw_mode,
                    move |_ctx, out| {
                        let _ = writeln!(out, "{}", ctrl_r.pids_max());
                        Ok(())
                    },
                    move |_ctx, data| {
                        if !ctrl_w.is_writable() {
                            return Err(Errno::EACCES);
                        }
                        let raw = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
                        let parsed = CgroupLimit::parse(raw)?;
                        ctrl_w.set_pids_max(parsed);
                        Ok(data.len())
                    },
                ),
            )?;
        }

        // 10. `pids.current` (read-only)
        {
            let ctrl = Arc::clone(&controller);
            tree.add_file(
                thread,
                b"pids.current",
                ReadOnlyAttr::new(move |_ctx, out| {
                    let _ = writeln!(out, "{}", ctrl.pids_current());
                    Ok(())
                }),
            )?;
        }

        Ok(Self { tree, controller })
    }

    /// Underlying per-FS [`Filesystem`] to mount at `/sys/fs/cgroup` in [`crate::Vfs`].
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        self.tree.filesystem()
    }

    /// Live [`CgroupController`] for updating usage, bumping events, and enforcing limits.
    #[inline]
    pub fn controller(&self) -> &Arc<CgroupController> {
        &self.controller
    }

    /// Underlying [`AttrTree`] for registering custom cgroup files if needed.
    #[inline]
    pub fn tree(&self) -> &AttrTree {
        &self.tree
    }
}
