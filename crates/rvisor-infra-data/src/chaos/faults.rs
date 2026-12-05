//! Fault-injection configuration, event audit log, and shared [`FaultController`].

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::rng::ChaosRng;

/// Default cap on retained [`FaultEvent`] records in [`FaultController`].
pub const DEFAULT_MAX_FAULT_EVENTS: usize = 4_096;

/// Declarative fault-injection knobs for a seeded chaos run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChaosFaultConfig {
    /// Kill the current Raft leader mid-commit every `N` steps (`0` disables leader kills).
    pub leader_kill_interval_steps: usize,
    /// Probability `(num, den)` per chaos step of installing a directed asymmetric partition
    /// `src -> dst` (while `dst -> src` continues delivering).
    pub asymmetric_partition_chance: (u32, u32),
    /// Probability `(num, den)` per `RVRF` frame of dropping the frame in the proxy.
    pub packet_drop_chance: (u32, u32),
    /// Probability `(num, den)` per `RVRF` frame of holding and reordering adjacent frames.
    pub packet_reorder_chance: (u32, u32),
    /// Maximum absolute per-node clock skew in milliseconds (`±max_clock_skew_ms`).
    pub max_clock_skew_ms: i64,
    /// Probability `(num, den)` per durable log write of pre-write `ENOSPC` refusal.
    pub disk_enospc_chance: (u32, u32),
    /// Probability `(num, den)` per durable log write of post-write `fdatasync` error
    /// returning ambiguous `DataError::Timeout` after the underlying append succeeds.
    pub disk_fsync_error_chance: (u32, u32),
}

impl Default for ChaosFaultConfig {
    fn default() -> Self {
        Self {
            leader_kill_interval_steps: 10,
            asymmetric_partition_chance: (1, 5),
            packet_drop_chance: (1, 20),
            packet_reorder_chance: (1, 25),
            max_clock_skew_ms: 500,
            disk_enospc_chance: (1, 14),
            disk_fsync_error_chance: (1, 14),
        }
    }
}

impl ChaosFaultConfig {
    /// Baseline configuration with all fault injection disabled.
    pub const fn none() -> Self {
        Self {
            leader_kill_interval_steps: 0,
            asymmetric_partition_chance: (0, 1),
            packet_drop_chance: (0, 1),
            packet_reorder_chance: (0, 1),
            max_clock_skew_ms: 0,
            disk_enospc_chance: (0, 1),
            disk_fsync_error_chance: (0, 1),
        }
    }

    /// Higher-intensity fault configuration for stress runs.
    pub const fn aggressive() -> Self {
        Self {
            leader_kill_interval_steps: 6,
            asymmetric_partition_chance: (1, 3),
            packet_drop_chance: (1, 10),
            packet_reorder_chance: (1, 12),
            max_clock_skew_ms: 1_500,
            disk_enospc_chance: (1, 8),
            disk_fsync_error_chance: (1, 8),
        }
    }
}

/// Classification of an injected or healed fault event.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum FaultKind {
    LeaderKillMidCommit,
    LeaderRestart,
    AsymmetricPartition,
    PartitionHeal,
    PacketDrop,
    PacketReorder,
    ClockSkew,
    DiskEnospc,
    DiskFsyncError,
}

/// Single audit record emitted when a fault is injected or healed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FaultEvent {
    pub step: usize,
    pub kind: FaultKind,
    pub node_id: Option<u64>,
    pub peer_id: Option<u64>,
    pub detail: String,
}

/// Per-node one-shot armed disk fault counters.
#[derive(Default, Debug)]
struct ArmedDiskFaults {
    enospc: u32,
    fsync_error: u32,
}

/// Action chosen by [`FaultController`] for an in-flight `RVRF` frame on edge `src -> dst`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PacketAction {
    Deliver,
    DropPartition,
    DropPacket,
    Reorder,
}

/// Thread-safe coordinator for deterministic fault injection, partition matrix, metrics, and
/// bounded fault audit logging across a chaos run.
#[derive(Debug)]
pub struct FaultController {
    config: ChaosFaultConfig,
    active: AtomicBool,
    current_step: AtomicUsize,
    net_rng: Mutex<ChaosRng>,
    disk_rng: Mutex<ChaosRng>,
    partitions: Mutex<HashSet<(u64, u64)>>,
    armed_disk: Mutex<HashMap<u64, ArmedDiskFaults>>,
    events: Mutex<Vec<FaultEvent>>,
    max_events: usize,
    packets_dropped: AtomicU64,
    packets_reordered: AtomicU64,
    disk_enospc_injected: AtomicU64,
    disk_fsync_errors_injected: AtomicU64,
}

impl FaultController {
    /// Create a new controller seeded from `seed` with fault injection initially enabled.
    pub fn new(seed: u64, config: ChaosFaultConfig) -> Self {
        let root = ChaosRng::new(seed);
        Self {
            config,
            active: AtomicBool::new(true),
            current_step: AtomicUsize::new(0),
            net_rng: Mutex::new(root.fork("chaos-net")),
            disk_rng: Mutex::new(root.fork("chaos-disk")),
            partitions: Mutex::new(HashSet::new()),
            armed_disk: Mutex::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            max_events: DEFAULT_MAX_FAULT_EVENTS,
            packets_dropped: AtomicU64::new(0),
            packets_reordered: AtomicU64::new(0),
            disk_enospc_injected: AtomicU64::new(0),
            disk_fsync_errors_injected: AtomicU64::new(0),
        }
    }

    /// Return the configured fault parameters.
    pub fn config(&self) -> &ChaosFaultConfig {
        &self.config
    }

    /// Update the logical chaos step tagged onto subsequent [`FaultEvent`] records.
    pub fn set_step(&self, step: usize) {
        self.current_step.store(step, Ordering::Release);
    }

    /// Return the current logical chaos step.
    pub fn step(&self) -> usize {
        self.current_step.load(Ordering::Acquire)
    }

    /// Enable or disable probabilistic fault injection globally.
    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    /// Returns `true` when fault injection is active.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Disable all probabilistic faults, clear all asymmetric partitions, and disarm all one-shot
    /// disk faults (used before final heal & invariant audit).
    pub fn disable_all(&self) {
        self.active.store(false, Ordering::Release);
        self.heal_all_partitions();
        self.armed_disk
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Record a fault event in the bounded audit log.
    pub fn record_event(
        &self,
        kind: FaultKind,
        node_id: Option<u64>,
        peer_id: Option<u64>,
        detail: impl Into<String>,
    ) {
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if events.len() < self.max_events {
            events.push(FaultEvent {
                step: self.step(),
                kind,
                node_id,
                peer_id,
                detail: detail.into(),
            });
        }
    }

    /// Snapshot all recorded [`FaultEvent`] entries.
    pub fn fault_log(&self) -> Vec<FaultEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Block directed network traffic `src -> dst` while leaving `dst -> src` unaffected.
    pub fn add_asymmetric_partition(&self, src: u64, dst: u64) -> bool {
        let inserted = self
            .partitions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((src, dst));
        if inserted {
            self.record_event(
                FaultKind::AsymmetricPartition,
                Some(src),
                Some(dst),
                format!("blocked directed link {src} -> {dst}"),
            );
        }
        inserted
    }

    /// Remove a directed partition `src -> dst`.
    pub fn heal_partition(&self, src: u64, dst: u64) -> bool {
        let removed = self
            .partitions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(src, dst));
        if removed {
            self.record_event(
                FaultKind::PartitionHeal,
                Some(src),
                Some(dst),
                format!("healed directed link {src} -> {dst}"),
            );
        }
        removed
    }

    /// Heal every active directed partition.
    pub fn heal_all_partitions(&self) {
        let drained: Vec<(u64, u64)> = {
            let mut guard = self.partitions.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().collect()
        };
        for (src, dst) in drained {
            self.record_event(
                FaultKind::PartitionHeal,
                Some(src),
                Some(dst),
                format!("healed directed link {src} -> {dst}"),
            );
        }
    }

    /// Returns `true` if directed link `src -> dst` is currently partitioned.
    pub fn is_partitioned(&self, src: u64, dst: u64) -> bool {
        self.partitions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(src, dst))
    }

    /// Deterministically arm one upcoming pre-write `ENOSPC` injection for `node_id`.
    pub fn arm_disk_enospc(&self, node_id: u64) {
        let mut guard = self.armed_disk.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(node_id).or_default();
        entry.enospc = entry.enospc.saturating_add(1);
    }

    /// Deterministically arm one upcoming post-write `fdatasync` error injection for `node_id`.
    pub fn arm_disk_fsync_error(&self, node_id: u64) {
        let mut guard = self.armed_disk.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(node_id).or_default();
        entry.fsync_error = entry.fsync_error.saturating_add(1);
    }

    /// Decide whether a durable write on `node_id` should fail pre-write with `ENOSPC`.
    pub fn should_inject_disk_enospc(&self, node_id: u64) -> bool {
        if !self.is_active() {
            return false;
        }
        {
            let mut guard = self.armed_disk.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&node_id)
                && entry.enospc > 0
            {
                entry.enospc -= 1;
                self.disk_enospc_injected.fetch_add(1, Ordering::Relaxed);
                self.record_event(
                    FaultKind::DiskEnospc,
                    Some(node_id),
                    None,
                    "armed pre-write ENOSPC injected",
                );
                return true;
            }
        }
        let (num, den) = self.config.disk_enospc_chance;
        if num == 0 || den == 0 {
            return false;
        }
        let hit = self
            .disk_rng
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chance(num, den);
        if hit {
            self.disk_enospc_injected.fetch_add(1, Ordering::Relaxed);
            self.record_event(
                FaultKind::DiskEnospc,
                Some(node_id),
                None,
                "seeded pre-write ENOSPC injected",
            );
        }
        hit
    }

    /// Decide whether a durable write on `node_id` should return a post-write `fdatasync`
    /// error (`DataError::Timeout`) after the underlying append succeeded.
    pub fn should_inject_disk_fsync_error(&self, node_id: u64) -> bool {
        if !self.is_active() {
            return false;
        }
        {
            let mut guard = self.armed_disk.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&node_id)
                && entry.fsync_error > 0
            {
                entry.fsync_error -= 1;
                self.disk_fsync_errors_injected
                    .fetch_add(1, Ordering::Relaxed);
                self.record_event(
                    FaultKind::DiskFsyncError,
                    Some(node_id),
                    None,
                    "armed post-write fdatasync error injected",
                );
                return true;
            }
        }
        let (num, den) = self.config.disk_fsync_error_chance;
        if num == 0 || den == 0 {
            return false;
        }
        let hit = self
            .disk_rng
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chance(num, den);
        if hit {
            self.disk_fsync_errors_injected
                .fetch_add(1, Ordering::Relaxed);
            self.record_event(
                FaultKind::DiskFsyncError,
                Some(node_id),
                None,
                "seeded post-write fdatasync error injected",
            );
        }
        hit
    }

    /// Decide how the TCP `RVRF` proxy should handle a frame on directed edge `src -> dst`.
    pub fn decide_packet_action(&self, src: u64, dst: u64) -> PacketAction {
        if self.is_partitioned(src, dst) {
            self.packets_dropped.fetch_add(1, Ordering::Relaxed);
            return PacketAction::DropPartition;
        }
        if !self.is_active() {
            return PacketAction::Deliver;
        }
        let (drop_num, drop_den) = self.config.packet_drop_chance;
        let (reorder_num, reorder_den) = self.config.packet_reorder_chance;
        if (drop_num == 0 || drop_den == 0) && (reorder_num == 0 || reorder_den == 0) {
            return PacketAction::Deliver;
        }
        let mut rng = self.net_rng.lock().unwrap_or_else(|e| e.into_inner());
        if drop_num > 0 && drop_den > 0 && rng.chance(drop_num, drop_den) {
            drop(rng);
            self.packets_dropped.fetch_add(1, Ordering::Relaxed);
            self.record_event(
                FaultKind::PacketDrop,
                Some(src),
                Some(dst),
                format!("dropped RVRF frame on {src} -> {dst}"),
            );
            return PacketAction::DropPacket;
        }
        if reorder_num > 0 && reorder_den > 0 && rng.chance(reorder_num, reorder_den) {
            drop(rng);
            self.packets_reordered.fetch_add(1, Ordering::Relaxed);
            self.record_event(
                FaultKind::PacketReorder,
                Some(src),
                Some(dst),
                format!("reordered RVRF frame on {src} -> {dst}"),
            );
            return PacketAction::Reorder;
        }
        PacketAction::Deliver
    }

    /// Record a direct one-shot `ENOSPC` injection from a [`super::log::FaultInjectingDataLog`].
    pub fn record_disk_enospc_injected(&self, node_id: u64, detail: impl Into<String>) {
        self.disk_enospc_injected.fetch_add(1, Ordering::Relaxed);
        self.record_event(FaultKind::DiskEnospc, Some(node_id), None, detail);
    }

    /// Record a direct one-shot `fdatasync` error injection from a
    /// [`super::log::FaultInjectingDataLog`].
    pub fn record_disk_fsync_error_injected(&self, node_id: u64, detail: impl Into<String>) {
        self.disk_fsync_errors_injected
            .fetch_add(1, Ordering::Relaxed);
        self.record_event(FaultKind::DiskFsyncError, Some(node_id), None, detail);
    }

    pub fn packets_dropped(&self) -> u64 {
        self.packets_dropped.load(Ordering::Relaxed)
    }

    pub fn packets_reordered(&self) -> u64 {
        self.packets_reordered.load(Ordering::Relaxed)
    }

    pub fn disk_enospc_injected(&self) -> u64 {
        self.disk_enospc_injected.load(Ordering::Relaxed)
    }

    pub fn disk_fsync_errors_injected(&self) -> u64 {
        self.disk_fsync_errors_injected.load(Ordering::Relaxed)
    }
}
