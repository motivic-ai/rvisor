//! Opaque cursor/watermark tokens and in-memory pagination for `GET /v1/frontend/sandboxes`.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use rvisor_infra_log::JobState;
use rvisor_infra_log::rpc::JobSummary;
use rvisor_infra_svid::base64url::{self, Base64UrlError};
use rvisor_protocol::{JobId, ShardId, TenantId};

use crate::http::MAX_REQUEST_LINE_BYTES;
use crate::tenancy::AuthIdentity;

/// Default page size when `cursor` or `after` is provided without `limit`.
pub(crate) const DEFAULT_PAGE_LIMIT: usize = 100;
/// Maximum page size; larger `limit` values are clamped to this bound.
pub(crate) const MAX_PAGE_LIMIT: usize = 500;
/// Maximum number of active shards a pagination token can represent.
pub(crate) const MAX_SHARD_ENTRIES: usize = 512;

const TOKEN_VERSION: u8 = 1;
const KIND_WATERMARK: u8 = 0;
const KIND_BACKWARD: u8 = 1;
const SCOPE_ALL: u8 = 0;
const SCOPE_TENANT: u8 = 1;

const STATE_NONE: u8 = 0;
const STATE_PENDING: u8 = 1;
const STATE_PLACED: u8 = 2;
const STATE_RUNNING: u8 = 3;
const STATE_EXITED: u8 = 4;

const FIXED_PREFIX_LEN: usize = 4;
const TENANT_ID_LEN: usize = 8;
const POSITION_LEN: usize = 2 + 8;
const SHARD_COUNT_LEN: usize = 2;
const SHARD_ENTRY_LEN: usize = 2 + 8;
const MAX_DECODED_BYTES: usize = FIXED_PREFIX_LEN
    + TENANT_ID_LEN
    + POSITION_LEN
    + SHARD_COUNT_LEN
    + MAX_SHARD_ENTRIES * SHARD_ENTRY_LEN;
const MAX_ENCODED_TOKEN_BYTES: usize = base64url::encoded_len(MAX_DECODED_BYTES);
const REQUEST_LINE_HEADROOM_BYTES: usize = 512;

const _: () =
    assert!(MAX_ENCODED_TOKEN_BYTES + REQUEST_LINE_HEADROOM_BYTES < MAX_REQUEST_LINE_BYTES);

const TOO_MANY_SHARDS_ERR: &str =
    "visible jobs span more than 512 shards; cursor pagination is unavailable";

/// Caller visibility scope bound into a pagination token.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum CursorScope {
    All,
    Tenant(TenantId),
}

impl From<AuthIdentity> for CursorScope {
    fn from(auth: AuthIdentity) -> Self {
        match auth {
            AuthIdentity::Tenant(tid) => Self::Tenant(tid),
            AuthIdentity::Admin | AuthIdentity::Unauthenticated => Self::All,
        }
    }
}

/// Decoded pagination token (either a backward-walk cursor or a forward watermark).
///
/// Binary layout (little-endian), encoded as RFC 4648 URL-safe base64 without padding:
/// - `version: u8` (`1`)
/// - `kind: u8` (`0 = watermark`, `1 = backward cursor`)
/// - `state_filter: u8` (`0 = none`, `1 = pending`, `2 = placed`, `3 = running`, `4 = exited`)
/// - `scope_kind: u8` (`0 = all`, `1 = tenant`)
/// - `tenant_id: u64` (present iff `scope_kind == 1`)
/// - `position: (shard: u16, sequence: u64)` (present iff `kind == 1`)
/// - `shard_count: u16` (`<= MAX_SHARD_ENTRIES` = 512, bounded so the largest encoded token
///   plus path and query parameters always fits inside `MAX_REQUEST_LINE_BYTES`; requests whose
///   visible jobs span more shards fail with `503 cursor_unavailable`)
/// - `watermark: [(shard: u16, max_sequence: u64); shard_count]` (strictly ascending by `shard`)
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CursorToken {
    pub(crate) scope: CursorScope,
    pub(crate) state_filter: Option<JobState>,
    pub(crate) position: Option<JobId>,
    pub(crate) watermark: Vec<(ShardId, u64)>,
}

impl CursorToken {
    /// Encode this token to an opaque URL-safe base64 string without padding.
    pub(crate) fn encode(&self) -> Result<String, &'static str> {
        if self.watermark.len() > MAX_SHARD_ENTRIES {
            return Err(TOO_MANY_SHARDS_ERR);
        }
        let mut cap = FIXED_PREFIX_LEN + SHARD_COUNT_LEN + self.watermark.len() * SHARD_ENTRY_LEN;
        if matches!(self.scope, CursorScope::Tenant(_)) {
            cap += TENANT_ID_LEN;
        }
        if self.position.is_some() {
            cap += POSITION_LEN;
        }
        let mut buf = Vec::with_capacity(cap);
        buf.push(TOKEN_VERSION);
        buf.push(if self.position.is_some() {
            KIND_BACKWARD
        } else {
            KIND_WATERMARK
        });
        buf.push(encode_state_filter(self.state_filter));
        match self.scope {
            CursorScope::All => buf.push(SCOPE_ALL),
            CursorScope::Tenant(tid) => {
                buf.push(SCOPE_TENANT);
                buf.extend_from_slice(&tid.to_le_bytes());
            }
        }
        if let Some(pos) = self.position {
            buf.extend_from_slice(&pos.shard.to_le_bytes());
            buf.extend_from_slice(&pos.sequence.to_le_bytes());
        }
        let shard_count = self.watermark.len() as u16;
        buf.extend_from_slice(&shard_count.to_le_bytes());
        for &(shard, seq) in &self.watermark {
            buf.extend_from_slice(&shard.to_le_bytes());
            buf.extend_from_slice(&seq.to_le_bytes());
        }
        Ok(base64url::encode(&buf))
    }

    /// Strictly decode a token, rejecting invalid base64, unsupported versions,
    /// truncation, trailing bytes, oversized shard counts, or unsorted shard entries.
    pub(crate) fn decode(raw: &str) -> Result<Self, &'static str> {
        let bytes = base64url::decode_bounded(raw, MAX_DECODED_BYTES).map_err(map_base64_err)?;
        if bytes.len() < FIXED_PREFIX_LEN {
            return Err("cursor is truncated");
        }
        if bytes[0] != TOKEN_VERSION {
            return Err("unsupported cursor version");
        }
        let has_position = match bytes[1] {
            KIND_WATERMARK => false,
            KIND_BACKWARD => true,
            _ => return Err("invalid cursor kind"),
        };
        let state_filter = decode_state_filter(bytes[2])?;
        let mut off = FIXED_PREFIX_LEN;

        let scope = match bytes[3] {
            SCOPE_ALL => CursorScope::All,
            SCOPE_TENANT => CursorScope::Tenant(u64::from_le_bytes(read_bytes(&bytes, &mut off)?)),
            _ => return Err("invalid cursor scope"),
        };

        let position = if has_position {
            let shard = u16::from_le_bytes(read_bytes(&bytes, &mut off)?);
            let sequence = u64::from_le_bytes(read_bytes(&bytes, &mut off)?);
            Some(JobId::new(shard, sequence))
        } else {
            None
        };

        let shard_count = usize::from(u16::from_le_bytes(read_bytes(&bytes, &mut off)?));
        if shard_count > MAX_SHARD_ENTRIES {
            return Err("cursor has too many shard entries");
        }
        let expected_remaining = shard_count * SHARD_ENTRY_LEN;
        let actual_remaining = bytes.len() - off;
        if actual_remaining < expected_remaining {
            return Err("cursor is truncated");
        }
        if actual_remaining > expected_remaining {
            return Err("cursor has trailing bytes");
        }

        let mut watermark = Vec::with_capacity(shard_count);
        let mut prev_shard: Option<ShardId> = None;
        for _ in 0..shard_count {
            let shard = u16::from_le_bytes(read_bytes(&bytes, &mut off)?);
            let seq = u64::from_le_bytes(read_bytes(&bytes, &mut off)?);
            if let Some(prev) = prev_shard
                && shard <= prev
            {
                return Err("cursor watermark shards are not ordered");
            }
            prev_shard = Some(shard);
            watermark.push((shard, seq));
        }

        Ok(Self {
            scope,
            state_filter,
            position,
            watermark,
        })
    }

    /// Decode and validate a backward-walk `cursor` token against the caller's scope and filter.
    pub(crate) fn decode_backward(
        raw: &str,
        scope: CursorScope,
        state_filter: Option<JobState>,
    ) -> Result<Self, &'static str> {
        let tok = Self::decode(raw)?;
        if tok.position.is_none() {
            return Err("expected backward cursor token");
        }
        tok.validate_context(scope, state_filter)?;
        Ok(tok)
    }

    /// Decode and validate a forward-read `after` watermark token against the caller's scope and filter.
    pub(crate) fn decode_watermark(
        raw: &str,
        scope: CursorScope,
        state_filter: Option<JobState>,
    ) -> Result<Self, &'static str> {
        let tok = Self::decode(raw)?;
        if tok.position.is_some() {
            return Err("expected watermark token");
        }
        tok.validate_context(scope, state_filter)?;
        Ok(tok)
    }

    fn validate_context(
        &self,
        scope: CursorScope,
        state_filter: Option<JobState>,
    ) -> Result<(), &'static str> {
        if self.scope != scope {
            return Err("cursor scope does not match caller");
        }
        if self.state_filter != state_filter {
            return Err("cursor state filter does not match request");
        }
        Ok(())
    }
}

/// Requested pagination mode.
pub(crate) enum PageMode {
    FirstBackward,
    Backward(CursorToken),
    Forward(CursorToken),
}

/// Representation of `next_cursor` in a paginated response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum NextCursor {
    More(String),
    Done,
    Omitted,
}

/// Result of paging a caller-visible job list.
pub(crate) struct PageResult {
    pub(crate) items: Vec<JobSummary>,
    pub(crate) limit: usize,
    pub(crate) next_cursor: NextCursor,
    pub(crate) watermark: String,
}

/// Parse and clamp a `limit` query parameter (`1..=500`, larger values clamped to 500).
pub(crate) fn parse_limit(raw: &str) -> Result<usize, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("`limit` must be a positive integer".to_owned());
    }
    match raw.parse::<u64>() {
        Ok(0) => Err("`limit` must be at least 1".to_owned()),
        Ok(val) => Ok(val.min(MAX_PAGE_LIMIT as u64) as usize),
        Err(_) => Ok(MAX_PAGE_LIMIT),
    }
}

/// Parse a `state` query parameter (`pending`, `placed`, `running`, `exited`).
pub(crate) fn parse_state_filter(raw: &str) -> Result<JobState, String> {
    match raw {
        "pending" => Ok(JobState::Pending),
        "placed" => Ok(JobState::Placed),
        "running" => Ok(JobState::Running),
        "exited" => Ok(JobState::Exited),
        _ => Err(format!(
            "invalid `state` `{raw}`: expected pending, placed, running, or exited"
        )),
    }
}

/// Page an already tenant-filtered list of jobs according to `mode`, `state_filter`, and `limit`.
pub(crate) fn paginate_jobs(
    mut jobs: Vec<JobSummary>,
    scope: CursorScope,
    state_filter: Option<JobState>,
    mode: PageMode,
    limit: usize,
) -> Result<PageResult, &'static str> {
    let limit = limit.clamp(1, MAX_PAGE_LIMIT);

    match mode {
        PageMode::FirstBackward => {
            let watermark = build_watermark(&jobs);
            if watermark.len() > MAX_SHARD_ENTRIES {
                return Err(TOO_MANY_SHARDS_ERR);
            }
            if let Some(st) = state_filter {
                jobs.retain(|j| j.state == st);
            }
            finish_backward_page(jobs, scope, state_filter, watermark, limit)
        }
        PageMode::Backward(tok) => {
            let last_key = order_key(tok.position.expect("backward cursor has position"));
            let watermark = tok.watermark;
            jobs.retain(|j| {
                order_key(j.job_id) < last_key
                    && watermark_contains(&watermark, j.job_id)
                    && state_filter.is_none_or(|st| j.state == st)
            });
            finish_backward_page(jobs, scope, state_filter, watermark, limit)
        }
        PageMode::Forward(tok) => {
            let watermark = tok.watermark;
            jobs.retain(|j| {
                !watermark_contains(&watermark, j.job_id)
                    && state_filter.is_none_or(|st| j.state == st)
            });
            jobs.sort_unstable_by_key(|a| order_key(a.job_id));
            jobs.truncate(limit);
            let new_watermark = advance_watermark(&watermark, &jobs);
            let watermark = CursorToken {
                scope,
                state_filter,
                position: None,
                watermark: new_watermark,
            }
            .encode()?;
            Ok(PageResult {
                items: jobs,
                limit,
                next_cursor: NextCursor::Omitted,
                watermark,
            })
        }
    }
}

fn finish_backward_page(
    mut jobs: Vec<JobSummary>,
    scope: CursorScope,
    state_filter: Option<JobState>,
    watermark: Vec<(ShardId, u64)>,
    limit: usize,
) -> Result<PageResult, &'static str> {
    jobs.sort_unstable_by_key(|a| Reverse(order_key(a.job_id)));
    let has_more = jobs.len() > limit;
    jobs.truncate(limit);
    let next_cursor = if has_more {
        let last = jobs.last().expect("limit >= 1").job_id;
        NextCursor::More(
            CursorToken {
                scope,
                state_filter,
                position: Some(last),
                watermark: watermark.clone(),
            }
            .encode()?,
        )
    } else {
        NextCursor::Done
    };
    let watermark = CursorToken {
        scope,
        state_filter,
        position: None,
        watermark,
    }
    .encode()?;
    Ok(PageResult {
        items: jobs,
        limit,
        next_cursor,
        watermark,
    })
}

#[inline]
fn order_key(id: JobId) -> (u64, ShardId) {
    (id.sequence, id.shard)
}

fn build_watermark(jobs: &[JobSummary]) -> Vec<(ShardId, u64)> {
    let mut max_by_shard: BTreeMap<ShardId, u64> = BTreeMap::new();
    for job in jobs {
        max_by_shard
            .entry(job.job_id.shard)
            .and_modify(|seq| *seq = (*seq).max(job.job_id.sequence))
            .or_insert(job.job_id.sequence);
    }
    max_by_shard.into_iter().collect()
}

fn advance_watermark(watermark: &[(ShardId, u64)], returned: &[JobSummary]) -> Vec<(ShardId, u64)> {
    if returned.is_empty() {
        return watermark.to_vec();
    }
    let mut map: BTreeMap<ShardId, u64> = watermark.iter().copied().collect();
    for job in returned {
        map.entry(job.job_id.shard)
            .and_modify(|seq| *seq = (*seq).max(job.job_id.sequence))
            .or_insert(job.job_id.sequence);
    }
    map.into_iter().collect()
}

fn watermark_contains(watermark: &[(ShardId, u64)], id: JobId) -> bool {
    watermark
        .binary_search_by_key(&id.shard, |&(s, _)| s)
        .ok()
        .is_some_and(|idx| id.sequence <= watermark[idx].1)
}

const fn encode_state_filter(state: Option<JobState>) -> u8 {
    match state {
        None => STATE_NONE,
        Some(JobState::Pending) => STATE_PENDING,
        Some(JobState::Placed) => STATE_PLACED,
        Some(JobState::Running) => STATE_RUNNING,
        Some(JobState::Exited) => STATE_EXITED,
    }
}

fn decode_state_filter(b: u8) -> Result<Option<JobState>, &'static str> {
    match b {
        STATE_NONE => Ok(None),
        STATE_PENDING => Ok(Some(JobState::Pending)),
        STATE_PLACED => Ok(Some(JobState::Placed)),
        STATE_RUNNING => Ok(Some(JobState::Running)),
        STATE_EXITED => Ok(Some(JobState::Exited)),
        _ => Err("invalid cursor state filter"),
    }
}

fn read_bytes<const N: usize>(bytes: &[u8], off: &mut usize) -> Result<[u8; N], &'static str> {
    let end = off
        .checked_add(N)
        .filter(|&e| e <= bytes.len())
        .ok_or("cursor is truncated")?;
    let arr: [u8; N] = bytes[*off..end].try_into().expect("slice length is N");
    *off = end;
    Ok(arr)
}

fn map_base64_err(err: Base64UrlError) -> &'static str {
    match err {
        Base64UrlError::InvalidLength => "invalid base64url length",
        Base64UrlError::TooLarge => "cursor exceeds maximum allowed size",
        Base64UrlError::InvalidByte(_) => "invalid base64url character",
        Base64UrlError::NonCanonicalTrailingBits => "non-canonical base64url trailing bits",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use rvisor_protocol::{Attempt, JobRuntime, PlacementEpoch};

    use super::*;

    fn mk_job(shard: ShardId, seq: u64, tenant_id: TenantId, state: JobState) -> JobSummary {
        JobSummary {
            job_id: JobId::new(shard, seq),
            tenant_id,
            runtime: JobRuntime::Rvisor,
            tier: rvisor_protocol::JobTier::OnDemand,
            preemption_outcome: rvisor_protocol::PreemptionOutcome::Move,
            cpu_millis: 1000,
            memory_mib: 512,
            state,
            worker_id: 0,
            attempt: Attempt(0),
            epoch: PlacementEpoch(0),
            control_endpoint: String::new(),
            exit_code: None,
            exit_reason: None,
        }
    }

    struct XorShift64(u64);

    impl XorShift64 {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn next_range(&mut self, upper: usize) -> usize {
            (self.next() as usize) % upper
        }
    }

    #[test]
    fn token_round_trip() {
        let cases = [
            CursorToken {
                scope: CursorScope::All,
                state_filter: None,
                position: None,
                watermark: vec![],
            },
            CursorToken {
                scope: CursorScope::All,
                state_filter: Some(JobState::Running),
                position: Some(JobId::new(2, 42)),
                watermark: vec![(0, 10), (1, 99), (2, 100)],
            },
            CursorToken {
                scope: CursorScope::Tenant(777),
                state_filter: Some(JobState::Pending),
                position: None,
                watermark: vec![(0, 1), (5, u64::MAX)],
            },
            CursorToken {
                scope: CursorScope::Tenant(1),
                state_filter: Some(JobState::Placed),
                position: Some(JobId::new(0, 1)),
                watermark: vec![(0, 5)],
            },
            CursorToken {
                scope: CursorScope::Tenant(u64::MAX),
                state_filter: Some(JobState::Exited),
                position: Some(JobId::new(u16::MAX, 123_456)),
                watermark: vec![(0, 1), (u16::MAX, 123_456)],
            },
        ];

        for tok in &cases {
            let encoded = tok.encode().expect("encode");
            assert!(!encoded.contains('='));
            assert!(!encoded.contains('+'));
            assert!(!encoded.contains('/'));
            let decoded = CursorToken::decode(&encoded).expect("round-trip decode");
            assert_eq!(&decoded, tok);
        }
    }

    #[test]
    fn max_shard_ceiling_fits_request_line_and_rejects_excess() {
        let max_watermark: Vec<(ShardId, u64)> = (0..MAX_SHARD_ENTRIES as u16)
            .map(|s| (s, u64::from(s) + 1))
            .collect();
        let max_tok = CursorToken {
            scope: CursorScope::Tenant(u64::MAX),
            state_filter: Some(JobState::Running),
            position: Some(JobId::new(u16::MAX, u64::MAX)),
            watermark: max_watermark.clone(),
        };
        let encoded = max_tok.encode().expect("512-shard token encodes");
        assert_eq!(encoded.len(), MAX_ENCODED_TOKEN_BYTES);
        assert!(encoded.len() + REQUEST_LINE_HEADROOM_BYTES < MAX_REQUEST_LINE_BYTES);
        assert_eq!(CursorToken::decode(&encoded).unwrap(), max_tok);

        // 513 shards refused on encode and in paginate_jobs (FirstBackward and Forward).
        let mut over_watermark = max_watermark;
        over_watermark.push((MAX_SHARD_ENTRIES as u16, 1));
        let over_tok = CursorToken {
            scope: CursorScope::All,
            state_filter: None,
            position: None,
            watermark: over_watermark,
        };
        assert!(over_tok.encode().is_err());

        let jobs_512: Vec<JobSummary> = (0..MAX_SHARD_ENTRIES as u16)
            .map(|s| mk_job(s, 1, 1, JobState::Running))
            .collect();
        let page_512 = paginate_jobs(
            jobs_512.clone(),
            CursorScope::All,
            None,
            PageMode::FirstBackward,
            10,
        )
        .expect("512 shards paginate");
        let wm_512 =
            CursorToken::decode_watermark(&page_512.watermark, CursorScope::All, None).unwrap();

        let mut jobs_513 = jobs_512;
        jobs_513.push(mk_job(MAX_SHARD_ENTRIES as u16, 1, 1, JobState::Running));
        assert!(
            paginate_jobs(
                jobs_513.clone(),
                CursorScope::All,
                None,
                PageMode::FirstBackward,
                10,
            )
            .is_err()
        );
        assert!(
            paginate_jobs(
                jobs_513,
                CursorScope::All,
                None,
                PageMode::Forward(wm_512),
                10,
            )
            .is_err()
        );
    }

    #[test]
    fn parse_limit_clamps_overflow_and_rejects_invalid() {
        assert_eq!(parse_limit("1"), Ok(1));
        assert_eq!(parse_limit("500"), Ok(MAX_PAGE_LIMIT));
        assert_eq!(parse_limit("501"), Ok(MAX_PAGE_LIMIT));
        // Numbers above u64::MAX clamp cleanly without panicking.
        assert_eq!(parse_limit("18446744073709551616"), Ok(MAX_PAGE_LIMIT));
        assert_eq!(parse_limit(&"9".repeat(100)), Ok(MAX_PAGE_LIMIT));

        for bad in ["", "0", "00000000000000000000000000", "-1", "12a", " 5"] {
            assert!(parse_limit(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn strict_decode_rejections() {
        // Empty and length mod 4 == 1
        assert!(CursorToken::decode("").is_err());
        assert!(CursorToken::decode("A").is_err());
        assert!(CursorToken::decode("AAAAA").is_err());

        // Minimal admin watermark token (0 shards): [1, 0, 0, 0, 0, 0]
        let valid_raw = vec![TOKEN_VERSION, KIND_WATERMARK, STATE_NONE, SCOPE_ALL, 0, 0];
        let valid_enc = base64url::encode(&valid_raw);
        assert!(CursorToken::decode(&valid_enc).is_ok());

        // Wrong version
        for bad_ver in [0u8, 2, 255] {
            let mut raw = valid_raw.clone();
            raw[0] = bad_ver;
            assert!(CursorToken::decode(&base64url::encode(&raw)).is_err());
        }

        // Invalid kind, state_filter, scope_kind
        for (idx, bad) in [(1, 2u8), (2, 5u8), (3, 2u8)] {
            let mut raw = valid_raw.clone();
            raw[idx] = bad;
            assert!(CursorToken::decode(&base64url::encode(&raw)).is_err());
        }

        // Truncation at every byte length shorter than valid_raw
        for len in 0..valid_raw.len() {
            assert!(
                CursorToken::decode(&base64url::encode(&valid_raw[..len])).is_err(),
                "expected truncation failure at len={len}"
            );
        }

        // Truncated tenant_id / position / shard entries
        let mut trunc_tenant = vec![TOKEN_VERSION, KIND_WATERMARK, STATE_NONE, SCOPE_TENANT];
        trunc_tenant.extend_from_slice(&[1, 2, 3, 4]);
        assert!(CursorToken::decode(&base64url::encode(&trunc_tenant)).is_err());

        let mut trunc_pos = vec![TOKEN_VERSION, KIND_BACKWARD, STATE_NONE, SCOPE_ALL];
        trunc_pos.extend_from_slice(&[0; 9]);
        assert!(CursorToken::decode(&base64url::encode(&trunc_pos)).is_err());

        let mut trunc_entries = vec![TOKEN_VERSION, KIND_WATERMARK, STATE_NONE, SCOPE_ALL];
        trunc_entries.extend_from_slice(&2u16.to_le_bytes());
        trunc_entries.extend_from_slice(&[0; 10]); // only 1 entry instead of 2
        assert!(CursorToken::decode(&base64url::encode(&trunc_entries)).is_err());

        // Trailing bytes
        let mut trailing = valid_raw.clone();
        trailing.push(0);
        assert!(CursorToken::decode(&base64url::encode(&trailing)).is_err());

        // More shard entries than MAX_SHARD_ENTRIES (513)
        let mut too_many_shards = vec![TOKEN_VERSION, KIND_WATERMARK, STATE_NONE, SCOPE_ALL];
        too_many_shards.extend_from_slice(&((MAX_SHARD_ENTRIES + 1) as u16).to_le_bytes());
        assert!(CursorToken::decode(&base64url::encode(&too_many_shards)).is_err());

        // Unsorted / duplicate shard entries
        let mut dup_shards = vec![TOKEN_VERSION, KIND_WATERMARK, STATE_NONE, SCOPE_ALL];
        dup_shards.extend_from_slice(&2u16.to_le_bytes());
        dup_shards.extend_from_slice(&1u16.to_le_bytes());
        dup_shards.extend_from_slice(&10u64.to_le_bytes());
        dup_shards.extend_from_slice(&1u16.to_le_bytes());
        dup_shards.extend_from_slice(&20u64.to_le_bytes());
        assert!(CursorToken::decode(&base64url::encode(&dup_shards)).is_err());

        let mut unsorted_shards = vec![TOKEN_VERSION, KIND_WATERMARK, STATE_NONE, SCOPE_ALL];
        unsorted_shards.extend_from_slice(&2u16.to_le_bytes());
        unsorted_shards.extend_from_slice(&2u16.to_le_bytes());
        unsorted_shards.extend_from_slice(&10u64.to_le_bytes());
        unsorted_shards.extend_from_slice(&1u16.to_le_bytes());
        unsorted_shards.extend_from_slice(&20u64.to_le_bytes());
        assert!(CursorToken::decode(&base64url::encode(&unsorted_shards)).is_err());

        // Non-canonical base64url rejected via shared codec
        assert!(CursorToken::decode(&format!("{valid_enc}=")).is_err());

        // Oversized input rejected before allocation
        let oversized = "A".repeat((MAX_DECODED_BYTES / 3 + 2) * 4);
        assert!(CursorToken::decode(&oversized).is_err());

        // Wrong token kind, scope mismatch, state filter mismatch
        let bw_tok = CursorToken {
            scope: CursorScope::Tenant(7),
            state_filter: Some(JobState::Running),
            position: Some(JobId::new(0, 3)),
            watermark: vec![(0, 5)],
        }
        .encode()
        .unwrap();
        let wm_tok = CursorToken {
            scope: CursorScope::Tenant(7),
            state_filter: Some(JobState::Running),
            position: None,
            watermark: vec![(0, 5)],
        }
        .encode()
        .unwrap();

        assert!(
            CursorToken::decode_watermark(&bw_tok, CursorScope::Tenant(7), Some(JobState::Running))
                .is_err()
        );
        assert!(
            CursorToken::decode_backward(&wm_tok, CursorScope::Tenant(7), Some(JobState::Running))
                .is_err()
        );
        assert!(
            CursorToken::decode_backward(&bw_tok, CursorScope::Tenant(8), Some(JobState::Running))
                .is_err()
        );
        assert!(
            CursorToken::decode_backward(&bw_tok, CursorScope::All, Some(JobState::Running))
                .is_err()
        );
        assert!(CursorToken::decode_backward(&bw_tok, CursorScope::Tenant(7), None).is_err());
        assert!(
            CursorToken::decode_backward(&bw_tok, CursorScope::Tenant(7), Some(JobState::Exited))
                .is_err()
        );
    }

    #[test]
    fn property_backward_walk_and_forward_reads_across_three_shards() {
        let mut rng = XorShift64(0x9e37_79b9_7f4a_7c15);
        let page_sizes = [1usize, 2, 3, 5, 7, 13, 32, 100];

        for &page_size in &page_sizes {
            // Seed an initial job set across 3 shards (shards 0, 1, 2); shard 3 starts empty.
            let mut next_seq = [1u64; 4];
            let mut live: BTreeMap<JobId, JobSummary> = BTreeMap::new();
            for _ in 0..45 {
                let shard = rng.next_range(3) as u16;
                let seq = next_seq[shard as usize];
                next_seq[shard as usize] += 1;
                let job = mk_job(shard, seq, 1, JobState::Running);
                live.insert(job.job_id, job);
            }

            let at_watermark: BTreeSet<JobId> = live.keys().copied().collect();
            let mut removed: BTreeSet<JobId> = BTreeSet::new();
            let mut created_after: BTreeSet<JobId> = BTreeSet::new();

            // Page 1: establishes watermark.
            let first = paginate_jobs(
                live.values().cloned().collect(),
                CursorScope::All,
                None,
                PageMode::FirstBackward,
                page_size,
            )
            .unwrap();
            let walk_watermark = first.watermark.clone();
            let mut walked: Vec<JobId> = Vec::new();
            let mut walked_set: BTreeSet<JobId> = BTreeSet::new();

            let mut page = first;
            loop {
                assert_eq!(page.watermark, walk_watermark);
                assert!(page.items.len() <= page_size);
                for item in &page.items {
                    assert!(
                        !created_after.contains(&item.job_id),
                        "job created after watermark leaked into walk: {:?}",
                        item.job_id
                    );
                    assert!(
                        walked_set.insert(item.job_id),
                        "duplicate job in backward walk: {:?}",
                        item.job_id
                    );
                    if let Some(&prev) = walked.last() {
                        assert!(
                            order_key(item.job_id) < order_key(prev),
                            "walk order not strictly descending: {:?} after {:?}",
                            item.job_id,
                            prev
                        );
                    }
                    walked.push(item.job_id);
                }

                let next_tok_str = match page.next_cursor {
                    NextCursor::More(tok) => tok,
                    NextCursor::Done => break,
                    NextCursor::Omitted => panic!("backward walk must not omit next_cursor"),
                };

                // Mutate between pages: insert new jobs (including shard 3 which had none at watermark)
                // and remove some old jobs (including occasionally the exact cursor item).
                for _ in 0..3 {
                    let shard = rng.next_range(4) as u16;
                    let seq = next_seq[shard as usize];
                    next_seq[shard as usize] += 1;
                    let job = mk_job(shard, seq, 1, JobState::Pending);
                    live.insert(job.job_id, job);
                    created_after.insert(JobId::new(shard, seq));
                }
                if !live.is_empty() {
                    let keys: Vec<JobId> = live.keys().copied().collect();
                    let victim = if rng.next_range(3) == 0 && !walked.is_empty() {
                        *walked.last().unwrap()
                    } else {
                        keys[rng.next_range(keys.len())]
                    };
                    if live.remove(&victim).is_some() {
                        removed.insert(victim);
                    }
                }

                let decoded = CursorToken::decode_backward(&next_tok_str, CursorScope::All, None)
                    .expect("decode next_cursor");
                page = paginate_jobs(
                    live.values().cloned().collect(),
                    CursorScope::All,
                    None,
                    PageMode::Backward(decoded),
                    page_size,
                )
                .unwrap();
            }

            // Every job present at the watermark and never removed appears exactly once.
            for &id in &at_watermark {
                if !removed.contains(&id) {
                    assert!(
                        walked_set.contains(&id),
                        "surviving watermark job missing from walk (page_size={page_size}): {id:?}"
                    );
                }
            }
            // Nothing created after the watermark appeared.
            for &id in &created_after {
                assert!(!walked_set.contains(&id));
            }

            // Forward reads from the walk's watermark return every surviving later job
            // exactly once, oldest first.
            let mut cur_wm = walk_watermark;
            let mut forward_seen: Vec<JobId> = Vec::new();
            let mut forward_set: BTreeSet<JobId> = BTreeSet::new();
            loop {
                let decoded_wm =
                    CursorToken::decode_watermark(&cur_wm, CursorScope::All, None).unwrap();
                let fwd = paginate_jobs(
                    live.values().cloned().collect(),
                    CursorScope::All,
                    None,
                    PageMode::Forward(decoded_wm),
                    page_size,
                )
                .unwrap();
                assert_eq!(fwd.next_cursor, NextCursor::Omitted);
                assert!(fwd.items.len() <= page_size);
                if fwd.items.is_empty() {
                    assert_eq!(
                        fwd.watermark, cur_wm,
                        "empty forward read must leave watermark unchanged"
                    );
                    break;
                }
                for item in &fwd.items {
                    assert!(
                        forward_set.insert(item.job_id),
                        "duplicate job in forward read: {:?}",
                        item.job_id
                    );
                    if let Some(&prev) = forward_seen.last() {
                        assert!(
                            order_key(item.job_id) > order_key(prev),
                            "forward order not strictly ascending: {:?} after {:?}",
                            item.job_id,
                            prev
                        );
                    }
                    forward_seen.push(item.job_id);
                }
                cur_wm = fwd.watermark;
            }

            let expected_forward: BTreeSet<JobId> =
                created_after.difference(&removed).copied().collect();
            assert_eq!(
                forward_set, expected_forward,
                "forward read set mismatch for page_size={page_size}"
            );

            // Union of surviving walked jobs and forward reads equals the full live set,
            // and walk and forward sets are disjoint.
            assert!(walked_set.is_disjoint(&forward_set));
            let walked_surviving: BTreeSet<JobId> =
                walked_set.difference(&removed).copied().collect();
            let union: BTreeSet<JobId> = walked_surviving.union(&forward_set).copied().collect();
            let full_live: BTreeSet<JobId> = live.keys().copied().collect();
            assert_eq!(union, full_live);
        }
    }

    #[test]
    fn skewed_shards_forward_churn_no_skip_no_repeat_exact_union() {
        let seeds = [
            0x1234_5678_9abc_def1u64,
            0x9e37_79b9_7f4a_7c15,
            0xdead_beef_cafe_babe,
            0x0fed_cba9_8765_4321,
            0x55aa_55aa_33cc_33cc,
            0x7777_1111_9999_3333,
        ];
        let limits = [1usize, 2, 3, 5];

        for &seed in &seeds {
            let mut rng = XorShift64(seed);
            for &limit in &limits {
                // Shard 0 far ahead (seq 1000..), shard 1 low (seq 1..=2), shard 2 empty at watermark.
                let mut next_seq = [1000u64, 1, 1];
                let mut live: BTreeMap<JobId, JobSummary> = BTreeMap::new();
                for _ in 0..8 {
                    let seq = next_seq[0];
                    next_seq[0] += 1;
                    let job = mk_job(0, seq, 1, JobState::Running);
                    live.insert(job.job_id, job);
                }
                for _ in 0..2 {
                    let seq = next_seq[1];
                    next_seq[1] += 1;
                    let job = mk_job(1, seq, 1, JobState::Running);
                    live.insert(job.job_id, job);
                }

                let at_watermark: BTreeSet<JobId> = live.keys().copied().collect();
                let mut created_after: BTreeSet<JobId> = BTreeSet::new();
                let mut removed: BTreeSet<JobId> = BTreeSet::new();

                // Complete backward walk first to establish the watermark.
                let first = paginate_jobs(
                    live.values().cloned().collect(),
                    CursorScope::All,
                    None,
                    PageMode::FirstBackward,
                    limit,
                )
                .unwrap();
                let walk_wm = first.watermark.clone();

                // Burst shard 0 well past `limit` right after the watermark is established.
                let shard0_burst_start = next_seq[0];
                for _ in 0..(limit * 3 + 2) {
                    let seq = next_seq[0];
                    next_seq[0] += 1;
                    let job = mk_job(0, seq, 1, JobState::Pending);
                    let id = job.job_id;
                    live.insert(id, job);
                    created_after.insert(id);
                }

                let mut walked_set: BTreeSet<JobId> = BTreeSet::new();
                let mut page = first;
                loop {
                    assert_eq!(page.watermark, walk_wm);
                    for item in &page.items {
                        assert!(!created_after.contains(&item.job_id));
                        assert!(walked_set.insert(item.job_id));
                    }
                    let next_tok = match page.next_cursor {
                        NextCursor::More(t) => t,
                        NextCursor::Done => break,
                        NextCursor::Omitted => panic!("backward walk must include next_cursor"),
                    };
                    let decoded =
                        CursorToken::decode_backward(&next_tok, CursorScope::All, None).unwrap();
                    page = paginate_jobs(
                        live.values().cloned().collect(),
                        CursorScope::All,
                        None,
                        PageMode::Backward(decoded),
                        limit,
                    )
                    .unwrap();
                }
                assert_eq!(walked_set, at_watermark);

                // Forward reads with concurrent churn between reads: shard 0 advances first
                // past `shard0_burst_start`, then smaller-sequence jobs arrive on shards 1 & 2
                // and some live jobs are removed between forward reads.
                let mut cur_wm = walk_wm;
                let mut forward_set: BTreeSet<JobId> = BTreeSet::new();
                let mut saw_high_shard0 = false;
                let mut saw_lagging_after_high = false;
                let mut churn_rounds_left = 6usize;

                loop {
                    let decoded_wm =
                        CursorToken::decode_watermark(&cur_wm, CursorScope::All, None).unwrap();
                    let fwd = paginate_jobs(
                        live.values().cloned().collect(),
                        CursorScope::All,
                        None,
                        PageMode::Forward(decoded_wm),
                        limit,
                    )
                    .unwrap();
                    assert_eq!(fwd.next_cursor, NextCursor::Omitted);
                    assert!(fwd.items.len() <= limit);
                    for w in fwd.items.windows(2) {
                        assert!(order_key(w[0].job_id) < order_key(w[1].job_id));
                    }
                    for item in &fwd.items {
                        assert!(
                            created_after.contains(&item.job_id),
                            "pre-watermark job returned in forward read: {:?}",
                            item.job_id
                        );
                        assert!(
                            forward_set.insert(item.job_id),
                            "duplicate job in forward read (seed={seed:#x}, limit={limit}): {:?}",
                            item.job_id
                        );
                        if item.job_id.shard == 0 && item.job_id.sequence >= shard0_burst_start {
                            saw_high_shard0 = true;
                        }
                        if saw_high_shard0
                            && (item.job_id.shard == 1 || item.job_id.shard == 2)
                            && item.job_id.sequence < shard0_burst_start
                        {
                            saw_lagging_after_high = true;
                        }
                    }

                    if fwd.items.is_empty() && churn_rounds_left == 0 {
                        assert_eq!(fwd.watermark, cur_wm);
                        break;
                    }
                    cur_wm = fwd.watermark;

                    if churn_rounds_left > 0 {
                        churn_rounds_left -= 1;
                        // Create smaller-sequence jobs on lagging shards 1 and 2, plus occasional shard 0.
                        for shard in [1u16, 2u16] {
                            let count = 1 + rng.next_range(2);
                            for _ in 0..count {
                                let seq = next_seq[shard as usize];
                                next_seq[shard as usize] += 1;
                                let job = mk_job(shard, seq, 1, JobState::Pending);
                                let id = job.job_id;
                                live.insert(id, job);
                                created_after.insert(id);
                            }
                        }
                        if rng.next_range(2) == 0 {
                            let seq = next_seq[0];
                            next_seq[0] += 1;
                            let job = mk_job(0, seq, 1, JobState::Pending);
                            let id = job.job_id;
                            live.insert(id, job);
                            created_after.insert(id);
                        }
                        // Remove a random live job (may be pre-watermark, already read, or unread).
                        if !live.is_empty() {
                            let keys: Vec<JobId> = live.keys().copied().collect();
                            let victim = keys[rng.next_range(keys.len())];
                            if live.remove(&victim).is_some() {
                                removed.insert(victim);
                            }
                        }
                    }
                }

                assert!(saw_high_shard0);
                assert!(
                    saw_lagging_after_high,
                    "expected small-sequence shard 1/2 job after high-sequence shard 0 read"
                );
                assert!(walked_set.is_disjoint(&forward_set));

                // No surviving post-watermark job was skipped.
                for &id in &created_after {
                    if !removed.contains(&id) {
                        assert!(
                            forward_set.contains(&id),
                            "surviving job skipped (seed={seed:#x}, limit={limit}): {id:?}"
                        );
                    }
                }

                // Exact union of surviving walked and forward jobs equals the full live set.
                let walked_surviving: BTreeSet<JobId> =
                    walked_set.difference(&removed).copied().collect();
                let forward_surviving: BTreeSet<JobId> =
                    forward_set.difference(&removed).copied().collect();
                let union: BTreeSet<JobId> = walked_surviving
                    .union(&forward_surviving)
                    .copied()
                    .collect();
                let full_live: BTreeSet<JobId> = live.keys().copied().collect();
                assert_eq!(union, full_live);
            }
        }
    }

    #[test]
    fn forward_read_union_without_deletions_equals_full_set() {
        let mut live: Vec<JobSummary> = Vec::new();
        for seq in 1..=6u64 {
            for shard in 0..3u16 {
                live.push(mk_job(shard, seq, 10, JobState::Running));
            }
        }

        // Backward walk with page size 4 while inserting newer jobs after page 1.
        let mut walked: BTreeSet<JobId> = BTreeSet::new();
        let first = paginate_jobs(
            live.clone(),
            CursorScope::Tenant(10),
            None,
            PageMode::FirstBackward,
            4,
        )
        .unwrap();
        let walk_wm = first.watermark.clone();
        let mut page = first;
        let mut extra_seq = 7u64;
        loop {
            assert_eq!(page.watermark, walk_wm);
            for item in &page.items {
                assert!(walked.insert(item.job_id));
            }
            let next_str = match page.next_cursor {
                NextCursor::More(tok) => tok,
                NextCursor::Done => break,
                NextCursor::Omitted => unreachable!(),
            };
            for shard in 0..3u16 {
                live.push(mk_job(shard, extra_seq, 10, JobState::Pending));
            }
            extra_seq += 1;
            let decoded =
                CursorToken::decode_backward(&next_str, CursorScope::Tenant(10), None).unwrap();
            page = paginate_jobs(
                live.clone(),
                CursorScope::Tenant(10),
                None,
                PageMode::Backward(decoded),
                4,
            )
            .unwrap();
        }

        // Forward reads with page size 3 until empty.
        let mut cur_wm = walk_wm;
        let mut forward: BTreeSet<JobId> = BTreeSet::new();
        loop {
            let decoded_wm =
                CursorToken::decode_watermark(&cur_wm, CursorScope::Tenant(10), None).unwrap();
            let fwd = paginate_jobs(
                live.clone(),
                CursorScope::Tenant(10),
                None,
                PageMode::Forward(decoded_wm),
                3,
            )
            .unwrap();
            if fwd.items.is_empty() {
                assert_eq!(fwd.watermark, cur_wm);
                break;
            }
            for item in &fwd.items {
                assert!(forward.insert(item.job_id));
            }
            cur_wm = fwd.watermark;
        }

        assert!(walked.is_disjoint(&forward));
        let union: BTreeSet<JobId> = walked.union(&forward).copied().collect();
        let full: BTreeSet<JobId> = live.iter().map(|j| j.job_id).collect();
        assert_eq!(union, full);
    }
}
