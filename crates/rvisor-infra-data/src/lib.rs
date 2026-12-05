#![forbid(unsafe_code)]

//! Data primitives service (`rvisor-infra-data`): `Ring`, `Queue`, `Dict`, `Counter`,
//! `Lock`, `RLock`, `RWLock`, and `Future`, speaking the binary `RVDT` v2 wire protocol.

pub mod auth;
pub mod backup;
pub mod catalog;
pub mod chaos;
pub mod client;
pub mod counter;
pub mod dict;
pub mod error;
pub mod future;
pub mod lock;
pub mod log;
#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod longpoll_probe;
#[cfg(not(feature = "bench"))]
pub(crate) mod longpoll_probe;
pub mod proto;
pub mod queue;
pub mod raft_log;
pub mod replication;
pub mod ring;
pub mod rpc;
pub mod sealed;
pub mod server;
pub mod service;
#[cfg(test)]
mod test_support;
pub mod tls;
pub mod util;

pub use rvisor_blob::BlobId;
pub use rvisor_lease::FencingToken;
pub use rvisor_protocol::{JobId, PlacementEpoch, WireError};

pub use auth::{
    BILLING_QUOTAS_DICT_NAME, CONTROL_NAMESPACE, Caller, FenceCell, GrantRule, JobGrant,
    RESERVED_NAMESPACE_PREFIX, RESERVED_ROLE_RULES, ReservedAccess, authorize,
    authorize_blob_roots, authorize_open_object, authorize_reserved, authorize_reserved_object,
    authorize_reserved_write, authorize_session_op, can_read_reserved, grant_rule, is_read_opcode,
    is_reserved_namespace, is_scheduler_billing_quota_target, role_name,
};
pub use catalog::{
    BlobSpiller, DEFAULT_BLOB_SPILL_THRESHOLD, JobFence, ObjectMeta, StoredValue,
    parse_session_holder_id, session_holder_id,
};
pub use client::DataClient;
pub use dict::{
    DEFAULT_DICT_SCAN_INDEX_IDLE_MS, DEFAULT_MAX_DEBIT_DEDUP_ENTRIES, DictScanIndexStats,
    PreparedDictTxWrite,
};
pub use error::{DataError, StatusCode};
pub use log::{
    BatchEnqueueError, CommitStats, DataLog, DataLogEntry, DurabilityMode, LocalWalDataLog,
    MAX_WAL_RECORD_PAYLOAD, UnresolvedSync,
};
pub use proto::{
    BinReader, BinWriter, Consistency, CounterCasResp, CounterDeltaSlot, CreateOrOpenReq,
    CreateOrOpenResp, DATA_FRAME_MAGIC, DATA_PROTO_VERSION, DEFAULT_MAX_BLOB_ROOTS_TOTAL,
    DEFAULT_MAX_DICT_CHANGE_LOG, DICT_DEBIT_FLAG_CREATE_IF_MISSING, DICT_DEBIT_FLAG_SATURATING,
    DICT_DEBIT_OUTCOME_WIRE_LEN, DictCasResp, DictChangeEntry, DictChangesResp, DictDebitItem,
    DictDebitOutcome, DictDebitResp, DictDebitStatus, DictDeltaEntry, DictGetItem, DictKeysResp,
    DictScanEntry, DictScanResp, DictTxWrite, FLAG_CANCEL, FLAG_DURABLE, FLAG_GRANT, FLAG_RESPONSE,
    FLAG_STALE_OK, FLAG_STREAM_END, FRAME_HEADER_LEN, FrameHeader, FutureAwaitResp,
    FutureSubscribeResp, GRANT_HANDLE_LEN, HelloResp, KNOWN_DICT_DEBIT_FLAGS_MASK,
    KNOWN_FLAGS_MASK, LockAcquireResp, LockCheckResp, LockMode, LockRenewResp, MAX_BLOB_ROOTS_PAGE,
    MAX_DATA_FRAME_LEN, MAX_DICT_CHANGES_LIMIT, MAX_DICT_DEBIT_BATCH, MAX_DICT_DEBIT_KEY_LEN,
    MAX_DICT_SCAN_LIMIT, MAX_DICT_SCAN_PREVIEW_BYTES, MAX_OBJECT_SCAN_EXAMINED,
    MAX_OBJECT_SCAN_LIMIT, MAX_QUEUE_PEEK_LIMIT, MAX_QUEUE_PEEK_PREVIEW_BYTES,
    MAX_SINGLE_ITEM_PAYLOAD_LEN, MIN_DATA_PROTO_VERSION, MIN_DICT_DEBIT_ITEM_WIRE_LEN,
    OBJ_FLAG_ENCRYPTED, OBJ_FLAG_SINGLE_READER, ObjectKind, ObjectScanEntry, ObjectScanResp,
    ObjectSummary, Opcode, QUOTA_ACCOUNT_VALUE_LEN, QueueDelivery, QueuePeekEntry, QueuePeekResp,
    QueuePeekState, QueuePutResp, QueueStatsResp, QuotaAccountValue, RawFrameHeader,
    RingAppendResp, RingFetchItem, RingFetchResp, RingSeekResp, RingStatsResp,
    is_supported_data_version, negotiate_data_version,
};
pub use raft_log::{DataRaftStateMachine, RaftDataLog};
pub use replication::{DEFAULT_BLACKOUT_FAILURE_THRESHOLD, RegionHealth};
pub use rpc::{DataRpcHandler, DataRpcServer};
pub use sealed::{
    ENTRY_AAD_DOMAIN, ENVELOPE_HEADER_LEN, ENVELOPE_MAGIC, ENVELOPE_NONCE_LEN, ENVELOPE_OVERHEAD,
    ENVELOPE_TAG_LEN, ENVELOPE_VERSION, KeyRing, MasterKey, SECRET_RECORD_MAGIC,
    SECRET_RECORD_VERSION, SECRET_SCOPE_BODY, SECRET_SCOPE_HEADERS, SecretMountMode, SecretRecord,
    SecretSubstitutionScope, build_entry_aad, envelope_key_id, rewrap, seal, unseal,
};
pub use server::{
    BoundAddress, DEFAULT_MAX_CONNECTIONS, DataServer, DataServerHandle, ListenEndpoint,
    MAX_GRANTS_PER_CONNECTION, write_addr_file,
};
pub use service::{
    DEFAULT_RAFT_COMPACT_BYTES, DEFAULT_RAFT_COMPACT_ENTRIES,
    DEFAULT_RAFT_COMPACT_TRAILING_ENTRIES, DataService, DataServiceConfig, DurableTiming,
    FrozenDataSnapshot, GrantRefusals, ReaperCoverageReport,
};
pub use tls::{
    DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD, DEFAULT_SVID_RELOAD_INTERVAL_MS,
    DEFAULT_TLS_HANDSHAKE_TIMEOUT, DEFAULT_TLS_SERVER_NAME, DataNodeMtlsConfig,
    DataPeerShardServerVerifier, DataRaftPeerMtlsConfig, default_tls_server_name,
    parse_svid_role_list, parse_tls_server_name,
};
pub use util::{Clock, FastBuildHasher, ManualClock, SystemClock};
