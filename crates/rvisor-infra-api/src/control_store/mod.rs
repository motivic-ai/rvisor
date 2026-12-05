//! Unified `api`-role [`ControlStore`] over `rvisor-infra-data` (`rvisor.control`),
//! `<1s` `DictChanges`-driven cross-front revocation watcher, `rvisor-lease` singleton
//! gates for `idle_pause` and `tunnel_watcher`, and bounded shard outbox -> per-project
//! Parquet history segments (`rvisor-blob::segment`) + bounded `Dict(capacity, ttl_ms)`
//! hot cache (`#1555`, `#1636`, `#1669`, `#1571`, `#1379`).

pub mod client;
pub mod handlers;
pub mod history;
pub mod revocation;
pub mod singleton;

use rvisor_protocol::TenantId;

/// Project identifier unifying multi-tenant control-plane records and per-project
/// Parquet history partitions (`ProjectId = TenantId`).
pub type ProjectId = TenantId;

/// Reserved `rvisor-infra-data` namespace owned by the control plane (`SvidRoleKind::Api`
/// read/write, `SvidRoleKind::Autoscaler` read-only).
pub const CONTROL_NAMESPACE: &str = "rvisor.control";

/// Dict storing cross-front revocation and metadata invalidation events watched via
/// `Opcode::DictChanges`.
pub const CONTROL_REVOCATIONS_DICT: &str = "revocations";

/// Bounded `Dict(capacity, ttl_ms)` hot cache for recent exited jobs, usage intervals,
/// and job metric summaries.
pub const CONTROL_HOT_HISTORY_DICT: &str = "history.hot";

/// Dict storing the latest persisted `SegmentCatalog` `BlobId` for cross-front Parquet
/// cold history queries.
pub const CONTROL_HISTORY_CATALOG_DICT: &str = "history.catalog";

/// `rvisor-infra-data` distributed lock name electing the singleton `idle_pause` sweeper.
pub const CONTROL_LEASE_IDLE_PAUSE: &str = "lease.idle_pause";

/// `rvisor-infra-data` distributed lock name electing the singleton `tunnel_watcher`.
pub const CONTROL_LEASE_TUNNEL_WATCHER: &str = "lease.tunnel_watcher";

pub use client::{
    ControlStore, ControlStoreConfig, ControlStoreError, DEFAULT_CONTROL_FAILOVER_BUDGET,
    DEFAULT_CONTROL_RPC_TIMEOUT,
};
pub use history::{
    DEFAULT_HOT_CACHE_CAPACITY, DEFAULT_HOT_CACHE_TTL_MS, DEFAULT_OUTBOX_MAX_BYTES,
    DEFAULT_OUTBOX_MAX_ENTRIES, FlushReport, HistoryOutbox, HistoryOutboxConfig, HistoryStore,
    HistoryStoreConfig, OutboxOverflowPolicy, OutboxStats, UsageQuery, UsageQueryResult,
};
pub use revocation::{
    DEFAULT_REVOCATION_DICT_CAPACITY, DEFAULT_REVOCATION_DICT_TTL_MS,
    DEFAULT_REVOCATION_WATCH_WAIT_MS, REVOCATION_EVENT_MAGIC, REVOCATION_EVENT_VERSION,
    RevocationCallback, RevocationEvent, RevocationWatcher, RevocationWatcherConfig,
    decode_revocation_event, encode_revocation_event,
};
pub use singleton::{DEFAULT_SINGLETON_LEASE_TTL_MS, SingletonLeaseConfig, SingletonLeaseGate};
