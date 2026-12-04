//! Opaque cursor/watermark tokens and in-memory pagination for `GET /v1/frontend/sandboxes`.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use rvisor_infra_log::JobState;
use rvisor_infra_log::rpc::JobSummary;
use rvisor_infra_svid::base64url::{self, Base64UrlError};
use rvisor_protocol::{ExitReason, JobId, ShardId, TenantId};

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
const STATE_STOPPED: u8 = 5;

/// API-level sandbox state filter (`pending`, `placed`, `running`, `exited`, `stopped`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum SandboxStateFilter {
    Pending,
    Placed,
    Running,
    Exited,
    Stopped,
}

impl SandboxStateFilter {
    pub(crate) fn matches(self, state: JobState, exit_reason: Option<ExitReason>) -> bool {
        match self {
            Self::Pending => state == JobState::Pending,
            Self::Placed => state == JobState::Placed,
            Self::Running => state == JobState::Running,
            Self::Stopped => state == JobState::Exited && exit_reason == Some(ExitReason::Moved),
            Self::Exited => state == JobState::Exited && exit_reason != Some(ExitReason::Moved),
        }
    }
}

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
    pub(crate) state_filter: Option<SandboxStateFilter>,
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
        state_filter: Option<SandboxStateFilter>,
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
        state_filter: Option<SandboxStateFilter>,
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
        state_filter: Option<SandboxStateFilter>,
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

/// Parse a `state` query parameter (`pending`, `placed`, `running`, `exited`, `stopped`).
pub(crate) fn parse_state_filter(raw: &str) -> Result<SandboxStateFilter, String> {
    match raw {
        "pending" => Ok(SandboxStateFilter::Pending),
        "placed" => Ok(SandboxStateFilter::Placed),
        "running" => Ok(SandboxStateFilter::Running),
        "exited" => Ok(SandboxStateFilter::Exited),
        "stopped" => Ok(SandboxStateFilter::Stopped),
        _ => Err(format!(
            "invalid `state` `{raw}`: expected pending, placed, running, exited, or stopped"
        )),
    }
}

/// Page an already tenant-filtered list of jobs according to `mode`, `state_filter`, and `limit`.
pub(crate) fn paginate_jobs(
    mut jobs: Vec<JobSummary>,
    scope: CursorScope,
    state_filter: Option<SandboxStateFilter>,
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
                jobs.retain(|j| st.matches(j.state, j.exit_reason));
            }
            finish_backward_page(jobs, scope, state_filter, watermark, limit)
        }
        PageMode::Backward(tok) => {
            let last_key = order_key(tok.position.expect("backward cursor has position"));
            let watermark = tok.watermark;
            jobs.retain(|j| {
                order_key(j.job_id) < last_key
                    && watermark_contains(&watermark, j.job_id)
                    && state_filter.is_none_or(|st| st.matches(j.state, j.exit_reason))
            });
            finish_backward_page(jobs, scope, state_filter, watermark, limit)
        }
        PageMode::Forward(tok) => {
            let watermark = tok.watermark;
            jobs.retain(|j| {
                !watermark_contains(&watermark, j.job_id)
                    && state_filter.is_none_or(|st| st.matches(j.state, j.exit_reason))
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
    state_filter: Option<SandboxStateFilter>,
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

const fn encode_state_filter(state: Option<SandboxStateFilter>) -> u8 {
    match state {
        None => STATE_NONE,
        Some(SandboxStateFilter::Pending) => STATE_PENDING,
        Some(SandboxStateFilter::Placed) => STATE_PLACED,
        Some(SandboxStateFilter::Running) => STATE_RUNNING,
        Some(SandboxStateFilter::Exited) => STATE_EXITED,
        Some(SandboxStateFilter::Stopped) => STATE_STOPPED,
    }
}

fn decode_state_filter(b: u8) -> Result<Option<SandboxStateFilter>, &'static str> {
    match b {
        STATE_NONE => Ok(None),
        STATE_PENDING => Ok(Some(SandboxStateFilter::Pending)),
        STATE_PLACED => Ok(Some(SandboxStateFilter::Placed)),
        STATE_RUNNING => Ok(Some(SandboxStateFilter::Running)),
        STATE_EXITED => Ok(Some(SandboxStateFilter::Exited)),
        STATE_STOPPED => Ok(Some(SandboxStateFilter::Stopped)),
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
#[path = "cursor_test.rs"]
mod tests;
