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

/// Control-plane reserved namespace (`"rvisor.control"`).
pub const CONTROL_NAMESPACE: &str = "rvisor.control";

/// Billing quota balances dict name inside [`CONTROL_NAMESPACE`] (`"rvisor.billing.quotas"`).
pub const BILLING_QUOTAS_DICT_NAME: &str = "rvisor.billing.quotas";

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

/// Verified raw signed grant bytes and holder SPIFFE URI preserved on [`JobGrant`] for
/// authenticated inter-region forwarding (`Opcode::GrantPresentForwarded`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ForwardedGrant {
    pub(crate) job_id: rvisor_protocol::JobId,
    pub(crate) holder: Box<str>,
    pub(crate) raw_bytes: Box<[u8]>,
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
    /// Original signed grant bytes and verified holder URI for forwarding to a home region.
    forwarded: Option<Arc<ForwardedGrant>>,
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
            forwarded: None,
        }
    }

    /// A grant that stood at or above its job's fence when `cell` counted `moves`, with the log
    /// index `raised_at` of the record that last raised the job's committed fence.
    pub fn fenced(grant: DataGrant, cell: Arc<FenceCell>, moves: u64, raised_at: u64) -> Self {
        Self {
            grant,
            raised_at,
            fence: Some((cell, AtomicU64::new(moves))),
            forwarded: None,
        }
    }

    /// Like [`Self::fenced`], also retaining the exact signed wire bytes for cross-region
    /// forwarding without re-encoding.
    pub(crate) fn fenced_with_raw(
        grant: DataGrant,
        cell: Arc<FenceCell>,
        moves: u64,
        raised_at: u64,
        raw_bytes: &[u8],
    ) -> Self {
        let forwarded = (!raw_bytes.is_empty()).then(|| {
            Arc::new(ForwardedGrant {
                job_id: grant.job_id,
                holder: grant.holder.as_str().into(),
                raw_bytes: raw_bytes.into(),
            })
        });
        Self {
            grant,
            raised_at,
            fence: Some((cell, AtomicU64::new(moves))),
            forwarded,
        }
    }

    #[inline]
    pub(crate) fn forwarded_grant(&self) -> Option<&Arc<ForwardedGrant>> {
        self.forwarded.as_ref()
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
        | Opcode::DictChanges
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
        | Opcode::DictDebit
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
        | Opcode::GrantPresentForwarded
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

/// Returns `true` iff `(namespace, name, kind)` names the single billing quota `Dict`
/// (`rvisor.control` / `rvisor.billing.quotas`) that `SvidRoleKind::Scheduler` may open and debit.
#[inline]
pub fn is_scheduler_billing_quota_target(namespace: &str, name: &str, kind: ObjectKind) -> bool {
    kind == ObjectKind::Dict && namespace == CONTROL_NAMESPACE && name == BILLING_QUOTAS_DICT_NAME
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
        | Opcode::DictChanges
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
        | Opcode::GrantPresentForwarded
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
        | Opcode::DictDebit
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

/// Object-scoped reserved-namespace check.
///
/// Identical to [`authorize_reserved`], except `SvidRoleKind::Scheduler` is permitted
/// `CreateOrOpenObject`, `OpenObject`, and `DictDebit` on the single billing quota `Dict`
/// (`rvisor.control` / `rvisor.billing.quotas`). Every other namespace, object, kind, and opcode
/// stays fail-closed via [`RESERVED_ROLE_RULES`].
#[inline]
pub fn authorize_reserved_object(
    caller: Caller<'_>,
    is_reserved: bool,
    namespace: &str,
    name: &str,
    kind: ObjectKind,
    opcode: Opcode,
) -> Result<(), DataError> {
    if !is_reserved {
        return Ok(());
    }
    if caller == Caller::Role(SvidRoleKind::Scheduler)
        && is_scheduler_billing_quota_target(namespace, name, kind)
        && matches!(
            opcode,
            Opcode::CreateOrOpenObject | Opcode::OpenObject | Opcode::DictDebit
        )
    {
        return Ok(());
    }
    authorize_reserved_slow(caller, opcode)
}

/// Reserved-namespace check for `Opcode::OpenObject` where `kind_raw == 0` means "any kind".
///
/// Permits `SvidRoleKind::Scheduler` only on `rvisor.control` / `rvisor.billing.quotas` when
/// `kind_raw` is `0` (unspecified; the catalog lookup then hides non-`Dict` objects as `NotFound`)
/// or `ObjectKind::Dict as u8`. Every other reserved target delegates to [`authorize_reserved_slow`].
#[inline]
pub fn authorize_open_object(
    caller: Caller<'_>,
    namespace: &str,
    name: &str,
    kind_raw: u8,
) -> Result<(), DataError> {
    if !is_reserved_namespace(namespace) {
        return Ok(());
    }
    if caller == Caller::Role(SvidRoleKind::Scheduler)
        && namespace == CONTROL_NAMESPACE
        && name == BILLING_QUOTAS_DICT_NAME
        && (kind_raw == 0 || kind_raw == ObjectKind::Dict as u8)
    {
        return Ok(());
    }
    authorize_reserved_slow(caller, Opcode::OpenObject)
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
#[path = "auth_test.rs"]
mod tests;
