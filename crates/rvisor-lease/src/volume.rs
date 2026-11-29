//! Volume-service adapter mapping `(volume_id, inode)` / `(volume_id, dir_inode)` and [`JobId`]
//! onto [`LeaseEngine`] without duplicating recall, pause, leader-grace, or fencing logic.

use rvisor_protocol::{JobId, LeaderTerm};

use crate::engine::LeaseEngine;
use crate::types::{
    AcquireOutcome, FencingToken, LeaseCheckError, LeaseCheckOk, LeaseConfig, LeaseError,
    LeaseMode, RecallNotice, ReleaseOutcome, RevokedLease,
};

/// Parsed volume resource key produced by [`VolumeLeaseAdapter::parse_resource_key`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum VolumeResourceKey {
    /// File-level lease key (`"vol:<vol_hex>:f:<ino_hex>"`).
    File { volume_id: u64, inode: u64 },
    /// Directory-level lease key (`"vol:<vol_hex>:d:<dir_ino_hex>"`).
    Dir { volume_id: u64, dir_inode: u64 },
}

#[inline]
fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Thin adapter demonstrating how `rvisor-infra-volume` maps file leases (`Exclusive` /
/// `SharedWrite`), directory leases (`Exclusive`), and [`JobId`] holders onto [`LeaseEngine`].
///
/// Volume leases live until explicitly released or revoked on recall silence timeout, so the
/// underlying [`LeaseConfig`] sets `default_ttl_ms = u64::MAX` and `max_ttl_ms = u64::MAX` while
/// enforcing `recall_silence_ms`, `announce_pause`, and `leader_grace_ms`. As with
/// [`LeaseEngine`], operational timestamps must be `< u64::MAX` because deadlines saturate at
/// `u64::MAX` and expire when `now_ms >= effective_deadline_ms`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeLeaseAdapter {
    engine: LeaseEngine,
}

impl VolumeLeaseAdapter {
    /// Construct a new [`VolumeLeaseAdapter`] with the given `recall_silence_ms` and
    /// `leader_grace_ms` (matching `VolumeServiceConfig` defaults of 5_000 ms / 10_000 ms).
    pub fn new(recall_silence_ms: u64, leader_grace_ms: u64) -> Self {
        let config = LeaseConfig {
            default_ttl_ms: u64::MAX,
            max_ttl_ms: u64::MAX,
            recall_silence_ms,
            leader_grace_ms,
            max_reentrant_depth: 1024,
        };
        Self {
            engine: LeaseEngine::new(config),
        }
    }

    /// Wrap an existing [`LeaseEngine`] (for example, restored via [`LeaseEngine::decode_snapshot`]).
    pub fn from_engine(engine: LeaseEngine) -> Self {
        Self { engine }
    }

    /// Borrow the underlying [`LeaseEngine`].
    pub fn engine(&self) -> &LeaseEngine {
        &self.engine
    }

    /// Mutably borrow the underlying [`LeaseEngine`].
    pub fn engine_mut(&mut self) -> &mut LeaseEngine {
        &mut self.engine
    }

    /// Unwrap the underlying [`LeaseEngine`].
    pub fn into_engine(self) -> LeaseEngine {
        self.engine
    }

    /// Format a canonical resource key for a file lease on `(volume_id, inode)`.
    pub fn file_resource_key(volume_id: u64, inode: u64) -> String {
        format!("vol:{volume_id:016x}:f:{inode:016x}")
    }

    /// Format a canonical resource key for a directory lease on `(volume_id, dir_inode)`.
    pub fn dir_resource_key(volume_id: u64, dir_inode: u64) -> String {
        format!("vol:{volume_id:016x}:d:{dir_inode:016x}")
    }

    /// Format a canonical holder key for a [`JobId`].
    pub fn job_holder_key(job_id: JobId) -> String {
        format!("job:{:04x}:{:016x}", job_id.shard, job_id.sequence)
    }

    /// Parse a canonical [`JobId`] holder key back into a [`JobId`].
    ///
    /// Strictly requires canonical lowercase hexadecimal digits (rejects leading `+` and uppercase
    /// `A`–`F`).
    pub fn parse_job_holder_key(holder: &str) -> Option<JobId> {
        let rest = holder.strip_prefix("job:")?;
        let (shard_hex, seq_hex) = rest.split_once(':')?;
        if shard_hex.len() != 4
            || seq_hex.len() != 16
            || !is_lower_hex(shard_hex)
            || !is_lower_hex(seq_hex)
        {
            return None;
        }
        let shard = u16::from_str_radix(shard_hex, 16).ok()?;
        let sequence = u64::from_str_radix(seq_hex, 16).ok()?;
        Some(JobId::new(shard, sequence))
    }

    /// Parse a canonical volume resource key back into [`VolumeResourceKey`].
    ///
    /// Strictly requires canonical lowercase hexadecimal digits (rejects leading `+` and uppercase
    /// `A`–`F`).
    pub fn parse_resource_key(resource: &str) -> Option<VolumeResourceKey> {
        let rest = resource.strip_prefix("vol:")?;
        let (vol_hex, tail) = rest.split_once(':')?;
        if vol_hex.len() != 16 || !is_lower_hex(vol_hex) {
            return None;
        }
        let volume_id = u64::from_str_radix(vol_hex, 16).ok()?;
        let (kind, ino_hex) = tail.split_once(':')?;
        if ino_hex.len() != 16 || !is_lower_hex(ino_hex) {
            return None;
        }
        let inode = u64::from_str_radix(ino_hex, 16).ok()?;
        match kind {
            "f" => Some(VolumeResourceKey::File { volume_id, inode }),
            "d" => Some(VolumeResourceKey::Dir {
                volume_id,
                dir_inode: inode,
            }),
            _ => None,
        }
    }

    /// Acquire a file lease (`shared_write == false` => [`LeaseMode::Exclusive`],
    /// `shared_write == true` => [`LeaseMode::Shared`]).
    pub fn acquire_file_lease(
        &mut self,
        volume_id: u64,
        inode: u64,
        job_id: JobId,
        shared_write: bool,
        now_ms: u64,
    ) -> Result<AcquireOutcome, LeaseError> {
        let resource = Self::file_resource_key(volume_id, inode);
        let holder = Self::job_holder_key(job_id);
        let mode = if shared_write {
            LeaseMode::Shared
        } else {
            LeaseMode::Exclusive
        };
        self.engine.acquire(&resource, &holder, mode, 0, now_ms)
    }

    /// Acquire an exclusive directory lease on `(volume_id, dir_inode)`.
    pub fn acquire_dir_lease(
        &mut self,
        volume_id: u64,
        dir_inode: u64,
        job_id: JobId,
        now_ms: u64,
    ) -> Result<AcquireOutcome, LeaseError> {
        let resource = Self::dir_resource_key(volume_id, dir_inode);
        let holder = Self::job_holder_key(job_id);
        self.engine
            .acquire(&resource, &holder, LeaseMode::Exclusive, 0, now_ms)
    }

    /// Check whether `job_id` holds a valid file lease at `token`.
    pub fn check_file_lease(
        &self,
        volume_id: u64,
        inode: u64,
        job_id: JobId,
        token: FencingToken,
        now_ms: u64,
    ) -> Result<LeaseCheckOk, LeaseCheckError> {
        let resource = Self::file_resource_key(volume_id, inode);
        let holder = Self::job_holder_key(job_id);
        self.engine.check(&resource, &holder, token, now_ms)
    }

    /// Check whether `job_id` holds a valid directory lease at `token`.
    pub fn check_dir_lease(
        &self,
        volume_id: u64,
        dir_inode: u64,
        job_id: JobId,
        token: FencingToken,
        now_ms: u64,
    ) -> Result<LeaseCheckOk, LeaseCheckError> {
        let resource = Self::dir_resource_key(volume_id, dir_inode);
        let holder = Self::job_holder_key(job_id);
        self.engine.check(&resource, &holder, token, now_ms)
    }

    /// Release a file lease held by `(job_id, token)`.
    pub fn release_file_lease(
        &mut self,
        volume_id: u64,
        inode: u64,
        job_id: JobId,
        token: FencingToken,
        now_ms: u64,
    ) -> Result<ReleaseOutcome, LeaseCheckError> {
        let resource = Self::file_resource_key(volume_id, inode);
        let holder = Self::job_holder_key(job_id);
        self.engine.release(&resource, &holder, token, now_ms)
    }

    /// Release a directory lease held by `(job_id, token)`.
    pub fn release_dir_lease(
        &mut self,
        volume_id: u64,
        dir_inode: u64,
        job_id: JobId,
        token: FencingToken,
        now_ms: u64,
    ) -> Result<ReleaseOutcome, LeaseCheckError> {
        let resource = Self::dir_resource_key(volume_id, dir_inode);
        let holder = Self::job_holder_key(job_id);
        self.engine.release(&resource, &holder, token, now_ms)
    }

    /// Recall active file leases on `(volume_id, inode)`, optionally excluding `requester`.
    pub fn recall_file(
        &mut self,
        volume_id: u64,
        inode: u64,
        requester: Option<JobId>,
        reason: u8,
        now_ms: u64,
    ) -> Vec<RecallNotice> {
        let resource = Self::file_resource_key(volume_id, inode);
        match requester {
            Some(req) => {
                let exclude = Self::job_holder_key(req);
                self.engine
                    .request_recall_except(&resource, &exclude, reason, now_ms)
            }
            None => self.engine.request_recall(&resource, reason, now_ms),
        }
    }

    /// Recall an active directory lease on `(volume_id, dir_inode)`, optionally excluding `requester`.
    pub fn recall_dir(
        &mut self,
        volume_id: u64,
        dir_inode: u64,
        requester: Option<JobId>,
        reason: u8,
        now_ms: u64,
    ) -> Vec<RecallNotice> {
        let resource = Self::dir_resource_key(volume_id, dir_inode);
        match requester {
            Some(req) => {
                let exclude = Self::job_holder_key(req);
                self.engine
                    .request_recall_except(&resource, &exclude, reason, now_ms)
            }
            None => self.engine.request_recall(&resource, reason, now_ms),
        }
    }

    /// Report flush progress for a recalled file lease held by `(job_id, token)`.
    pub fn report_file_recall_progress(
        &mut self,
        volume_id: u64,
        inode: u64,
        job_id: JobId,
        token: FencingToken,
        bytes_remaining: u64,
        now_ms: u64,
    ) -> bool {
        let resource = Self::file_resource_key(volume_id, inode);
        let holder = Self::job_holder_key(job_id);
        self.engine
            .report_recall_progress(&resource, &holder, token, bytes_remaining, now_ms)
    }

    /// Report flush progress for a recalled directory lease held by `(job_id, token)`.
    pub fn report_dir_recall_progress(
        &mut self,
        volume_id: u64,
        dir_inode: u64,
        job_id: JobId,
        token: FencingToken,
        bytes_remaining: u64,
        now_ms: u64,
    ) -> bool {
        let resource = Self::dir_resource_key(volume_id, dir_inode);
        let holder = Self::job_holder_key(job_id);
        self.engine
            .report_recall_progress(&resource, &holder, token, bytes_remaining, now_ms)
    }

    /// Announce a planned pause (live migration) for `job_id` at `now_ms` until `pause_until_ms`.
    pub fn announce_job_pause(&mut self, job_id: JobId, pause_until_ms: u64, now_ms: u64) {
        let holder = Self::job_holder_key(job_id);
        self.engine.announce_pause(&holder, pause_until_ms, now_ms);
    }

    /// Extend active volume lease/recall deadlines on a consensus leader change.
    pub fn on_leader_change(&mut self, new_term: LeaderTerm, now_ms: u64) -> u64 {
        self.engine.on_leader_change(new_term, now_ms)
    }

    /// Reap all timed-out recalls / expired leases at `now_ms`.
    pub fn tick(&mut self, now_ms: u64) -> Vec<RevokedLease> {
        self.engine.tick(now_ms)
    }
}
