//! Versioned binary snapshot/restore state for [`crate::GuestFs`] (Issue #659).
//!
//! Captures and restores:
//! - `/run/rvisor/events` monotonic counters and per-open `seen_generation`
//! - `/run/rvisor/lifetime` attribute
//! - `/run/rvisor/signal` per-thread-group catchable signal registrations (keyed by `tgid`)
//! - `/run/rvisor/hold` open-FD-scoped maintenance holds
//! - Open `/run/rvisor/*` file descriptors (exact FD number, relative path, open flags,
//!   `O_CLOEXEC`, seek offset, per-OFD `desc_id` for `dup()` correlation, and optional
//!   pre-snapshot `attr_open_id` for non-`O_PATH` `FileKind::ATTR` files)
//! - `/run/rvisor/snapshot` and `/run/rvisor/fork` per-open transaction states (pending,
//!   ready, or failed) so pending transactions resolve cleanly as `resumed` or `cloned`
//!   on restore without returning `EBADF`.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::OpenFlags;
use rvisor_kernel_task::{is_uncatchable, is_valid_signal};

use crate::events::{EventCounters, EventKey};
use crate::lifetime::Lifetime;
use crate::maintenance::MaintenanceKind;
use crate::transaction::{ForkTxRequest, SnapshotTxRequest, TxKind, TxRequest};

/// Binary magic header for [`GuestFsSnapshotState`] (`"RVGF"`).
pub const GUESTFS_SNAPSHOT_MAGIC: [u8; 4] = *b"RVGF";

/// Newest wire version for [`GuestFsSnapshotState`]. Version 2 appends the
/// `/run/rvisor/ready` flag and is written only when it is set, so a state without it
/// keeps its version 1 bytes.
pub const GUESTFS_SNAPSHOT_VERSION: u16 = 2;

/// Oldest wire version still decoded.
pub const MIN_GUESTFS_SNAPSHOT_VERSION: u16 = 1;

const MAX_COLLECTION_LEN: usize = 65_536;
const MAX_BYTE_BLOB_LEN: usize = 4 * 1024 * 1024;

/// Error returned when decoding a malformed [`GuestFsSnapshotState`] payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuestFsSnapshotDecodeError(pub String);

impl fmt::Display for GuestFsSnapshotDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GuestFsSnapshotDecodeError {}

/// Persisted `/run/rvisor/signal` registration scoped to a process `tgid`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedSignalRegistration {
    pub tgid: u32,
    pub event: EventKey,
    pub signo: i32,
}

/// Persisted `/run/rvisor/hold` registration bound to a pre-snapshot `open_id`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedHold {
    pub open_id: u64,
    pub kind: MaintenanceKind,
    pub max_ms: u64,
    pub acked_events: BTreeSet<String>,
}

/// Persisted open file descriptor pointing into `/run/rvisor/*`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuestFsOpenFd {
    /// Guest file descriptor number in the init task's `FdTable`.
    pub fd: u32,
    /// Relative path under `/run/rvisor` without leading `/` (e.g. `"snapshot"`,
    /// `"events"`, `"hold"`, `"signal"`, `"meta/job_id"`, or `""` for `/run/rvisor`).
    pub rel_path: String,
    /// Open file status flags (`OpenFlags::bits()`).
    pub open_flags: u32,
    /// Whether `FD_CLOEXEC` is set on this descriptor.
    pub cloexec: bool,
    /// Current file seek offset.
    pub offset: u64,
    /// Per-open-file-description identifier assigned at capture time so `dup()`ed FDs
    /// share one open file description regardless of file kind (`ATTR`, `DIR`, or `O_PATH`),
    /// while independent opens always receive distinct `desc_id`s.
    pub desc_id: u64,
    /// Pre-snapshot `AttrFileStore` `open_id` (`FileDescMeta::backend_id`) for non-`O_PATH`
    /// `FileKind::ATTR` open file descriptions; `None` for directories and `O_PATH` FDs.
    pub attr_open_id: Option<u64>,
}

/// Persisted status of an open `/run/rvisor/snapshot` or `/run/rvisor/fork` transaction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SavedTxStatus {
    Pending,
    Ready(Vec<u8>),
    Failed(i32),
}

/// Persisted `/run/rvisor/snapshot` or `/run/rvisor/fork` transaction entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedTxEntry {
    pub open_id: u64,
    pub kind: TxKind,
    pub tx_gen: u64,
    pub submitted_epoch: u64,
    pub request: TxRequest,
    pub status: SavedTxStatus,
}

/// Complete serializable snapshot of [`crate::GuestFs`] state and open `/run/rvisor/*` FDs.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GuestFsSnapshotState {
    pub events: EventCounters,
    pub lifetime: Lifetime,
    pub next_tx_gen: u64,
    pub signals: Vec<SavedSignalRegistration>,
    pub holds: Vec<SavedHold>,
    pub open_fds: Vec<GuestFsOpenFd>,
    /// Per-open `seen_generation` for `/run/rvisor/events` FDs: `(open_id, seen_generation)`.
    pub events_open_seen: Vec<(u64, u64)>,
    pub transactions: Vec<SavedTxEntry>,
    /// Whether the guest has declared readiness via `/run/rvisor/ready`.
    pub ready: bool,
}

impl GuestFsSnapshotState {
    /// Returns `true` if there is no non-default guestfs state or open FDs to persist.
    pub fn is_empty(&self) -> bool {
        self.events == EventCounters::default()
            && self.lifetime == Lifetime::Max
            && !self.ready
            && self.signals.is_empty()
            && self.holds.is_empty()
            && self.open_fds.is_empty()
            && self.events_open_seen.is_empty()
            && self.transactions.is_empty()
    }

    /// Deterministically encode this state into a versioned binary payload.
    pub fn encode_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&GUESTFS_SNAPSHOT_MAGIC);
        let version = if self.ready {
            GUESTFS_SNAPSHOT_VERSION
        } else {
            MIN_GUESTFS_SNAPSHOT_VERSION
        };
        out.extend_from_slice(&version.to_le_bytes());

        // Event counters
        out.extend_from_slice(&self.events.cloned.to_le_bytes());
        out.extend_from_slice(&self.events.resumed.to_le_bytes());
        out.extend_from_slice(&self.events.maintenance.to_le_bytes());
        out.extend_from_slice(&self.events.generation.to_le_bytes());

        // Lifetime
        match self.lifetime {
            Lifetime::Max => out.push(0u8),
            Lifetime::Seconds(secs) => {
                out.push(1u8);
                out.extend_from_slice(&secs.to_le_bytes());
            }
        }

        // Next transaction generation
        out.extend_from_slice(&self.next_tx_gen.to_le_bytes());

        // Signal registrations
        write_u32(&mut out, self.signals.len());
        for sig in &self.signals {
            out.extend_from_slice(&sig.tgid.to_le_bytes());
            out.push(encode_event_key(sig.event));
            out.extend_from_slice(&sig.signo.to_le_bytes());
        }

        // Active holds
        write_u32(&mut out, self.holds.len());
        for hold in &self.holds {
            out.extend_from_slice(&hold.open_id.to_le_bytes());
            out.push(encode_maintenance_kind(hold.kind));
            out.extend_from_slice(&hold.max_ms.to_le_bytes());
            write_u32(&mut out, hold.acked_events.len());
            for ev in &hold.acked_events {
                write_str(&mut out, ev);
            }
        }

        // Open FDs
        write_u32(&mut out, self.open_fds.len());
        for fd in &self.open_fds {
            out.extend_from_slice(&fd.fd.to_le_bytes());
            write_str(&mut out, &fd.rel_path);
            out.extend_from_slice(&fd.open_flags.to_le_bytes());
            out.push(u8::from(fd.cloexec));
            out.extend_from_slice(&fd.offset.to_le_bytes());
            out.extend_from_slice(&fd.desc_id.to_le_bytes());
            match fd.attr_open_id {
                None => out.push(0u8),
                Some(open_id) => {
                    out.push(1u8);
                    out.extend_from_slice(&open_id.to_le_bytes());
                }
            }
        }

        // Events per-open seen_generation
        write_u32(&mut out, self.events_open_seen.len());
        for &(open_id, seen_gen) in &self.events_open_seen {
            out.extend_from_slice(&open_id.to_le_bytes());
            out.extend_from_slice(&seen_gen.to_le_bytes());
        }

        // Transactions
        write_u32(&mut out, self.transactions.len());
        for tx in &self.transactions {
            out.extend_from_slice(&tx.open_id.to_le_bytes());
            out.push(encode_tx_kind(tx.kind));
            out.extend_from_slice(&tx.tx_gen.to_le_bytes());
            out.extend_from_slice(&tx.submitted_epoch.to_le_bytes());
            match &tx.request {
                TxRequest::Snapshot(req) => {
                    out.push(0u8);
                    match &req.mode {
                        None => out.push(0u8),
                        Some(mode) => {
                            out.push(1u8);
                            write_str(&mut out, mode);
                        }
                    }
                    write_u32(&mut out, req.options.len());
                    for (k, v) in &req.options {
                        write_str(&mut out, k);
                        write_str(&mut out, v);
                    }
                }
                TxRequest::Fork(req) => {
                    out.push(1u8);
                    write_u32(&mut out, req.options.len());
                    for (k, v) in &req.options {
                        write_str(&mut out, k);
                        write_str(&mut out, v);
                    }
                }
            }
            match &tx.status {
                SavedTxStatus::Pending => out.push(0u8),
                SavedTxStatus::Ready(bytes) => {
                    out.push(1u8);
                    write_u32(&mut out, bytes.len());
                    out.extend_from_slice(bytes);
                }
                SavedTxStatus::Failed(errno) => {
                    out.push(2u8);
                    out.extend_from_slice(&errno.to_le_bytes());
                }
            }
        }

        if self.ready {
            out.push(1);
        }

        out
    }

    /// Decode and validate a [`GuestFsSnapshotState`] payload.
    pub fn decode_bytes(bytes: &[u8]) -> Result<Self, GuestFsSnapshotDecodeError> {
        let mut r = Reader::new(bytes);
        let magic = r.read_bytes(4)?;
        if magic != GUESTFS_SNAPSHOT_MAGIC {
            return Err(GuestFsSnapshotDecodeError(
                "invalid GuestFsSnapshotState magic".into(),
            ));
        }
        let version = r.read_u16()?;
        if !(MIN_GUESTFS_SNAPSHOT_VERSION..=GUESTFS_SNAPSHOT_VERSION).contains(&version) {
            return Err(GuestFsSnapshotDecodeError(format!(
                "unsupported GuestFsSnapshotState version {version}"
            )));
        }

        let events = EventCounters {
            cloned: r.read_u64()?,
            resumed: r.read_u64()?,
            maintenance: r.read_u64()?,
            generation: r.read_u64()?,
        };

        let lifetime = match r.read_u8()? {
            0 => Lifetime::Max,
            1 => Lifetime::Seconds(r.read_u64()?),
            other => {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "unknown Lifetime tag {other}"
                )));
            }
        };

        let next_tx_gen = r.read_u64()?;

        let sig_count = r.read_count("signals")?;
        let mut signals = Vec::with_capacity(sig_count.min(64));
        for _ in 0..sig_count {
            let tgid = r.read_u32()?;
            let event = decode_event_key(r.read_u8()?)?;
            let signo = r.read_i32()?;
            if !is_valid_signal(signo) || is_uncatchable(signo) {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "invalid or uncatchable signal {signo} in GuestFsSnapshotState"
                )));
            }
            signals.push(SavedSignalRegistration { tgid, event, signo });
        }

        let hold_count = r.read_count("holds")?;
        let mut holds = Vec::with_capacity(hold_count.min(64));
        for _ in 0..hold_count {
            let open_id = r.read_u64()?;
            let kind = decode_maintenance_kind(r.read_u8()?)?;
            let max_ms = r.read_u64()?;
            let ack_count = r.read_count("hold.acked_events")?;
            let mut acked_events = BTreeSet::new();
            for _ in 0..ack_count {
                acked_events.insert(r.read_str()?);
            }
            holds.push(SavedHold {
                open_id,
                kind,
                max_ms,
                acked_events,
            });
        }

        let fd_count = r.read_count("open_fds")?;
        let mut open_fds = Vec::with_capacity(fd_count.min(64));
        for _ in 0..fd_count {
            let fd = r.read_u32()?;
            let rel_path = r.read_str()?;
            validate_rel_path(&rel_path)?;
            let open_flags = r.read_u32()?;
            let cloexec = r.read_bool("open_fd.cloexec")?;
            let offset = r.read_u64()?;
            let desc_id = r.read_u64()?;
            let has_attr_open_id = r.read_bool("open_fd.has_attr_open_id")?;
            let attr_open_id = if has_attr_open_id {
                Some(r.read_u64()?)
            } else {
                None
            };
            open_fds.push(GuestFsOpenFd {
                fd,
                rel_path,
                open_flags,
                cloexec,
                offset,
                desc_id,
                attr_open_id,
            });
        }

        let seen_count = r.read_count("events_open_seen")?;
        let mut events_open_seen = Vec::with_capacity(seen_count.min(64));
        for _ in 0..seen_count {
            let open_id = r.read_u64()?;
            let seen_gen = r.read_u64()?;
            events_open_seen.push((open_id, seen_gen));
        }

        let tx_count = r.read_count("transactions")?;
        let mut transactions = Vec::with_capacity(tx_count.min(64));
        for _ in 0..tx_count {
            let open_id = r.read_u64()?;
            let kind = decode_tx_kind(r.read_u8()?)?;
            let tx_gen = r.read_u64()?;
            let submitted_epoch = r.read_u64()?;
            let request = match r.read_u8()? {
                0 => {
                    if kind != TxKind::Snapshot {
                        return Err(GuestFsSnapshotDecodeError(
                            "TxKind/TxRequest mismatch (expected Snapshot)".into(),
                        ));
                    }
                    let has_mode = r.read_bool("snapshot_req.has_mode")?;
                    let mode = if has_mode { Some(r.read_str()?) } else { None };
                    let opt_count = r.read_count("snapshot_req.options")?;
                    let mut options = BTreeMap::new();
                    for _ in 0..opt_count {
                        let k = r.read_str()?;
                        let v = r.read_str()?;
                        options.insert(k, v);
                    }
                    TxRequest::Snapshot(SnapshotTxRequest { mode, options })
                }
                1 => {
                    if kind != TxKind::Fork {
                        return Err(GuestFsSnapshotDecodeError(
                            "TxKind/TxRequest mismatch (expected Fork)".into(),
                        ));
                    }
                    let opt_count = r.read_count("fork_req.options")?;
                    let mut options = BTreeMap::new();
                    for _ in 0..opt_count {
                        let k = r.read_str()?;
                        let v = r.read_str()?;
                        options.insert(k, v);
                    }
                    TxRequest::Fork(ForkTxRequest { options })
                }
                other => {
                    return Err(GuestFsSnapshotDecodeError(format!(
                        "unknown TxRequest tag {other}"
                    )));
                }
            };
            let status = match r.read_u8()? {
                0 => SavedTxStatus::Pending,
                1 => {
                    let len = r.read_u32()? as usize;
                    if len > MAX_BYTE_BLOB_LEN {
                        return Err(GuestFsSnapshotDecodeError(format!(
                            "tx ready payload too large ({len} bytes)"
                        )));
                    }
                    let data = r.read_bytes(len)?.to_vec();
                    SavedTxStatus::Ready(data)
                }
                2 => {
                    let raw = r.read_i32()?;
                    if raw <= 0 {
                        return Err(GuestFsSnapshotDecodeError(format!(
                            "invalid errno {raw} in failed tx status"
                        )));
                    }
                    SavedTxStatus::Failed(raw)
                }
                other => {
                    return Err(GuestFsSnapshotDecodeError(format!(
                        "unknown SavedTxStatus tag {other}"
                    )));
                }
            };
            transactions.push(SavedTxEntry {
                open_id,
                kind,
                tx_gen,
                submitted_epoch,
                request,
                status,
            });
        }

        let ready = if version >= 2 {
            r.read_bool("ready")?
        } else {
            false
        };

        if r.remaining() != 0 {
            return Err(GuestFsSnapshotDecodeError(format!(
                "GuestFsSnapshotState has {} trailing bytes",
                r.remaining()
            )));
        }

        let state = Self {
            events,
            lifetime,
            next_tx_gen,
            signals,
            holds,
            open_fds,
            events_open_seen,
            transactions,
            ready,
        };
        state.validate()?;
        Ok(state)
    }

    /// Validate all structural invariants and cross-table `open_id` bindings.
    pub fn validate(&self) -> Result<(), GuestFsSnapshotDecodeError> {
        let mut seen_signals: BTreeSet<(u32, EventKey)> = BTreeSet::new();
        for sig in &self.signals {
            if !is_valid_signal(sig.signo) || is_uncatchable(sig.signo) {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "invalid or uncatchable signal {} in GuestFsSnapshotState",
                    sig.signo
                )));
            }
            if !seen_signals.insert((sig.tgid, sig.event)) {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "duplicate signal registration for tgid {} event {:?}",
                    sig.tgid, sig.event
                )));
            }
        }

        let mut seen_fds: BTreeSet<u32> = BTreeSet::new();
        let mut desc_specs: BTreeMap<u64, &GuestFsOpenFd> = BTreeMap::new();
        let mut attr_open_fds: BTreeMap<u64, &GuestFsOpenFd> = BTreeMap::new();

        for fd in &self.open_fds {
            validate_rel_path(&fd.rel_path)?;
            if !seen_fds.insert(fd.fd) {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "duplicate fd {} in GuestFsSnapshotState",
                    fd.fd
                )));
            }
            let is_opath = OpenFlags::from_bits(fd.open_flags).contains(OpenFlags::PATH);
            if is_opath && fd.attr_open_id.is_some() {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "O_PATH fd {} cannot carry attr_open_id",
                    fd.fd
                )));
            }
            if let Some(first) = desc_specs.get(&fd.desc_id) {
                if first.rel_path != fd.rel_path
                    || first.open_flags != fd.open_flags
                    || first.offset != fd.offset
                    || first.attr_open_id != fd.attr_open_id
                {
                    return Err(GuestFsSnapshotDecodeError(format!(
                        "duplicated open_fds sharing desc_id {} disagree (fd {} vs fd {})",
                        fd.desc_id, first.fd, fd.fd
                    )));
                }
            } else {
                desc_specs.insert(fd.desc_id, fd);
                if let Some(oid) = fd.attr_open_id
                    && attr_open_fds.insert(oid, fd).is_some()
                {
                    return Err(GuestFsSnapshotDecodeError(format!(
                        "attr_open_id {oid} claimed by multiple distinct desc_ids"
                    )));
                }
            }
        }

        let mut seen_hold_open_ids: BTreeSet<u64> = BTreeSet::new();
        for hold in &self.holds {
            if !seen_hold_open_ids.insert(hold.open_id) {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "duplicate hold open_id {}",
                    hold.open_id
                )));
            }
            match attr_open_fds.get(&hold.open_id) {
                Some(fd) if fd.rel_path == "hold" => {}
                _ => {
                    return Err(GuestFsSnapshotDecodeError(format!(
                        "hold open_id {} does not match a non-O_PATH open FD for \"hold\"",
                        hold.open_id
                    )));
                }
            }
        }

        let mut seen_events_open_ids: BTreeSet<u64> = BTreeSet::new();
        for &(open_id, _) in &self.events_open_seen {
            if !seen_events_open_ids.insert(open_id) {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "duplicate events_open_seen open_id {open_id}"
                )));
            }
            match attr_open_fds.get(&open_id) {
                Some(fd) if fd.rel_path == "events" => {}
                _ => {
                    return Err(GuestFsSnapshotDecodeError(format!(
                        "events_open_seen open_id {open_id} does not match a non-O_PATH open FD for \"events\""
                    )));
                }
            }
        }

        let mut seen_tx_open_ids: BTreeSet<u64> = BTreeSet::new();
        for tx in &self.transactions {
            if !seen_tx_open_ids.insert(tx.open_id) {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "duplicate transaction open_id {}",
                    tx.open_id
                )));
            }
            match (tx.kind, &tx.request) {
                (TxKind::Snapshot, TxRequest::Snapshot(_)) | (TxKind::Fork, TxRequest::Fork(_)) => {
                }
                _ => {
                    return Err(GuestFsSnapshotDecodeError(format!(
                        "TxKind/TxRequest mismatch for open_id {}",
                        tx.open_id
                    )));
                }
            }
            if let SavedTxStatus::Failed(raw) = tx.status
                && raw <= 0
            {
                return Err(GuestFsSnapshotDecodeError(format!(
                    "invalid errno {raw} in failed tx status"
                )));
            }
            let expected_path = match tx.kind {
                TxKind::Snapshot => "snapshot",
                TxKind::Fork => "fork",
            };
            match attr_open_fds.get(&tx.open_id) {
                Some(fd) if fd.rel_path == expected_path => {}
                _ => {
                    return Err(GuestFsSnapshotDecodeError(format!(
                        "transaction open_id {} does not match a non-O_PATH open FD for {expected_path:?}",
                        tx.open_id
                    )));
                }
            }
        }

        Ok(())
    }
}

pub(crate) fn errno_from_raw(raw: i32) -> Errno {
    Errno(raw)
}

fn validate_rel_path(path: &str) -> Result<(), GuestFsSnapshotDecodeError> {
    if path.starts_with('/') || path.contains('\0') {
        return Err(GuestFsSnapshotDecodeError(format!(
            "invalid guestfs relative path {path:?}"
        )));
    }
    for comp in path.split('/') {
        if comp == ".." {
            return Err(GuestFsSnapshotDecodeError(format!(
                "guestfs relative path must not contain '..': {path:?}"
            )));
        }
    }
    Ok(())
}

fn encode_event_key(key: EventKey) -> u8 {
    match key {
        EventKey::Cloned => 0,
        EventKey::Resumed => 1,
        EventKey::Maintenance => 2,
    }
}

fn decode_event_key(v: u8) -> Result<EventKey, GuestFsSnapshotDecodeError> {
    match v {
        0 => Ok(EventKey::Cloned),
        1 => Ok(EventKey::Resumed),
        2 => Ok(EventKey::Maintenance),
        other => Err(GuestFsSnapshotDecodeError(format!(
            "unknown EventKey tag {other}"
        ))),
    }
}

fn encode_maintenance_kind(kind: MaintenanceKind) -> u8 {
    match kind {
        MaintenanceKind::Migrate => 0,
        MaintenanceKind::Pause => 1,
        MaintenanceKind::Terminate => 2,
        MaintenanceKind::Renumber => 3,
    }
}

fn decode_maintenance_kind(v: u8) -> Result<MaintenanceKind, GuestFsSnapshotDecodeError> {
    match v {
        0 => Ok(MaintenanceKind::Migrate),
        1 => Ok(MaintenanceKind::Pause),
        2 => Ok(MaintenanceKind::Terminate),
        3 => Ok(MaintenanceKind::Renumber),
        other => Err(GuestFsSnapshotDecodeError(format!(
            "unknown MaintenanceKind tag {other}"
        ))),
    }
}

fn encode_tx_kind(kind: TxKind) -> u8 {
    match kind {
        TxKind::Snapshot => 0,
        TxKind::Fork => 1,
    }
}

fn decode_tx_kind(v: u8) -> Result<TxKind, GuestFsSnapshotDecodeError> {
    match v {
        0 => Ok(TxKind::Snapshot),
        1 => Ok(TxKind::Fork),
        other => Err(GuestFsSnapshotDecodeError(format!(
            "unknown TxKind tag {other}"
        ))),
    }
}

fn write_u32(out: &mut Vec<u8>, len: usize) {
    let v = u32::try_from(len).expect("guestfs snapshot collection length fits in u32");
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_u32(out, s.len());
    out.extend_from_slice(s.as_bytes());
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], GuestFsSnapshotDecodeError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| GuestFsSnapshotDecodeError("length overflow".into()))?;
        if end > self.buf.len() {
            return Err(GuestFsSnapshotDecodeError(format!(
                "unexpected EOF (need {len} bytes, {} remaining)",
                self.remaining()
            )));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, GuestFsSnapshotDecodeError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_bool(&mut self, field: &str) -> Result<bool, GuestFsSnapshotDecodeError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(GuestFsSnapshotDecodeError(format!(
                "invalid bool {other} for {field}"
            ))),
        }
    }

    fn read_u16(&mut self) -> Result<u16, GuestFsSnapshotDecodeError> {
        let b: [u8; 2] = self.read_bytes(2)?.try_into().unwrap();
        Ok(u16::from_le_bytes(b))
    }

    fn read_u32(&mut self) -> Result<u32, GuestFsSnapshotDecodeError> {
        let b: [u8; 4] = self.read_bytes(4)?.try_into().unwrap();
        Ok(u32::from_le_bytes(b))
    }

    fn read_i32(&mut self) -> Result<i32, GuestFsSnapshotDecodeError> {
        let b: [u8; 4] = self.read_bytes(4)?.try_into().unwrap();
        Ok(i32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64, GuestFsSnapshotDecodeError> {
        let b: [u8; 8] = self.read_bytes(8)?.try_into().unwrap();
        Ok(u64::from_le_bytes(b))
    }

    fn read_count(&mut self, field: &str) -> Result<usize, GuestFsSnapshotDecodeError> {
        let n = self.read_u32()? as usize;
        if n > MAX_COLLECTION_LEN {
            return Err(GuestFsSnapshotDecodeError(format!(
                "{field} count {n} exceeds limit {MAX_COLLECTION_LEN}"
            )));
        }
        Ok(n)
    }

    fn read_str(&mut self) -> Result<String, GuestFsSnapshotDecodeError> {
        let len = self.read_u32()? as usize;
        if len > MAX_BYTE_BLOB_LEN {
            return Err(GuestFsSnapshotDecodeError(format!(
                "string length {len} exceeds limit"
            )));
        }
        let raw = self.read_bytes(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| GuestFsSnapshotDecodeError("invalid UTF-8 string".into()))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use rvisor_kernel_abi::signal::{SIGKILL, SIGUSR1, SIGUSR2};
    use rvisor_kernel_fs::OpenFlags;

    use super::*;

    fn sample_state() -> GuestFsSnapshotState {
        let mut acked = BTreeSet::new();
        acked.insert("maint-1".to_owned());

        let mut snap_opts = BTreeMap::new();
        snap_opts.insert("label".to_owned(), "ckpt-1".to_owned());

        let mut fork_opts = BTreeMap::new();
        fork_opts.insert("region".to_owned(), "us-east".to_owned());

        GuestFsSnapshotState {
            events: EventCounters {
                cloned: 2,
                resumed: 5,
                maintenance: 1,
                generation: 8,
            },
            lifetime: Lifetime::Seconds(3600),
            next_tx_gen: 42,
            signals: vec![
                SavedSignalRegistration {
                    tgid: 1,
                    event: EventKey::Resumed,
                    signo: SIGUSR1,
                },
                SavedSignalRegistration {
                    tgid: 1,
                    event: EventKey::Cloned,
                    signo: SIGUSR2,
                },
            ],
            holds: vec![SavedHold {
                open_id: 10,
                kind: MaintenanceKind::Pause,
                max_ms: 5000,
                acked_events: acked,
            }],
            open_fds: vec![
                GuestFsOpenFd {
                    fd: 3,
                    rel_path: "events".into(),
                    open_flags: OpenFlags::RDONLY.bits(),
                    cloexec: true,
                    offset: 0,
                    desc_id: 1,
                    attr_open_id: Some(9),
                },
                GuestFsOpenFd {
                    fd: 4,
                    rel_path: "hold".into(),
                    open_flags: OpenFlags::RDWR.bits(),
                    cloexec: false,
                    offset: 0,
                    desc_id: 2,
                    attr_open_id: Some(10),
                },
                GuestFsOpenFd {
                    fd: 5,
                    rel_path: "snapshot".into(),
                    open_flags: OpenFlags::RDWR.bits(),
                    cloexec: false,
                    offset: 0,
                    desc_id: 3,
                    attr_open_id: Some(11),
                },
                GuestFsOpenFd {
                    fd: 6,
                    rel_path: "fork".into(),
                    open_flags: OpenFlags::RDWR.bits(),
                    cloexec: true,
                    offset: 4,
                    desc_id: 4,
                    attr_open_id: Some(12),
                },
                GuestFsOpenFd {
                    fd: 7,
                    rel_path: "".into(),
                    open_flags: OpenFlags::RDONLY.bits(),
                    cloexec: false,
                    offset: 0,
                    desc_id: 5,
                    attr_open_id: None,
                },
                GuestFsOpenFd {
                    fd: 8,
                    rel_path: "meta".into(),
                    open_flags: (OpenFlags::RDONLY | OpenFlags::PATH).bits(),
                    cloexec: true,
                    offset: 0,
                    desc_id: 6,
                    attr_open_id: None,
                },
                // dup() of fd 4 (`hold`): same desc_id and OFD fields, different cloexec
                GuestFsOpenFd {
                    fd: 9,
                    rel_path: "hold".into(),
                    open_flags: OpenFlags::RDWR.bits(),
                    cloexec: true,
                    offset: 0,
                    desc_id: 2,
                    attr_open_id: Some(10),
                },
            ],
            events_open_seen: vec![(9, 8)],
            transactions: vec![
                SavedTxEntry {
                    open_id: 11,
                    kind: TxKind::Snapshot,
                    tx_gen: 40,
                    submitted_epoch: 1,
                    request: TxRequest::Snapshot(SnapshotTxRequest {
                        mode: Some("full".into()),
                        options: snap_opts,
                    }),
                    status: SavedTxStatus::Pending,
                },
                SavedTxEntry {
                    open_id: 12,
                    kind: TxKind::Fork,
                    tx_gen: 41,
                    submitted_epoch: 1,
                    request: TxRequest::Fork(ForkTxRequest { options: fork_opts }),
                    status: SavedTxStatus::Ready(b"role parent\n".to_vec()),
                },
            ],
            ready: true,
        }
    }

    #[test]
    fn codec_round_trip_and_corrupt_rejection() {
        let state = sample_state();
        assert!(!state.is_empty());
        let encoded = state.encode_bytes();
        let decoded = GuestFsSnapshotState::decode_bytes(&encoded).expect("decode valid state");
        assert_eq!(decoded, state);

        // Deterministic encoding
        assert_eq!(decoded.encode_bytes(), encoded);

        // Empty default state round-trips and reports is_empty()
        let empty = GuestFsSnapshotState::default();
        assert!(empty.is_empty());
        assert_eq!(
            GuestFsSnapshotState::decode_bytes(&empty.encode_bytes()).unwrap(),
            empty
        );

        // Bad magic rejected
        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(GuestFsSnapshotState::decode_bytes(&bad_magic).is_err());

        // Unsupported version rejected
        let mut bad_ver = encoded.clone();
        bad_ver[4] = 99;
        assert!(GuestFsSnapshotState::decode_bytes(&bad_ver).is_err());

        // Truncated payload rejected
        assert!(GuestFsSnapshotState::decode_bytes(&encoded[..encoded.len() - 1]).is_err());
        assert!(GuestFsSnapshotState::decode_bytes(&encoded[..3]).is_err());

        // Trailing bytes rejected
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(GuestFsSnapshotState::decode_bytes(&trailing).is_err());

        // Uncatchable signal (SIGKILL) rejected
        let mut bad_sig = state.clone();
        bad_sig.signals[0].signo = SIGKILL;
        assert!(GuestFsSnapshotState::decode_bytes(&bad_sig.encode_bytes()).is_err());

        // Path traversal in rel_path rejected
        let mut bad_path = state.clone();
        bad_path.open_fds[0].rel_path = "../etc/passwd".into();
        assert!(GuestFsSnapshotState::decode_bytes(&bad_path.encode_bytes()).is_err());

        let mut abs_path = state.clone();
        abs_path.open_fds[0].rel_path = "/events".into();
        assert!(GuestFsSnapshotState::decode_bytes(&abs_path.encode_bytes()).is_err());
    }

    #[test]
    fn decode_rejects_duplicates_disagreeing_dups_and_mismatched_open_id_bindings() {
        let base = sample_state();

        // 1. Duplicate fd number
        let mut dup_fd = base.clone();
        dup_fd.open_fds.push(GuestFsOpenFd {
            fd: 3,
            rel_path: "meta".into(),
            open_flags: OpenFlags::RDONLY.bits(),
            cloexec: false,
            offset: 0,
            desc_id: 99,
            attr_open_id: None,
        });
        assert!(GuestFsSnapshotState::decode_bytes(&dup_fd.encode_bytes()).is_err());

        // 2. Duplicate (tgid, event) in signals
        let mut dup_sig = base.clone();
        dup_sig.signals.push(SavedSignalRegistration {
            tgid: 1,
            event: EventKey::Resumed,
            signo: SIGUSR2,
        });
        assert!(GuestFsSnapshotState::decode_bytes(&dup_sig.encode_bytes()).is_err());

        // 3. Duplicate open_id in holds
        let mut dup_hold = base.clone();
        let hold0 = dup_hold.holds[0].clone();
        dup_hold.holds.push(hold0);
        assert!(GuestFsSnapshotState::decode_bytes(&dup_hold.encode_bytes()).is_err());

        // 4. Duplicate open_id in events_open_seen
        let mut dup_seen = base.clone();
        dup_seen.events_open_seen.push((9, 9));
        assert!(GuestFsSnapshotState::decode_bytes(&dup_seen.encode_bytes()).is_err());

        // 5. Duplicate open_id in transactions
        let mut dup_tx = base.clone();
        let tx0 = dup_tx.transactions[0].clone();
        dup_tx.transactions.push(tx0);
        assert!(GuestFsSnapshotState::decode_bytes(&dup_tx.encode_bytes()).is_err());

        // 6. dup()ed open_fds sharing desc_id disagreeing on rel_path / open_flags / offset / attr_open_id
        let mut bad_dup_path = base.clone();
        bad_dup_path.open_fds[6].rel_path = "events".into();
        assert!(GuestFsSnapshotState::decode_bytes(&bad_dup_path.encode_bytes()).is_err());

        let mut bad_dup_flags = base.clone();
        bad_dup_flags.open_fds[6].open_flags = OpenFlags::RDONLY.bits();
        assert!(GuestFsSnapshotState::decode_bytes(&bad_dup_flags.encode_bytes()).is_err());

        let mut bad_dup_offset = base.clone();
        bad_dup_offset.open_fds[6].offset = 123;
        assert!(GuestFsSnapshotState::decode_bytes(&bad_dup_offset.encode_bytes()).is_err());

        let mut bad_dup_attr = base.clone();
        bad_dup_attr.open_fds[6].attr_open_id = Some(999);
        assert!(GuestFsSnapshotState::decode_bytes(&bad_dup_attr.encode_bytes()).is_err());

        // 7. Distinct desc_ids claiming the same attr_open_id
        let mut aliased_attr = base.clone();
        aliased_attr.open_fds.push(GuestFsOpenFd {
            fd: 10,
            rel_path: "hold".into(),
            open_flags: OpenFlags::RDWR.bits(),
            cloexec: false,
            offset: 0,
            desc_id: 77,
            attr_open_id: Some(10),
        });
        assert!(GuestFsSnapshotState::decode_bytes(&aliased_attr.encode_bytes()).is_err());

        // 8. O_PATH FD carrying attr_open_id
        let mut opath_attr = base.clone();
        opath_attr.open_fds.push(GuestFsOpenFd {
            fd: 10,
            rel_path: "hold".into(),
            open_flags: (OpenFlags::RDONLY | OpenFlags::PATH).bits(),
            cloexec: false,
            offset: 0,
            desc_id: 78,
            attr_open_id: Some(777),
        });
        assert!(GuestFsSnapshotState::decode_bytes(&opath_attr.encode_bytes()).is_err());

        // 9. Mismatched open_id bindings:
        //    - SavedHold pointing to "events" (open_id 9)
        let mut hold_on_events = base.clone();
        hold_on_events.holds[0].open_id = 9;
        assert!(GuestFsSnapshotState::decode_bytes(&hold_on_events.encode_bytes()).is_err());

        //    - SavedHold pointing to an O_PATH FD (no attr_open_id)
        let mut hold_on_opath = base.clone();
        hold_on_opath.open_fds[1].open_flags |= OpenFlags::PATH.bits();
        hold_on_opath.open_fds[1].attr_open_id = None;
        hold_on_opath.open_fds[6].open_flags |= OpenFlags::PATH.bits();
        hold_on_opath.open_fds[6].attr_open_id = None;
        assert!(GuestFsSnapshotState::decode_bytes(&hold_on_opath.encode_bytes()).is_err());

        //    - events_open_seen pointing to "hold" (open_id 10)
        let mut seen_on_hold = base.clone();
        seen_on_hold.events_open_seen[0].0 = 10;
        assert!(GuestFsSnapshotState::decode_bytes(&seen_on_hold.encode_bytes()).is_err());

        //    - Snapshot tx pointing to "fork" (open_id 12)
        let mut snap_on_fork = base.clone();
        snap_on_fork.transactions[0].open_id = 12;
        assert!(GuestFsSnapshotState::decode_bytes(&snap_on_fork.encode_bytes()).is_err());

        //    - Fork tx pointing to "snapshot" (open_id 11)
        let mut fork_on_snap = base.clone();
        fork_on_snap.transactions[1].open_id = 11;
        assert!(GuestFsSnapshotState::decode_bytes(&fork_on_snap.encode_bytes()).is_err());

        //    - Dangling open_id not present in open_fds
        let mut dangling_hold = base;
        dangling_hold.holds[0].open_id = 9999;
        assert!(GuestFsSnapshotState::decode_bytes(&dangling_hold.encode_bytes()).is_err());
    }

    #[test]
    fn decode_v1_blob_defaults_ready_false_and_v2_round_trips_ready() {
        let mut state = sample_state();
        state.ready = true;
        let v2_bytes = state.encode_bytes();
        assert_eq!(u16::from_le_bytes([v2_bytes[4], v2_bytes[5]]), 2);

        // Strip trailing v2 ready byte and rewrite version header to 1 to form a v1 blob.
        let mut v1_bytes = v2_bytes[..v2_bytes.len() - 1].to_vec();
        v1_bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        let v1_bytes_for_not_ready = v1_bytes.clone();

        let decoded_v1 = GuestFsSnapshotState::decode_bytes(&v1_bytes).expect("decode v1 blob");
        let mut expected_v1 = state.clone();
        expected_v1.ready = false;
        assert_eq!(decoded_v1, expected_v1);

        // Version 1 blob with an extra trailing byte must still be rejected.
        let mut v1_trailing = v1_bytes.clone();
        v1_trailing.push(1);
        assert!(GuestFsSnapshotState::decode_bytes(&v1_trailing).is_err());

        // Version 0 rejected.
        let mut v0_bytes = v1_bytes;
        v0_bytes[4..6].copy_from_slice(&0u16.to_le_bytes());
        assert!(GuestFsSnapshotState::decode_bytes(&v0_bytes).is_err());

        // Invalid boolean tag for v2 ready byte rejected.
        let mut bad_ready = v2_bytes;
        *bad_ready.last_mut().unwrap() = 2;
        assert!(GuestFsSnapshotState::decode_bytes(&bad_ready).is_err());

        // Ready-only state is non-empty and round-trips.
        let mut not_ready = state.clone();
        not_ready.ready = false;
        assert_eq!(not_ready.encode_bytes(), v1_bytes_for_not_ready);

        let ready_only = GuestFsSnapshotState {
            ready: true,
            ..GuestFsSnapshotState::default()
        };
        assert!(!ready_only.is_empty());
        assert_eq!(
            GuestFsSnapshotState::decode_bytes(&ready_only.encode_bytes()).unwrap(),
            ready_only
        );
    }
}
