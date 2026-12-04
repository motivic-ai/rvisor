//! Versioned, bounded, little-endian binary codec for [`LeaseCommand`] and [`LeaseEngine`] snapshots.
//!
//! Zero external dependencies; guards all decoded lengths against untrusted/corrupt inputs before
//! allocating. Snapshots are emitted in canonical sorted order so equivalent state machines produce
//! byte-for-byte identical snapshots across Raft replicas.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rvisor_common::bin::{BinError, BinReader as CommonBinReader, BinWriter as CommonBinWriter};
use rvisor_protocol::{LeaderTerm, WireError};

use crate::engine::{
    ActiveHolders, ActiveLease, ExpiryEntry, LastDisposition, LeaseEngine, MultiHolders,
    ResourceEntry, ResourceState, lease_eviction_raw,
};
use crate::hash::FastMap;
use crate::types::{FencingToken, LeaseCommand, LeaseConfig, LeaseMode, MAX_KEY_LEN, RecallState};

/// 4-byte magic prefix for encoded [`LeaseCommand`] records (`"RVLC"`).
pub const COMMAND_MAGIC: [u8; 4] = *b"RVLC";

/// 4-byte magic prefix for encoded [`LeaseEngine`] snapshots (`"RVLE"`).
pub const SNAPSHOT_MAGIC: [u8; 4] = rvisor_protocol::magic::LEASE_SNAPSHOT_MAGIC;

/// Current binary codec schema version.
pub const CODEC_VERSION: u16 = 1;

/// Oldest binary codec schema version supported by this build.
pub const MIN_CODEC_VERSION: u16 = 1;

/// Hard upper bound on collection item counts decoded from snapshots.
const MAX_SNAPSHOT_ENTRIES: usize = 10_000_000;

/// Returns `true` if `version` is within `[MIN_CODEC_VERSION, CODEC_VERSION]`.
pub const fn is_supported_codec_version(version: u16) -> bool {
    version >= MIN_CODEC_VERSION && version <= CODEC_VERSION
}

// ---------------------------------------------------------------------------
// Bounded little-endian BinWriter / BinReader backed by `rvisor_common::bin`
// ---------------------------------------------------------------------------

struct BinWriter {
    inner: CommonBinWriter,
}

impl BinWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            inner: CommonBinWriter::with_capacity(cap),
        }
    }

    fn into_vec(self) -> Vec<u8> {
        self.inner.into_vec()
    }

    #[inline]
    fn put_bytes(&mut self, bytes: &[u8]) {
        self.inner.put_bytes(bytes);
    }

    #[inline]
    fn put_u8(&mut self, v: u8) {
        self.inner.put_u8(v);
    }

    #[inline]
    fn put_u16(&mut self, v: u16) {
        self.inner.put_u16(v);
    }

    #[inline]
    fn put_u32(&mut self, v: u32) {
        self.inner.put_u32(v);
    }

    #[inline]
    fn put_u64(&mut self, v: u64) {
        self.inner.put_u64(v);
    }

    #[inline]
    fn put_opt_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.put_u8(0),
            Some(x) => {
                self.put_u8(1);
                self.put_u64(x);
            }
        }
    }

    fn put_str(&mut self, field: &'static str, s: &str) -> Result<(), WireError> {
        if s.len() > MAX_KEY_LEN {
            return Err(WireError::InvalidField(field));
        }
        self.inner
            .put_str_u32(s)
            .map_err(|_| WireError::InvalidField(field))
    }

    fn put_len(&mut self, field: &'static str, len: usize) -> Result<(), WireError> {
        if len > MAX_SNAPSHOT_ENTRIES {
            return Err(WireError::InvalidField(field));
        }
        let n = u32::try_from(len).map_err(|_| WireError::InvalidField(field))?;
        self.put_u32(n);
        Ok(())
    }
}

struct BinReader<'a> {
    inner: CommonBinReader<'a>,
}

impl<'a> BinReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self {
            inner: CommonBinReader::new(buf),
        }
    }

    #[inline]
    fn map_err(&self, field: &'static str, err: BinError) -> WireError {
        match err {
            BinError::UnexpectedEof { needed, remaining } => WireError::BufferTooShort {
                expected: self.inner.position().saturating_add(needed),
                actual: self.inner.position().saturating_add(remaining),
            },
            BinError::TrailingBytes(n) => WireError::TrailingBytes(n),
            BinError::LengthExceeded { .. } | BinError::InvalidBool(_) | BinError::InvalidUtf8 => {
                WireError::InvalidField(field)
            }
        }
    }

    fn finish(self) -> Result<(), WireError> {
        self.inner.finish_exact().map_err(|err| match err {
            BinError::TrailingBytes(n) => WireError::TrailingBytes(n),
            _ => WireError::InvalidField("trailing bytes"),
        })
    }

    fn get_magic(&mut self, expected: [u8; 4]) -> Result<(), WireError> {
        let raw = self
            .inner
            .get_exact::<4>()
            .map_err(|e| self.map_err("magic", e))?;
        if raw != expected {
            return Err(WireError::InvalidMagic(raw));
        }
        Ok(())
    }

    #[inline]
    fn get_u8(&mut self) -> Result<u8, WireError> {
        self.inner.get_u8().map_err(|e| self.map_err("u8", e))
    }

    #[inline]
    fn get_u16(&mut self) -> Result<u16, WireError> {
        self.inner.get_u16().map_err(|e| self.map_err("u16", e))
    }

    #[inline]
    fn get_u32(&mut self) -> Result<u32, WireError> {
        self.inner.get_u32().map_err(|e| self.map_err("u32", e))
    }

    #[inline]
    fn get_u64(&mut self) -> Result<u64, WireError> {
        self.inner.get_u64().map_err(|e| self.map_err("u64", e))
    }

    fn get_opt_u64(&mut self, field: &'static str) -> Result<Option<u64>, WireError> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.get_u64()?)),
            other => Err(WireError::InvalidDiscriminant {
                field,
                value: u64::from(other),
            }),
        }
    }

    fn get_string(&mut self, field: &'static str) -> Result<String, WireError> {
        self.inner
            .get_str_u32(MAX_KEY_LEN)
            .map(str::to_owned)
            .map_err(|e| self.map_err(field, e))
    }

    fn get_len(&mut self, field: &'static str, min_item_bytes: usize) -> Result<usize, WireError> {
        let len = self.get_u32()? as usize;
        if len > MAX_SNAPSHOT_ENTRIES {
            return Err(WireError::InvalidField(field));
        }
        let min_bytes = len
            .checked_mul(min_item_bytes)
            .ok_or(WireError::InvalidField(field))?;
        if min_bytes > self.inner.remaining() {
            return Err(WireError::BufferTooShort {
                expected: self.inner.position().saturating_add(min_bytes),
                actual: self.inner.position().saturating_add(self.inner.remaining()),
            });
        }
        Ok(len)
    }
}

// ---------------------------------------------------------------------------
// LeaseCommand binary codec
// ---------------------------------------------------------------------------

const CMD_ACQUIRE: u8 = 1;
const CMD_RENEW: u8 = 2;
const CMD_RELEASE: u8 = 3;
const CMD_REQUEST_RECALL: u8 = 4;
const CMD_REQUEST_RECALL_EXCEPT: u8 = 5;
const CMD_REPORT_RECALL_PROGRESS: u8 = 6;
const CMD_ANNOUNCE_PAUSE: u8 = 7;
const CMD_LEADER_CHANGE: u8 = 8;
const CMD_TICK: u8 = 9;

/// Encode a [`LeaseCommand`] into a versioned little-endian binary buffer.
pub fn encode_command(cmd: &LeaseCommand) -> Result<Vec<u8>, WireError> {
    let mut w = BinWriter::with_capacity(64);
    w.put_bytes(&COMMAND_MAGIC);
    w.put_u16(CODEC_VERSION);
    match cmd {
        LeaseCommand::Acquire {
            resource,
            holder,
            mode,
            ttl_ms,
            now_ms,
        } => {
            w.put_u8(CMD_ACQUIRE);
            w.put_str("resource", resource)?;
            w.put_str("holder", holder)?;
            w.put_u8(mode.as_u8());
            w.put_u64(*ttl_ms);
            w.put_u64(*now_ms);
        }
        LeaseCommand::Renew {
            resource,
            holder,
            fencing_token,
            ttl_ms,
            now_ms,
        } => {
            w.put_u8(CMD_RENEW);
            w.put_str("resource", resource)?;
            w.put_str("holder", holder)?;
            w.put_u64(fencing_token.0);
            w.put_u64(*ttl_ms);
            w.put_u64(*now_ms);
        }
        LeaseCommand::Release {
            resource,
            holder,
            fencing_token,
            now_ms,
        } => {
            w.put_u8(CMD_RELEASE);
            w.put_str("resource", resource)?;
            w.put_str("holder", holder)?;
            w.put_u64(fencing_token.0);
            w.put_u64(*now_ms);
        }
        LeaseCommand::RequestRecall {
            resource,
            reason,
            now_ms,
        } => {
            w.put_u8(CMD_REQUEST_RECALL);
            w.put_str("resource", resource)?;
            w.put_u8(*reason);
            w.put_u64(*now_ms);
        }
        LeaseCommand::RequestRecallExcept {
            resource,
            exclude_holder,
            reason,
            now_ms,
        } => {
            w.put_u8(CMD_REQUEST_RECALL_EXCEPT);
            w.put_str("resource", resource)?;
            w.put_str("exclude_holder", exclude_holder)?;
            w.put_u8(*reason);
            w.put_u64(*now_ms);
        }
        LeaseCommand::ReportRecallProgress {
            resource,
            holder,
            fencing_token,
            bytes_remaining,
            now_ms,
        } => {
            w.put_u8(CMD_REPORT_RECALL_PROGRESS);
            w.put_str("resource", resource)?;
            w.put_str("holder", holder)?;
            w.put_u64(fencing_token.0);
            w.put_u64(*bytes_remaining);
            w.put_u64(*now_ms);
        }
        LeaseCommand::AnnouncePause {
            holder,
            pause_until_ms,
            now_ms,
        } => {
            w.put_u8(CMD_ANNOUNCE_PAUSE);
            w.put_str("holder", holder)?;
            w.put_u64(*pause_until_ms);
            w.put_u64(*now_ms);
        }
        LeaseCommand::LeaderChange { new_term, now_ms } => {
            w.put_u8(CMD_LEADER_CHANGE);
            w.put_u64(new_term.0);
            w.put_u64(*now_ms);
        }
        LeaseCommand::Tick { now_ms } => {
            w.put_u8(CMD_TICK);
            w.put_u64(*now_ms);
        }
    }
    Ok(w.into_vec())
}

/// Decode a [`LeaseCommand`] from a binary buffer produced by [`encode_command`].
pub fn decode_command(bytes: &[u8]) -> Result<LeaseCommand, WireError> {
    let mut r = BinReader::new(bytes);
    r.get_magic(COMMAND_MAGIC)?;
    let version = r.get_u16()?;
    if !is_supported_codec_version(version) {
        return Err(WireError::UnsupportedVersion(version));
    }
    let tag = r.get_u8()?;
    let cmd = match tag {
        CMD_ACQUIRE => LeaseCommand::Acquire {
            resource: r.get_string("resource")?,
            holder: r.get_string("holder")?,
            mode: LeaseMode::from_u8(r.get_u8()?)?,
            ttl_ms: r.get_u64()?,
            now_ms: r.get_u64()?,
        },
        CMD_RENEW => LeaseCommand::Renew {
            resource: r.get_string("resource")?,
            holder: r.get_string("holder")?,
            fencing_token: FencingToken(r.get_u64()?),
            ttl_ms: r.get_u64()?,
            now_ms: r.get_u64()?,
        },
        CMD_RELEASE => LeaseCommand::Release {
            resource: r.get_string("resource")?,
            holder: r.get_string("holder")?,
            fencing_token: FencingToken(r.get_u64()?),
            now_ms: r.get_u64()?,
        },
        CMD_REQUEST_RECALL => LeaseCommand::RequestRecall {
            resource: r.get_string("resource")?,
            reason: r.get_u8()?,
            now_ms: r.get_u64()?,
        },
        CMD_REQUEST_RECALL_EXCEPT => LeaseCommand::RequestRecallExcept {
            resource: r.get_string("resource")?,
            exclude_holder: r.get_string("exclude_holder")?,
            reason: r.get_u8()?,
            now_ms: r.get_u64()?,
        },
        CMD_REPORT_RECALL_PROGRESS => LeaseCommand::ReportRecallProgress {
            resource: r.get_string("resource")?,
            holder: r.get_string("holder")?,
            fencing_token: FencingToken(r.get_u64()?),
            bytes_remaining: r.get_u64()?,
            now_ms: r.get_u64()?,
        },
        CMD_ANNOUNCE_PAUSE => LeaseCommand::AnnouncePause {
            holder: r.get_string("holder")?,
            pause_until_ms: r.get_u64()?,
            now_ms: r.get_u64()?,
        },
        CMD_LEADER_CHANGE => LeaseCommand::LeaderChange {
            new_term: LeaderTerm(r.get_u64()?),
            now_ms: r.get_u64()?,
        },
        CMD_TICK => LeaseCommand::Tick {
            now_ms: r.get_u64()?,
        },
        other => {
            return Err(WireError::InvalidDiscriminant {
                field: "lease_command",
                value: u64::from(other),
            });
        }
    };
    r.finish()?;
    Ok(cmd)
}

impl LeaseCommand {
    /// Encode this command into a versioned little-endian binary payload.
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        encode_command(self)
    }

    /// Decode a [`LeaseCommand`] from a binary payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        decode_command(bytes)
    }
}

// ---------------------------------------------------------------------------
// LeaseEngine snapshot binary codec
// ---------------------------------------------------------------------------

const DISP_ACTIVE: u8 = 0;
const DISP_RELEASED: u8 = 1;
const DISP_EXPIRED: u8 = 2;

fn encode_active_lease(
    w: &mut BinWriter,
    holder: &str,
    lease: &ActiveLease,
) -> Result<(), WireError> {
    w.put_str("holder", holder)?;
    w.put_u64(lease.fencing_token.0);
    w.put_u8(lease.mode.as_u8());
    w.put_u64(lease.acquired_at_ms);
    w.put_u64(lease.expires_at_ms);
    w.put_u32(lease.reentrant_depth);
    match &lease.recall {
        None => w.put_u8(0),
        Some(recall) => {
            w.put_u8(1);
            w.put_u64(recall.issued_at_ms);
            w.put_u64(recall.silence_deadline_ms);
            w.put_opt_u64(recall.last_bytes_remaining);
            w.put_u8(recall.reason);
        }
    }
    Ok(())
}

/// Encode a canonical, deterministic binary snapshot of `engine`.
pub fn encode_snapshot(engine: &LeaseEngine) -> Result<Vec<u8>, WireError> {
    let est_cap = 64usize
        .saturating_add(engine.pauses.len().saturating_mul(24))
        .saturating_add(engine.resources.len().saturating_mul(96));
    let mut w = BinWriter::with_capacity(est_cap);

    w.put_bytes(&SNAPSHOT_MAGIC);
    w.put_u16(CODEC_VERSION);

    // Config
    w.put_u64(engine.config.default_ttl_ms);
    w.put_u64(engine.config.max_ttl_ms);
    w.put_u64(engine.config.recall_silence_ms);
    w.put_u64(engine.config.leader_grace_ms);
    w.put_u32(engine.config.max_reentrant_depth);

    // Leader state
    w.put_u64(engine.leader_term.0);
    w.put_u64(engine.leader_grace_until_ms);

    // Pauses (sorted canonically by holder)
    let mut pauses: Vec<(&str, u64)> = engine
        .pauses
        .iter()
        .map(|(h, &until)| (h.as_str(), until))
        .collect();
    pauses.sort_unstable_by(|a, b| a.0.cmp(b.0));
    w.put_len("pauses", pauses.len())?;
    for (holder, until) in pauses {
        w.put_str("pause.holder", holder)?;
        w.put_u64(until);
    }

    // Resources (sorted canonically by name)
    let mut res_order: Vec<usize> = (0..engine.resources.len()).collect();
    res_order.sort_unstable_by(|&a, &b| engine.resources[a].name.cmp(&engine.resources[b].name));

    w.put_len("resources", res_order.len())?;
    let mut holder_scratch: Vec<(&str, &ActiveLease)> = Vec::new();
    for idx in res_order {
        let entry = &engine.resources[idx];
        let res = &entry.state;
        w.put_str("resource", &entry.name)?;
        w.put_u64(res.last_token.0);
        w.put_str("last_holder", &res.last_holder)?;
        match res.last_disposition {
            LastDisposition::Active => w.put_u8(DISP_ACTIVE),
            LastDisposition::Released => w.put_u8(DISP_RELEASED),
            LastDisposition::Expired { expired_at_ms } => {
                w.put_u8(DISP_EXPIRED);
                w.put_u64(expired_at_ms);
            }
        }

        match &res.active {
            ActiveHolders::Empty => {
                w.put_u32(0);
            }
            ActiveHolders::Single(holder, lease) => {
                w.put_u32(1);
                encode_active_lease(&mut w, holder, lease)?;
            }
            ActiveHolders::Multi(m) => {
                holder_scratch.clear();
                holder_scratch.extend(m.by_holder.iter().map(|(h, l)| (h.as_str(), l)));
                holder_scratch.sort_unstable_by(|a, b| a.0.cmp(b.0));
                w.put_len("active_leases", holder_scratch.len())?;
                for &(holder, lease) in &holder_scratch {
                    encode_active_lease(&mut w, holder, lease)?;
                }
            }
        }
    }

    Ok(w.into_vec())
}

/// Decode a [`LeaseEngine`] from a binary snapshot produced by [`encode_snapshot`].
pub fn decode_snapshot(bytes: &[u8]) -> Result<LeaseEngine, WireError> {
    let mut r = BinReader::new(bytes);
    r.get_magic(SNAPSHOT_MAGIC)?;
    let version = r.get_u16()?;
    if !is_supported_codec_version(version) {
        return Err(WireError::UnsupportedVersion(version));
    }

    let config = LeaseConfig {
        default_ttl_ms: r.get_u64()?,
        max_ttl_ms: r.get_u64()?,
        recall_silence_ms: r.get_u64()?,
        leader_grace_ms: r.get_u64()?,
        max_reentrant_depth: r.get_u32()?,
    };
    let leader_term = LeaderTerm(r.get_u64()?);
    let leader_grace_until_ms = r.get_u64()?;

    // Minimum bytes per pause entry: 4 (holder len) + 1 (non-empty holder) + 8 (u64) = 13.
    let num_pauses = r.get_len("pauses", 13)?;
    let mut pauses = FastMap::with_capacity_and_hasher(num_pauses, Default::default());
    for _ in 0..num_pauses {
        let holder = r.get_string("pause.holder")?;
        if holder.is_empty() {
            return Err(WireError::InvalidField("empty pause holder"));
        }
        let until = r.get_u64()?;
        if pauses.insert(holder, until).is_some() {
            return Err(WireError::InvalidField("duplicate pause holder"));
        }
    }

    // Minimum bytes per resource entry:
    // 4 (name len) + 1 (non-empty name) + 8 (last_token) + 4 (last_holder len) + 1 (disp) + 4 (active len) = 22.
    let num_resources = r.get_len("resources", 22)?;
    let mut resources = Vec::with_capacity(num_resources);
    let mut resource_index = FastMap::with_capacity_and_hasher(num_resources, Default::default());
    let mut heap_entries = Vec::new();
    let mut total_active_leases = 0usize;

    for res_idx in 0..num_resources {
        let name = r.get_string("resource")?;
        if name.is_empty() {
            return Err(WireError::InvalidField("empty resource name"));
        }
        let last_token = FencingToken(r.get_u64()?);
        let last_holder = r.get_string("last_holder")?;
        if last_token == FencingToken::ZERO {
            if !last_holder.is_empty() {
                return Err(WireError::InvalidField(
                    "zero last_token with non-empty last_holder",
                ));
            }
        } else if last_holder.is_empty() {
            return Err(WireError::InvalidField(
                "non-zero last_token with empty last_holder",
            ));
        }
        let last_disposition = match r.get_u8()? {
            DISP_ACTIVE => LastDisposition::Active,
            DISP_RELEASED => LastDisposition::Released,
            DISP_EXPIRED => LastDisposition::Expired {
                expired_at_ms: r.get_u64()?,
            },
            other => {
                return Err(WireError::InvalidDiscriminant {
                    field: "last_disposition",
                    value: u64::from(other),
                });
            }
        };
        if last_token == FencingToken::ZERO && last_disposition != LastDisposition::Released {
            return Err(WireError::InvalidField(
                "zero last_token must have Released disposition",
            ));
        }

        // Minimum bytes per active lease:
        // 4 (holder len) + 1 (holder) + 8 (token) + 1 (mode) + 8 (acq) + 8 (exp) + 4 (depth) + 1 (recall tag) = 35.
        let num_active = r.get_len("active_leases", 35)?;
        if num_active > 0 && last_token == FencingToken::ZERO {
            return Err(WireError::InvalidField(
                "active leases present with zero last_token",
            ));
        }

        let mut active = ActiveHolders::Empty;
        let mut expected_mode: Option<LeaseMode> = None;

        for _ in 0..num_active {
            let holder = r.get_string("holder")?;
            if holder.is_empty() {
                return Err(WireError::InvalidField("empty active lease holder"));
            }
            let fencing_token = FencingToken(r.get_u64()?);
            if fencing_token == FencingToken::ZERO || fencing_token > last_token {
                return Err(WireError::InvalidField(
                    "active lease fencing token out of range",
                ));
            }
            let mode = LeaseMode::from_u8(r.get_u8()?)?;
            if let Some(prev_mode) = expected_mode {
                if prev_mode != mode || mode != LeaseMode::Shared {
                    return Err(WireError::InvalidField(
                        "conflicting concurrent active lease modes in snapshot",
                    ));
                }
            } else {
                expected_mode = Some(mode);
            }
            let acquired_at_ms = r.get_u64()?;
            let expires_at_ms = r.get_u64()?;
            let reentrant_depth = r.get_u32()?;
            if reentrant_depth == 0 {
                return Err(WireError::InvalidField("active lease reentrant_depth is 0"));
            }
            if mode == LeaseMode::Exclusive && reentrant_depth != 1 {
                return Err(WireError::InvalidField(
                    "exclusive active lease reentrant_depth must be 1",
                ));
            }
            let recall = match r.get_u8()? {
                0 => None,
                1 => Some(RecallState {
                    issued_at_ms: r.get_u64()?,
                    silence_deadline_ms: r.get_u64()?,
                    last_bytes_remaining: r.get_opt_u64("recall.last_bytes_remaining")?,
                    reason: r.get_u8()?,
                }),
                other => {
                    return Err(WireError::InvalidDiscriminant {
                        field: "recall_present",
                        value: u64::from(other),
                    });
                }
            };

            let mut lease = ActiveLease {
                fencing_token,
                mode,
                acquired_at_ms,
                expires_at_ms,
                reentrant_depth,
                recall,
                scheduled_deadline_ms: 0,
            };
            let (evict_at, _) = lease_eviction_raw(&lease, &holder, &pauses, leader_grace_until_ms);
            lease.scheduled_deadline_ms = evict_at;

            // Reject duplicate holder or duplicate fencing_token within the same resource.
            match &mut active {
                ActiveHolders::Empty => {
                    active = ActiveHolders::Single(holder, lease);
                }
                ActiveHolders::Single(existing_h, existing_l) => {
                    if existing_h == &holder || existing_l.fencing_token == fencing_token {
                        return Err(WireError::InvalidField(
                            "duplicate holder or fencing token in snapshot",
                        ));
                    }
                    let prev = std::mem::replace(&mut active, ActiveHolders::Empty);
                    let ActiveHolders::Single(h0, l0) = prev else {
                        unreachable!();
                    };
                    let mut m = MultiHolders {
                        by_holder: FastMap::with_capacity_and_hasher(
                            num_active,
                            Default::default(),
                        ),
                        by_token: FastMap::with_capacity_and_hasher(num_active, Default::default()),
                    };
                    m.by_token.insert(l0.fencing_token, h0.clone());
                    m.by_holder.insert(h0, l0);
                    m.by_token.insert(fencing_token, holder.clone());
                    m.by_holder.insert(holder, lease);
                    active = ActiveHolders::Multi(m);
                }
                ActiveHolders::Multi(m) => {
                    if m.by_holder.contains_key(&holder) || m.by_token.contains_key(&fencing_token)
                    {
                        return Err(WireError::InvalidField(
                            "duplicate holder or fencing token in snapshot",
                        ));
                    }
                    m.by_token.insert(fencing_token, holder.clone());
                    m.by_holder.insert(holder, lease);
                }
            }

            heap_entries.push(Reverse(ExpiryEntry {
                deadline_ms: evict_at,
                res_idx,
                fencing_token,
            }));
            total_active_leases += 1;
        }

        match active.get_by_token(last_token) {
            Some((active_holder, _)) => {
                if active_holder != last_holder {
                    return Err(WireError::InvalidField(
                        "active lease for last_token does not match last_holder",
                    ));
                }
                if last_disposition != LastDisposition::Active {
                    return Err(WireError::InvalidField(
                        "active last_token must have Active disposition",
                    ));
                }
            }
            None => {
                if last_disposition == LastDisposition::Active {
                    return Err(WireError::InvalidField(
                        "Active disposition without active last_token",
                    ));
                }
            }
        }

        if resource_index.insert(name.clone(), res_idx).is_some() {
            return Err(WireError::InvalidField(
                "duplicate resource name in snapshot",
            ));
        }
        resources.push(ResourceEntry {
            name,
            state: ResourceState {
                last_token,
                last_holder,
                last_disposition,
                active,
            },
        });
    }

    r.finish()?;

    Ok(LeaseEngine {
        config,
        leader_term,
        leader_grace_until_ms,
        pauses,
        resources,
        resource_index,
        expiry_heap: BinaryHeap::from(heap_entries),
        total_active_leases,
    })
}
