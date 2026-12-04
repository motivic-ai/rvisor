#![forbid(unsafe_code)]

//! Per-machine data relay and same-worker shared-memory fast path built on `rvisor-ring`.
//!
//! Provides:
//! - [`shm_queue`]: Direct zero-daemon-copy single-reader shared-memory Queue
//!   ([`LocalShmQueueProducer`], [`LocalShmQueueMultiProducer`], [`LocalShmQueueConsumer`]) with
//!   packed frame batching and adaptive spin + `eventfd` wakeup, alongside a competing
//!   multi-reader broker queue ([`LocalMultiReaderQueue`]) with delivery IDs, visibility timeouts,
//!   `ack`, and `nack`.
//! - [`shm_ring`]: Bounded append log ([`LocalRing`]) with monotonic sequence numbers, entry-count
//!   retention, per-reader cursors, batch fetch from cursor to tail, and `RingLagged` detection.
//! - [`daemon`]: Multi-session Unix-socket `SCM_RIGHTS` + `SO_PEERCRED` relay daemon
//!   ([`WorkerDataDaemon`], [`WorkerDataHandle`], [`UpstreamDataRelay`], and
//!   [`run_data_relay_main`] for `rvisor-worker --personality data`).
//! - [`proto`]: Compact `"RVDR"` v3 binary framing over `rvisor_ring::RingPair`.

pub mod daemon;
pub mod error;
pub mod mtls;
pub mod proto;
pub mod shm_queue;
pub mod shm_ring;
pub mod upstream;

pub use daemon::{
    CliParseOutcome, DEFAULT_HELLO_TIMEOUT, DEFAULT_MAX_QUEUE_CAPACITY, DEFAULT_MAX_QUEUES,
    DEFAULT_MAX_READERS_PER_RING, DEFAULT_MAX_RING_CAPACITY, DEFAULT_MAX_RINGS,
    DEFAULT_MAX_SESSIONS, DEFAULT_SHUTDOWN_TIMEOUT, DataRelayCliArgs, DataRelayTlsCliConfig,
    NamedQueueSnapshot, NamedRingSnapshot, PeerCredValidator, UpstreamDataRelay, WorkerDataConfig,
    WorkerDataDaemon, WorkerDataHandle, WorkerDataSnapshot, WorkerDataStats, parse_cli_args,
    run_data_relay_main,
};
pub use error::{StatusCode, WorkerDataError};
pub use mtls::{
    DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME, DEFAULT_SVID_RELOAD_INTERVAL_MS,
    build_data_upstream_client_tls, parse_server_name,
};
pub use proto::{
    BatchSliceIter, DEFAULT_DATA_MAX_MSG_LEN, DEFAULT_DATA_RING_CAPACITY, DEFAULT_DATA_SPIN_BUDGET,
    DEFAULT_DATA_SPIN_ITERS, DataResponse, FrameHeader, MAX_BATCH_ITEMS, MAX_NAME_LEN,
    MIN_WORKER_DATA_PROTO_VERSION, QueueDelivery, RVDR_HEADER_LEN, RequestFrameView, RequestView,
    RingEntry, SeekTarget, WORKER_DATA_MAGIC, WORKER_DATA_PROTO_VERSION,
    default_data_ring_pair_config, is_supported_proto_version, negotiate_version,
};
pub use rvisor_protocol::FencingToken;
pub use rvisor_protocol::JobId;
pub use rvisor_ring::RingConfig;
pub use shm_queue::{
    DEFAULT_SHM_QUEUE_MAX_MSG_LEN, DEFAULT_SHM_QUEUE_RING_CAPACITY, DEFAULT_SHM_QUEUE_SPIN_ITERS,
    InFlightItemSnapshot, LocalMultiReaderQueue, LocalQueueSnapshot, LocalShmQueueConsumer,
    LocalShmQueueMultiProducer, LocalShmQueueProducer, MAX_VISIBILITY_TIMEOUT,
    MAX_VISIBILITY_TIMEOUT_MS, QueuedItemSnapshot, create_local_shm_queue,
    default_shm_queue_ring_config,
};
pub use shm_ring::{
    LocalRing, LocalRingCursorSnapshot, LocalRingFetch, LocalRingInfo, LocalRingSnapshot,
};
pub use upstream::{
    DEFAULT_MAX_REDIRECT_HOPS, DEFAULT_UPSTREAM_FAILOVER_TIMEOUT,
    DEFAULT_UPSTREAM_HANDSHAKE_TIMEOUT, DEFAULT_UPSTREAM_IO_TIMEOUT, MAX_RVDT_FRAME_LEN,
    RVDT_FLAG_RESPONSE, RVDT_HEADER_LEN, RVDT_MAGIC, RVDT_STATUS_DRAINING, RVDT_STATUS_NOT_LEADER,
    RVDT_VERSION, SocketDataUpstreamRelay, UpstreamEndpoint, is_idempotent_read_opcode,
    parse_endpoint_list,
};
