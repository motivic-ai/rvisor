//! Structured decision-trace schema for scheduler batch placement (`M5 C4`).
//!
//! Captures per-request filter rejection counts, chosen worker, sticky affinity tier,
//! deterministic fallback reasons, fuel consumption, and per-phase latency breakdown,
//! with zero-dependency canonical JSON and binary serialization for offline inspection.

use std::fmt;

use rvisor_protocol::{JobId, WorkerId, format_worker_id};

use crate::filter::AffinityTier;
use crate::stages::FilterReject;

/// Current version of the structured decision-trace schema.
pub const DECISION_TRACE_SCHEMA_VERSION: u32 = 2;

const TRACE_MAGIC: [u8; 4] = *b"RVTR";

/// Error decoding a binary-serialized [`BatchDecisionTrace`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TraceDecodeError {
    Truncated,
    InvalidMagic,
    UnsupportedVersion(u32),
    InvalidDiscriminant(&'static str, u8),
    InvalidUtf8,
    TrailingBytes(usize),
}

impl fmt::Display for TraceDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("decision trace buffer truncated"),
            Self::InvalidMagic => f.write_str("invalid decision trace magic"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported decision trace version {v}"),
            Self::InvalidDiscriminant(field, v) => {
                write!(f, "invalid discriminant {v} for {field}")
            }
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 in decision trace"),
            Self::TrailingBytes(n) => {
                write!(
                    f,
                    "decision trace buffer contains {n} unexpected trailing bytes"
                )
            }
        }
    }
}

impl std::error::Error for TraceDecodeError {}

/// Reason a placement fell back from a WebAssembly plugin to the built-in native placer.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum FallbackReason {
    /// Plugin succeeded and passed authoritative host validation.
    #[default]
    None,
    /// Host ran in native mode with no Wasm plugin attached.
    NoPluginLoaded,
    /// Plugin exhausted its per-call Wasmtime fuel budget.
    OutOfFuel,
    /// Plugin attempted to exceed the 4 MiB linear-memory `StoreLimits` ceiling.
    MemoryLimitExceeded,
    /// Plugin trapped (e.g. `unreachable`, divide-by-zero, out-of-bounds memory access).
    PluginTrap,
    /// Plugin returned an out-of-range worker index, mismatched `worker_id`, or invalid status.
    InvalidPluginOutput,
    /// Plugin chose a worker rejected by the host's authoritative built-in filter stages.
    HostValidationRejected(FilterReject),
}

impl FallbackReason {
    pub const fn is_fallback(self) -> bool {
        !matches!(self, Self::None)
    }

    pub const fn tag_and_subcode(self) -> (u8, u8) {
        match self {
            Self::None => (0, 0),
            Self::NoPluginLoaded => (1, 0),
            Self::OutOfFuel => (2, 0),
            Self::MemoryLimitExceeded => (3, 0),
            Self::PluginTrap => (4, 0),
            Self::InvalidPluginOutput => (5, 0),
            Self::HostValidationRejected(rej) => (6, rej.code()),
        }
    }

    pub const fn from_tag_and_subcode(tag: u8, sub: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::None),
            1 => Some(Self::NoPluginLoaded),
            2 => Some(Self::OutOfFuel),
            3 => Some(Self::MemoryLimitExceeded),
            4 => Some(Self::PluginTrap),
            5 => Some(Self::InvalidPluginOutput),
            6 => match FilterReject::from_code(sub) {
                Some(rej) => Some(Self::HostValidationRejected(rej)),
                None => None,
            },
            _ => None,
        }
    }

    pub fn as_label(self) -> String {
        match self {
            Self::None => "none".to_owned(),
            Self::NoPluginLoaded => "no_plugin_loaded".to_owned(),
            Self::OutOfFuel => "out_of_fuel".to_owned(),
            Self::MemoryLimitExceeded => "memory_limit_exceeded".to_owned(),
            Self::PluginTrap => "plugin_trap".to_owned(),
            Self::InvalidPluginOutput => "invalid_plugin_output".to_owned(),
            Self::HostValidationRejected(rej) => format!("host_rejected:{}", rej.as_str()),
        }
    }
}

/// Per-stage rejection tallies recorded during candidate evaluation for one request.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct StageRejectionCounts {
    pub page_size: u32,
    pub va_width: u32,
    pub draining: u32,
    pub shape_class: u32,
    pub job_tier: u32,
    pub capacity: u32,
    pub vivid: u32,
    pub vivid_lazy_memory: u32,
    pub excluded: u32,
    pub region_pinned: u32,
    pub other_filter: u32,
}

impl StageRejectionCounts {
    /// Increment the counter corresponding to a built-in [`FilterReject`].
    pub fn record(&mut self, reject: FilterReject) {
        match reject {
            FilterReject::UnsupportedPageSize => self.page_size = self.page_size.saturating_add(1),
            FilterReject::UnsupportedUserVaBits => self.va_width = self.va_width.saturating_add(1),
            FilterReject::Disconnected | FilterReject::Draining | FilterReject::LeaseExpired => {
                self.draining = self.draining.saturating_add(1)
            }
            FilterReject::ShapeClassMismatch => {
                self.shape_class = self.shape_class.saturating_add(1)
            }
            FilterReject::InvalidRequestTier | FilterReject::OnDemandTierExcludesReclaimable => {
                self.job_tier = self.job_tier.saturating_add(1)
            }
            FilterReject::InsufficientCapacity | FilterReject::InsufficientGpus => {
                self.capacity = self.capacity.saturating_add(1)
            }
            FilterReject::VividUnavailable => self.vivid = self.vivid.saturating_add(1),
            FilterReject::VividLazyMemoryUnavailable => {
                self.vivid_lazy_memory = self.vivid_lazy_memory.saturating_add(1)
            }
            FilterReject::ExcludedWorker => self.excluded = self.excluded.saturating_add(1),
            FilterReject::RegionPinnedMismatch => {
                self.region_pinned = self.region_pinned.saturating_add(1)
            }
            FilterReject::UnsupportedJobKind | FilterReject::UnsupportedRuntime => {
                self.other_filter = self.other_filter.saturating_add(1)
            }
        }
    }

    pub const fn total_rejected(&self) -> u32 {
        self.page_size
            .saturating_add(self.va_width)
            .saturating_add(self.draining)
            .saturating_add(self.shape_class)
            .saturating_add(self.job_tier)
            .saturating_add(self.capacity)
            .saturating_add(self.vivid)
            .saturating_add(self.vivid_lazy_memory)
            .saturating_add(self.excluded)
            .saturating_add(self.region_pinned)
            .saturating_add(self.other_filter)
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        for v in [
            self.page_size,
            self.va_width,
            self.draining,
            self.shape_class,
            self.job_tier,
            self.capacity,
            self.vivid,
            self.vivid_lazy_memory,
            self.excluded,
            self.region_pinned,
            self.other_filter,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn decode_from(cur: &mut Cursor<'_>) -> Result<Self, TraceDecodeError> {
        Ok(Self {
            page_size: cur.read_u32()?,
            va_width: cur.read_u32()?,
            draining: cur.read_u32()?,
            shape_class: cur.read_u32()?,
            job_tier: cur.read_u32()?,
            capacity: cur.read_u32()?,
            vivid: cur.read_u32()?,
            vivid_lazy_memory: cur.read_u32()?,
            excluded: cur.read_u32()?,
            region_pinned: cur.read_u32()?,
            other_filter: cur.read_u32()?,
        })
    }
}

/// Structured placement decision trace for one request within a batch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestDecisionTrace {
    pub request_index: u32,
    pub job_id: JobId,
    pub candidates_evaluated: u32,
    pub stage_rejections: StageRejectionCounts,
    pub chosen_worker_id: Option<WorkerId>,
    pub affinity_tier: AffinityTier,
    pub score: i64,
    pub fallback_reason: FallbackReason,
}

/// Structured batch-level placement decision trace (serializable to JSON and compact binary).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchDecisionTrace {
    pub schema_version: u32,
    pub batch_id: u64,
    pub plugin_name: String,
    pub plugin_version: u64,
    pub seed: u64,
    pub worker_count: u32,
    pub request_count: u32,
    pub placed_count: u32,
    pub fallback_count: u32,
    pub fuel_budget: u64,
    pub fuel_consumed: u64,
    pub copy_latency_ns: u64,
    pub plugin_latency_ns: u64,
    pub validate_latency_ns: u64,
    pub total_latency_ns: u64,
    pub batch_fallback_reason: FallbackReason,
    pub requests: Vec<RequestDecisionTrace>,
}

impl BatchDecisionTrace {
    /// Serialize into canonical, dependency-free JSON for observability and audit logs.
    pub fn to_json(&self) -> String {
        let mut s = String::with_capacity(256 + self.requests.len() * 192);
        s.push('{');
        s.push_str(&format!(
            "\"schema_version\":{},\"batch_id\":{},\"plugin_name\":\"{}\",\"plugin_version\":{},\"seed\":{},\"worker_count\":{},\"request_count\":{},\"placed_count\":{},\"fallback_count\":{},\"fuel_budget\":{},\"fuel_consumed\":{},\"copy_latency_ns\":{},\"plugin_latency_ns\":{},\"validate_latency_ns\":{},\"total_latency_ns\":{},\"batch_fallback_reason\":\"{}\",\"requests\":[",
            self.schema_version,
            self.batch_id,
            escape_json(&self.plugin_name),
            self.plugin_version,
            self.seed,
            self.worker_count,
            self.request_count,
            self.placed_count,
            self.fallback_count,
            self.fuel_budget,
            self.fuel_consumed,
            self.copy_latency_ns,
            self.plugin_latency_ns,
            self.validate_latency_ns,
            self.total_latency_ns,
            escape_json(&self.batch_fallback_reason.as_label()),
        ));
        for (idx, r) in self.requests.iter().enumerate() {
            if idx > 0 {
                s.push(',');
            }
            let chosen = match r.chosen_worker_id {
                Some(wid) => format!("\"{}\"", format_worker_id(wid)),
                None => "null".to_owned(),
            };
            let sr = r.stage_rejections;
            s.push_str(&format!(
                "{{\"request_index\":{},\"job_id\":\"{}\",\"candidates_evaluated\":{},\"stage_rejections\":{{\"page_size\":{},\"va_width\":{},\"draining\":{},\"shape_class\":{},\"job_tier\":{},\"capacity\":{},\"vivid\":{},\"vivid_lazy_memory\":{},\"excluded\":{},\"region_pinned\":{},\"other_filter\":{}}},\"chosen_worker_id\":{},\"affinity_tier\":\"{}\",\"score\":{},\"fallback_reason\":\"{}\"}}",
                r.request_index,
                r.job_id,
                r.candidates_evaluated,
                sr.page_size,
                sr.va_width,
                sr.draining,
                sr.shape_class,
                sr.job_tier,
                sr.capacity,
                sr.vivid,
                sr.vivid_lazy_memory,
                sr.excluded,
                sr.region_pinned,
                sr.other_filter,
                chosen,
                r.affinity_tier.as_str(),
                r.score,
                escape_json(&r.fallback_reason.as_label()),
            ));
        }
        s.push_str("]}");
        s
    }

    /// Encode into a deterministic compact little-endian binary envelope.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128 + self.plugin_name.len() + self.requests.len() * 80);
        out.extend_from_slice(&TRACE_MAGIC);
        out.extend_from_slice(&self.schema_version.to_le_bytes());
        out.extend_from_slice(&self.batch_id.to_le_bytes());
        let name_bytes = self.plugin_name.as_bytes();
        out.extend_from_slice(&(name_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&self.plugin_version.to_le_bytes());
        out.extend_from_slice(&self.seed.to_le_bytes());
        out.extend_from_slice(&self.worker_count.to_le_bytes());
        out.extend_from_slice(&self.request_count.to_le_bytes());
        out.extend_from_slice(&self.placed_count.to_le_bytes());
        out.extend_from_slice(&self.fallback_count.to_le_bytes());
        out.extend_from_slice(&self.fuel_budget.to_le_bytes());
        out.extend_from_slice(&self.fuel_consumed.to_le_bytes());
        out.extend_from_slice(&self.copy_latency_ns.to_le_bytes());
        out.extend_from_slice(&self.plugin_latency_ns.to_le_bytes());
        out.extend_from_slice(&self.validate_latency_ns.to_le_bytes());
        out.extend_from_slice(&self.total_latency_ns.to_le_bytes());
        let (fb_tag, fb_sub) = self.batch_fallback_reason.tag_and_subcode();
        out.push(fb_tag);
        out.push(fb_sub);
        out.extend_from_slice(&(self.requests.len() as u32).to_le_bytes());
        for r in &self.requests {
            out.extend_from_slice(&r.request_index.to_le_bytes());
            out.extend_from_slice(&r.job_id.to_le_bytes());
            out.extend_from_slice(&r.candidates_evaluated.to_le_bytes());
            r.stage_rejections.encode_into(&mut out);
            match r.chosen_worker_id {
                Some(wid) => {
                    out.push(1);
                    out.extend_from_slice(&wid.to_le_bytes());
                }
                None => {
                    out.push(0);
                    out.extend_from_slice(&0u64.to_le_bytes());
                }
            }
            out.push(r.affinity_tier as u8);
            out.extend_from_slice(&r.score.to_le_bytes());
            let (r_tag, r_sub) = r.fallback_reason.tag_and_subcode();
            out.push(r_tag);
            out.push(r_sub);
        }
        out
    }

    /// Decode a binary envelope produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, TraceDecodeError> {
        let mut cur = Cursor::new(bytes);
        let magic = cur.read_exact::<4>()?;
        if magic != TRACE_MAGIC {
            return Err(TraceDecodeError::InvalidMagic);
        }
        let schema_version = cur.read_u32()?;
        if schema_version != DECISION_TRACE_SCHEMA_VERSION {
            return Err(TraceDecodeError::UnsupportedVersion(schema_version));
        }
        let batch_id = cur.read_u64()?;
        let name_len = cur.read_u32()? as usize;
        let name_slice = cur.read_slice(name_len)?;
        let plugin_name = std::str::from_utf8(name_slice)
            .map_err(|_| TraceDecodeError::InvalidUtf8)?
            .to_owned();
        let plugin_version = cur.read_u64()?;
        let seed = cur.read_u64()?;
        let worker_count = cur.read_u32()?;
        let request_count = cur.read_u32()?;
        let placed_count = cur.read_u32()?;
        let fallback_count = cur.read_u32()?;
        let fuel_budget = cur.read_u64()?;
        let fuel_consumed = cur.read_u64()?;
        let copy_latency_ns = cur.read_u64()?;
        let plugin_latency_ns = cur.read_u64()?;
        let validate_latency_ns = cur.read_u64()?;
        let total_latency_ns = cur.read_u64()?;
        let fb_tag = cur.read_u8()?;
        let fb_sub = cur.read_u8()?;
        let batch_fallback_reason = FallbackReason::from_tag_and_subcode(fb_tag, fb_sub).ok_or(
            TraceDecodeError::InvalidDiscriminant("batch_fallback", fb_tag),
        )?;
        let req_len = cur.read_u32()? as usize;
        let mut requests = Vec::with_capacity(req_len.min(4096));
        for _ in 0..req_len {
            let request_index = cur.read_u32()?;
            let job_id = JobId::from_le_bytes(cur.read_exact::<10>()?);
            let candidates_evaluated = cur.read_u32()?;
            let stage_rejections = StageRejectionCounts::decode_from(&mut cur)?;
            let has_worker = cur.read_u8()?;
            let wid = cur.read_u64()?;
            let chosen_worker_id = match has_worker {
                0 => None,
                1 => Some(wid),
                other => {
                    return Err(TraceDecodeError::InvalidDiscriminant("has_worker", other));
                }
            };
            let aff_raw = cur.read_u8()?;
            let affinity_tier = AffinityTier::try_from_u8(aff_raw).ok_or(
                TraceDecodeError::InvalidDiscriminant("affinity_tier", aff_raw),
            )?;
            let score = cur.read_i64()?;
            let r_tag = cur.read_u8()?;
            let r_sub = cur.read_u8()?;
            let fallback_reason = FallbackReason::from_tag_and_subcode(r_tag, r_sub)
                .ok_or(TraceDecodeError::InvalidDiscriminant("req_fallback", r_tag))?;
            requests.push(RequestDecisionTrace {
                request_index,
                job_id,
                candidates_evaluated,
                stage_rejections,
                chosen_worker_id,
                affinity_tier,
                score,
                fallback_reason,
            });
        }
        let trailing = cur.remaining();
        if trailing != 0 {
            return Err(TraceDecodeError::TrailingBytes(trailing));
        }
        Ok(Self {
            schema_version,
            batch_id,
            plugin_name,
            plugin_version,
            seed,
            worker_count,
            request_count,
            placed_count,
            fallback_count,
            fuel_budget,
            fuel_consumed,
            copy_latency_ns,
            plugin_latency_ns,
            validate_latency_ns,
            total_latency_ns,
            batch_fallback_reason,
            requests,
        })
    }
}

fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], TraceDecodeError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(TraceDecodeError::Truncated)?;
        if end > self.bytes.len() {
            return Err(TraceDecodeError::Truncated);
        }
        let s = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_exact<const N: usize>(&mut self) -> Result<[u8; N], TraceDecodeError> {
        let s = self.read_slice(N)?;
        Ok(s.try_into().unwrap())
    }

    fn read_u8(&mut self) -> Result<u8, TraceDecodeError> {
        Ok(self.read_exact::<1>()?[0])
    }

    fn read_u32(&mut self) -> Result<u32, TraceDecodeError> {
        Ok(u32::from_le_bytes(self.read_exact::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, TraceDecodeError> {
        Ok(u64::from_le_bytes(self.read_exact::<8>()?))
    }

    fn read_i64(&mut self) -> Result<i64, TraceDecodeError> {
        Ok(i64::from_le_bytes(self.read_exact::<8>()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_trace_binary_and_json_roundtrip() {
        let mut rej = StageRejectionCounts::default();
        rej.record(FilterReject::OnDemandTierExcludesReclaimable);
        rej.record(FilterReject::InsufficientCapacity);
        for reject in [
            FilterReject::VividUnavailable,
            FilterReject::VividLazyMemoryUnavailable,
        ] {
            assert_eq!(FilterReject::from_code(reject.code()), Some(reject));
            rej.record(reject);
        }
        rej.record(FilterReject::VividLazyMemoryUnavailable);
        let trace = BatchDecisionTrace {
            schema_version: DECISION_TRACE_SCHEMA_VERSION,
            batch_id: 99,
            plugin_name: "pack".to_owned(),
            plugin_version: 2,
            seed: 12345,
            worker_count: 10,
            request_count: 1,
            placed_count: 1,
            fallback_count: 0,
            fuel_budget: 50_000_000,
            fuel_consumed: 4_200,
            copy_latency_ns: 1_500,
            plugin_latency_ns: 3_100,
            validate_latency_ns: 400,
            total_latency_ns: 5_000,
            batch_fallback_reason: FallbackReason::None,
            requests: vec![RequestDecisionTrace {
                request_index: 0,
                job_id: JobId::new(1, 7),
                candidates_evaluated: 10,
                stage_rejections: rej,
                chosen_worker_id: Some(42),
                affinity_tier: AffinityTier::Vpc,
                score: 987_654,
                fallback_reason: FallbackReason::None,
            }],
        };

        let bin = trace.encode();
        let decoded = BatchDecisionTrace::decode(&bin).expect("decode trace");
        assert_eq!(decoded, trace);

        let json = trace.to_json();
        assert!(json.contains("\"plugin_name\":\"pack\""));
        assert!(json.contains("\"job_id\":\"job-000g000000000007\""));
        assert_eq!(
            "job-000g000000000007".parse::<JobId>().ok(),
            Some(JobId::new(1, 7))
        );
        assert!(json.contains("\"fuel_consumed\":4200"));
        assert!(json.contains("\"affinity_tier\":\"vpc\""));
        assert!(json.contains("\"job_tier\":1"));
        assert!(json.contains("\"vivid\":1"));
        assert!(json.contains("\"vivid_lazy_memory\":2"));
        assert!(json.contains("\"chosen_worker_id\":\"worker-000000000001a\""));

        // Trailing bytes rejected.
        let mut with_trailing = bin.clone();
        with_trailing.extend_from_slice(&[0xAA, 0xBB]);
        assert_eq!(
            BatchDecisionTrace::decode(&with_trailing),
            Err(TraceDecodeError::TrailingBytes(2))
        );

        // Invalid AffinityTier discriminant (>= 5) rejected.
        // In the single request record, affinity_tier sits 11 bytes before the end:
        // affinity_tier (1 B) + score (8 B) + fallback (2 B) = 11 bytes.
        let aff_pos = bin.len() - 11;
        let mut bad_aff = bin;
        bad_aff[aff_pos] = 5;
        assert_eq!(
            BatchDecisionTrace::decode(&bad_aff),
            Err(TraceDecodeError::InvalidDiscriminant("affinity_tier", 5))
        );
    }
}
