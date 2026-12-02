#![forbid(unsafe_code)]

//! Head-to-head release evaluation benchmark comparing `rvisor-infra-volume`'s native integer-keyed
//! lease state machine against `rvisor-lease` (`VolumeLeaseAdapter` and `LeaseEngine`) for
//! Issue #110.
//!
//! Run in release mode for authoritative numbers:
//! ```sh
//! cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Under `cfg!(debug_assertions)`, iteration counts scale down so `cargo xtask test rvisor-infra-volume`
//! (`--include-ignored`) verifies every path in < 1 second without bitrot.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_volume::{
    DirLeaseEpoch, InodeId, LeaseEpoch, LeaseMode as VolLeaseMode, LocalWalVolumeLog, ManualClock,
    ROOT_INODE, RecallNotice as VolRecallNotice, RecallReason, VolumeConfig, VolumeId,
    VolumeMessage, VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeService,
    VolumeServiceConfig,
};
use rvisor_lease::{
    AcquireOutcome, FencingToken, LeaseCommand, LeaseConfig, LeaseEngine, LeaseMode,
    VolumeLeaseAdapter, VolumeResourceKey, decode_command, decode_snapshot, encode_command,
    encode_snapshot,
};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch};

const VOL_ID: VolumeId = 42;
const RECALL_SILENCE_MS: u64 = 5_000;
const LEADER_GRACE_MS: u64 = 10_000;

fn scale(release_n: usize, debug_n: usize) -> usize {
    if cfg!(debug_assertions) {
        debug_n
    } else {
        release_n
    }
}

fn job(seq: u64) -> JobId {
    JobId::new(1, seq)
}

#[derive(Copy, Clone, Debug)]
struct TrialMetrics {
    wall_ms: f64,
    ns_per_op: f64,
    mops: f64,
}

impl TrialMetrics {
    fn from_duration(ops: usize, dur: Duration) -> Self {
        let secs = dur.as_secs_f64();
        let wall_ms = secs * 1_000.0;
        let ns_per_op = (secs * 1e9) / (ops as f64);
        let mops = (ops as f64) / secs / 1e6;
        Self {
            wall_ms,
            ns_per_op,
            mops,
        }
    }
}

fn summarize(label: &str, ops_label: &str, mut trials: Vec<TrialMetrics>) -> TrialMetrics {
    assert!(!trials.is_empty());
    trials.sort_by(|a, b| a.ns_per_op.total_cmp(&b.ns_per_op));
    let min = trials[0];
    let med = trials[trials.len() / 2];
    let max = trials[trials.len() - 1];
    println!(
        "  {label:<44} | med {med_ns:>7.1} ns/{ops_label} (min {min_ns:>6.1}, max {max_ns:>7.1}) | {med_mops:>7.2} M/s ({min_mops:.2}..{max_mops:.2}) | wall {wall:>6.2} ms",
        med_ns = med.ns_per_op,
        min_ns = min.ns_per_op,
        max_ns = max.ns_per_op,
        med_mops = med.mops,
        min_mops = max.mops, // fastest ns/op corresponds to highest M/s; min M/s is max ns/op
        max_mops = min.mops,
        wall = med.wall_ms,
    );
    med
}

fn summarize_wall(label: &str, mut wall_ms: Vec<f64>) -> f64 {
    assert!(!wall_ms.is_empty());
    wall_ms.sort_by(|a, b| a.total_cmp(b));
    let min = wall_ms[0];
    let med = wall_ms[wall_ms.len() / 2];
    let max = wall_ms[wall_ms.len() - 1];
    println!("  {label:<44} | med {med:>7.3} ms (min {min:>7.3}, max {max:>7.3} ms)");
    med
}

// ---------------------------------------------------------------------------
// Exact native lease-table model mirroring `crates/rvisor-infra-volume/src/service.rs`
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct NativeRecallState {
    issued_at_ms: u64,
    silence_deadline_ms: u64,
    last_bytes_remaining: Option<u64>,
    reason: RecallReason,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct NativeFileLease {
    job_id: JobId,
    mode: VolLeaseMode,
    epoch: LeaseEpoch,
    recall: Option<NativeRecallState>,
}

#[derive(Clone, Debug)]
struct NativeDirLease {
    dir_inode: InodeId,
    job_id: JobId,
    epoch: DirLeaseEpoch,
    ino_start: InodeId,
    ino_count: u32,
    used_inodes: BTreeSet<InodeId>,
    nested_dirs: BTreeSet<InodeId>,
    recall: Option<NativeRecallState>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct RecallExpiryEntry {
    deadline_ms: u64,
    inode: InodeId,
    job_id: JobId,
    epoch: LeaseEpoch,
}

struct NativeVolumeLeaseTable {
    recall_silence_ms: u64,
    leader_grace_ms: u64,
    next_lease_epoch: LeaseEpoch,
    next_inode: InodeId,
    file_leases: BTreeMap<InodeId, BTreeMap<JobId, NativeFileLease>>,
    dir_leases: BTreeMap<InodeId, NativeDirLease>,
    dir_lease_owner_by_inode: BTreeMap<InodeId, InodeId>,
    pauses: BTreeMap<JobId, u64>,
    leader_grace_until_ms: u64,
    recall_heap: BinaryHeap<Reverse<RecallExpiryEntry>>,
    use_recall_heap: bool,
}

impl NativeVolumeLeaseTable {
    fn new(use_recall_heap: bool) -> Self {
        Self {
            recall_silence_ms: RECALL_SILENCE_MS,
            leader_grace_ms: LEADER_GRACE_MS,
            next_lease_epoch: 1,
            next_inode: 100_000,
            file_leases: BTreeMap::new(),
            dir_leases: BTreeMap::new(),
            dir_lease_owner_by_inode: BTreeMap::new(),
            pauses: BTreeMap::new(),
            leader_grace_until_ms: 0,
            recall_heap: BinaryHeap::new(),
            use_recall_heap,
        }
    }

    #[inline]
    fn effective_deadline(&self, recall: &NativeRecallState, job_id: JobId) -> u64 {
        let pause = self.pauses.get(&job_id).copied().unwrap_or(0);
        recall
            .silence_deadline_ms
            .max(pause)
            .max(self.leader_grace_until_ms)
    }

    #[inline]
    fn acquire_file(&mut self, inode: InodeId, job_id: JobId, mode: VolLeaseMode) -> LeaseEpoch {
        if let Some(existing) = self.file_leases.get(&inode).and_then(|m| m.get(&job_id))
            && existing.mode == mode
        {
            return existing.epoch;
        }
        let epoch = self.next_lease_epoch;
        self.next_lease_epoch = self.next_lease_epoch.saturating_add(1);
        self.file_leases.entry(inode).or_default().insert(
            job_id,
            NativeFileLease {
                job_id,
                mode,
                epoch,
                recall: None,
            },
        );
        epoch
    }

    #[inline]
    fn check_file(&self, inode: InodeId, job_id: JobId, epoch: LeaseEpoch) -> bool {
        self.file_leases
            .get(&inode)
            .and_then(|m| m.get(&job_id))
            .is_some_and(|l| l.epoch == epoch)
    }

    #[inline]
    fn release_file(&mut self, inode: InodeId, job_id: JobId, epoch: LeaseEpoch) -> bool {
        let expected = self
            .file_leases
            .get(&inode)
            .and_then(|m| m.get(&job_id))
            .map(|l| l.epoch);
        if expected != Some(epoch) {
            return false;
        }
        if let Some(leases) = self.file_leases.get_mut(&inode) {
            leases.remove(&job_id);
            if leases.is_empty() {
                self.file_leases.remove(&inode);
            }
        }
        true
    }

    fn issue_file_recall(
        &mut self,
        inode: InodeId,
        target: JobId,
        reason: RecallReason,
        now_ms: u64,
    ) -> bool {
        let deadline = now_ms.saturating_add(self.recall_silence_ms);
        let Some(lease) = self
            .file_leases
            .get_mut(&inode)
            .and_then(|m| m.get_mut(&target))
        else {
            return false;
        };
        if lease.recall.is_some() {
            return false;
        }
        let recall = NativeRecallState {
            issued_at_ms: now_ms,
            silence_deadline_ms: deadline,
            last_bytes_remaining: None,
            reason,
        };
        lease.recall = Some(recall);
        let epoch = lease.epoch;
        if self.use_recall_heap {
            let eff = self.effective_deadline(&recall, target);
            self.recall_heap.push(Reverse(RecallExpiryEntry {
                deadline_ms: eff,
                inode,
                job_id: target,
                epoch,
            }));
        }
        true
    }

    fn report_file_progress(
        &mut self,
        inode: InodeId,
        job_id: JobId,
        epoch: LeaseEpoch,
        bytes_remaining: u64,
        now_ms: u64,
    ) -> bool {
        let new_deadline = now_ms.saturating_add(self.recall_silence_ms);
        let Some(lease) = self
            .file_leases
            .get_mut(&inode)
            .and_then(|m| m.get_mut(&job_id))
        else {
            return false;
        };
        if lease.epoch != epoch {
            return false;
        }
        let Some(recall) = &mut lease.recall else {
            return false;
        };
        if recall
            .last_bytes_remaining
            .is_none_or(|prev| bytes_remaining < prev)
        {
            recall.silence_deadline_ms = recall.silence_deadline_ms.max(new_deadline);
            recall.last_bytes_remaining = Some(bytes_remaining);
            true
        } else {
            false
        }
    }

    fn announce_pause(&mut self, job_id: JobId, until_ms: u64) {
        let entry = self.pauses.entry(job_id).or_insert(0);
        *entry = (*entry).max(until_ms);
    }

    fn on_leader_change(&mut self, now_ms: u64) {
        let grace_until_ms = now_ms.saturating_add(self.leader_grace_ms);
        self.leader_grace_until_ms = self.leader_grace_until_ms.max(grace_until_ms);
        if !self.use_recall_heap {
            // Mirrors current `service.rs` `LogCommand::LeaderChange` (lines 3136-3150).
            for leases in self.file_leases.values_mut() {
                for lease in leases.values_mut() {
                    if let Some(recall) = &mut lease.recall {
                        recall.silence_deadline_ms = recall.silence_deadline_ms.max(grace_until_ms);
                    }
                }
            }
            for dl in self.dir_leases.values_mut() {
                if let Some(recall) = &mut dl.recall {
                    recall.silence_deadline_ms = recall.silence_deadline_ms.max(grace_until_ms);
                }
            }
        }
    }

    fn tick_file_recalls(&mut self, now_ms: u64) -> usize {
        if self.use_recall_heap {
            if now_ms < self.leader_grace_until_ms {
                return 0;
            }
            let mut revoked = 0usize;
            let mut rescheduled = Vec::new();
            while let Some(&Reverse(top)) = self.recall_heap.peek() {
                if top.deadline_ms > now_ms {
                    break;
                }
                self.recall_heap.pop();
                let Some(lease) = self
                    .file_leases
                    .get(&top.inode)
                    .and_then(|m| m.get(&top.job_id))
                else {
                    continue;
                };
                if lease.epoch != top.epoch {
                    continue;
                }
                let Some(recall) = &lease.recall else {
                    continue;
                };
                let eff = self.effective_deadline(recall, top.job_id);
                if now_ms >= eff {
                    if let Some(leases) = self.file_leases.get_mut(&top.inode) {
                        leases.remove(&top.job_id);
                        if leases.is_empty() {
                            self.file_leases.remove(&top.inode);
                        }
                    }
                    revoked += 1;
                } else {
                    rescheduled.push(RecallExpiryEntry {
                        deadline_ms: eff,
                        inode: top.inode,
                        job_id: top.job_id,
                        epoch: top.epoch,
                    });
                }
            }
            for entry in rescheduled {
                self.recall_heap.push(Reverse(entry));
            }
            return revoked;
        }

        // Mirrors current `service.rs` `tick_timeouts_locked` full scan (lines 1245-1274).
        let mut expired = Vec::new();
        for (&ino, leases) in &self.file_leases {
            for (&job_id, lease) in leases {
                if let Some(recall) = &lease.recall {
                    let deadline = self.effective_deadline(recall, job_id);
                    if now_ms >= deadline {
                        expired.push((ino, job_id, lease.epoch));
                    }
                }
            }
        }
        let count = expired.len();
        for (ino, job_id, epoch) in expired {
            let _ = self.release_file(ino, job_id, epoch);
        }
        count
    }

    fn acquire_dir(
        &mut self,
        dir_inode: InodeId,
        job_id: JobId,
        reserved_ino_count: u32,
    ) -> (DirLeaseEpoch, InodeId) {
        let epoch = self.next_lease_epoch;
        self.next_lease_epoch = self.next_lease_epoch.saturating_add(1);
        let ino_start = self.next_inode;
        self.next_inode += u64::from(reserved_ino_count);
        self.dir_leases.insert(
            dir_inode,
            NativeDirLease {
                dir_inode,
                job_id,
                epoch,
                ino_start,
                ino_count: reserved_ino_count,
                used_inodes: BTreeSet::new(),
                nested_dirs: BTreeSet::new(),
                recall: None,
            },
        );
        self.dir_lease_owner_by_inode.insert(dir_inode, dir_inode);
        (epoch, ino_start)
    }

    fn add_nested_dir(&mut self, root_dir: InodeId, nested_ino: InodeId) {
        if let Some(dl) = self.dir_leases.get_mut(&root_dir) {
            let range_end = dl.ino_start + u64::from(dl.ino_count);
            debug_assert!(nested_ino >= dl.ino_start && nested_ino < range_end);
            dl.used_inodes.insert(nested_ino);
            dl.nested_dirs.insert(nested_ino);
        }
        self.dir_lease_owner_by_inode.insert(nested_ino, root_dir);
    }

    #[inline]
    fn conflicting_dir_lease(&self, dir_inode: InodeId, caller: JobId) -> Option<(InodeId, JobId)> {
        let &root_dir = self.dir_lease_owner_by_inode.get(&dir_inode)?;
        let dl = self.dir_leases.get(&root_dir)?;
        (dl.job_id != caller).then_some((root_dir, dl.job_id))
    }

    fn release_dir(&mut self, dir_inode: InodeId) {
        if let Some(dl) = self.dir_leases.remove(&dir_inode) {
            self.dir_lease_owner_by_inode.remove(&dl.dir_inode);
            for nested in dl.nested_dirs {
                self.dir_lease_owner_by_inode.remove(&nested);
            }
        }
    }

    fn quiesce_all(&mut self, now_ms: u64) -> (Vec<JobId>, Vec<VolRecallNotice>) {
        let mut holders = BTreeSet::new();
        for leases in self.file_leases.values() {
            for &j in leases.keys() {
                holders.insert(j);
            }
        }
        for dl in self.dir_leases.values() {
            holders.insert(dl.job_id);
        }
        let deadline = now_ms.saturating_add(self.recall_silence_ms);
        let mut notices = Vec::new();
        for (&inode, leases) in &mut self.file_leases {
            for (&_job_id, lease) in leases.iter_mut() {
                if lease.recall.is_none() {
                    lease.recall = Some(NativeRecallState {
                        issued_at_ms: now_ms,
                        silence_deadline_ms: deadline,
                        last_bytes_remaining: None,
                        reason: RecallReason::SnapshotQuiesce,
                    });
                    notices.push(VolRecallNotice::FileRecall {
                        volume_id: VOL_ID,
                        inode,
                        epoch: lease.epoch,
                        reason: RecallReason::SnapshotQuiesce,
                    });
                }
            }
        }
        for (&dir_inode, dl) in &mut self.dir_leases {
            if dl.recall.is_none() {
                dl.recall = Some(NativeRecallState {
                    issued_at_ms: now_ms,
                    silence_deadline_ms: deadline,
                    last_bytes_remaining: None,
                    reason: RecallReason::SnapshotQuiesce,
                });
                notices.push(VolRecallNotice::DirRecall {
                    volume_id: VOL_ID,
                    dir_inode,
                    epoch: dl.epoch,
                    reason: RecallReason::SnapshotQuiesce,
                });
            }
        }
        (holders.into_iter().collect(), notices)
    }

    /// Compact integer-only binary snapshot of active file leases (for W4d size & speed comparison).
    fn encode_compact_snapshot(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.file_leases.len() * 40 + 32);
        out.extend_from_slice(b"RVVN");
        out.extend_from_slice(&self.next_lease_epoch.to_le_bytes());
        out.extend_from_slice(&self.leader_grace_until_ms.to_le_bytes());
        out.extend_from_slice(&(self.pauses.len() as u32).to_le_bytes());
        for (&j, &until) in &self.pauses {
            out.extend_from_slice(&j.shard.to_le_bytes());
            out.extend_from_slice(&j.sequence.to_le_bytes());
            out.extend_from_slice(&until.to_le_bytes());
        }
        out.extend_from_slice(&(self.file_leases.len() as u32).to_le_bytes());
        for (&ino, leases) in &self.file_leases {
            out.extend_from_slice(&ino.to_le_bytes());
            out.extend_from_slice(&(leases.len() as u32).to_le_bytes());
            for (&j, l) in leases {
                out.extend_from_slice(&j.shard.to_le_bytes());
                out.extend_from_slice(&j.sequence.to_le_bytes());
                out.push(l.mode as u8);
                out.extend_from_slice(&l.epoch.to_le_bytes());
                match &l.recall {
                    None => out.push(0),
                    Some(r) => {
                        out.push(1);
                        out.extend_from_slice(&r.issued_at_ms.to_le_bytes());
                        out.extend_from_slice(&r.silence_deadline_ms.to_le_bytes());
                        out.push(r.reason as u8);
                    }
                }
            }
        }
        out
    }

    fn decode_compact_snapshot(bytes: &[u8]) -> usize {
        let mut pos = 0usize;
        assert_eq!(&bytes[pos..pos + 4], b"RVVN");
        pos += 4;
        let _next_ep = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let _grace = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let n_pauses = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        let mut pauses = BTreeMap::new();
        for _ in 0..n_pauses {
            let shard = u16::from_le_bytes(bytes[pos..pos + 2].try_into().unwrap());
            pos += 2;
            let seq = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
            pos += 8;
            let until = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
            pos += 8;
            pauses.insert(JobId::new(shard, seq), until);
        }
        let n_inodes = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        let mut map: BTreeMap<InodeId, BTreeMap<JobId, NativeFileLease>> = BTreeMap::new();
        let mut count = 0usize;
        for _ in 0..n_inodes {
            let ino = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
            pos += 8;
            let n_holders = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            let mut inner = BTreeMap::new();
            for _ in 0..n_holders {
                let shard = u16::from_le_bytes(bytes[pos..pos + 2].try_into().unwrap());
                pos += 2;
                let seq = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
                pos += 8;
                let mode = VolLeaseMode::from_u8(bytes[pos]).unwrap();
                pos += 1;
                let epoch = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
                pos += 8;
                let recall = if bytes[pos] == 0 {
                    pos += 1;
                    None
                } else {
                    pos += 1;
                    let issued_at_ms = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
                    pos += 8;
                    let silence_deadline_ms =
                        u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
                    pos += 8;
                    let reason = RecallReason::from_u8(bytes[pos]).unwrap();
                    pos += 1;
                    Some(NativeRecallState {
                        issued_at_ms,
                        silence_deadline_ms,
                        last_bytes_remaining: None,
                        reason,
                    })
                };
                let job_id = JobId::new(shard, seq);
                inner.insert(
                    job_id,
                    NativeFileLease {
                        job_id,
                        mode,
                        epoch,
                        recall,
                    },
                );
                count += 1;
            }
            map.insert(ino, inner);
        }
        assert_eq!(pos, bytes.len());
        black_box((pauses, map));
        count
    }
}

/// Sidecar metadata `rvisor-infra-volume` STILL has to own when delegating lease tokens/recalls
/// to `rvisor-lease::VolumeLeaseAdapter` (because `rvisor-lease` tracks neither directory inode
/// ranges / nested dirs nor per-volume active-resource enumeration for quiesce).
struct AdapterDirSidecar {
    job_id: JobId,
    token: FencingToken,
    ino_start: InodeId,
    ino_count: u32,
    used_inodes: BTreeSet<InodeId>,
    nested_dirs: BTreeSet<InodeId>,
}

struct BridgedVolumeAdapter {
    adapter: VolumeLeaseAdapter,
    next_inode: InodeId,
    // Required sidecar indexes that `rvisor-lease` does not provide:
    active_files: BTreeMap<InodeId, BTreeSet<JobId>>,
    dir_meta: BTreeMap<InodeId, AdapterDirSidecar>,
    dir_lease_owner_by_inode: BTreeMap<InodeId, InodeId>,
}

impl BridgedVolumeAdapter {
    fn new() -> Self {
        Self {
            adapter: VolumeLeaseAdapter::new(RECALL_SILENCE_MS, LEADER_GRACE_MS),
            next_inode: 100_000,
            active_files: BTreeMap::new(),
            dir_meta: BTreeMap::new(),
            dir_lease_owner_by_inode: BTreeMap::new(),
        }
    }

    fn acquire_dir(
        &mut self,
        dir_inode: InodeId,
        job_id: JobId,
        reserved_ino_count: u32,
        now_ms: u64,
    ) -> (FencingToken, InodeId) {
        let AcquireOutcome::Granted(g) = self
            .adapter
            .acquire_dir_lease(VOL_ID, dir_inode, job_id, now_ms)
            .unwrap()
        else {
            panic!("expected dir lease grant");
        };
        let ino_start = self.next_inode;
        self.next_inode += u64::from(reserved_ino_count);
        self.dir_meta.insert(
            dir_inode,
            AdapterDirSidecar {
                job_id,
                token: g.fencing_token,
                ino_start,
                ino_count: reserved_ino_count,
                used_inodes: BTreeSet::new(),
                nested_dirs: BTreeSet::new(),
            },
        );
        self.dir_lease_owner_by_inode.insert(dir_inode, dir_inode);
        (g.fencing_token, ino_start)
    }

    fn add_nested_dir(&mut self, root_dir: InodeId, nested_ino: InodeId) {
        if let Some(meta) = self.dir_meta.get_mut(&root_dir) {
            let range_end = meta.ino_start + u64::from(meta.ino_count);
            debug_assert!(nested_ino >= meta.ino_start && nested_ino < range_end);
            meta.used_inodes.insert(nested_ino);
            meta.nested_dirs.insert(nested_ino);
        }
        self.dir_lease_owner_by_inode.insert(nested_ino, root_dir);
    }

    #[inline]
    fn conflicting_dir_lease(&self, dir_inode: InodeId, caller: JobId) -> Option<(InodeId, JobId)> {
        let &root_dir = self.dir_lease_owner_by_inode.get(&dir_inode)?;
        let meta = self.dir_meta.get(&root_dir)?;
        (meta.job_id != caller).then_some((root_dir, meta.job_id))
    }

    fn release_dir(&mut self, dir_inode: InodeId, now_ms: u64) {
        if let Some(meta) = self.dir_meta.remove(&dir_inode) {
            let _ = self
                .adapter
                .release_dir_lease(VOL_ID, dir_inode, meta.job_id, meta.token, now_ms)
                .unwrap();
            self.dir_lease_owner_by_inode.remove(&dir_inode);
            for nested in meta.nested_dirs {
                self.dir_lease_owner_by_inode.remove(&nested);
            }
        }
    }

    fn quiesce_all(&mut self, now_ms: u64) -> (Vec<JobId>, Vec<VolRecallNotice>) {
        let mut holders = BTreeSet::new();
        for set in self.active_files.values() {
            for &j in set {
                holders.insert(j);
            }
        }
        for meta in self.dir_meta.values() {
            holders.insert(meta.job_id);
        }
        let mut notices = Vec::new();
        let file_inodes: Vec<InodeId> = self.active_files.keys().copied().collect();
        for ino in file_inodes {
            for n in self.adapter.recall_file(
                VOL_ID,
                ino,
                None,
                RecallReason::SnapshotQuiesce as u8,
                now_ms,
            ) {
                if let Some(VolumeResourceKey::File { volume_id, inode }) =
                    VolumeLeaseAdapter::parse_resource_key(&n.resource)
                {
                    let _job = VolumeLeaseAdapter::parse_job_holder_key(&n.holder);
                    notices.push(VolRecallNotice::FileRecall {
                        volume_id,
                        inode,
                        epoch: n.fencing_token.get(),
                        reason: RecallReason::SnapshotQuiesce,
                    });
                }
            }
        }
        let dir_inodes: Vec<InodeId> = self.dir_meta.keys().copied().collect();
        for dir_ino in dir_inodes {
            for n in self.adapter.recall_dir(
                VOL_ID,
                dir_ino,
                None,
                RecallReason::SnapshotQuiesce as u8,
                now_ms,
            ) {
                if let Some(VolumeResourceKey::Dir {
                    volume_id,
                    dir_inode,
                }) = VolumeLeaseAdapter::parse_resource_key(&n.resource)
                {
                    let _job = VolumeLeaseAdapter::parse_job_holder_key(&n.holder);
                    notices.push(VolRecallNotice::DirRecall {
                        volume_id,
                        dir_inode,
                        epoch: n.fencing_token.get(),
                        reason: RecallReason::SnapshotQuiesce,
                    });
                }
            }
        }
        (holders.into_iter().collect(), notices)
    }
}

fn volume_lease_config() -> LeaseConfig {
    LeaseConfig {
        default_ttl_ms: u64::MAX,
        max_ttl_ms: u64::MAX,
        recall_silence_ms: RECALL_SILENCE_MS,
        leader_grace_ms: LEADER_GRACE_MS,
        max_reentrant_depth: 1024,
    }
}

// ===========================================================================
// W1 — Uncontended file lease lifecycle (acquire -> check -> release)
//      1,000 inodes x 100 rounds = 100,000 cycles (3 trials)
// ===========================================================================

#[test]
#[ignore = "bench: run via cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1"]
fn bench_w1_uncontended_file_lease_lifecycle() {
    let trials = scale(3, 1);
    let n_inodes = scale(1_000, 50);
    let rounds = scale(100, 10);
    let total_cycles = n_inodes * rounds;
    let svc_rounds = scale(5, 2); // 5,000 full end-to-end RPC cycles (15,000 RPCs incl. WAL + dry-run clone)
    let svc_cycles = n_inodes * svc_rounds;
    let j = job(1);

    println!(
        "\n=== W1: UNCONTENDED FILE LEASE LIFECYCLE (acquire -> check -> release; {n_inodes} inodes x {rounds} rounds = {total_cycles} cycles, {trials} trials) ==="
    );

    // 1. Native isolated lease table (`BTreeMap<InodeId, BTreeMap<JobId, FileLeaseState>>`)
    let mut native_res = Vec::with_capacity(trials);
    for _ in 0..trials {
        let mut tbl = NativeVolumeLeaseTable::new(false);
        let t0 = Instant::now();
        for _ in 0..rounds {
            for ino in 2..(2 + n_inodes as u64) {
                let ep = tbl.acquire_file(ino, j, VolLeaseMode::Exclusive);
                let ok = tbl.check_file(ino, j, ep);
                debug_assert!(ok);
                let rel = tbl.release_file(ino, j, ep);
                debug_assert!(rel);
                black_box((ep, ok, rel));
            }
        }
        native_res.push(TrialMetrics::from_duration(total_cycles, t0.elapsed()));
        assert!(tbl.file_leases.is_empty());
    }
    let m_native = summarize("Native isolated BTreeMap", "cyc", native_res);

    // 2. Native isolated BTreeMap + recall-only BinaryHeap (zero heap ops when uncontended)
    let mut native_heap_res = Vec::with_capacity(trials);
    for _ in 0..trials {
        let mut tbl = NativeVolumeLeaseTable::new(true);
        let t0 = Instant::now();
        for _ in 0..rounds {
            for ino in 2..(2 + n_inodes as u64) {
                let ep = tbl.acquire_file(ino, j, VolLeaseMode::Exclusive);
                let ok = tbl.check_file(ino, j, ep);
                debug_assert!(ok);
                let rel = tbl.release_file(ino, j, ep);
                debug_assert!(rel);
                black_box((ep, ok, rel));
            }
        }
        native_heap_res.push(TrialMetrics::from_duration(total_cycles, t0.elapsed()));
        assert!(tbl.file_leases.is_empty());
    }
    let _m_native_heap = summarize("Native BTreeMap + recall-only heap", "cyc", native_heap_res);

    // 3. `rvisor-lease::VolumeLeaseAdapter` (as shipped; formats keys on every call)
    let mut adapter_res = Vec::with_capacity(trials);
    for _ in 0..trials {
        let mut adapter = VolumeLeaseAdapter::new(RECALL_SILENCE_MS, LEADER_GRACE_MS);
        // Warm resource table (same steady-state regime as repeated cycles over existing files)
        for ino in 2..(2 + n_inodes as u64) {
            if let AcquireOutcome::Granted(g) = adapter
                .acquire_file_lease(VOL_ID, ino, j, false, 1_000)
                .unwrap()
            {
                adapter
                    .release_file_lease(VOL_ID, ino, j, g.fencing_token, 1_000)
                    .unwrap();
            }
        }
        let mut now = 2_000u64;
        let t0 = Instant::now();
        for _ in 0..rounds {
            for ino in 2..(2 + n_inodes as u64) {
                now += 1;
                let AcquireOutcome::Granted(g) = adapter
                    .acquire_file_lease(VOL_ID, ino, j, false, now)
                    .unwrap()
                else {
                    unreachable!();
                };
                let ck = adapter
                    .check_file_lease(VOL_ID, ino, j, g.fencing_token, now)
                    .unwrap();
                let rel = adapter
                    .release_file_lease(VOL_ID, ino, j, g.fencing_token, now)
                    .unwrap();
                black_box((ck, rel));
            }
        }
        adapter_res.push(TrialMetrics::from_duration(total_cycles, t0.elapsed()));
        assert_eq!(adapter.engine().active_lease_count(), 0);
    }
    let m_adapter = summarize("VolumeLeaseAdapter (shipped)", "cyc", adapter_res);

    // 4. `rvisor-lease::LeaseEngine` with pre-formatted reusable `&str` keys
    let pre_keys: Vec<String> = (2..(2 + n_inodes as u64))
        .map(|ino| VolumeLeaseAdapter::file_resource_key(VOL_ID, ino))
        .collect();
    let holder_key = VolumeLeaseAdapter::job_holder_key(j);
    let mut engine_res = Vec::with_capacity(trials);
    for _ in 0..trials {
        let mut eng = LeaseEngine::new(volume_lease_config());
        for res in &pre_keys {
            if let AcquireOutcome::Granted(g) = eng
                .acquire(res, &holder_key, LeaseMode::Exclusive, 0, 1_000)
                .unwrap()
            {
                eng.release(res, &holder_key, g.fencing_token, 1_000)
                    .unwrap();
            }
        }
        let mut now = 2_000u64;
        let t0 = Instant::now();
        for _ in 0..rounds {
            for res in &pre_keys {
                now += 1;
                let AcquireOutcome::Granted(g) = eng
                    .acquire(res, &holder_key, LeaseMode::Exclusive, 0, now)
                    .unwrap()
                else {
                    unreachable!();
                };
                let ck = eng.check(res, &holder_key, g.fencing_token, now).unwrap();
                let rel = eng.release(res, &holder_key, g.fencing_token, now).unwrap();
                black_box((ck, rel));
            }
        }
        engine_res.push(TrialMetrics::from_duration(total_cycles, t0.elapsed()));
        assert_eq!(eng.active_lease_count(), 0);
    }
    let m_engine = summarize("LeaseEngine (pre-formatted &str keys)", "cyc", engine_res);

    // 5. Full end-to-end `VolumeService::execute` RPC path (in-memory WAL + BlobStore,
    //    AcquireLease -> CheckWritableSharedMmap -> ReleaseLease across the same 1,000 inodes)
    let mut svc_res = Vec::with_capacity(trials);
    for _ in 0..trials {
        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(LocalWalVolumeLog::in_memory());
        let clock = Arc::new(ManualClock::new(1_000));
        let svc =
            VolumeService::open(store, log, clock, None, VolumeServiceConfig::default()).unwrap();
        svc.create_volume(
            VOL_ID,
            VolumeConfig {
                flush_threshold_ops: u32::MAX,
                ..VolumeConfig::default()
            },
        )
        .unwrap();
        let (sess, _, _) = svc
            .open_session(VOL_ID, 0, j, PlacementEpoch(1), Vec::new())
            .unwrap();
        let mut inodes = Vec::with_capacity(n_inodes);
        let mut seq = 1u64;
        for i in 0..n_inodes {
            let resp = svc
                .execute(VolumeRequestEnvelope {
                    session_id: sess,
                    seq,
                    request: VolumeRequest::Create {
                        parent: ROOT_INODE,
                        name: format!("f-{i:04}"),
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        exclusive: true,
                    },
                })
                .unwrap();
            seq += 1;
            let VolumeResponse::Attr { attr } = resp else {
                unreachable!();
            };
            inodes.push(attr.inode);
        }

        let t0 = Instant::now();
        for _ in 0..svc_rounds {
            for &ino in &inodes {
                let VolumeResponse::LeaseGranted { epoch, .. } = svc
                    .execute(VolumeRequestEnvelope {
                        session_id: sess,
                        seq,
                        request: VolumeRequest::AcquireLease {
                            inode: ino,
                            mode: VolLeaseMode::Exclusive,
                        },
                    })
                    .unwrap()
                else {
                    unreachable!();
                };
                seq += 1;
                let ck = svc
                    .execute(VolumeRequestEnvelope {
                        session_id: sess,
                        seq: 0,
                        request: VolumeRequest::CheckWritableSharedMmap { inode: ino },
                    })
                    .unwrap();
                let rel = svc
                    .execute(VolumeRequestEnvelope {
                        session_id: sess,
                        seq,
                        request: VolumeRequest::ReleaseLease { inode: ino, epoch },
                    })
                    .unwrap();
                seq += 1;
                black_box((ck, rel));
            }
        }
        svc_res.push(TrialMetrics::from_duration(svc_cycles, t0.elapsed()));
    }
    let m_svc = summarize(
        &format!("Native VolumeService e2e RPC ({svc_cycles} cyc)"),
        "cyc",
        svc_res,
    );

    println!(
        "  -> Ratios (median ns/cyc): VolumeLeaseAdapter is {:.2}x slower than Native isolated; LeaseEngine(reused) is {:.2}x vs Native isolated; e2e RPC={:.1} ns/cyc (dominated by WAL+dry-run).",
        m_adapter.ns_per_op / m_native.ns_per_op,
        m_engine.ns_per_op / m_native.ns_per_op,
        m_svc.ns_per_op,
    );
}

// ===========================================================================
// W2 — Hot write-path lease check (1,000,000 active-lease validations)
// ===========================================================================

#[test]
#[ignore = "bench: run via cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1"]
fn bench_w2_hot_write_path_lease_check() {
    let trials = scale(3, 1);
    let checks = scale(1_000_000, 5_000);
    let n_active = scale(1_000, 50);
    let j = job(7);

    println!(
        "\n=== W2: HOT WRITE-PATH LEASE CHECK ({checks} validations across {n_active} active inodes & 1 hot inode, {trials} trials) ==="
    );

    // Prepare Native table, VolumeLeaseAdapter, and LeaseEngine with `n_active` active leases.
    let mut native = NativeVolumeLeaseTable::new(false);
    let mut adapter = VolumeLeaseAdapter::new(RECALL_SILENCE_MS, LEADER_GRACE_MS);
    let mut engine = LeaseEngine::new(volume_lease_config());

    let mut native_epochs = Vec::with_capacity(n_active);
    let mut adapter_tokens = Vec::with_capacity(n_active);
    let mut engine_tokens = Vec::with_capacity(n_active);
    let pre_keys: Vec<String> = (2..(2 + n_active as u64))
        .map(|ino| VolumeLeaseAdapter::file_resource_key(VOL_ID, ino))
        .collect();
    let holder_key = VolumeLeaseAdapter::job_holder_key(j);

    for (idx, pre_key) in pre_keys.iter().enumerate() {
        let ino = 2 + idx as u64;
        native_epochs.push(native.acquire_file(ino, j, VolLeaseMode::Exclusive));
        let AcquireOutcome::Granted(ga) = adapter
            .acquire_file_lease(VOL_ID, ino, j, false, 1_000)
            .unwrap()
        else {
            unreachable!();
        };
        adapter_tokens.push(ga.fencing_token);
        let AcquireOutcome::Granted(ge) = engine
            .acquire(pre_key, &holder_key, LeaseMode::Exclusive, 0, 1_000)
            .unwrap()
        else {
            unreachable!();
        };
        engine_tokens.push(ge.fencing_token);
    }

    // W2a: 1,000 active leased inodes (round-robin)
    println!("  [W2a: {n_active} active leased inodes, round-robin]");
    let mut t_native_multi = Vec::with_capacity(trials);
    let mut t_adapter_multi = Vec::with_capacity(trials);
    let mut t_engine_multi = Vec::with_capacity(trials);

    for _ in 0..trials {
        let t0 = Instant::now();
        let mut hits = 0usize;
        for i in 0..checks {
            let idx = i % n_active;
            if native.check_file(2 + idx as u64, j, native_epochs[idx]) {
                hits += 1;
            }
        }
        assert_eq!(hits, checks);
        black_box(hits);
        t_native_multi.push(TrialMetrics::from_duration(checks, t0.elapsed()));

        let t1 = Instant::now();
        let mut hits = 0usize;
        for i in 0..checks {
            let idx = i % n_active;
            if adapter
                .check_file_lease(VOL_ID, 2 + idx as u64, j, adapter_tokens[idx], 2_000)
                .is_ok()
            {
                hits += 1;
            }
        }
        assert_eq!(hits, checks);
        black_box(hits);
        t_adapter_multi.push(TrialMetrics::from_duration(checks, t1.elapsed()));

        let t2 = Instant::now();
        let mut hits = 0usize;
        for i in 0..checks {
            let idx = i % n_active;
            if engine
                .check(&pre_keys[idx], &holder_key, engine_tokens[idx], 2_000)
                .is_ok()
            {
                hits += 1;
            }
        }
        assert_eq!(hits, checks);
        black_box(hits);
        t_engine_multi.push(TrialMetrics::from_duration(checks, t2.elapsed()));
    }
    let m_nat_m = summarize(
        &format!("Native BTreeMap check ({n_active} inodes)"),
        "op",
        t_native_multi,
    );
    let m_adp_m = summarize(
        "VolumeLeaseAdapter::check_file_lease",
        "op",
        t_adapter_multi,
    );
    let m_eng_m = summarize(
        "LeaseEngine::check (reused &str keys)",
        "op",
        t_engine_multi,
    );
    println!(
        "  -> W2a ratios: VolumeLeaseAdapter is {:.2}x slower than Native; LeaseEngine(reused) is {:.2}x vs Native.",
        m_adp_m.ns_per_op / m_nat_m.ns_per_op,
        m_eng_m.ns_per_op / m_nat_m.ns_per_op,
    );

    // W2b: Single hot inode repeated check
    println!("  [W2b: 1 hot active inode, repeated]");
    let mut t_native_hot = Vec::with_capacity(trials);
    let mut t_adapter_hot = Vec::with_capacity(trials);
    let mut t_engine_hot = Vec::with_capacity(trials);
    let ep0 = native_epochs[0];
    let tok_a0 = adapter_tokens[0];
    let tok_e0 = engine_tokens[0];
    let key0 = &pre_keys[0];

    for _ in 0..trials {
        let t0 = Instant::now();
        let mut hits = 0usize;
        for _ in 0..checks {
            if native.check_file(black_box(2), j, ep0) {
                hits += 1;
            }
        }
        assert_eq!(hits, checks);
        black_box(hits);
        t_native_hot.push(TrialMetrics::from_duration(checks, t0.elapsed()));

        let t1 = Instant::now();
        let mut hits = 0usize;
        for _ in 0..checks {
            if adapter
                .check_file_lease(VOL_ID, black_box(2), j, tok_a0, 2_000)
                .is_ok()
            {
                hits += 1;
            }
        }
        assert_eq!(hits, checks);
        black_box(hits);
        t_adapter_hot.push(TrialMetrics::from_duration(checks, t1.elapsed()));

        let t2 = Instant::now();
        let mut hits = 0usize;
        for _ in 0..checks {
            if engine
                .check(black_box(key0.as_str()), &holder_key, tok_e0, 2_000)
                .is_ok()
            {
                hits += 1;
            }
        }
        assert_eq!(hits, checks);
        black_box(hits);
        t_engine_hot.push(TrialMetrics::from_duration(checks, t2.elapsed()));
    }
    let m_nat_h = summarize("Native BTreeMap check (1 hot inode)", "op", t_native_hot);
    let m_adp_h = summarize("VolumeLeaseAdapter::check_file_lease", "op", t_adapter_hot);
    let m_eng_h = summarize("LeaseEngine::check (reused &str keys)", "op", t_engine_hot);
    println!(
        "  -> W2b ratios: VolumeLeaseAdapter is {:.2}x slower than Native; LeaseEngine(reused) is {:.2}x vs Native.",
        m_adp_h.ns_per_op / m_nat_h.ns_per_op,
        m_eng_h.ns_per_op / m_nat_h.ns_per_op,
    );
}

// ===========================================================================
// W3 — Contended recall + progress + pause + leader-change grace + tick sweep
//      10,000 active leases across 100 jobs; recall 2,000; progress 1,000;
//      pause 20 jobs; leader change; 100 no-op ticks; 3-wave expiry sweep
// ===========================================================================

#[test]
#[ignore = "bench: run via cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1"]
fn bench_w3_contended_recall_progress_pause_leader_tick() {
    let trials = scale(3, 1);
    let n_leases = scale(10_000, 500);
    let n_jobs = scale(100, 20);
    let n_recall = scale(2_000, 100);
    let n_progress = scale(1_000, 50);
    let n_paused_jobs = scale(20, 4);
    let noop_ticks = scale(100, 10);

    // Exact expected reap counts across 3 waves:
    // - Wave 1 (T=16_000): recalled in [n_progress..n_recall) whose job >= n_paused_jobs
    // - Wave 2 (T=18_000): recalled in [0..n_progress) whose job >= n_paused_jobs
    // - Wave 3 (T=30_000): recalled in [0..n_recall) whose job < n_paused_jobs
    let expected_w1 = (n_progress..n_recall)
        .filter(|i| (i % n_jobs) >= n_paused_jobs)
        .count();
    let expected_w2 = (0..n_progress)
        .filter(|i| (i % n_jobs) >= n_paused_jobs)
        .count();
    let expected_w3 = (0..n_recall)
        .filter(|i| (i % n_jobs) < n_paused_jobs)
        .count();
    assert_eq!(expected_w1 + expected_w2 + expected_w3, n_recall);

    let pre_res: Vec<String> = (0..n_leases)
        .map(|i| VolumeLeaseAdapter::file_resource_key(VOL_ID, 2 + i as u64))
        .collect();
    let pre_jobs: Vec<String> = (0..n_jobs)
        .map(|j| VolumeLeaseAdapter::job_holder_key(job(j as u64 + 1)))
        .collect();

    println!(
        "\n=== W3: CONTENDED RECALL + PROGRESS + PAUSE + LEADER GRACE + TICK ({n_leases} active, {n_jobs} jobs, {n_recall} recalls, {n_progress} progress, {n_paused_jobs} paused, {noop_ticks} no-op ticks, {trials} trials) ==="
    );

    // Per-engine wall times: (total_ms, recall_prog_pause_leader_ms, noop_ticks_ms, reap_waves_ms)
    let mut native_scan_tot = Vec::with_capacity(trials);
    let mut native_scan_noop = Vec::with_capacity(trials);
    let mut native_scan_reap = Vec::with_capacity(trials);

    let mut native_heap_tot = Vec::with_capacity(trials);
    let mut native_heap_noop = Vec::with_capacity(trials);
    let mut native_heap_reap = Vec::with_capacity(trials);

    let mut adapter_tot = Vec::with_capacity(trials);
    let mut adapter_noop = Vec::with_capacity(trials);
    let mut adapter_reap = Vec::with_capacity(trials);

    let mut engine_tot = Vec::with_capacity(trials);
    let mut engine_noop = Vec::with_capacity(trials);
    let mut engine_reap = Vec::with_capacity(trials);

    for _ in 0..trials {
        // 1. Native current `service.rs` full scan
        {
            let mut tbl = NativeVolumeLeaseTable::new(false);
            let mut epochs = Vec::with_capacity(n_leases);
            for i in 0..n_leases {
                let j = job((i % n_jobs) as u64 + 1);
                epochs.push(tbl.acquire_file(2 + i as u64, j, VolLeaseMode::Exclusive));
            }
            let t_all = Instant::now();
            for i in 0..n_recall {
                let j = job((i % n_jobs) as u64 + 1);
                assert!(tbl.issue_file_recall(2 + i as u64, j, RecallReason::WriteConflict, 2_000));
            }
            for pj in 0..n_paused_jobs {
                tbl.announce_pause(job(pj as u64 + 1), 30_000);
            }
            tbl.on_leader_change(6_000); // leader grace until 16_000

            let t_noop = Instant::now();
            for _ in 0..noop_ticks {
                assert_eq!(tbl.tick_file_recalls(10_000), 0);
            }
            native_scan_noop.push(t_noop.elapsed().as_secs_f64() * 1_000.0);

            for (i, &ep) in epochs.iter().enumerate().take(n_progress) {
                let j = job((i % n_jobs) as u64 + 1);
                assert!(tbl.report_file_progress(2 + i as u64, j, ep, 4096, 13_000)); // extends to 18_000
            }

            let t_reap = Instant::now();
            assert_eq!(tbl.tick_file_recalls(16_000), expected_w1);
            assert_eq!(tbl.tick_file_recalls(18_000), expected_w2);
            assert_eq!(tbl.tick_file_recalls(30_000), expected_w3);
            native_scan_reap.push(t_reap.elapsed().as_secs_f64() * 1_000.0);
            native_scan_tot.push(t_all.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(tbl.file_leases.len(), n_leases - n_recall);
        }

        // 2. Native `BTreeMap` + recall-only `BinaryHeap`
        {
            let mut tbl = NativeVolumeLeaseTable::new(true);
            let mut epochs = Vec::with_capacity(n_leases);
            for i in 0..n_leases {
                let j = job((i % n_jobs) as u64 + 1);
                epochs.push(tbl.acquire_file(2 + i as u64, j, VolLeaseMode::Exclusive));
            }
            let t_all = Instant::now();
            for i in 0..n_recall {
                let j = job((i % n_jobs) as u64 + 1);
                assert!(tbl.issue_file_recall(2 + i as u64, j, RecallReason::WriteConflict, 2_000));
            }
            for pj in 0..n_paused_jobs {
                tbl.announce_pause(job(pj as u64 + 1), 30_000);
            }
            tbl.on_leader_change(6_000);

            let t_noop = Instant::now();
            for _ in 0..noop_ticks {
                assert_eq!(tbl.tick_file_recalls(10_000), 0);
            }
            native_heap_noop.push(t_noop.elapsed().as_secs_f64() * 1_000.0);

            for (i, &ep) in epochs.iter().enumerate().take(n_progress) {
                let j = job((i % n_jobs) as u64 + 1);
                assert!(tbl.report_file_progress(2 + i as u64, j, ep, 4096, 13_000));
            }

            let t_reap = Instant::now();
            assert_eq!(tbl.tick_file_recalls(16_000), expected_w1);
            assert_eq!(tbl.tick_file_recalls(18_000), expected_w2);
            assert_eq!(tbl.tick_file_recalls(30_000), expected_w3);
            native_heap_reap.push(t_reap.elapsed().as_secs_f64() * 1_000.0);
            native_heap_tot.push(t_all.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(tbl.file_leases.len(), n_leases - n_recall);
        }

        // 3. `VolumeLeaseAdapter` (shipped)
        {
            let mut adapter = VolumeLeaseAdapter::new(RECALL_SILENCE_MS, LEADER_GRACE_MS);
            let mut tokens = Vec::with_capacity(n_leases);
            for i in 0..n_leases {
                let j = job((i % n_jobs) as u64 + 1);
                let AcquireOutcome::Granted(g) = adapter
                    .acquire_file_lease(VOL_ID, 2 + i as u64, j, false, 1_000)
                    .unwrap()
                else {
                    unreachable!();
                };
                tokens.push(g.fencing_token);
            }
            let t_all = Instant::now();
            for i in 0..n_recall {
                let notices = adapter.recall_file(
                    VOL_ID,
                    2 + i as u64,
                    None,
                    RecallReason::WriteConflict as u8,
                    2_000,
                );
                assert_eq!(notices.len(), 1);
            }
            for pj in 0..n_paused_jobs {
                adapter.announce_job_pause(job(pj as u64 + 1), 30_000, 5_000);
            }
            adapter.on_leader_change(LeaderTerm(2), 6_000);

            let t_noop = Instant::now();
            for _ in 0..noop_ticks {
                assert!(adapter.tick(10_000).is_empty());
            }
            adapter_noop.push(t_noop.elapsed().as_secs_f64() * 1_000.0);

            for (i, &tok) in tokens.iter().enumerate().take(n_progress) {
                let j = job((i % n_jobs) as u64 + 1);
                assert!(adapter.report_file_recall_progress(
                    VOL_ID,
                    2 + i as u64,
                    j,
                    tok,
                    4096,
                    13_000
                ));
            }

            let t_reap = Instant::now();
            assert_eq!(adapter.tick(16_000).len(), expected_w1);
            assert_eq!(adapter.tick(18_000).len(), expected_w2);
            assert_eq!(adapter.tick(30_000).len(), expected_w3);
            adapter_reap.push(t_reap.elapsed().as_secs_f64() * 1_000.0);
            adapter_tot.push(t_all.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(adapter.engine().active_lease_count(), n_leases - n_recall);
        }

        // 4. `LeaseEngine` (reused pre-formatted `&str` keys)
        {
            let mut eng = LeaseEngine::new(volume_lease_config());
            let mut tokens = Vec::with_capacity(n_leases);
            for i in 0..n_leases {
                let AcquireOutcome::Granted(g) = eng
                    .acquire(
                        &pre_res[i],
                        &pre_jobs[i % n_jobs],
                        LeaseMode::Exclusive,
                        0,
                        1_000,
                    )
                    .unwrap()
                else {
                    unreachable!();
                };
                tokens.push(g.fencing_token);
            }
            let t_all = Instant::now();
            for res in pre_res.iter().take(n_recall) {
                let notices = eng.request_recall(res, RecallReason::WriteConflict as u8, 2_000);
                assert_eq!(notices.len(), 1);
            }
            for paused_job in pre_jobs.iter().take(n_paused_jobs) {
                eng.announce_pause(paused_job, 30_000, 5_000);
            }
            eng.on_leader_change(LeaderTerm(2), 6_000);

            let t_noop = Instant::now();
            for _ in 0..noop_ticks {
                assert!(eng.tick(10_000).is_empty());
            }
            engine_noop.push(t_noop.elapsed().as_secs_f64() * 1_000.0);

            for i in 0..n_progress {
                assert!(eng.report_recall_progress(
                    &pre_res[i],
                    &pre_jobs[i % n_jobs],
                    tokens[i],
                    4096,
                    13_000
                ));
            }

            let t_reap = Instant::now();
            assert_eq!(eng.tick(16_000).len(), expected_w1);
            assert_eq!(eng.tick(18_000).len(), expected_w2);
            assert_eq!(eng.tick(30_000).len(), expected_w3);
            engine_reap.push(t_reap.elapsed().as_secs_f64() * 1_000.0);
            engine_tot.push(t_all.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(eng.active_lease_count(), n_leases - n_recall);
        }
    }

    println!(
        "  [Total W3 workflow (recall + pause + leader + {noop_ticks} no-op ticks + progress + 3-wave reap)]"
    );
    let w_scan = summarize_wall("Native scan (pre-opt baseline)", native_scan_tot);
    let w_nheap = summarize_wall("Native recall-heap (service.rs)", native_heap_tot);
    let w_adp = summarize_wall("VolumeLeaseAdapter (shipped)", adapter_tot);
    let w_eng = summarize_wall("LeaseEngine (reused &str keys)", engine_tot);

    println!("  [Breakdown — {noop_ticks} no-op tick() calls with {n_leases} active leases]");
    summarize_wall("  Native scan no-op ticks", native_scan_noop);
    summarize_wall("  Native recall-heap no-op ticks", native_heap_noop);
    summarize_wall("  VolumeLeaseAdapter no-op ticks", adapter_noop);
    summarize_wall("  LeaseEngine no-op ticks", engine_noop);

    println!("  [Breakdown — 3-wave expiry sweep reaping {n_recall} recalls]");
    summarize_wall("  Native scan 3-wave reap", native_scan_reap);
    summarize_wall("  Native recall-heap 3-wave reap", native_heap_reap);
    summarize_wall("  VolumeLeaseAdapter 3-wave reap", adapter_reap);
    summarize_wall("  LeaseEngine 3-wave reap", engine_reap);

    println!(
        "  -> Total W3 ratios: Native+recall-heap is {:.2}x faster than Native scan, {:.2}x faster than VolumeLeaseAdapter, {:.2}x vs LeaseEngine(reused).",
        w_scan / w_nheap,
        w_adp / w_nheap,
        w_eng / w_nheap,
    );

    // W3b: Real `VolumeService::execute` read-RPC latency with `svc_active` active leases
    //      (every `execute()` invokes `tick_timeouts_locked()`).
    let svc_active = scale(2_000, 100);
    let svc_reads = scale(10_000, 500);
    let mut svc_read_res = Vec::with_capacity(trials);
    for _ in 0..trials {
        let store = Arc::new(MemoryStore::new());
        let log = Arc::new(LocalWalVolumeLog::in_memory());
        let clock = Arc::new(ManualClock::new(1_000));
        let svc =
            VolumeService::open(store, log, clock, None, VolumeServiceConfig::default()).unwrap();
        svc.create_volume(
            VOL_ID,
            VolumeConfig {
                flush_threshold_ops: u32::MAX,
                ..VolumeConfig::default()
            },
        )
        .unwrap();
        let (sess, _, _) = svc
            .open_session(VOL_ID, 0, job(1), PlacementEpoch(1), Vec::new())
            .unwrap();
        let mut inodes = Vec::with_capacity(svc_active);
        let mut seq = 1u64;
        for i in 0..svc_active {
            let VolumeResponse::Attr { attr } = svc
                .execute(VolumeRequestEnvelope {
                    session_id: sess,
                    seq,
                    request: VolumeRequest::Create {
                        parent: ROOT_INODE,
                        name: format!("r-{i:05}"),
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        exclusive: true,
                    },
                })
                .unwrap()
            else {
                unreachable!();
            };
            seq += 1;
            let VolumeResponse::LeaseGranted { .. } = svc
                .execute(VolumeRequestEnvelope {
                    session_id: sess,
                    seq,
                    request: VolumeRequest::AcquireLease {
                        inode: attr.inode,
                        mode: VolLeaseMode::Exclusive,
                    },
                })
                .unwrap()
            else {
                unreachable!();
            };
            seq += 1;
            inodes.push(attr.inode);
        }

        let t0 = Instant::now();
        for i in 0..svc_reads {
            let ino = inodes[i % svc_active];
            let resp = svc
                .execute(VolumeRequestEnvelope {
                    session_id: sess,
                    seq: 0,
                    request: VolumeRequest::CheckWritableSharedMmap { inode: ino },
                })
                .unwrap();
            black_box(resp);
        }
        svc_read_res.push(TrialMetrics::from_duration(svc_reads, t0.elapsed()));
    }
    println!(
        "  [W3b: Real VolumeService::execute read RPC ({svc_reads} CheckWritableSharedMmap with {svc_active} active leases)]"
    );
    summarize(
        "Real VolumeService read RPC (with tick)",
        "rpc",
        svc_read_res,
    );
}

// ===========================================================================
// W4 — Directory lease + nested dir conflicts + snapshot quiesce + WAL/snapshot
// ===========================================================================

#[test]
#[ignore = "bench: run via cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1"]
fn bench_w4_dir_lease_quiesce_and_wal_codec() {
    let trials = scale(3, 1);
    let n_dirs = scale(100, 10);
    let nested_per_dir = scale(10, 4);
    let conflict_checks = scale(100_000, 2_000);
    let quiesce_files = scale(1_000, 50);
    let wal_cmds = scale(100_000, 2_000);
    let snap_leases = scale(10_000, 500);

    println!(
        "\n=== W4: DIR LEASE + NESTED DIR CONFLICTS + SNAPSHOT QUIESCE + WAL/SNAPSHOT ROUNDTRIP ({trials} trials) ==="
    );

    // W4a: Dir lease acquire + nested dirs + 100,000 nested dir conflict checks + release
    println!(
        "  [W4a: {n_dirs} dir leases x {nested_per_dir} nested dirs + {conflict_checks} nested conflict checks + release]"
    );
    let mut w4a_native_total = Vec::with_capacity(trials);
    let mut w4a_native_meta = Vec::with_capacity(trials);
    let mut w4a_bridged_total = Vec::with_capacity(trials);
    let mut w4a_bridged_meta = Vec::with_capacity(trials);
    let holder = job(1);
    let other = job(2);

    for _ in 0..trials {
        // Native
        {
            let mut tbl = NativeVolumeLeaseTable::new(false);
            let mut nested_inos = Vec::with_capacity(n_dirs * nested_per_dir);
            let t0 = Instant::now();
            for d in 0..n_dirs {
                let dir_ino = 10 + d as u64;
                let (_ep, ino_start) = tbl.acquire_dir(dir_ino, holder, 64);
                for k in 0..nested_per_dir {
                    let sub = ino_start + k as u64;
                    tbl.add_nested_dir(dir_ino, sub);
                    nested_inos.push(sub);
                }
            }
            let d_acq = t0.elapsed();
            let t_chk = Instant::now();
            let mut conflicts = 0usize;
            for i in 0..conflict_checks {
                let target = nested_inos[i % nested_inos.len()];
                if tbl.conflicting_dir_lease(target, other).is_some() {
                    conflicts += 1;
                }
            }
            let d_chk = t_chk.elapsed();
            assert_eq!(conflicts, conflict_checks);
            let t_rel = Instant::now();
            for d in 0..n_dirs {
                tbl.release_dir(10 + d as u64);
            }
            let d_rel = t_rel.elapsed();
            assert!(tbl.dir_leases.is_empty());
            assert!(tbl.dir_lease_owner_by_inode.is_empty());
            w4a_native_meta.push((d_acq + d_rel).as_secs_f64() * 1_000.0);
            w4a_native_total.push((d_acq + d_chk + d_rel).as_secs_f64() * 1_000.0);
        }

        // VolumeLeaseAdapter + required sidecar (`dir_meta` + `dir_lease_owner_by_inode`)
        {
            let mut bridged = BridgedVolumeAdapter::new();
            let mut nested_inos = Vec::with_capacity(n_dirs * nested_per_dir);
            let t0 = Instant::now();
            for d in 0..n_dirs {
                let dir_ino = 10 + d as u64;
                let (_tok, ino_start) = bridged.acquire_dir(dir_ino, holder, 64, 1_000);
                for k in 0..nested_per_dir {
                    let sub = ino_start + k as u64;
                    bridged.add_nested_dir(dir_ino, sub);
                    nested_inos.push(sub);
                }
            }
            let d_acq = t0.elapsed();
            let t_chk = Instant::now();
            let mut conflicts = 0usize;
            for i in 0..conflict_checks {
                let target = nested_inos[i % nested_inos.len()];
                if bridged.conflicting_dir_lease(target, other).is_some() {
                    conflicts += 1;
                }
            }
            let d_chk = t_chk.elapsed();
            assert_eq!(conflicts, conflict_checks);
            let t_rel = Instant::now();
            for d in 0..n_dirs {
                bridged.release_dir(10 + d as u64, 2_000);
            }
            let d_rel = t_rel.elapsed();
            assert!(bridged.dir_meta.is_empty());
            assert!(bridged.dir_lease_owner_by_inode.is_empty());
            assert_eq!(bridged.adapter.engine().active_lease_count(), 0);
            w4a_bridged_meta.push((d_acq + d_rel).as_secs_f64() * 1_000.0);
            w4a_bridged_total.push((d_acq + d_chk + d_rel).as_secs_f64() * 1_000.0);
        }
    }
    let nat_dm = summarize_wall("Native dir acquire+nested+release", w4a_native_meta);
    let brg_dm = summarize_wall(
        "Adapter+sidecar dir acquire+nested+release",
        w4a_bridged_meta,
    );
    summarize_wall(
        "Native total (incl. nested conflict checks)",
        w4a_native_total,
    );
    summarize_wall("Adapter+sidecar total (incl. checks)", w4a_bridged_total);
    println!(
        "  -> W4a dir lifecycle ratio: Adapter+sidecar is {:.2}x slower on acquire+nested+release (and still requires 100% of sidecar BTreeMaps for nested conflict checks).",
        brg_dm / nat_dm,
    );

    // W4b: Volume-wide SnapshotQuiesce over `quiesce_files` file leases + `n_dirs` dir leases
    println!("  [W4b: Volume SnapshotQuiesce ({quiesce_files} file leases + {n_dirs} dir leases)]");
    let mut w4b_native = Vec::with_capacity(trials);
    let mut w4b_bridged = Vec::with_capacity(trials);
    for _ in 0..trials {
        {
            let mut tbl = NativeVolumeLeaseTable::new(false);
            for i in 0..quiesce_files {
                tbl.acquire_file(
                    1000 + i as u64,
                    job((i % 20) as u64 + 1),
                    VolLeaseMode::Exclusive,
                );
            }
            for d in 0..n_dirs {
                tbl.acquire_dir(10 + d as u64, job((d % 20) as u64 + 1), 16);
            }
            let t0 = Instant::now();
            let (holders, notices) = tbl.quiesce_all(5_000);
            w4b_native.push(t0.elapsed().as_secs_f64() * 1_000.0);
            assert!(!holders.is_empty());
            assert_eq!(notices.len(), quiesce_files + n_dirs);
        }
        {
            let mut bridged = BridgedVolumeAdapter::new();
            for i in 0..quiesce_files {
                let ino = 1000 + i as u64;
                let j = job((i % 20) as u64 + 1);
                bridged
                    .adapter
                    .acquire_file_lease(VOL_ID, ino, j, false, 1_000)
                    .unwrap();
                bridged.active_files.entry(ino).or_default().insert(j);
            }
            for d in 0..n_dirs {
                bridged.acquire_dir(10 + d as u64, job((d % 20) as u64 + 1), 16, 1_000);
            }
            let t0 = Instant::now();
            let (holders, notices) = bridged.quiesce_all(5_000);
            w4b_bridged.push(t0.elapsed().as_secs_f64() * 1_000.0);
            assert!(!holders.is_empty());
            assert_eq!(notices.len(), quiesce_files + n_dirs);
        }
    }
    let q_nat = summarize_wall("Native VolumeState::quiesce_all", w4b_native);
    let q_brg = summarize_wall("VolumeLeaseAdapter + sidecar quiesce", w4b_bridged);
    println!(
        "  -> W4b ratio: VolumeLeaseAdapter + sidecar quiesce is {:.2}x slower than Native.",
        q_brg / q_nat
    );

    // W4c: WAL command encode + decode roundtrip (100,000 AcquireLease / ReleaseLease commands)
    println!("  [W4c: WAL/wire command encode+decode ({wal_cmds} Acquire+Release pairs)]");
    let mut w4c_vol = Vec::with_capacity(trials);
    let mut w4c_lease = Vec::with_capacity(trials);
    let mut vol_cmd_bytes = 0usize;
    let mut lease_cmd_bytes = 0usize;

    for _ in 0..trials {
        // rvisor-infra-volume integer-encoded binary framing
        let t0 = Instant::now();
        for i in 0..wal_cmds {
            let ino = 2 + (i % 1000) as u64;
            let acq_msg = VolumeMessage::Request(VolumeRequestEnvelope {
                session_id: 1,
                seq: i as u64 + 1,
                request: VolumeRequest::AcquireLease {
                    inode: ino,
                    mode: VolLeaseMode::Exclusive,
                },
            });
            let enc_a = acq_msg.encode_frame(i as u64).unwrap();
            vol_cmd_bytes = enc_a.len();
            let dec_a = VolumeMessage::decode_frame(&enc_a).unwrap();

            let rel_msg = VolumeMessage::Request(VolumeRequestEnvelope {
                session_id: 1,
                seq: i as u64 + 2,
                request: VolumeRequest::ReleaseLease {
                    inode: ino,
                    epoch: i as u64 + 1,
                },
            });
            let enc_r = rel_msg.encode_frame(i as u64).unwrap();
            let dec_r = VolumeMessage::decode_frame(&enc_r).unwrap();
            black_box((dec_a, dec_r));
        }
        w4c_vol.push(TrialMetrics::from_duration(wal_cmds * 2, t0.elapsed()));

        // rvisor-lease RVLC command codec with canonical volume/job string keys
        let t1 = Instant::now();
        for i in 0..wal_cmds {
            let ino = 2 + (i % 1000) as u64;
            let acq = LeaseCommand::Acquire {
                resource: VolumeLeaseAdapter::file_resource_key(VOL_ID, ino),
                holder: VolumeLeaseAdapter::job_holder_key(holder),
                mode: LeaseMode::Exclusive,
                ttl_ms: 0,
                now_ms: 1_000 + i as u64,
            };
            let enc_a = encode_command(&acq).unwrap();
            lease_cmd_bytes = enc_a.len();
            let dec_a = decode_command(&enc_a).unwrap();

            let rel = LeaseCommand::Release {
                resource: VolumeLeaseAdapter::file_resource_key(VOL_ID, ino),
                holder: VolumeLeaseAdapter::job_holder_key(holder),
                fencing_token: FencingToken(i as u64 + 1),
                now_ms: 1_000 + i as u64,
            };
            let enc_r = encode_command(&rel).unwrap();
            let dec_r = decode_command(&enc_r).unwrap();
            black_box((dec_a, dec_r));
        }
        w4c_lease.push(TrialMetrics::from_duration(wal_cmds * 2, t1.elapsed()));
    }
    let m_w4c_vol = summarize(
        &format!("Volume integer frame ({vol_cmd_bytes} B/cmd)"),
        "cmd",
        w4c_vol,
    );
    let m_w4c_lse = summarize(
        &format!("rvisor-lease RVLC ({lease_cmd_bytes} B/cmd)"),
        "cmd",
        w4c_lease,
    );
    println!(
        "  -> W4c ratio: rvisor-lease RVLC is {:.2}x slower and {:.2}x larger per command than volume integer framing.",
        m_w4c_lse.ns_per_op / m_w4c_vol.ns_per_op,
        (lease_cmd_bytes as f64) / (vol_cmd_bytes as f64),
    );

    // W4d: Snapshot encode + decode at 10,000 active leases
    println!("  [W4d: Snapshot encode+decode at {snap_leases} active file leases]");
    let mut native_snap_src = NativeVolumeLeaseTable::new(false);
    let mut adapter_snap_src = VolumeLeaseAdapter::new(RECALL_SILENCE_MS, LEADER_GRACE_MS);
    for i in 0..snap_leases {
        let ino = 2 + i as u64;
        let j = job((i % 100) as u64 + 1);
        native_snap_src.acquire_file(ino, j, VolLeaseMode::Exclusive);
        adapter_snap_src
            .acquire_file_lease(VOL_ID, ino, j, false, 1_000)
            .unwrap();
        if i % 10 == 0 {
            native_snap_src.issue_file_recall(ino, j, RecallReason::WriteConflict, 1_500);
            adapter_snap_src.recall_file(
                VOL_ID,
                ino,
                None,
                RecallReason::WriteConflict as u8,
                1_500,
            );
        }
    }
    for pj in 0..20u64 {
        native_snap_src.announce_pause(job(pj + 1), 90_000);
        adapter_snap_src.announce_job_pause(job(pj + 1), 90_000, 1_500);
    }

    let mut nat_enc = Vec::with_capacity(trials);
    let mut nat_dec = Vec::with_capacity(trials);
    let mut lse_enc = Vec::with_capacity(trials);
    let mut lse_dec = Vec::with_capacity(trials);
    let mut nat_snap_bytes = 0usize;
    let mut lse_snap_bytes = 0usize;

    for _ in 0..trials {
        let t0 = Instant::now();
        let nb = native_snap_src.encode_compact_snapshot();
        nat_enc.push(t0.elapsed().as_secs_f64() * 1_000.0);
        nat_snap_bytes = nb.len();

        let t1 = Instant::now();
        let n_restored = NativeVolumeLeaseTable::decode_compact_snapshot(&nb);
        nat_dec.push(t1.elapsed().as_secs_f64() * 1_000.0);
        assert_eq!(n_restored, snap_leases);

        let t2 = Instant::now();
        let lb = encode_snapshot(adapter_snap_src.engine()).unwrap();
        lse_enc.push(t2.elapsed().as_secs_f64() * 1_000.0);
        lse_snap_bytes = lb.len();

        let t3 = Instant::now();
        let restored = decode_snapshot(&lb).unwrap();
        lse_dec.push(t3.elapsed().as_secs_f64() * 1_000.0);
        assert_eq!(restored.active_lease_count(), snap_leases);
    }
    summarize_wall(
        &format!(
            "Native integer snap encode ({:.1} KiB)",
            nat_snap_bytes as f64 / 1024.0
        ),
        nat_enc,
    );
    summarize_wall("Native integer snap decode", nat_dec);
    summarize_wall(
        &format!(
            "rvisor-lease RVLS encode ({:.1} KiB)",
            lse_snap_bytes as f64 / 1024.0
        ),
        lse_enc,
    );
    summarize_wall("rvisor-lease RVLS decode", lse_dec);
    println!(
        "  -> W4d size: rvisor-lease RVLS snapshot is {:.2}x larger ({:.1} KiB vs {:.1} KiB) due to hex string keys + last_holder history.",
        (lse_snap_bytes as f64) / (nat_snap_bytes as f64),
        lse_snap_bytes as f64 / 1024.0,
        nat_snap_bytes as f64 / 1024.0,
    );
}
