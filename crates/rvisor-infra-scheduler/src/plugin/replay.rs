//! Deterministic batch recording, offline replay, and shadow-mode diff reporting (`M5 C4`).
//!
//! Every placement call is a pure function of `(workers, requests, reservations, excluded, seed)`.
//! [`RecordedBatch`] captures the exact inputs (plus optional live outcomes) and serializes
//! losslessly to a deterministic binary envelope so operators can replay production traffic
//! offline against candidate WebAssembly plugins and inspect bit-exact diffs.

use std::fmt;
use std::time::{Duration, Instant};

use rvisor_protocol::{HostArch, JobCreateRequest, JobId, ShardId, WorkerId};

use crate::filter::AffinityTier;
use crate::plugin::trace::{BatchDecisionTrace, FallbackReason};
use crate::reservations::{ReservationTracker, ShardReservation};
use crate::table::{WorkerHostMeta, WorkerLocality, WorkerRow, WorkerTable};

const REPLAY_MAGIC: [u8; 4] = rvisor_protocol::magic::SCHEDULER_REPLAY_MAGIC;
const REPLAY_VERSION: u32 = 3;

/// Error decoding a [`RecordedBatch`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplayDecodeError {
    Truncated,
    InvalidMagic,
    UnsupportedVersion(u32),
    InvalidDiscriminant(&'static str, u8),
    InvalidRecord(String),
    TrailingBytes(usize),
}

impl fmt::Display for ReplayDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("recorded batch buffer truncated"),
            Self::InvalidMagic => f.write_str("invalid recorded batch magic"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported recorded batch version {v}"),
            Self::InvalidDiscriminant(field, v) => {
                write!(f, "invalid discriminant {v} for {field}")
            }
            Self::InvalidRecord(msg) => write!(f, "invalid recorded request: {msg}"),
            Self::TrailingBytes(n) => {
                write!(
                    f,
                    "recorded batch buffer contains {n} unexpected trailing bytes"
                )
            }
        }
    }
}

impl std::error::Error for ReplayDecodeError {}

/// One placement request passed into a scheduler batch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchPlacementRequest {
    pub job_id: JobId,
    pub request: JobCreateRequest,
    /// Optional explicit preferred VPC ID (0 = resolve from remembered `affinity_hint.worker_id`).
    pub preferred_vpc_id: u32,
    /// Workers excluded from placing this request (e.g. previous refusals or cancellations).
    pub excluded_workers: Vec<WorkerId>,
}

impl BatchPlacementRequest {
    pub fn new(job_id: JobId, request: JobCreateRequest) -> Self {
        Self {
            job_id,
            request,
            preferred_vpc_id: 0,
            excluded_workers: Vec::new(),
        }
    }

    pub fn with_preferred_vpc(mut self, vpc_id: u32) -> Self {
        self.preferred_vpc_id = vpc_id;
        self
    }

    pub fn with_excluded(mut self, excluded: Vec<WorkerId>) -> Self {
        self.excluded_workers = excluded;
        self
    }
}

/// Authoritative per-request outcome produced by a batch placement run.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PlacementDecision {
    pub job_id: JobId,
    pub worker_id: Option<WorkerId>,
    pub affinity_tier: AffinityTier,
    pub score: i64,
    pub fallback_reason: FallbackReason,
}

/// Snapshot of one worker row and its host guardrail/liveness state at batch recording time.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RecordedWorker {
    pub row: WorkerRow,
    pub arch: HostArch,
    pub page_size_bytes: u32,
    pub user_va_bits: u8,
    pub vivid: bool,
    pub vivid_partial_restore: bool,
    pub connected: bool,
    pub lease_expired: bool,
}

/// Complete pure-function batch recording suitable for deterministic offline replay or shadow diffing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordedBatch {
    pub batch_id: u64,
    pub shard_id: ShardId,
    pub seed: u64,
    pub sample_k: u32,
    pub workers: Vec<RecordedWorker>,
    pub remembered_localities: Vec<(WorkerId, WorkerLocality)>,
    pub requests: Vec<BatchPlacementRequest>,
    pub reservations: Vec<ShardReservation>,
    pub live_outcomes: Vec<PlacementDecision>,
}

impl RecordedBatch {
    /// Capture a [`RecordedBatch`] snapshot from live host structures at instant `now`.
    #[allow(clippy::too_many_arguments)]
    pub fn capture(
        batch_id: u64,
        table: &WorkerTable,
        reservations: &ReservationTracker,
        requests: &[BatchPlacementRequest],
        seed: u64,
        sample_k: u32,
        now: Instant,
        live_outcomes: Vec<PlacementDecision>,
    ) -> Self {
        let mut workers = Vec::with_capacity(table.len());
        for idx in 0..table.len() {
            let meta = table.host_meta[idx];
            workers.push(RecordedWorker {
                row: table.row(idx),
                arch: meta.arch,
                page_size_bytes: meta.page_size_bytes,
                user_va_bits: meta.user_va_bits,
                vivid: meta.vivid,
                vivid_partial_restore: meta.vivid_partial_restore,
                connected: meta.connected,
                lease_expired: now >= meta.lease_expires_at,
            });
        }

        let mut remembered_localities = Vec::new();
        for req in requests {
            let wid = req.request.affinity_hint.worker_id;
            if wid != 0
                && let Some(loc) = table.locality_of(wid)
                && !remembered_localities.iter().any(|(w, _)| *w == wid)
            {
                remembered_localities.push((wid, loc));
            }
        }
        remembered_localities.sort_unstable_by_key(|(wid, _)| *wid);

        Self {
            batch_id,
            shard_id: reservations.shard_id(),
            seed,
            sample_k,
            workers,
            remembered_localities,
            requests: requests.to_vec(),
            reservations: reservations.snapshot_all(),
            live_outcomes,
        }
    }

    /// Rehydrate a [`WorkerTable`] and [`ReservationTracker`] at a reference instant `now`
    /// for exact deterministic offline replay.
    pub fn materialize(&self, now: Instant) -> (WorkerTable, ReservationTracker) {
        let mut table = WorkerTable::with_capacity(self.workers.len());
        for &(wid, loc) in &self.remembered_localities {
            table.remember_locality(wid, loc);
        }
        let valid_exp = now + Duration::from_secs(3600);
        for w in &self.workers {
            let meta = WorkerHostMeta {
                arch: w.arch,
                page_size_bytes: w.page_size_bytes,
                user_va_bits: w.user_va_bits,
                vivid: w.vivid,
                vivid_partial_restore: w.vivid_partial_restore,
                connected: w.connected,
                lease_expires_at: if w.lease_expired { now } else { valid_exp },
            };
            table.upsert(w.row, meta);
        }
        table.refresh_host_eligibility(now);
        table.sync_soa_bytes();

        let mut tracker = ReservationTracker::new(self.shard_id);
        for r in &self.reservations {
            tracker.record_with_seq(
                r.worker_id,
                r.shard_seq,
                r.job_id,
                r.cpu_millis,
                r.memory_mib,
            );
        }
        (table, tracker)
    }

    /// Encode into a deterministic binary envelope for persistence and offline replay.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            64 + self.workers.len() * 74 + self.requests.len() * 224 + self.reservations.len() * 36,
        );
        out.extend_from_slice(&REPLAY_MAGIC);
        out.extend_from_slice(&REPLAY_VERSION.to_le_bytes());
        out.extend_from_slice(&self.batch_id.to_le_bytes());
        out.extend_from_slice(&self.shard_id.to_le_bytes());
        out.extend_from_slice(&self.seed.to_le_bytes());
        out.extend_from_slice(&self.sample_k.to_le_bytes());

        // Workers
        out.extend_from_slice(&(self.workers.len() as u32).to_le_bytes());
        for w in &self.workers {
            out.extend_from_slice(&w.row.to_le_bytes());
            out.push(w.arch as u8);
            out.extend_from_slice(&w.page_size_bytes.to_le_bytes());
            out.push(w.user_va_bits);
            out.push(u8::from(w.vivid));
            out.push(u8::from(w.vivid_partial_restore));
            out.push(u8::from(w.connected));
            out.push(u8::from(w.lease_expired));
        }

        // Remembered localities
        out.extend_from_slice(&(self.remembered_localities.len() as u32).to_le_bytes());
        for &(wid, loc) in &self.remembered_localities {
            out.extend_from_slice(&wid.to_le_bytes());
            out.extend_from_slice(&loc.region_id.to_le_bytes());
            out.extend_from_slice(&loc.az_id.to_le_bytes());
            out.extend_from_slice(&loc.vpc_id.to_le_bytes());
        }

        // Requests
        out.extend_from_slice(&(self.requests.len() as u32).to_le_bytes());
        for req in &self.requests {
            out.extend_from_slice(&req.job_id.to_le_bytes());
            let encoded = req
                .request
                .encode()
                .expect("valid JobCreateRequest in RecordedBatch");
            out.extend_from_slice(&encoded);
            out.extend_from_slice(&req.preferred_vpc_id.to_le_bytes());
            out.extend_from_slice(&(req.excluded_workers.len() as u32).to_le_bytes());
            for &wid in &req.excluded_workers {
                out.extend_from_slice(&wid.to_le_bytes());
            }
        }

        // Reservations
        out.extend_from_slice(&(self.reservations.len() as u32).to_le_bytes());
        for res in &self.reservations {
            out.extend_from_slice(&res.worker_id.to_le_bytes());
            out.extend_from_slice(&res.shard_seq.to_le_bytes());
            out.extend_from_slice(&res.job_id.to_le_bytes());
            out.extend_from_slice(&res.cpu_millis.to_le_bytes());
            out.extend_from_slice(&res.memory_mib.to_le_bytes());
        }

        // Live outcomes
        out.extend_from_slice(&(self.live_outcomes.len() as u32).to_le_bytes());
        for d in &self.live_outcomes {
            out.extend_from_slice(&d.job_id.to_le_bytes());
            match d.worker_id {
                Some(wid) => {
                    out.push(1);
                    out.extend_from_slice(&wid.to_le_bytes());
                }
                None => {
                    out.push(0);
                    out.extend_from_slice(&0u64.to_le_bytes());
                }
            }
            out.push(d.affinity_tier as u8);
            out.extend_from_slice(&d.score.to_le_bytes());
            let (tag, sub) = d.fallback_reason.tag_and_subcode();
            out.push(tag);
            out.push(sub);
        }

        out
    }

    /// Decode a binary envelope created by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, ReplayDecodeError> {
        let mut cur = ReplayCursor::new(bytes);
        if cur.read_exact::<4>()? != REPLAY_MAGIC {
            return Err(ReplayDecodeError::InvalidMagic);
        }
        let ver = cur.read_u32()?;
        if ver != REPLAY_VERSION {
            return Err(ReplayDecodeError::UnsupportedVersion(ver));
        }
        let batch_id = cur.read_u64()?;
        let shard_id = cur.read_u16()?;
        let seed = cur.read_u64()?;
        let sample_k = cur.read_u32()?;

        let w_len = cur.read_u32()? as usize;
        let mut workers = Vec::with_capacity(w_len.min(65_536));
        for _ in 0..w_len {
            let row = WorkerRow::from_le_bytes(cur.read_exact::<64>()?);
            let arch = match cur.read_u8()? {
                1 => HostArch::Arm64,
                2 => HostArch::X86_64,
                other => return Err(ReplayDecodeError::InvalidDiscriminant("arch", other)),
            };
            let page_size_bytes = cur.read_u32()?;
            let user_va_bits = cur.read_u8()?;
            let vivid = cur.read_u8()? != 0;
            let vivid_partial_restore = cur.read_u8()? != 0;
            let connected = cur.read_u8()? != 0;
            let lease_expired = cur.read_u8()? != 0;
            workers.push(RecordedWorker {
                row,
                arch,
                page_size_bytes,
                user_va_bits,
                vivid,
                vivid_partial_restore,
                connected,
                lease_expired,
            });
        }

        let loc_len = cur.read_u32()? as usize;
        let mut remembered_localities = Vec::with_capacity(loc_len.min(65_536));
        for _ in 0..loc_len {
            let wid = cur.read_u64()?;
            let region_id = cur.read_u16()?;
            let az_id = cur.read_u32()?;
            let vpc_id = cur.read_u32()?;
            remembered_localities.push((
                wid,
                WorkerLocality {
                    region_id,
                    az_id,
                    vpc_id,
                },
            ));
        }

        let r_len = cur.read_u32()? as usize;
        let mut requests = Vec::with_capacity(r_len.min(16_384));
        for _ in 0..r_len {
            let job_id = JobId::from_le_bytes(cur.read_exact::<10>()?);
            let req_bytes = cur.read_exact::<{ JobCreateRequest::WIRE_LEN }>()?;
            let request = JobCreateRequest::decode(&req_bytes)
                .map_err(|e| ReplayDecodeError::InvalidRecord(e.to_string()))?;
            let preferred_vpc_id = cur.read_u32()?;
            let ex_len = cur.read_u32()? as usize;
            let mut excluded_workers = Vec::with_capacity(ex_len.min(4096));
            for _ in 0..ex_len {
                excluded_workers.push(cur.read_u64()?);
            }
            requests.push(BatchPlacementRequest {
                job_id,
                request,
                preferred_vpc_id,
                excluded_workers,
            });
        }

        let res_len = cur.read_u32()? as usize;
        let mut reservations = Vec::with_capacity(res_len.min(65_536));
        for _ in 0..res_len {
            reservations.push(ShardReservation {
                worker_id: cur.read_u64()?,
                shard_seq: cur.read_u64()?,
                job_id: JobId::from_le_bytes(cur.read_exact::<10>()?),
                cpu_millis: cur.read_u32()?,
                memory_mib: cur.read_u32()?,
            });
        }

        let out_len = cur.read_u32()? as usize;
        let mut live_outcomes = Vec::with_capacity(out_len.min(16_384));
        for _ in 0..out_len {
            let job_id = JobId::from_le_bytes(cur.read_exact::<10>()?);
            let has_w = cur.read_u8()?;
            let wid = cur.read_u64()?;
            let worker_id = match has_w {
                0 => None,
                1 => Some(wid),
                other => return Err(ReplayDecodeError::InvalidDiscriminant("has_worker", other)),
            };
            let aff_raw = cur.read_u8()?;
            let affinity_tier = AffinityTier::try_from_u8(aff_raw).ok_or(
                ReplayDecodeError::InvalidDiscriminant("affinity_tier", aff_raw),
            )?;
            let score = cur.read_i64()?;
            let tag = cur.read_u8()?;
            let sub = cur.read_u8()?;
            let fallback_reason = FallbackReason::from_tag_and_subcode(tag, sub)
                .ok_or(ReplayDecodeError::InvalidDiscriminant("fallback", tag))?;
            live_outcomes.push(PlacementDecision {
                job_id,
                worker_id,
                affinity_tier,
                score,
                fallback_reason,
            });
        }

        let trailing = cur.remaining();
        if trailing != 0 {
            return Err(ReplayDecodeError::TrailingBytes(trailing));
        }

        Ok(Self {
            batch_id,
            shard_id,
            seed,
            sample_k,
            workers,
            remembered_localities,
            requests,
            reservations,
            live_outcomes,
        })
    }
}

/// Per-request disagreement between a live plugin and a shadow/candidate plugin.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ShadowRequestDiff {
    pub request_index: u32,
    pub job_id: JobId,
    pub live_worker_id: Option<WorkerId>,
    pub shadow_worker_id: Option<WorkerId>,
    pub live_score: i64,
    pub shadow_score: i64,
    pub shadow_fallback: FallbackReason,
}

/// Comparison report produced by shadow mode or offline plugin replay comparison.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShadowDiffReport {
    pub batch_id: u64,
    pub live_plugin_name: String,
    pub shadow_plugin_name: String,
    pub total_requests: u32,
    pub agreed_count: u32,
    pub disagreed_count: u32,
    pub live_fuel_consumed: u64,
    pub shadow_fuel_consumed: u64,
    pub live_latency_ns: u64,
    pub shadow_latency_ns: u64,
    pub shadow_trace: BatchDecisionTrace,
    pub diffs: Vec<ShadowRequestDiff>,
}

impl ShadowDiffReport {
    /// Fraction of requests where live and shadow plugins chose the exact same worker (`0.0..=1.0`).
    pub fn agreement_rate(&self) -> f64 {
        if self.total_requests == 0 {
            1.0
        } else {
            (self.agreed_count as f64) / (self.total_requests as f64)
        }
    }

    /// Build a diff report comparing live decisions + trace against shadow decisions + trace.
    pub fn build(
        batch_id: u64,
        live_plugin_name: String,
        live_decisions: &[PlacementDecision],
        live_fuel: u64,
        live_latency_ns: u64,
        shadow_decisions: &[PlacementDecision],
        shadow_trace: BatchDecisionTrace,
    ) -> Self {
        let total = live_decisions.len().min(shadow_decisions.len());
        let mut agreed = 0u32;
        let mut diffs = Vec::new();
        for i in 0..total {
            let l = live_decisions[i];
            let s = shadow_decisions[i];
            if l.worker_id == s.worker_id {
                agreed += 1;
            } else {
                diffs.push(ShadowRequestDiff {
                    request_index: i as u32,
                    job_id: l.job_id,
                    live_worker_id: l.worker_id,
                    shadow_worker_id: s.worker_id,
                    live_score: l.score,
                    shadow_score: s.score,
                    shadow_fallback: s.fallback_reason,
                });
            }
        }
        let disagreed = (total as u32).saturating_sub(agreed);
        Self {
            batch_id,
            live_plugin_name,
            shadow_plugin_name: shadow_trace.plugin_name.clone(),
            total_requests: total as u32,
            agreed_count: agreed,
            disagreed_count: disagreed,
            live_fuel_consumed: live_fuel,
            shadow_fuel_consumed: shadow_trace.fuel_consumed,
            live_latency_ns,
            shadow_latency_ns: shadow_trace.total_latency_ns,
            shadow_trace,
            diffs,
        }
    }
}

/// Cumulative shadow-mode agreement and fallback metrics across batches.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ShadowMetrics {
    pub batches_evaluated: u64,
    pub total_requests: u64,
    pub agreed_requests: u64,
    pub disagreed_requests: u64,
    pub shadow_fallbacks: u64,
}

impl ShadowMetrics {
    pub fn record(&mut self, report: &ShadowDiffReport) {
        self.batches_evaluated += 1;
        self.total_requests += report.total_requests as u64;
        self.agreed_requests += report.agreed_count as u64;
        self.disagreed_requests += report.disagreed_count as u64;
        self.shadow_fallbacks += report.shadow_trace.fallback_count as u64;
    }

    pub fn agreement_rate(&self) -> f64 {
        if self.total_requests == 0 {
            1.0
        } else {
            (self.agreed_requests as f64) / (self.total_requests as f64)
        }
    }
}

struct ReplayCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ReplayCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_exact<const N: usize>(&mut self) -> Result<[u8; N], ReplayDecodeError> {
        let end = self
            .pos
            .checked_add(N)
            .ok_or(ReplayDecodeError::Truncated)?;
        if end > self.bytes.len() {
            return Err(ReplayDecodeError::Truncated);
        }
        let mut arr = [0u8; N];
        arr.copy_from_slice(&self.bytes[self.pos..end]);
        self.pos = end;
        Ok(arr)
    }

    fn read_u8(&mut self) -> Result<u8, ReplayDecodeError> {
        Ok(self.read_exact::<1>()?[0])
    }

    fn read_u16(&mut self) -> Result<u16, ReplayDecodeError> {
        Ok(u16::from_le_bytes(self.read_exact::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, ReplayDecodeError> {
        Ok(u32::from_le_bytes(self.read_exact::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, ReplayDecodeError> {
        Ok(u64::from_le_bytes(self.read_exact::<8>()?))
    }

    fn read_i64(&mut self) -> Result<i64, ReplayDecodeError> {
        Ok(i64::from_le_bytes(self.read_exact::<8>()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_decode_rejects_invalid_affinity_tier_and_trailing_bytes() {
        let batch = RecordedBatch {
            batch_id: 7,
            shard_id: 1,
            seed: 42,
            sample_k: 0,
            workers: Vec::new(),
            remembered_localities: Vec::new(),
            requests: Vec::new(),
            reservations: Vec::new(),
            live_outcomes: vec![PlacementDecision {
                job_id: JobId::new(1, 9),
                worker_id: Some(12),
                affinity_tier: AffinityTier::Az,
                score: 100,
                fallback_reason: FallbackReason::None,
            }],
        };
        let bin = batch.encode();
        assert_eq!(RecordedBatch::decode(&bin).expect("decode valid"), batch);

        let mut with_trailing = bin.clone();
        with_trailing.extend_from_slice(&[1, 2, 3]);
        assert_eq!(
            RecordedBatch::decode(&with_trailing),
            Err(ReplayDecodeError::TrailingBytes(3))
        );

        // In live_outcomes, affinity_tier sits 11 bytes before the end:
        // affinity_tier (1 B) + score (8 B) + fallback (2 B) = 11 bytes.
        let aff_pos = bin.len() - 11;
        let mut bad_aff = bin;
        bad_aff[aff_pos] = 5;
        assert_eq!(
            RecordedBatch::decode(&bad_aff),
            Err(ReplayDecodeError::InvalidDiscriminant("affinity_tier", 5))
        );
    }

    #[test]
    fn replay_decode_rejects_v1_and_v2_formats() {
        let batch = RecordedBatch {
            batch_id: 1,
            shard_id: 0,
            seed: 9,
            sample_k: 0,
            workers: Vec::new(),
            remembered_localities: Vec::new(),
            requests: Vec::new(),
            reservations: Vec::new(),
            live_outcomes: Vec::new(),
        };
        let mut bin = batch.encode();
        assert_eq!(bin[4..8], REPLAY_VERSION.to_le_bytes());
        for version in [1u32, 2] {
            bin[4..8].copy_from_slice(&version.to_le_bytes());
            assert_eq!(
                RecordedBatch::decode(&bin),
                Err(ReplayDecodeError::UnsupportedVersion(version))
            );
        }
    }
}
