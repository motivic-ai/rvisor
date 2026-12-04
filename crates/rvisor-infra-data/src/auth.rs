//! Namespace authorization rules for authenticated `RVDT` connections.
//!
//! One table, one pure rule: namespaces starting with [`RESERVED_NAMESPACE_PREFIX`]
//! (`"rvisor."`) are reserved for control-plane callers (`api` full access,
//! `autoscaler` read-only) and peer data nodes; all other namespaces remain open to
//! every admitted role. Listeners without TLS carry [`Caller::None`] and apply no
//! namespace check.
//!
//! A request sent under a job's grant carries [`Caller::Job`] and is held to the grant:
//! [`grant_rule`] says what each opcode needs, and [`JobGrant::check_object`] looks for it
//! among the grant's entries.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_infra_svid::{SvidId, SvidRole, SvidRoleKind};
use rvisor_protocol::{
    DATA_GRANT_OP_DELETE, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DataGrant, DataGrantEntry,
};

use crate::catalog::JobFence;
use crate::error::DataError;
use crate::proto::{ObjectKind, Opcode};

/// Namespace prefix reserved for control-plane state (`"rvisor."`).
pub const RESERVED_NAMESPACE_PREFIX: &str = "rvisor.";

/// Counts the times a job's fence has risen, so a handle reads the fence again only then.
#[derive(Debug, Default)]
pub struct FenceCell {
    pub(crate) order: std::sync::RwLock<()>,
    moves: AtomicU64,
}

impl FenceCell {
    pub fn moved(&self) {
        self.moves.fetch_add(1, Ordering::Release);
    }

    pub fn moves(&self) -> u64 {
        self.moves.load(Ordering::Acquire)
    }
}

pub(crate) fn check_grant_expiry(
    job: rvisor_protocol::JobId,
    not_after: u64,
    now_ms: u64,
) -> Result<(), DataError> {
    if now_ms > not_after {
        return Err(DataError::Unauthorized(format!(
            "the grant for {job} expired"
        )));
    }
    Ok(())
}

/// A grant that a connection presented with `GrantPresent` and the service verified.
#[derive(Debug)]
pub struct JobGrant {
    grant: DataGrant,
    /// The job's cell and its count when this grant last stood at or above the job's fence.
    fence: Option<(Arc<FenceCell>, AtomicU64)>,
    /// Log index of the raise this grant was admitted at or after: what the log ordered below
    /// it is applied to an object before this grant reads the object.
    raised_at: u64,
}

impl PartialEq for JobGrant {
    fn eq(&self, other: &Self) -> bool {
        self.grant == other.grant
    }
}

impl Eq for JobGrant {}

impl JobGrant {
    pub fn new(grant: DataGrant) -> Self {
        Self {
            grant,
            fence: None,
            raised_at: 0,
        }
    }

    /// A grant that stood at or above its job's fence when `cell` counted `moves`, with the log
    /// index `raised_at` of the record that last raised the job's committed fence.
    pub fn fenced(grant: DataGrant, cell: Arc<FenceCell>, moves: u64, raised_at: u64) -> Self {
        Self {
            grant,
            raised_at,
            fence: Some((cell, AtomicU64::new(moves))),
        }
    }

    pub fn fence(&self) -> JobFence {
        JobFence {
            incarnation: self.grant.incarnation,
            epoch: self.grant.epoch.0,
        }
    }

    /// The cell's count when the job's fence has risen since this grant last compared with it.
    #[inline]
    pub fn fence_moves(&self) -> Option<u64> {
        let (cell, seen) = self.fence.as_ref()?;
        let moves = cell.moves();
        (moves != seen.load(Ordering::Relaxed)).then_some(moves)
    }

    #[inline]
    pub fn raised_at(&self) -> u64 {
        self.raised_at
    }

    /// Records that the grant still stood at or above the fence when the cell counted `moves`.
    pub fn fence_holds_at(&self, moves: u64) {
        if let Some((_, seen)) = &self.fence {
            seen.store(moves, Ordering::Relaxed);
        }
    }

    pub fn grant(&self) -> &DataGrant {
        &self.grant
    }

    /// Refuses once the node's clock is past the grant's `not_after_unix_ms`.
    #[inline]
    pub fn check_live(&self, now_ms: u64) -> Result<(), DataError> {
        check_grant_expiry(self.grant.job_id, self.grant.not_after_unix_ms, now_ms)
    }

    fn entry(&self, object_id: u64, kind: ObjectKind) -> Option<&DataGrantEntry> {
        let entries = &self.grant.entries;
        entries
            .binary_search_by_key(&(object_id, kind as u8), |e| (e.object_id, e.kind))
            .ok()
            .map(|idx| &entries[idx])
    }

    /// Whether the grant has an entry for this object, whatever its operation bits.
    pub fn names_object(&self, object_id: u64, kind: ObjectKind, namespace: &str) -> bool {
        namespace == self.grant.namespace && self.entry(object_id, kind).is_some()
    }

    /// Check `opcode` on object `object_id`, which the catalog says is a `kind` in `namespace`.
    ///
    /// An object the grant does not name, under that kind and in the grant's namespace, answers
    /// as an id that does not exist. An object it names without the operation's bit answers
    /// `Unauthorized`.
    pub fn check_object(
        &self,
        opcode: Opcode,
        object_id: u64,
        kind: ObjectKind,
        namespace: &str,
        now_ms: u64,
    ) -> Result<(), DataError> {
        self.check_live(now_ms)?;
        self.check_object_permission(opcode, object_id, kind, namespace)
    }

    pub(crate) fn check_object_permission(
        &self,
        opcode: Opcode,
        object_id: u64,
        kind: ObjectKind,
        namespace: &str,
    ) -> Result<(), DataError> {
        let entry = self
            .entry(object_id, kind)
            .filter(|_| namespace == self.grant.namespace)
            .ok_or_else(|| DataError::NotFound(format!("object {object_id} not found")))?;
        let allowed = match grant_rule(opcode) {
            GrantRule::Bit(bit) => entry.ops & bit != 0,
            GrantRule::AnyBit => entry.ops & (DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE) != 0,
            GrantRule::Named => true,
            GrantRule::Free | GrantRule::Never => false,
        };
        if allowed {
            return Ok(());
        }
        Err(DataError::Unauthorized(format!(
            "the grant for {} does not allow {opcode:?} on object {object_id}",
            self.grant.job_id
        )))
    }
}

/// What a request under a job's grant needs in order to run `opcode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantRule {
    /// An entry for the object with this operation bit.
    Bit(u8),
    /// An entry for the object with operation bit 0 or bit 1.
    AnyBit,
    /// An entry for the object the request names, with any bit.
    Named,
    /// Nothing: the request touches no object.
    Free,
    /// Refused under a grant.
    Never,
}

/// The rule for each opcode, by the table in `rvisor_protocol::data_grant`.
///
/// Exhaustive over every [`Opcode`] variant so a new opcode has to be classified here.
pub const fn grant_rule(opcode: Opcode) -> GrantRule {
    match opcode {
        Opcode::Hello | Opcode::Ping | Opcode::CancelStream => GrantRule::Free,

        Opcode::CreateOrOpenObject | Opcode::OpenObject => GrantRule::Named,
        Opcode::DeleteObject => GrantRule::Bit(DATA_GRANT_OP_DELETE),

        Opcode::RingStats | Opcode::QueueStats => GrantRule::AnyBit,

        Opcode::RingFetch
        | Opcode::RingSeek
        | Opcode::QueueGet
        | Opcode::QueueAck
        | Opcode::QueueNack
        | Opcode::QueuePeek
        | Opcode::DictGet
        | Opcode::DictKeys
        | Opcode::DictScan
        | Opcode::DictLen
        | Opcode::CounterGet
        | Opcode::LockCheck
        | Opcode::FutureAwait
        | Opcode::FutureSubscribe
        | Opcode::FutureAckNotification => GrantRule::Bit(DATA_GRANT_OP_READ),

        Opcode::RingAppend
        | Opcode::QueuePut
        | Opcode::DictPut
        | Opcode::DictDelete
        | Opcode::DictCas
        | Opcode::DictTx
        | Opcode::DictClear
        | Opcode::CounterAdd
        | Opcode::CounterSet
        | Opcode::CounterCas
        | Opcode::LockAcquire
        | Opcode::LockRelease
        | Opcode::LockRenew
        | Opcode::FutureResolve => GrantRule::Bit(DATA_GRANT_OP_WRITE),

        // Sessions wait for the grant's fence; the rest is never a job's to call.
        Opcode::OpenSession
        | Opcode::HeartbeatSession
        | Opcode::CloseSession
        | Opcode::SessionOpenFenced
        | Opcode::ListObjects
        | Opcode::ObjectScan
        | Opcode::BlobRoots
        | Opcode::GrantPresent
        | Opcode::SyncDictDelta
        | Opcode::SyncCounterDelta => GrantRule::Never,
    }
}

/// Authenticated peer identity carried on a client connection after the mTLS handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller<'g> {
    /// Listener without TLS (plaintext TCP or Unix domain socket): no identity, all ops allowed.
    None,
    /// Peer `rvisor-infra-data` node (`SvidRole::Log` on the expected data shard in the
    /// verified trust domain): allowed all ops for cross-region sync and `Global` forwarding.
    DataNode,
    /// Any other admitted SPIFFE workload role.
    Role(SvidRoleKind),
    /// A `worker` peer acting for one job, under the grant it presented for it.
    Job(&'g JobGrant),
}

impl Caller<'_> {
    /// The role the namespace rules apply to, if any. A job acts through its worker.
    const fn rule_role(self) -> Option<SvidRoleKind> {
        match self {
            Self::None | Self::DataNode => None,
            Self::Role(role) => Some(role),
            Self::Job(_) => Some(SvidRoleKind::Worker),
        }
    }

    /// Classify a verified client [`SvidId`] after the mTLS handshake.
    ///
    /// A peer presenting `SvidRole::Log` on `expected_shard` (when `Some`, and matching
    /// `expected_trust_domain` when supplied; the TLS verifier also enforces the trust domain)
    /// is classified as [`Caller::DataNode`]. When `expected_shard` is `None`, no peer is
    /// classified as a data node (fail closed) and `SvidRole::Log` remains `Caller::Role(Log)`.
    /// This matches [`crate::DataPeerShardServerVerifier`] so cross-region data peers can sync
    /// and forward `Global` operations while non-data `Log` shards (such as `rvisor-infra-log`
    /// shard `"0"`) remain classified as `Caller::Role(Log)`.
    pub fn from_verified_svid(
        svid: &SvidId,
        expected_trust_domain: Option<&str>,
        expected_shard: Option<&str>,
    ) -> Result<Self, DataError> {
        if let Some(td) = expected_trust_domain
            && svid.trust_domain != td
        {
            return Err(DataError::Unauthorized(format!(
                "peer SVID trust domain '{}' does not match expected '{td}'",
                svid.trust_domain
            )));
        }
        let role = svid.role().map_err(|e| {
            DataError::Unauthorized(format!("failed to parse verified peer SVID role: {e}"))
        })?;
        Ok(match role {
            SvidRole::Log { ref shard, .. } if expected_shard == Some(shard.as_str()) => {
                Self::DataNode
            }
            other => Self::Role(other.kind()),
        })
    }
}

/// Access level granted to a SPIFFE role on reserved (`rvisor.*`) namespaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReservedAccess {
    /// Every opcode refused.
    None,
    /// Read opcodes only (section 6 of `WIRE_PROTOCOL.md`).
    ReadOnly,
    /// Every opcode allowed.
    ReadWrite,
}

/// Per-role access table for namespaces starting with [`RESERVED_NAMESPACE_PREFIX`].
pub const RESERVED_ROLE_RULES: &[(SvidRoleKind, ReservedAccess)] = &[
    (SvidRoleKind::Api, ReservedAccess::ReadWrite),
    (SvidRoleKind::Autoscaler, ReservedAccess::ReadOnly),
    (SvidRoleKind::Worker, ReservedAccess::None),
    (SvidRoleKind::Switch, ReservedAccess::None),
    (SvidRoleKind::Edge, ReservedAccess::None),
    (SvidRoleKind::Scheduler, ReservedAccess::None),
    (SvidRoleKind::Log, ReservedAccess::None),
    (SvidRoleKind::Membership, ReservedAccess::None),
];

/// Canonical lowercase name of a SPIFFE workload role kind.
pub const fn role_name(role: SvidRoleKind) -> &'static str {
    match role {
        SvidRoleKind::Worker => "worker",
        SvidRoleKind::Switch => "switch",
        SvidRoleKind::Edge => "edge",
        SvidRoleKind::Api => "api",
        SvidRoleKind::Scheduler => "scheduler",
        SvidRoleKind::Log => "log",
        SvidRoleKind::Membership => "membership",
        SvidRoleKind::Autoscaler => "autoscaler",
    }
}

/// Look up the [`ReservedAccess`] granted to `role` in [`RESERVED_ROLE_RULES`].
pub const fn reserved_access_for_role(role: SvidRoleKind) -> ReservedAccess {
    let mut i = 0;
    while i < RESERVED_ROLE_RULES.len() {
        let (kind, access) = RESERVED_ROLE_RULES[i];
        if kind as u8 == role as u8 {
            return access;
        }
        i += 1;
    }
    ReservedAccess::None
}

/// Returns `true` if `namespace` starts with [`RESERVED_NAMESPACE_PREFIX`].
#[inline]
pub fn is_reserved_namespace(namespace: &str) -> bool {
    namespace.starts_with(RESERVED_NAMESPACE_PREFIX)
}

/// Returns `true` if `caller` is permitted to read objects in a reserved namespace.
#[inline]
pub const fn can_read_reserved(caller: Caller<'_>) -> bool {
    match caller.rule_role() {
        None => true,
        Some(role) => !matches!(reserved_access_for_role(role), ReservedAccess::None),
    }
}

/// Returns `true` for the pure read opcodes allowed to a read-only role on reserved namespaces.
///
/// `RingSeek` mutates server-stored reader cursors and is intentionally excluded; `RingFetch`
/// with a non-empty `reader_id` is additionally gated by [`authorize_reserved_write`].
///
/// Exhaustive over every [`Opcode`] variant so adding a new opcode to `proto.rs` without
/// classifying it fails to compile.
pub const fn is_read_opcode(opcode: Opcode) -> bool {
    match opcode {
        // Pure read opcodes
        Opcode::ListObjects
        | Opcode::OpenObject
        | Opcode::ObjectScan
        | Opcode::RingFetch
        | Opcode::RingStats
        | Opcode::QueueStats
        | Opcode::QueuePeek
        | Opcode::DictGet
        | Opcode::DictKeys
        | Opcode::DictScan
        | Opcode::DictLen
        | Opcode::CounterGet
        | Opcode::LockCheck
        | Opcode::FutureAwait => true,

        // Non-read opcodes (mutations, cursor seeks, sync, and connection/session control)
        Opcode::Hello
        | Opcode::Ping
        | Opcode::OpenSession
        | Opcode::HeartbeatSession
        | Opcode::CloseSession
        | Opcode::CreateOrOpenObject
        | Opcode::DeleteObject
        | Opcode::CancelStream
        | Opcode::BlobRoots
        | Opcode::SessionOpenFenced
        | Opcode::GrantPresent
        | Opcode::RingAppend
        | Opcode::RingSeek
        | Opcode::QueuePut
        | Opcode::QueueGet
        | Opcode::QueueAck
        | Opcode::QueueNack
        | Opcode::DictPut
        | Opcode::DictDelete
        | Opcode::DictCas
        | Opcode::DictTx
        | Opcode::DictClear
        | Opcode::CounterAdd
        | Opcode::CounterSet
        | Opcode::CounterCas
        | Opcode::LockAcquire
        | Opcode::LockRelease
        | Opcode::LockRenew
        | Opcode::FutureResolve
        | Opcode::FutureSubscribe
        | Opcode::FutureAckNotification
        | Opcode::SyncDictDelta
        | Opcode::SyncCounterDelta => false,
    }
}

/// Check whether `caller` may execute `opcode` against `namespace`.
#[inline]
pub fn authorize(caller: Caller<'_>, namespace: &str, opcode: Opcode) -> Result<(), DataError> {
    authorize_reserved(caller, is_reserved_namespace(namespace), opcode)
}

/// Hot-path check using a precomputed `is_reserved` flag stored on `ObjectMeta`.
#[inline]
pub fn authorize_reserved(
    caller: Caller<'_>,
    is_reserved: bool,
    opcode: Opcode,
) -> Result<(), DataError> {
    if !is_reserved {
        return Ok(());
    }
    authorize_reserved_slow(caller, opcode)
}

/// Check whether `caller` may modify state in a reserved namespace (used when a read opcode
/// takes parameters that mutate state, such as `RingFetch` with a non-empty `reader_id`).
#[inline]
pub fn authorize_reserved_write(
    caller: Caller<'_>,
    is_reserved: bool,
    opcode: Opcode,
) -> Result<(), DataError> {
    if !is_reserved {
        return Ok(());
    }
    authorize_reserved_write_slow(caller, opcode)
}

/// Cross-region CRDT sync opcodes (`SyncDictDelta`, `SyncCounterDelta`) are permitted only on
/// unauthenticated listeners ([`Caller::None`]) or from peer `rvisor-infra-data` nodes
/// ([`Caller::DataNode`]), regardless of namespace.
pub fn authorize_sync(caller: Caller<'_>, opcode: Opcode) -> Result<(), DataError> {
    match caller {
        Caller::None | Caller::DataNode => Ok(()),
        Caller::Role(role) => Err(DataError::Unauthorized(format!(
            "role '{}' is not permitted to run {opcode:?}",
            role_name(role)
        ))),
        Caller::Job(grant) => Err(DataError::Unauthorized(format!(
            "the grant for {} does not allow {opcode:?}",
            grant.grant().job_id
        ))),
    }
}

/// `BlobRoots` lists the content hash of every spilled value in every namespace, so on an mTLS
/// listener it answers only callers that may modify reserved namespaces (the collector presents
/// an `api` identity).
pub fn authorize_blob_roots(caller: Caller<'_>) -> Result<(), DataError> {
    let Some(role) = caller.rule_role() else {
        return Ok(());
    };
    if matches!(reserved_access_for_role(role), ReservedAccess::ReadWrite) {
        return Ok(());
    }
    Err(DataError::Unauthorized(format!(
        "role '{}' is not permitted to run BlobRoots",
        role_name(role)
    )))
}

/// Session lifecycle opcodes (`OpenSession`, `SessionOpenFenced`, `HeartbeatSession`,
/// `CloseSession`) are permitted only on unauthenticated listeners ([`Caller::None`]),
/// peer `rvisor-infra-data` nodes ([`Caller::DataNode`]), and control/execution roles
/// (`Api`, `Worker`, `Scheduler`). Read-only or non-session roles (`Autoscaler`, `Edge`,
/// `Switch`, non-data `Log`, `Membership`) and job grants ([`Caller::Job`]) are rejected.
pub fn authorize_session_op(caller: Caller<'_>, opcode: Opcode) -> Result<(), DataError> {
    match caller {
        Caller::None
        | Caller::DataNode
        | Caller::Role(SvidRoleKind::Api | SvidRoleKind::Worker | SvidRoleKind::Scheduler) => {
            Ok(())
        }
        Caller::Role(role) => Err(DataError::Unauthorized(format!(
            "role '{}' is not permitted to run {opcode:?}",
            role_name(role)
        ))),
        Caller::Job(grant) => Err(DataError::Unauthorized(format!(
            "the grant for {} does not allow {opcode:?}",
            grant.grant().job_id
        ))),
    }
}

#[cold]
fn authorize_reserved_slow(caller: Caller<'_>, opcode: Opcode) -> Result<(), DataError> {
    let Some(role) = caller.rule_role() else {
        return Ok(());
    };
    let allowed = match reserved_access_for_role(role) {
        ReservedAccess::ReadWrite => true,
        ReservedAccess::ReadOnly => is_read_opcode(opcode),
        ReservedAccess::None => false,
    };
    if allowed {
        return Ok(());
    }
    Err(DataError::Unauthorized(format!(
        "role '{}' is not permitted to run {:?} on a reserved namespace",
        role_name(role),
        opcode
    )))
}

#[cold]
fn authorize_reserved_write_slow(caller: Caller<'_>, opcode: Opcode) -> Result<(), DataError> {
    let Some(role) = caller.rule_role() else {
        return Ok(());
    };
    if matches!(reserved_access_for_role(role), ReservedAccess::ReadWrite) {
        return Ok(());
    }
    Err(DataError::Unauthorized(format!(
        "role '{}' is not permitted to modify reserved namespace state via {:?}",
        role_name(role),
        opcode
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::StatusCode;
    use crate::tls::{DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD};

    #[test]
    fn every_opcode_has_its_grant_rule() {
        use GrantRule::{AnyBit, Bit, Free, Named, Never};
        let (bit0, bit1) = (Bit(DATA_GRANT_OP_READ), Bit(DATA_GRANT_OP_WRITE));
        let table: &[(Opcode, GrantRule)] = &[
            (Opcode::Hello, Free),
            (Opcode::Ping, Free),
            (Opcode::OpenSession, Never),
            (Opcode::HeartbeatSession, Never),
            (Opcode::CloseSession, Never),
            (Opcode::CreateOrOpenObject, Named),
            (Opcode::DeleteObject, Bit(DATA_GRANT_OP_DELETE)),
            (Opcode::ListObjects, Never),
            (Opcode::CancelStream, Free),
            (Opcode::BlobRoots, Never),
            (Opcode::SessionOpenFenced, Never),
            (Opcode::OpenObject, Named),
            (Opcode::ObjectScan, Never),
            (Opcode::GrantPresent, Never),
            (Opcode::RingAppend, bit1),
            (Opcode::RingFetch, bit0),
            (Opcode::RingSeek, bit0),
            (Opcode::RingStats, AnyBit),
            (Opcode::QueuePut, bit1),
            (Opcode::QueueGet, bit0),
            (Opcode::QueueAck, bit0),
            (Opcode::QueueNack, bit0),
            (Opcode::QueueStats, AnyBit),
            (Opcode::QueuePeek, bit0),
            (Opcode::DictGet, bit0),
            (Opcode::DictPut, bit1),
            (Opcode::DictDelete, bit1),
            (Opcode::DictCas, bit1),
            (Opcode::DictKeys, bit0),
            (Opcode::DictScan, bit0),
            (Opcode::DictTx, bit1),
            (Opcode::DictLen, bit0),
            (Opcode::DictClear, bit1),
            (Opcode::CounterAdd, bit1),
            (Opcode::CounterGet, bit0),
            (Opcode::CounterSet, bit1),
            (Opcode::CounterCas, bit1),
            (Opcode::LockAcquire, bit1),
            (Opcode::LockRelease, bit1),
            (Opcode::LockRenew, bit1),
            (Opcode::LockCheck, bit0),
            (Opcode::FutureResolve, bit1),
            (Opcode::FutureAwait, bit0),
            (Opcode::FutureSubscribe, bit0),
            (Opcode::FutureAckNotification, bit0),
            (Opcode::SyncDictDelta, Never),
            (Opcode::SyncCounterDelta, Never),
        ];
        for &(opcode, rule) in table {
            assert_eq!(grant_rule(opcode), rule, "{opcode:?}");
        }
        // One row per opcode: every raw value that decodes is in the table.
        let known = (0..=u16::MAX).filter_map(Opcode::from_u16).count();
        assert_eq!(table.len(), known);
    }

    #[test]
    fn exhaustive_opcode_rule_table() {
        // Every Opcode in proto.rs must appear here with its expected autoscaler permission on a
        // reserved namespace (`true` = read opcode, `false` = refused for autoscaler).
        let table: &[(Opcode, bool)] = &[
            // Control / Session / Catalog (0x00xx)
            (Opcode::Hello, false),
            (Opcode::Ping, false),
            (Opcode::OpenSession, false),
            (Opcode::HeartbeatSession, false),
            (Opcode::CloseSession, false),
            (Opcode::CreateOrOpenObject, false),
            (Opcode::DeleteObject, false),
            (Opcode::ListObjects, true),
            (Opcode::CancelStream, false),
            (Opcode::BlobRoots, false),
            (Opcode::SessionOpenFenced, false),
            (Opcode::OpenObject, true),
            (Opcode::ObjectScan, true),
            (Opcode::GrantPresent, false),
            // Ring (0x01xx)
            (Opcode::RingAppend, false),
            (Opcode::RingFetch, true),
            (Opcode::RingSeek, false),
            (Opcode::RingStats, true),
            // Queue (0x02xx)
            (Opcode::QueuePut, false),
            (Opcode::QueueGet, false),
            (Opcode::QueueAck, false),
            (Opcode::QueueNack, false),
            (Opcode::QueueStats, true),
            (Opcode::QueuePeek, true),
            // Dict (0x03xx)
            (Opcode::DictGet, true),
            (Opcode::DictPut, false),
            (Opcode::DictDelete, false),
            (Opcode::DictCas, false),
            (Opcode::DictKeys, true),
            (Opcode::DictScan, true),
            (Opcode::DictTx, false),
            (Opcode::DictLen, true),
            (Opcode::DictClear, false),
            // Counter (0x04xx)
            (Opcode::CounterAdd, false),
            (Opcode::CounterGet, true),
            (Opcode::CounterSet, false),
            (Opcode::CounterCas, false),
            // Lock (0x05xx)
            (Opcode::LockAcquire, false),
            (Opcode::LockRelease, false),
            (Opcode::LockRenew, false),
            (Opcode::LockCheck, true),
            // Future (0x06xx)
            (Opcode::FutureResolve, false),
            (Opcode::FutureAwait, true),
            (Opcode::FutureSubscribe, false),
            (Opcode::FutureAckNotification, false),
            // Replication & Cross-Region Sync (0x07xx)
            (Opcode::SyncDictDelta, false),
            (Opcode::SyncCounterDelta, false),
        ];

        // Verify the table covers every valid Opcode in `proto.rs` without duplicates.
        let mut all_opcodes = Vec::new();
        for raw in 0..=u16::MAX {
            if let Some(op) = Opcode::from_u16(raw) {
                all_opcodes.push(op);
            }
        }
        assert_eq!(
            table.len(),
            all_opcodes.len(),
            "opcode rule table must classify every Opcode in proto.rs"
        );
        for op in &all_opcodes {
            assert_eq!(
                table.iter().filter(|(t, _)| t == op).count(),
                1,
                "Opcode::{op:?} must appear exactly once in rule table"
            );
        }

        // Verify every SvidRoleKind appears in RESERVED_ROLE_RULES.
        assert_eq!(RESERVED_ROLE_RULES.len(), DEFAULT_DATA_CLIENT_ROLES.len());
        for role in DEFAULT_DATA_CLIENT_ROLES {
            assert_eq!(
                RESERVED_ROLE_RULES
                    .iter()
                    .filter(|(r, _)| *r == role)
                    .count(),
                1,
                "role {role:?} must appear once in RESERVED_ROLE_RULES"
            );
        }

        let reserved_ns = "rvisor.control";
        let ordinary_namespaces = ["", "tenant-a", "rvisor", "rvisor_control", "app.rvisor.x"];

        for &(opcode, expect_autoscaler_ok) in table {
            assert_eq!(
                is_read_opcode(opcode),
                expect_autoscaler_ok,
                "is_read_opcode mismatch for {opcode:?}"
            );

            // Unauthenticated (no TLS), peer DataNode, and Api are allowed everything.
            assert!(authorize(Caller::None, reserved_ns, opcode).is_ok());
            assert!(authorize(Caller::DataNode, reserved_ns, opcode).is_ok());
            assert!(authorize(Caller::Role(SvidRoleKind::Api), reserved_ns, opcode).is_ok());

            // Autoscaler: read opcodes only on reserved namespaces.
            let auto_res = authorize(Caller::Role(SvidRoleKind::Autoscaler), reserved_ns, opcode);
            if expect_autoscaler_ok {
                assert!(
                    auto_res.is_ok(),
                    "autoscaler must be allowed {opcode:?} on reserved namespace"
                );
            } else {
                let err = auto_res.expect_err("autoscaler must be refused non-read on reserved");
                assert_eq!(err.status_code(), StatusCode::Unauthorized);
                let msg = err.to_string();
                assert!(msg.contains("autoscaler"), "msg missing role: {msg}");
                assert!(msg.contains("reserved"), "msg missing reserved: {msg}");
                assert!(!msg.contains("rvisor.control"), "msg leaked ns/name: {msg}");
            }

            // Every other role is refused on reserved namespaces.
            for role in [
                SvidRoleKind::Worker,
                SvidRoleKind::Switch,
                SvidRoleKind::Edge,
                SvidRoleKind::Scheduler,
                SvidRoleKind::Log,
                SvidRoleKind::Membership,
            ] {
                let err = authorize(Caller::Role(role), reserved_ns, opcode)
                    .expect_err("non-control role must be refused on reserved namespace");
                assert_eq!(err.status_code(), StatusCode::Unauthorized);
                let msg = err.to_string();
                assert!(msg.contains(role_name(role)), "msg missing role: {msg}");
                assert!(msg.contains("reserved"), "msg missing reserved: {msg}");
            }

            // Ordinary namespaces remain open to every admitted role.
            for ns in ordinary_namespaces {
                assert!(authorize(Caller::None, ns, opcode).is_ok());
                assert!(authorize(Caller::DataNode, ns, opcode).is_ok());
                for role in DEFAULT_DATA_CLIENT_ROLES {
                    assert!(
                        authorize(Caller::Role(role), ns, opcode).is_ok(),
                        "role {role:?} must be allowed {opcode:?} on ordinary namespace '{ns}'"
                    );
                }
            }
        }
    }

    #[test]
    fn caller_from_verified_svid_classifies_data_nodes_and_roles() {
        let td = "rvisor.test";
        let shard = Some(DEFAULT_DATA_SVID_SHARD);
        let same_region_data =
            SvidId::from_role(td, &SvidRole::log("us-west", DEFAULT_DATA_SVID_SHARD, "n1"))
                .unwrap();
        let cross_region_data =
            SvidId::from_role(td, &SvidRole::log("eu-west", DEFAULT_DATA_SVID_SHARD, "n2"))
                .unwrap();
        let other_log_shard =
            SvidId::from_role(td, &SvidRole::log("us-west", "0", "log-1")).unwrap();
        let api = SvidId::from_role(td, &SvidRole::api("us-west", "api-1")).unwrap();
        let autoscaler = SvidId::from_role(td, &SvidRole::autoscaler("us-west", "as-1")).unwrap();
        let worker = SvidId::from_role(td, &SvidRole::worker("us-west", "w-1")).unwrap();

        assert_eq!(
            Caller::from_verified_svid(&same_region_data, Some(td), shard).unwrap(),
            Caller::DataNode
        );
        assert_eq!(
            Caller::from_verified_svid(&cross_region_data, Some(td), shard).unwrap(),
            Caller::DataNode
        );
        assert_eq!(
            Caller::from_verified_svid(&same_region_data, Some(td), None).unwrap(),
            Caller::Role(SvidRoleKind::Log)
        );
        assert_eq!(
            Caller::from_verified_svid(&other_log_shard, Some(td), shard).unwrap(),
            Caller::Role(SvidRoleKind::Log)
        );
        assert_eq!(
            Caller::from_verified_svid(&api, Some(td), shard).unwrap(),
            Caller::Role(SvidRoleKind::Api)
        );
        assert_eq!(
            Caller::from_verified_svid(&autoscaler, Some(td), shard).unwrap(),
            Caller::Role(SvidRoleKind::Autoscaler)
        );
        assert_eq!(
            Caller::from_verified_svid(&worker, Some(td), shard).unwrap(),
            Caller::Role(SvidRoleKind::Worker)
        );

        let wrong_td = SvidId::from_role("other.td", &SvidRole::api("us-west", "api-1")).unwrap();
        assert_eq!(
            Caller::from_verified_svid(&wrong_td, Some(td), shard)
                .unwrap_err()
                .status_code(),
            StatusCode::Unauthorized
        );

        assert!(authorize_reserved_write(Caller::None, true, Opcode::RingFetch).is_ok());
        assert!(authorize_reserved_write(Caller::DataNode, true, Opcode::RingFetch).is_ok());
        assert!(
            authorize_reserved_write(Caller::Role(SvidRoleKind::Api), true, Opcode::RingFetch)
                .is_ok()
        );
        assert!(
            authorize_reserved_write(
                Caller::Role(SvidRoleKind::Autoscaler),
                false,
                Opcode::RingFetch
            )
            .is_ok()
        );
        assert_eq!(
            authorize_reserved_write(
                Caller::Role(SvidRoleKind::Autoscaler),
                true,
                Opcode::RingFetch
            )
            .unwrap_err()
            .status_code(),
            StatusCode::Unauthorized
        );
        assert_eq!(
            authorize_reserved_write(Caller::Role(SvidRoleKind::Worker), true, Opcode::RingFetch)
                .unwrap_err()
                .status_code(),
            StatusCode::Unauthorized
        );
    }

    #[test]
    fn authorize_sync_allows_only_none_and_data_node() {
        use rvisor_protocol::{Attempt, JobId, PlacementEpoch};

        let sync_opcodes = [Opcode::SyncDictDelta, Opcode::SyncCounterDelta];
        let all_roles = [
            SvidRoleKind::Api,
            SvidRoleKind::Autoscaler,
            SvidRoleKind::Worker,
            SvidRoleKind::Switch,
            SvidRoleKind::Edge,
            SvidRoleKind::Scheduler,
            SvidRoleKind::Log,
            SvidRoleKind::Membership,
        ];
        assert_eq!(all_roles.len(), DEFAULT_DATA_CLIENT_ROLES.len());

        let job_grant = JobGrant::new(DataGrant {
            kid: 1,
            job_id: JobId::new(0, 42),
            incarnation: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            worker_id: 1,
            not_after_unix_ms: u64::MAX,
            ephemeral_kinds: 0,
            audience: "rvisor.test/data".into(),
            namespace: "tenant-a".into(),
            holder: "spiffe://rvisor.test/role/worker/region/us-west/id/w-1".into(),
            entries: Vec::new(),
        });

        for opcode in sync_opcodes {
            assert!(
                authorize_sync(Caller::None, opcode).is_ok(),
                "Caller::None must be allowed {opcode:?}"
            );
            assert!(
                authorize_sync(Caller::DataNode, opcode).is_ok(),
                "Caller::DataNode must be allowed {opcode:?}"
            );

            for role in all_roles {
                let err = authorize_sync(Caller::Role(role), opcode)
                    .expect_err("non-DataNode role must be refused sync");
                assert_eq!(err.status_code(), StatusCode::Unauthorized);
                let msg = err.to_string();
                assert!(
                    msg.contains(role_name(role)),
                    "msg missing role '{}': {msg}",
                    role_name(role)
                );
                assert!(
                    msg.contains(&format!("{opcode:?}")),
                    "msg missing opcode {opcode:?}: {msg}"
                );
            }

            let err = authorize_sync(Caller::Job(&job_grant), opcode)
                .expect_err("Caller::Job must be refused sync");
            assert_eq!(err.status_code(), StatusCode::Unauthorized);
            let msg = err.to_string();
            assert!(
                msg.contains(&job_grant.grant().job_id.to_string()),
                "msg missing job_id: {msg}"
            );
            assert!(
                msg.contains(&format!("{opcode:?}")),
                "msg missing opcode {opcode:?}: {msg}"
            );
        }
    }
}
