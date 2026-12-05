use std::collections::{BTreeSet, HashSet};

use rvisor_protocol::{
    BlobId, Digest, ExitReason, JobId, LeaderTerm, PlacementEpoch, PlacementRecord, ProjectId,
    RequestId, ShardId,
};

use crate::util::FastBuildHasher;

use super::{
    CURRENT_SHARD_SM_VERSION, DedupEntry, JobEntry, JobState, LiveJobRoot,
    SNAPSHOT_MANIFEST_BLOB_TAG, ShardCapabilities, ShardLog, ShardStateMachineVersion,
};

impl ShardLog {
    /// Return the shard identifier owned by this log.
    #[inline]
    pub fn shard_id(&self) -> ShardId {
        self.shard_id
    }

    /// Return the shard's current [`LeaderTerm`].
    #[inline]
    pub fn leader_term(&self) -> LeaderTerm {
        self.leader_term
    }

    /// Return the state-machine version governing this shard log.
    #[inline]
    pub fn state_machine_version(&self) -> ShardStateMachineVersion {
        CURRENT_SHARD_SM_VERSION
    }

    /// Return this shard log's supported and effective state-machine capabilities.
    #[inline]
    pub fn capabilities(&self) -> ShardCapabilities {
        ShardCapabilities::CURRENT
    }

    /// Return the current committed log index (0 before any mutations).
    #[inline]
    pub fn log_index(&self) -> u64 {
        self.log_index
    }

    /// Return the next shard-local job sequence that will be assigned on create.
    #[inline]
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// O(1) lookup of a job's current live [`PlacementRecord`].
    ///
    /// Returns `None` if the job belongs to a different shard, is unknown,
    /// has not yet been placed, or has terminally exited.
    #[inline]
    pub fn placement(&self, job_id: JobId) -> Option<PlacementRecord> {
        if job_id.shard != self.shard_id {
            return None;
        }
        self.placements.get(&job_id.sequence).copied()
    }

    /// Return the currently open [`PlacementKind::MoveIntent`] for `job_id`, if any.
    #[inline]
    pub fn open_move_intent(&self, job_id: JobId) -> Option<PlacementRecord> {
        self.job(job_id).and_then(|e| e.open_move_intent)
    }

    /// Return the next unallocated [`PlacementEpoch`] for `job_id`.
    #[inline]
    pub fn next_placement_epoch(&self, job_id: JobId) -> Option<PlacementEpoch> {
        self.job(job_id).map(|e| e.next_epoch)
    }

    /// Look up full materialized state for `job_id`.
    #[inline]
    pub fn job(&self, job_id: JobId) -> Option<&JobEntry> {
        if job_id.shard != self.shard_id {
            return None;
        }
        self.jobs.get(&job_id.sequence)
    }

    /// Look up a `RequestId` in the active idempotency map.
    #[inline]
    pub fn lookup_request(&self, request_id: &RequestId) -> Option<DedupEntry> {
        self.dedup.get(request_id).copied()
    }

    /// Number of entries currently stored in the `RequestId` idempotency map.
    #[inline]
    pub fn dedup_len(&self) -> usize {
        self.dedup.len()
    }

    /// Total number of jobs tracked in this shard (live and exited).
    #[inline]
    pub fn job_count(&self) -> usize {
        self.jobs.len()
    }

    /// Number of jobs with an active live placement.
    #[inline]
    pub fn live_placement_count(&self) -> usize {
        self.placements.len()
    }

    /// Iterate over all jobs tracked in this shard.
    pub fn jobs(&self) -> impl Iterator<Item = &JobEntry> {
        self.jobs.values()
    }

    /// Iterate over all active live [`PlacementRecord`]s.
    pub fn live_placements(&self) -> impl Iterator<Item = &PlacementRecord> {
        self.placements.values()
    }

    /// Return manifest and spec blob roots for every live job, every stopped job
    /// (`JobState::Exited` with [`ExitReason::Moved`]) carrying a `last_snapshot`,
    /// and every owner-recorded snapshot manifest in this shard.
    ///
    /// Consumed by `rvisor-infra-registry` at garbage-collection mark time so
    /// live jobs, stopped jobs, and tenant-owned snapshot manifests remain GC roots
    /// without per-job registry writes.
    pub fn live_job_roots(&self) -> Vec<LiveJobRoot> {
        let mut roots = Vec::new();
        let mut emitted_manifests: HashSet<BlobId, FastBuildHasher> =
            HashSet::with_hasher(FastBuildHasher::new());

        for entry in self.jobs.values() {
            let result_blob = entry.result.filter(|id| !id.is_zero());
            if entry.state.is_live() {
                let tag = entry.create_request.blob_tag;
                let manifest_blob = if entry.create_request.manifest_digest != [0u8; 32] {
                    let mb = BlobId::new(tag, entry.create_request.manifest_digest);
                    emitted_manifests.insert(mb);
                    Some(mb)
                } else {
                    None
                };
                let spec_blob = if entry.create_request.spec_digest != [0u8; 32] {
                    Some(BlobId::new(tag, entry.create_request.spec_digest))
                } else {
                    None
                };
                roots.push(LiveJobRoot {
                    job_id: entry.job_id,
                    manifest_blob,
                    spec_blob,
                    result_blob,
                });
            } else if entry.state == JobState::Exited
                && entry
                    .last_exit
                    .is_some_and(|e| e.reason == ExitReason::Moved)
                && let Some(digest) = entry.last_snapshot
                && digest != [0u8; 32]
            {
                let mb = BlobId::new(entry.create_request.blob_tag, digest);
                emitted_manifests.insert(mb);
                roots.push(LiveJobRoot {
                    job_id: entry.job_id,
                    manifest_blob: Some(mb),
                    spec_blob: None,
                    result_blob,
                });
            } else if let Some(rb) = result_blob {
                roots.push(LiveJobRoot {
                    job_id: entry.job_id,
                    manifest_blob: None,
                    spec_blob: None,
                    result_blob: Some(rb),
                });
            }
        }

        if !self.manifest_owners.is_empty() {
            let mut extra_manifests = BTreeSet::new();
            for &(_tenant_id, manifest) in &self.manifest_owners {
                if manifest != [0u8; 32] {
                    let mb = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, manifest);
                    if !emitted_manifests.contains(&mb) {
                        extra_manifests.insert(mb);
                    }
                }
            }
            let sentinel = JobId::new(self.shard_id, 0);
            for mb in extra_manifests {
                roots.push(LiveJobRoot {
                    job_id: sentinel,
                    manifest_blob: Some(mb),
                    spec_blob: None,
                    result_blob: None,
                });
            }
        }

        roots
    }

    /// Whether `manifest` is recorded as a snapshot of one of `tenant_id`'s jobs.
    pub fn manifest_owned(&self, tenant_id: ProjectId, manifest: &Digest) -> bool {
        self.manifest_owners.contains(&(tenant_id, *manifest))
    }

    /// Whether any v2 manifest-owner entries are present in this shard log.
    pub fn has_manifest_owners(&self) -> bool {
        !self.manifest_owners.is_empty()
    }
}
