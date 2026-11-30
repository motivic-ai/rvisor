//! Columnar plain-data, 4 KiB CoW extent-buffered, flow-hash-sharded TCP stack
//! (RFC 9293 + RFC 7323 + RFC 5961 + RFC 2018/6675 + RFC 8312 + RFC 8985 + RFC 4821).

pub mod columns;
pub mod congestion;
pub mod engine;
pub mod flow_map;
pub mod rack;
pub mod sack;
pub mod schema_upgrade;
pub mod shard;
pub mod syn_cookie;

pub use columns::{
    BufMetaRow, CaState, CongestionAlgo, ConnHandle, ConnTupleRow, EcnTelemetryV2Row,
    HOT_FLAG_APP_LIMITED, HOT_FLAG_FIN_QUEUED, HOT_FLAG_FIN_SENT, HOT_FLAG_IN_RECOVERY,
    HOT_FLAG_NEED_ACK, HOT_FLAG_SHUT_RD, HOT_FLAG_SHUT_WR, HOT_FLAG_USER_CLOSED, NetSchemaVersion,
    OPT_FLAG_BOUND, OPT_FLAG_CORK, OPT_FLAG_KEEPALIVE, OPT_FLAG_LINGER_ON, OPT_FLAG_NODELAY,
    OPT_FLAG_QUICKACK, OPT_FLAG_RCVBUF_LOCK, OPT_FLAG_REUSEADDR, OPT_FLAG_REUSEPORT,
    OPT_FLAG_SNDBUF_LOCK, OPT_FLAG_SYN_COOKIES_FORCED, OPT_FLAG_V6ONLY, RttNsV3Row,
    SackCubicRackRow, StatsRow, TABLE_BYTES_PER_CONN_V1, TUPLE_FLAG_ACCEPTED,
    TUPLE_FLAG_DEDICATED_INGRESS, TUPLE_FLAG_ECN_NEGOTIATED, TUPLE_FLAG_LOOPBACK,
    TUPLE_FLAG_PASSIVE_OPEN, TUPLE_FLAG_SACK_PERM, TUPLE_FLAG_SYN_COOKIE_BORN,
    TUPLE_FLAG_TS_ENABLED, TUPLE_FLAG_WSCALE_ENABLED, TcpHotRow, TcpOptsRow, TcpState, TimersRow,
    WARM_FLAG_DSACK_SEEN, WARM_FLAG_ECN_CWR_NEEDED, WARM_FLAG_ECN_ECHO, WARM_FLAG_FAST_CONV,
    WARM_FLAG_PERSIST_ACTIVE, WARM_FLAG_REORDERED, WARM_FLAG_TLP_IN_FLIGHT, seq_ge, seq_gt,
    seq_in_range, seq_le, seq_lt,
};
pub use congestion::{
    HYSTART_CSS_GROWTH_DIVISOR, HYSTART_CSS_ROUNDS, HYSTART_MAX_RTT_THRESH_US,
    HYSTART_MIN_RTT_THRESH_US, HYSTART_N_RTT_SAMPLE, HyStartState,
};
pub use engine::{
    ControlSocketState, DEFAULT_TCP_SHARDS, SocketAddr, TCP_CONGESTION, TCP_DEFER_ACCEPT,
    TCP_LINGER2, TCP_QUICKACK, TCP_SYNCNT, TcpEngine, TcpEngineSnapshot, TcpSocketId,
};
pub use flow_map::{CacheAligned, FlowKey, FlowMap};
pub use rack::SentSegTracker;
pub use sack::{OooQueue, OooSegment, SackScoreboard};
pub use schema_upgrade::{
    COL_BUF_META, COL_CONN_TUPLE, COL_ECN_TELEMETRY_V2, COL_RTT_NS_V3, COL_SACK_CUBIC_RACK,
    COL_STATS, COL_TCP_HOT, COL_TCP_OPTS, COL_TIMERS, DEFAULT_TCP_TABLE_CHUNK_SHIFT,
    ExportedShardTable, TABLE_BYTES_PER_CONN_V2, TABLE_BYTES_PER_CONN_V3, TcpConnKind,
    TcpConnTable, TcpV1ToV2Upgrade, TcpV1ToV3Upgrade, TcpV2ToV3Upgrade, TcpV3ToV2RollbackUpgrade,
    export_shard_to_table_v1, read_v3_rtt_column, tcp_schema_v1, tcp_schema_v2, tcp_schema_v3,
    tcp_table_schema, tcp_upgrade_for,
};
pub use shard::{
    DEFAULT_DELACK_US, DEFAULT_INITIAL_RTO_US, DEFAULT_MAX_RTO_US, DEFAULT_MIN_RTO_US,
    DEFAULT_TIMEWAIT_US, EPIPE, ETIMEDOUT, LossEvent, LossEventKind, RecoveryStats, SegmentOutcome,
    ShardSnapshot, TcpConfig, TcpProcEntry, TcpShard,
};
pub use syn_cookie::{DecodedSynCookie, SYN_COOKIE_MSS_TABLE, SynCookieSecret};
