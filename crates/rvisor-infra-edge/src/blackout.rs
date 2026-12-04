//! Phase 2 Step 7 (`#799`) — Unplanned Region Blackout Cutover, Epoch Fencing,
//! and 80-bit `JobId` Regional IPv6 Routing.
//!
//! Provides:
//! 1. [`RegionState`] and [`RegionStatusEvent`]: exact wire contract shared with
//!    `rvisor-infra-membership` / `rvisor-infra-api` (`GET /v1/internal/regions/status`
//!    and `EventHub` notifications), including pure-Rust JSON parsing and encoding.
//! 2. [`RegionHealthTracker`]: strictly monotonic per-region epoch state machine
//!    that rejects stale epochs (`epoch < current_epoch`) and prevents a blacked-out
//!    region from returning to `Recovering`/`Healthy` unless `epoch > blackout_epoch`.
//! 3. [`BlackoutCounters`]: `Release`/`Acquire` atomic counters for `arm64`-safe
//!    lock-free observability of fenced packets, evicted routes, and relay drops.
//! 4. IPv4 pool-drain integration helpers hooking `RegionState::Blackout` into
//!    [`PortBlockAllocator`] and [`ReplicatedPortBlockGroup`].
//! 5. [`JobIdRegionPartition`] and zero-allocation `const fn` bijective IPv6
//!    derivation/extraction for both data (`fd00:7276:0000::/48`) and control
//!    (`fd00:7276:0001::/48`) prefixes, plus `O(1)` home-region hint extraction.

use std::collections::HashMap;
use std::fmt;
use std::net::Ipv6Addr;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{JobId, RequestId};

use crate::api_client::json::{self, Map as JsonMap, Value as JsonValue};
use crate::control_stream::{DEFAULT_CONTROL_PREFIX_48, derive_control_ipv6};
use crate::port_blocks::{
    IpDrainStatus, PortBlockAllocator, ReplicatedAllocatorError, ReplicatedPortBlockGroup,
};

/// Default `/48` ULA private prefix for sandbox data-plane IPv6 addresses (`fd00:7276:0000::/48`).
/// Matches `rvisor_kernel_net::addr::DEFAULT_PRIVATE_PREFIX`.
pub const DEFAULT_DATA_PREFIX_48: [u8; 6] = [0xfd, 0x00, 0x72, 0x76, 0x00, 0x00];

// ===========================================================================
// 1. Region Health Wire Contract (`#799`)
// ===========================================================================

/// Operational health state of a region as reported by control-plane membership.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RegionState {
    Healthy,
    Degraded,
    Blackout,
    Recovering,
}

impl RegionState {
    /// Canonical lowercase wire representation used by `GET /v1/internal/regions/status`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Blackout => "blackout",
            Self::Recovering => "recovering",
        }
    }

    /// Parse a wire string (case-insensitive) into a [`RegionState`].
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("healthy") {
            Some(Self::Healthy)
        } else if raw.eq_ignore_ascii_case("degraded") {
            Some(Self::Degraded)
        } else if raw.eq_ignore_ascii_case("blackout") {
            Some(Self::Blackout)
        } else if raw.eq_ignore_ascii_case("recovering") {
            Some(Self::Recovering)
        } else {
            None
        }
    }
}

impl fmt::Display for RegionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Control-plane region health status event (`GET /v1/internal/regions/status` / `EventHub`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct RegionStatusEvent {
    pub region_id: u16,
    pub state: RegionState,
    pub epoch: u64,
    pub updated_at_unix_ms: u64,
}

/// Error returned when decoding a [`RegionStatusEvent`] from JSON.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlackoutParseError {
    InvalidJson(String),
    MissingField(&'static str),
    InvalidField { field: &'static str, detail: String },
}

impl fmt::Display for BlackoutParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(msg) => write!(f, "invalid region status JSON: {msg}"),
            Self::MissingField(field) => write!(f, "missing required field `{field}`"),
            Self::InvalidField { field, detail } => {
                write!(f, "invalid field `{field}`: {detail}")
            }
        }
    }
}

impl std::error::Error for BlackoutParseError {}

impl RegionStatusEvent {
    /// Serialize this event into canonical JSON matching `GET /v1/internal/regions/status`.
    pub fn to_json(&self) -> String {
        format!(
            "{{\"region_id\":{},\"state\":\"{}\",\"epoch\":{},\"updated_at_unix_ms\":{}}}",
            self.region_id,
            self.state.as_str(),
            self.epoch,
            self.updated_at_unix_ms
        )
    }

    /// Parse a single [`RegionStatusEvent`] from JSON bytes.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, BlackoutParseError> {
        let val =
            json::parse_bytes(bytes).map_err(|e| BlackoutParseError::InvalidJson(e.to_string()))?;
        let obj = val.as_object().ok_or_else(|| {
            BlackoutParseError::InvalidJson("expected JSON object for RegionStatusEvent".into())
        })?;
        parse_event_object(obj)
    }

    /// Parse a single [`RegionStatusEvent`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self, BlackoutParseError> {
        Self::from_json_bytes(s.as_bytes())
    }
}

/// Parse a `GET /v1/internal/regions/status` response payload (either a bare JSON array
/// `[{...}, ...]` or an object envelope `{"regions": [{...}, ...]}`).
pub fn parse_region_status_list_json(
    bytes: &[u8],
) -> Result<Vec<RegionStatusEvent>, BlackoutParseError> {
    let val =
        json::parse_bytes(bytes).map_err(|e| BlackoutParseError::InvalidJson(e.to_string()))?;
    let items: &[JsonValue] = if let Some(arr) = val.as_array() {
        arr
    } else if let Some(obj) = val.as_object() {
        let regions_val = obj
            .get("regions")
            .ok_or(BlackoutParseError::MissingField("regions"))?;
        regions_val
            .as_array()
            .ok_or_else(|| BlackoutParseError::InvalidField {
                field: "regions",
                detail: "expected JSON array".into(),
            })?
    } else {
        return Err(BlackoutParseError::InvalidJson(
            "expected JSON array or {\"regions\": [...]} object".into(),
        ));
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object().ok_or_else(|| {
            BlackoutParseError::InvalidJson("region status entry is not a JSON object".into())
        })?;
        out.push(parse_event_object(obj)?);
    }
    Ok(out)
}

fn parse_event_object(
    obj: &JsonMap<String, JsonValue>,
) -> Result<RegionStatusEvent, BlackoutParseError> {
    let region_id_u64 = obj
        .get("region_id")
        .ok_or(BlackoutParseError::MissingField("region_id"))?
        .as_u64()
        .ok_or_else(|| BlackoutParseError::InvalidField {
            field: "region_id",
            detail: "expected unsigned integer".into(),
        })?;
    let region_id = u16::try_from(region_id_u64).map_err(|_| BlackoutParseError::InvalidField {
        field: "region_id",
        detail: format!("value {region_id_u64} exceeds u16::MAX"),
    })?;

    let state_str = obj
        .get("state")
        .ok_or(BlackoutParseError::MissingField("state"))?
        .as_str()
        .ok_or_else(|| BlackoutParseError::InvalidField {
            field: "state",
            detail: "expected string".into(),
        })?;
    let state = RegionState::parse(state_str).ok_or_else(|| BlackoutParseError::InvalidField {
        field: "state",
        detail: format!("unknown region state `{state_str}`"),
    })?;

    let epoch = obj
        .get("epoch")
        .ok_or(BlackoutParseError::MissingField("epoch"))?
        .as_u64()
        .ok_or_else(|| BlackoutParseError::InvalidField {
            field: "epoch",
            detail: "expected unsigned integer".into(),
        })?;

    let updated_at_unix_ms = obj
        .get("updated_at_unix_ms")
        .ok_or(BlackoutParseError::MissingField("updated_at_unix_ms"))?
        .as_u64()
        .ok_or_else(|| BlackoutParseError::InvalidField {
            field: "updated_at_unix_ms",
            detail: "expected unsigned integer".into(),
        })?;

    Ok(RegionStatusEvent {
        region_id,
        state,
        epoch,
        updated_at_unix_ms,
    })
}

// ===========================================================================
// 2. Monotonic Per-Region Blackout State Machine
// ===========================================================================

/// Stored health record for a single region.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RegionHealthRecord {
    pub region_id: u16,
    pub state: RegionState,
    pub epoch: u64,
    pub updated_at_unix_ms: u64,
    /// Highest epoch at which this region entered `RegionState::Blackout`, if any.
    pub last_blackout_epoch: Option<u64>,
}

/// Errors rejected by [`RegionHealthTracker`] and [`crate::router::EdgeRouter::apply_region_status`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BlackoutError {
    /// Event epoch is strictly less than the region's current monotonic epoch.
    StaleEpoch {
        region_id: u16,
        current_epoch: u64,
        event_epoch: u64,
    },
    /// A region in `Blackout` at `blackout_epoch` cannot leave `Blackout` at `event_epoch <= blackout_epoch`.
    RecoveryRequiresHigherEpoch {
        region_id: u16,
        blackout_epoch: u64,
        event_epoch: u64,
    },
}

impl fmt::Display for BlackoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::StaleEpoch {
                region_id,
                current_epoch,
                event_epoch,
            } => write!(
                f,
                "stale region status event for region {region_id}: event_epoch={event_epoch} < current_epoch={current_epoch}"
            ),
            Self::RecoveryRequiresHigherEpoch {
                region_id,
                blackout_epoch,
                event_epoch,
            } => write!(
                f,
                "region {region_id} in blackout at epoch {blackout_epoch} requires strictly higher epoch to recover (got {event_epoch})"
            ),
        }
    }
}

impl std::error::Error for BlackoutError {}

/// Errors returned by [`crate::router::EdgeRouter::try_add_remote_region_peer`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PeerRegistrationError {
    /// Target region is currently fenced in [`RegionState::Blackout`].
    RegionBlackedOut { region_id: u16, blackout_epoch: u64 },
    /// Attempted to re-register a retired `(key_id, rx_key)` pair (violates replay safety).
    RetiredKeyReused { region_id: u16, key_id: u16 },
}

impl fmt::Display for PeerRegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::RegionBlackedOut {
                region_id,
                blackout_epoch,
            } => write!(
                f,
                "cannot register relay peer for blacked-out region {region_id} (blackout_epoch={blackout_epoch})"
            ),
            Self::RetiredKeyReused { region_id, key_id } => write!(
                f,
                "cannot re-register retired inter-region key_id={key_id} for region {region_id}"
            ),
        }
    }
}

impl std::error::Error for PeerRegistrationError {}

/// Transition produced by [`RegionHealthTracker::apply`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RegionTransition {
    /// Region entered `Blackout` (or advanced its blackout epoch).
    EnteredBlackout {
        region_id: u16,
        previous_state: Option<RegionState>,
        epoch: u64,
    },
    /// Previously blacked-out region transitioned out of `Blackout` at a strictly higher epoch.
    Recovered {
        region_id: u16,
        new_state: RegionState,
        epoch: u64,
    },
    /// Non-blackout state update (`Healthy` <-> `Degraded` <-> `Recovering`).
    Updated {
        region_id: u16,
        previous_state: Option<RegionState>,
        new_state: RegionState,
        epoch: u64,
    },
    /// Duplicate event at the same `(state, epoch)`.
    Unchanged {
        region_id: u16,
        state: RegionState,
        epoch: u64,
    },
}

/// High-level action returned by [`crate::router::EdgeRouter::apply_region_status`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BlackoutAction {
    /// Region entered `Blackout`: peer evicted, inbound AEAD key retired, stale routes evicted.
    BlackoutApplied {
        region_id: u16,
        epoch: u64,
        evicted_peer: bool,
        evicted_routes: usize,
    },
    /// Previously blacked-out region exited `Blackout` at a strictly higher epoch;
    /// fresh relay peer registration with a new `(key_id, rx_key)` is now permitted.
    Recovered {
        region_id: u16,
        state: RegionState,
        epoch: u64,
    },
    /// Non-blackout region health updated.
    Updated {
        region_id: u16,
        state: RegionState,
        epoch: u64,
    },
    /// Idempotent duplicate status event.
    Unchanged {
        region_id: u16,
        state: RegionState,
        epoch: u64,
    },
}

/// Strictly monotonic per-region health and blackout epoch tracker.
#[derive(Clone, Debug, Default)]
pub struct RegionHealthTracker {
    regions: HashMap<u16, RegionHealthRecord>,
}

impl RegionHealthTracker {
    /// Create an empty tracker.
    pub fn new() -> Self {
        Self {
            regions: HashMap::new(),
        }
    }

    /// Apply a [`RegionStatusEvent`], enforcing strictly monotonic epochs and
    /// `epoch > blackout_epoch` for recovery out of [`RegionState::Blackout`].
    pub fn apply(&mut self, event: RegionStatusEvent) -> Result<RegionTransition, BlackoutError> {
        if let Some(&cur) = self.regions.get(&event.region_id) {
            if event.epoch < cur.epoch {
                return Err(BlackoutError::StaleEpoch {
                    region_id: event.region_id,
                    current_epoch: cur.epoch,
                    event_epoch: event.epoch,
                });
            }

            if cur.state == RegionState::Blackout {
                if event.state == RegionState::Blackout {
                    if event.epoch == cur.epoch {
                        // Idempotent duplicate blackout at same epoch.
                        return Ok(RegionTransition::Unchanged {
                            region_id: event.region_id,
                            state: cur.state,
                            epoch: cur.epoch,
                        });
                    }
                    // Higher-epoch blackout re-asserts and advances the blackout epoch.
                    self.regions.insert(
                        event.region_id,
                        RegionHealthRecord {
                            region_id: event.region_id,
                            state: RegionState::Blackout,
                            epoch: event.epoch,
                            updated_at_unix_ms: event.updated_at_unix_ms,
                            last_blackout_epoch: Some(event.epoch),
                        },
                    );
                    return Ok(RegionTransition::EnteredBlackout {
                        region_id: event.region_id,
                        previous_state: Some(cur.state),
                        epoch: event.epoch,
                    });
                }

                // Leaving Blackout requires strictly `event.epoch > blackout_epoch`.
                if event.epoch <= cur.epoch {
                    return Err(BlackoutError::RecoveryRequiresHigherEpoch {
                        region_id: event.region_id,
                        blackout_epoch: cur.epoch,
                        event_epoch: event.epoch,
                    });
                }

                self.regions.insert(
                    event.region_id,
                    RegionHealthRecord {
                        region_id: event.region_id,
                        state: event.state,
                        epoch: event.epoch,
                        updated_at_unix_ms: event.updated_at_unix_ms,
                        last_blackout_epoch: cur.last_blackout_epoch.or(Some(cur.epoch)),
                    },
                );
                return Ok(RegionTransition::Recovered {
                    region_id: event.region_id,
                    new_state: event.state,
                    epoch: event.epoch,
                });
            }

            if event.epoch == cur.epoch && event.state == cur.state {
                return Ok(RegionTransition::Unchanged {
                    region_id: event.region_id,
                    state: cur.state,
                    epoch: cur.epoch,
                });
            }

            let entering_blackout = event.state == RegionState::Blackout;
            let last_blackout_epoch = if entering_blackout {
                Some(event.epoch)
            } else {
                cur.last_blackout_epoch
            };
            self.regions.insert(
                event.region_id,
                RegionHealthRecord {
                    region_id: event.region_id,
                    state: event.state,
                    epoch: event.epoch,
                    updated_at_unix_ms: event.updated_at_unix_ms,
                    last_blackout_epoch,
                },
            );
            if entering_blackout {
                Ok(RegionTransition::EnteredBlackout {
                    region_id: event.region_id,
                    previous_state: Some(cur.state),
                    epoch: event.epoch,
                })
            } else {
                Ok(RegionTransition::Updated {
                    region_id: event.region_id,
                    previous_state: Some(cur.state),
                    new_state: event.state,
                    epoch: event.epoch,
                })
            }
        } else {
            let entering_blackout = event.state == RegionState::Blackout;
            self.regions.insert(
                event.region_id,
                RegionHealthRecord {
                    region_id: event.region_id,
                    state: event.state,
                    epoch: event.epoch,
                    updated_at_unix_ms: event.updated_at_unix_ms,
                    last_blackout_epoch: entering_blackout.then_some(event.epoch),
                },
            );
            if entering_blackout {
                Ok(RegionTransition::EnteredBlackout {
                    region_id: event.region_id,
                    previous_state: None,
                    epoch: event.epoch,
                })
            } else {
                Ok(RegionTransition::Updated {
                    region_id: event.region_id,
                    previous_state: None,
                    new_state: event.state,
                    epoch: event.epoch,
                })
            }
        }
    }

    /// Return `true` if `region_id` is currently in [`RegionState::Blackout`].
    #[inline]
    pub fn is_blacked_out(&self, region_id: u16) -> bool {
        self.regions
            .get(&region_id)
            .is_some_and(|r| r.state == RegionState::Blackout)
    }

    /// Return the blackout epoch if `region_id` is currently in [`RegionState::Blackout`].
    #[inline]
    pub fn active_blackout_epoch(&self, region_id: u16) -> Option<u64> {
        self.regions
            .get(&region_id)
            .filter(|r| r.state == RegionState::Blackout)
            .map(|r| r.epoch)
    }

    /// Look up the current health record for `region_id`.
    #[inline]
    pub fn region_record(&self, region_id: u16) -> Option<RegionHealthRecord> {
        self.regions.get(&region_id).copied()
    }

    /// Return all region IDs currently in [`RegionState::Blackout`], sorted ascending.
    pub fn blacked_out_regions(&self) -> Vec<u16> {
        let mut out: Vec<u16> = self
            .regions
            .values()
            .filter(|r| r.state == RegionState::Blackout)
            .map(|r| r.region_id)
            .collect();
        out.sort_unstable();
        out
    }
}

// ===========================================================================
// 3. Atomic Blackout Counters (`Release`/`Acquire` for arm64 safety)
// ===========================================================================

/// Point-in-time snapshot of blackout fencing counters.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BlackoutCountersSnapshot {
    pub blackout_fenced_packets: u64,
    pub blackout_evicted_routes: u64,
    pub blackout_relay_drops: u64,
}

/// Lock-free atomic blackout counters using `AcqRel` / `Acquire` ordering so
/// cross-thread reads on weakly-ordered architectures (`arm64`) always observe
/// consistent handoffs.
#[derive(Debug, Default)]
pub struct BlackoutCounters {
    fenced_packets: AtomicU64,
    evicted_routes: AtomicU64,
    relay_drops: AtomicU64,
}

impl BlackoutCounters {
    pub const fn new() -> Self {
        Self {
            fenced_packets: AtomicU64::new(0),
            evicted_routes: AtomicU64::new(0),
            relay_drops: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn inc_fenced_packets(&self) {
        self.fenced_packets.fetch_add(1, Ordering::AcqRel);
    }

    #[inline]
    pub fn add_evicted_routes(&self, count: u64) {
        if count > 0 {
            self.evicted_routes.fetch_add(count, Ordering::AcqRel);
        }
    }

    #[inline]
    pub fn inc_relay_drops(&self) {
        self.relay_drops.fetch_add(1, Ordering::AcqRel);
    }

    #[inline]
    pub fn snapshot(&self) -> BlackoutCountersSnapshot {
        BlackoutCountersSnapshot {
            blackout_fenced_packets: self.fenced_packets.load(Ordering::Acquire),
            blackout_evicted_routes: self.evicted_routes.load(Ordering::Acquire),
            blackout_relay_drops: self.relay_drops.load(Ordering::Acquire),
        }
    }
}

// ===========================================================================
// 4. Optional IPv4 Address-Pool Drain Integration (`#725` + `#799`)
// ===========================================================================

/// When `event.state == RegionState::Blackout`, mark every IPv4 address owned by
/// `event.region_id` in `allocator` as draining so new block/chunk allocations
/// never pick addresses belonging to the blacked-out region.
pub fn drain_blackout_region_in_allocator(
    allocator: &mut PortBlockAllocator,
    event: RegionStatusEvent,
) -> Vec<IpDrainStatus> {
    if event.state != RegionState::Blackout {
        return Vec::new();
    }
    allocator.drain_region_addresses(event.region_id)
}

/// When `event.state == RegionState::Blackout`, propose Raft `BeginIpDrain` commands
/// on `group` for every registered IPv4 address belonging to `event.region_id`.
pub fn drain_blackout_region_in_group<F>(
    group: &ReplicatedPortBlockGroup,
    event: RegionStatusEvent,
    now_ms: u64,
    mut next_request_id: F,
) -> Result<Vec<IpDrainStatus>, ReplicatedAllocatorError>
where
    F: FnMut() -> RequestId,
{
    if event.state != RegionState::Blackout {
        return Ok(Vec::new());
    }
    let addrs = group.addresses_in_region(event.region_id);
    let mut statuses = Vec::with_capacity(addrs.len());
    for (pool, public_ip) in addrs {
        let status = group.begin_ip_drain(next_request_id(), pool, public_ip, now_ms)?;
        statuses.push(status);
    }
    Ok(statuses)
}

// ===========================================================================
// 5. 80-bit `JobId` `(region_id, local_shard)` Bijective IPv6 Routing
// ===========================================================================

/// Partition of `JobId::shard` (16 bits) into `(region_id, local_shard)` while
/// keeping `JobId` strictly 80 bits (`shard: u16` + `sequence: u64`).
///
/// Layout of `JobId::shard` (16 bits, MSB to LSB):
/// - Top `region_bits` bits (`1..=15`): `region_id`
/// - Bottom `16 - region_bits` bits: `local_shard`
///
/// Defaults to `8 / 8` (up to 256 regions x 256 local shards per region).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct JobIdRegionPartition {
    region_bits: u8,
}

impl JobIdRegionPartition {
    /// Default balanced split: top 8 bits `region_id` (`0..=255`), bottom 8 bits `local_shard` (`0..=255`).
    pub const DEFAULT: Self = Self { region_bits: 8 };

    /// Construct a partition with `region_bits` in `1..=15` (leaving `16 - region_bits` for `local_shard`).
    #[inline]
    pub const fn new(region_bits: u8) -> Option<Self> {
        if region_bits >= 1 && region_bits <= 15 {
            Some(Self { region_bits })
        } else {
            None
        }
    }

    /// Number of high bits in `JobId::shard` assigned to `region_id`.
    #[inline]
    pub const fn region_bits(self) -> u8 {
        self.region_bits
    }

    /// Number of low bits in `JobId::shard` assigned to `local_shard`.
    #[inline]
    pub const fn local_shard_bits(self) -> u8 {
        16 - self.region_bits
    }

    /// Maximum representable `region_id` under this partition.
    #[inline]
    pub const fn max_region_id(self) -> u16 {
        (1u16 << self.region_bits) - 1
    }

    /// Maximum representable `local_shard` under this partition.
    #[inline]
    pub const fn max_local_shard(self) -> u16 {
        (1u16 << (16 - self.region_bits)) - 1
    }

    /// Pack `(region_id, local_shard)` into a 16-bit `JobId::shard`.
    /// Returns `None` if either component exceeds its bit width.
    #[inline]
    pub const fn pack_shard(self, region_id: u16, local_shard: u16) -> Option<u16> {
        if region_id > self.max_region_id() || local_shard > self.max_local_shard() {
            return None;
        }
        Some((region_id << self.local_shard_bits()) | local_shard)
    }

    /// Unpack a 16-bit `JobId::shard` into `(region_id, local_shard)`.
    #[inline]
    pub const fn unpack_shard(self, shard: u16) -> (u16, u16) {
        let shift = self.local_shard_bits();
        let region_id = shard >> shift;
        let local_shard = shard & self.max_local_shard();
        (region_id, local_shard)
    }

    /// Construct an 80-bit [`JobId`] from `(region_id, local_shard, sequence)`.
    #[inline]
    pub const fn encode_job_id(
        self,
        region_id: u16,
        local_shard: u16,
        sequence: u64,
    ) -> Option<JobId> {
        match self.pack_shard(region_id, local_shard) {
            Some(shard) => Some(JobId::new(shard, sequence)),
            None => None,
        }
    }

    /// Losslessly decode an 80-bit [`JobId`] into `(region_id, local_shard, sequence)`.
    #[inline]
    pub const fn decode_job_id(self, job_id: JobId) -> (u16, u16, u64) {
        let (region_id, local_shard) = self.unpack_shard(job_id.shard);
        (region_id, local_shard, job_id.sequence)
    }

    /// Zero-allocation `O(1)` extraction of the home `region_id` from a [`JobId`].
    #[inline]
    pub const fn home_region_of_job(self, job_id: JobId) -> u16 {
        job_id.shard >> self.local_shard_bits()
    }
}

impl Default for JobIdRegionPartition {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Zero-allocation bijective derivation of a 128-bit IPv6 address from a `/48` prefix
/// and an 80-bit [`JobId`] (`prefix_48[6] || shard_be[2] || sequence_be[8]`).
#[inline]
pub const fn derive_sandbox_ipv6(prefix_48: [u8; 6], job_id: JobId) -> Ipv6Addr {
    derive_control_ipv6(prefix_48, job_id)
}

/// Zero-allocation inverse of [`derive_sandbox_ipv6`]: extracts the 80-bit [`JobId`]
/// if and only if `addr` falls under `prefix_48`.
#[inline]
pub const fn extract_job_id_from_ipv6(prefix_48: [u8; 6], addr: Ipv6Addr) -> Option<JobId> {
    let o = addr.octets();
    if o[0] != prefix_48[0]
        || o[1] != prefix_48[1]
        || o[2] != prefix_48[2]
        || o[3] != prefix_48[3]
        || o[4] != prefix_48[4]
        || o[5] != prefix_48[5]
    {
        return None;
    }
    let shard = u16::from_be_bytes([o[6], o[7]]);
    let sequence = u64::from_be_bytes([o[8], o[9], o[10], o[11], o[12], o[13], o[14], o[15]]);
    Some(JobId::new(shard, sequence))
}

/// Derive a sandbox's data-plane IPv6 address under [`DEFAULT_DATA_PREFIX_48`] (`fd00:7276:0000::/48`).
#[inline]
pub const fn derive_data_ipv6(job_id: JobId) -> Ipv6Addr {
    derive_sandbox_ipv6(DEFAULT_DATA_PREFIX_48, job_id)
}

/// Extract an 80-bit [`JobId`] from a data-plane IPv6 address under [`DEFAULT_DATA_PREFIX_48`].
#[inline]
pub const fn extract_job_id_from_data_ipv6(addr: Ipv6Addr) -> Option<JobId> {
    extract_job_id_from_ipv6(DEFAULT_DATA_PREFIX_48, addr)
}

/// Zero-allocation `O(1)` extraction of the home `region_id` hint directly from a sandbox IPv6
/// address under `prefix_48` without any map lookup.
#[inline]
pub const fn extract_home_region_from_ipv6(
    prefix_48: [u8; 6],
    partition: JobIdRegionPartition,
    addr: Ipv6Addr,
) -> Option<u16> {
    match extract_job_id_from_ipv6(prefix_48, addr) {
        Some(job_id) => Some(partition.home_region_of_job(job_id)),
        None => None,
    }
}

/// Zero-allocation `O(1)` extraction of the home `region_id` hint from an IPv6 address
/// under either `data_prefix_48` (`fd00:7276:0000::/48`) or `control_prefix_48`
/// (`fd00:7276:0001::/48`).
#[inline]
pub const fn extract_home_region_from_any_prefix(
    data_prefix_48: [u8; 6],
    control_prefix_48: [u8; 6],
    partition: JobIdRegionPartition,
    addr: Ipv6Addr,
) -> Option<u16> {
    if let Some(region) = extract_home_region_from_ipv6(data_prefix_48, partition, addr) {
        return Some(region);
    }
    extract_home_region_from_ipv6(control_prefix_48, partition, addr)
}

/// Convenience helper checking both default prefixes (`DEFAULT_DATA_PREFIX_48` and
/// `DEFAULT_CONTROL_PREFIX_48`) with `partition`.
#[inline]
pub const fn extract_home_region_default_prefixes(
    partition: JobIdRegionPartition,
    addr: Ipv6Addr,
) -> Option<u16> {
    extract_home_region_from_any_prefix(
        DEFAULT_DATA_PREFIX_48,
        DEFAULT_CONTROL_PREFIX_48,
        partition,
        addr,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    use crate::port_blocks::{PoolConfig, PoolId};

    #[test]
    fn region_status_json_roundtrip_single_and_list() {
        let ev = RegionStatusEvent {
            region_id: 7,
            state: RegionState::Blackout,
            epoch: 42,
            updated_at_unix_ms: 1_700_000_012_345,
        };
        let encoded = ev.to_json();
        let decoded = RegionStatusEvent::from_json_str(&encoded).expect("decode single event");
        assert_eq!(decoded, ev);

        // Case-insensitive state parsing & envelope object matching GET /v1/internal/regions/status
        let envelope = br#"{
            "regions": [
                {"region_id": 1, "state": "Healthy", "epoch": 3, "updated_at_unix_ms": 1000},
                {"region_id": 2, "state": "blackout", "epoch": 10, "updated_at_unix_ms": 2000},
                {"region_id": 3, "state": "Recovering", "epoch": 11, "updated_at_unix_ms": 3000},
                {"region_id": 4, "state": "DEGRADED", "epoch": 5, "updated_at_unix_ms": 4000}
            ]
        }"#;
        let list = parse_region_status_list_json(envelope).expect("parse envelope");
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].state, RegionState::Healthy);
        assert_eq!(list[1].state, RegionState::Blackout);
        assert_eq!(list[2].state, RegionState::Recovering);
        assert_eq!(list[3].state, RegionState::Degraded);

        // Bare JSON array form
        let bare =
            br#"[{"region_id": 9, "state": "blackout", "epoch": 99, "updated_at_unix_ms": 555}]"#;
        let bare_list = parse_region_status_list_json(bare).expect("parse bare array");
        assert_eq!(bare_list.len(), 1);
        assert_eq!(bare_list[0].region_id, 9);
        assert_eq!(bare_list[0].epoch, 99);
    }

    #[test]
    fn region_health_tracker_enforces_strict_monotonic_epochs_and_blackout_fence() {
        let mut tracker = RegionHealthTracker::new();

        // Initial Healthy at epoch 5
        let t1 = tracker
            .apply(RegionStatusEvent {
                region_id: 1,
                state: RegionState::Healthy,
                epoch: 5,
                updated_at_unix_ms: 100,
            })
            .unwrap();
        assert_eq!(
            t1,
            RegionTransition::Updated {
                region_id: 1,
                previous_state: None,
                new_state: RegionState::Healthy,
                epoch: 5,
            }
        );

        // Stale epoch 4 rejected
        let err = tracker
            .apply(RegionStatusEvent {
                region_id: 1,
                state: RegionState::Degraded,
                epoch: 4,
                updated_at_unix_ms: 101,
            })
            .unwrap_err();
        assert_eq!(
            err,
            BlackoutError::StaleEpoch {
                region_id: 1,
                current_epoch: 5,
                event_epoch: 4,
            }
        );

        // Enter Blackout at epoch 10
        let t2 = tracker
            .apply(RegionStatusEvent {
                region_id: 1,
                state: RegionState::Blackout,
                epoch: 10,
                updated_at_unix_ms: 200,
            })
            .unwrap();
        assert_eq!(
            t2,
            RegionTransition::EnteredBlackout {
                region_id: 1,
                previous_state: Some(RegionState::Healthy),
                epoch: 10,
            }
        );
        assert!(tracker.is_blacked_out(1));
        assert_eq!(tracker.active_blackout_epoch(1), Some(10));

        // Duplicate Blackout at same epoch 10 is idempotent
        let t_dup = tracker
            .apply(RegionStatusEvent {
                region_id: 1,
                state: RegionState::Blackout,
                epoch: 10,
                updated_at_unix_ms: 201,
            })
            .unwrap();
        assert_eq!(
            t_dup,
            RegionTransition::Unchanged {
                region_id: 1,
                state: RegionState::Blackout,
                epoch: 10,
            }
        );

        // Recovery at epoch == 10 MUST be rejected
        for state in [
            RegionState::Recovering,
            RegionState::Healthy,
            RegionState::Degraded,
        ] {
            let err = tracker
                .apply(RegionStatusEvent {
                    region_id: 1,
                    state,
                    epoch: 10,
                    updated_at_unix_ms: 202,
                })
                .unwrap_err();
            assert_eq!(
                err,
                BlackoutError::RecoveryRequiresHigherEpoch {
                    region_id: 1,
                    blackout_epoch: 10,
                    event_epoch: 10,
                }
            );
        }
        assert!(tracker.is_blacked_out(1));

        // Recovery at strictly higher epoch 11 succeeds
        let t3 = tracker
            .apply(RegionStatusEvent {
                region_id: 1,
                state: RegionState::Recovering,
                epoch: 11,
                updated_at_unix_ms: 300,
            })
            .unwrap();
        assert_eq!(
            t3,
            RegionTransition::Recovered {
                region_id: 1,
                new_state: RegionState::Recovering,
                epoch: 11,
            }
        );
        assert!(!tracker.is_blacked_out(1));
        assert_eq!(
            tracker.region_record(1).unwrap().last_blackout_epoch,
            Some(10)
        );

        // Recovering(11) -> Healthy(11) at same epoch is allowed
        let t4 = tracker
            .apply(RegionStatusEvent {
                region_id: 1,
                state: RegionState::Healthy,
                epoch: 11,
                updated_at_unix_ms: 310,
            })
            .unwrap();
        assert_eq!(
            t4,
            RegionTransition::Updated {
                region_id: 1,
                previous_state: Some(RegionState::Recovering),
                new_state: RegionState::Healthy,
                epoch: 11,
            }
        );

        // Late stale blackout from epoch 10 rejected
        let err = tracker
            .apply(RegionStatusEvent {
                region_id: 1,
                state: RegionState::Blackout,
                epoch: 10,
                updated_at_unix_ms: 315,
            })
            .unwrap_err();
        assert_eq!(
            err,
            BlackoutError::StaleEpoch {
                region_id: 1,
                current_epoch: 11,
                event_epoch: 10,
            }
        );
    }

    #[test]
    fn job_id_region_partition_bijective_ipv6_across_all_valid_splits() {
        assert!(JobIdRegionPartition::new(0).is_none());
        assert!(JobIdRegionPartition::new(16).is_none());

        for region_bits in 1u8..=15 {
            let part = JobIdRegionPartition::new(region_bits).expect("valid split");
            assert_eq!(part.region_bits() + part.local_shard_bits(), 16);

            let test_regions = [0u16, 1, part.max_region_id() / 2, part.max_region_id()];
            let test_shards = [0u16, 1, part.max_local_shard() / 2, part.max_local_shard()];
            let test_seqs = [0u64, 1, 0x0123_4567_89ab_cdef, u64::MAX];

            // Out-of-bounds components rejected
            assert!(part.pack_shard(part.max_region_id() + 1, 0).is_none());
            assert!(part.pack_shard(0, part.max_local_shard() + 1).is_none());

            for &r in &test_regions {
                for &s in &test_shards {
                    for &seq in &test_seqs {
                        let job_id = part.encode_job_id(r, s, seq).expect("encode job_id");
                        assert_eq!(part.decode_job_id(job_id), (r, s, seq));
                        assert_eq!(part.home_region_of_job(job_id), r);

                        // Data prefix round-trip
                        let data_ip = derive_data_ipv6(job_id);
                        assert_eq!(extract_job_id_from_data_ipv6(data_ip), Some(job_id));
                        assert_eq!(
                            extract_home_region_from_ipv6(DEFAULT_DATA_PREFIX_48, part, data_ip),
                            Some(r)
                        );
                        assert_eq!(extract_home_region_default_prefixes(part, data_ip), Some(r));

                        // Control prefix round-trip
                        let ctrl_ip = derive_control_ipv6(DEFAULT_CONTROL_PREFIX_48, job_id);
                        assert_ne!(data_ip, ctrl_ip);
                        assert_eq!(
                            extract_job_id_from_ipv6(DEFAULT_CONTROL_PREFIX_48, ctrl_ip),
                            Some(job_id)
                        );
                        assert_eq!(
                            extract_home_region_from_ipv6(DEFAULT_CONTROL_PREFIX_48, part, ctrl_ip),
                            Some(r)
                        );
                        assert_eq!(extract_home_region_default_prefixes(part, ctrl_ip), Some(r));

                        // Cross-prefix isolation
                        assert!(extract_job_id_from_data_ipv6(ctrl_ip).is_none());
                        assert!(
                            extract_job_id_from_ipv6(DEFAULT_CONTROL_PREFIX_48, data_ip).is_none()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn drain_blackout_region_in_allocator_excludes_blacked_out_region_ips() {
        let mut alloc = PortBlockAllocator::new(PoolConfig {
            port_start: 1024,
            port_end: 1024 + 64 * 2,
            block_size: 64,
            quarantine_ms: 5_000,
        })
        .unwrap();
        let ip_r1 = Ipv4Addr::new(198, 51, 100, 1);
        let ip_r2 = Ipv4Addr::new(203, 0, 113, 2);
        alloc.register_address(PoolId::Shared, ip_r1, 1).unwrap();
        alloc.register_address(PoolId::Shared, ip_r2, 2).unwrap();

        let statuses = drain_blackout_region_in_allocator(
            &mut alloc,
            RegionStatusEvent {
                region_id: 1,
                state: RegionState::Blackout,
                epoch: 10,
                updated_at_unix_ms: 1_000,
            },
        );
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].public_ip, ip_r1);
        assert!(statuses[0].draining);

        // New allocations must only pick Region 2's healthy IP.
        let b1 = alloc
            .allocate_block(PoolId::Shared, JobId::new(2, 1), 1_001)
            .unwrap();
        let b2 = alloc
            .allocate_block(PoolId::Shared, JobId::new(2, 2), 1_002)
            .unwrap();
        assert_eq!(b1.public_ip, ip_r2);
        assert_eq!(b2.public_ip, ip_r2);
        assert!(
            alloc
                .allocate_block(PoolId::Shared, JobId::new(2, 3), 1_003)
                .is_err()
        );
    }
}
