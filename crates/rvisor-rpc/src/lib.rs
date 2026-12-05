#![forbid(unsafe_code)]

//! Production shared-tier multiplexed binary RPC transport (`rvisor-rpc` / `RVRP`)
//! and single-source schema code generator for `rvisor`.
//!
//! # Unified Framing (`RVRP` + `RVDT`)
//!
//! Every edge SDK path (`rvisor-infra-api`, `rvisor-sdk`, `rvisor`, Python SDK) and
//! data-primitive path (`rvisor-infra-data`, `rvisor-worker-data`, `rvisor-warden-data`)
//! shares one 16-byte little-endian `RVRP` frame header over plaintext TCP or `rustls`
//! TLS 1.3 (`ring` provider, zero procedural macros):
//!
//! - **Multiplexing & flow control:** arbitrary concurrent streams (`u32` IDs) on one
//!   connection with independent ordering and credit-based per-stream + per-connection
//!   `WINDOW_UPDATE` backpressure.
//! - **Deadlines & cancellation:** per-call monotonic `deadline_ms` carried in `OPEN`,
//!   enforced at both ends, with far-end `CANCEL` stopping in-flight server work.
//! - **Explicit end-of-stream:** `END_STREAM` (or single-frame `DATA | FLAG_END_STREAM`)
//!   carries a unified [`StatusCode`] (`0..=17` RPC codes + `256..=266` data-service
//!   domain codes) plus optional structured binary error `details` (`FLAG_HAS_DETAILS`),
//!   so premature TCP/TLS EOF is always surfaced as [`StatusCode::Unavailable`].
//! - **Half-close, keepalive, graceful drain:** `FLAG_HALF_CLOSE`, `PING`/`PING(ACK)`,
//!   and `GOAWAY(last_stream_id)` for rolling upgrades.
//! - **Zero-overhead unary fast path:** `OPEN | FLAG_HALF_CLOSE | FLAG_NO_META` carries
//!   unary requests in 1 frame (16-byte header) and replies in 1 `DATA | FLAG_END_STREAM`
//!   frame (16-byte header) = 32 bytes framing round-trip, with `FLAG_DURABLE` and
//!   `FLAG_STALE_OK` carried directly in the 1-byte header flags field.
//! - **Versioning:** connect-time `HELLO` negotiates `[MIN_PROTOCOL_VERSION, CURRENT_PROTOCOL_VERSION]`
//!   (v2-only pre-1.0), and schema envelopes carry a `u32` length prefix so older decoders
//!   skip unknown trailing fields cleanly.

pub mod codegen;
pub mod edge;
pub mod http_wire;
pub mod server;
pub mod wire;

pub use server::{
    LazyResponder, RequestContext, RpcHandler, RvrpServer, RvrpServerConfig, ServerStream,
    UnaryAction, UnaryResponder,
};
pub use wire::{
    ADAPTIVE_READ_CAP_CEILING, CURRENT_PROTOCOL_VERSION, CallOptions, ClientConn,
    ClientConnectConfig, ClientStream, DATA_METHOD_BASE, DEFAULT_CONN_WINDOW,
    DEFAULT_MAX_MSG_BYTES, DEFAULT_STREAM_WINDOW, EDGE_METHOD_MAX, EDGE_METHOD_MIN, FLAG_ACK,
    FLAG_DURABLE, FLAG_END_STREAM, FLAG_HALF_CLOSE, FLAG_HAS_DETAILS, FLAG_NO_META, FLAG_STALE_OK,
    FRAME_CANCEL, FRAME_DATA, FRAME_END_STREAM, FRAME_GOAWAY, FRAME_HEADER_LEN, FRAME_HELLO,
    FRAME_OPEN, FRAME_PING, FRAME_WINDOW_UPDATE, FrameHeader, HelloPayload, KNOWN_FLAGS_MASK,
    MAX_HARD_FRAME_PAYLOAD, MAX_READ_BYTES_PER_TICK, MIN_PROTOCOL_VERSION, MioTransport, OpenMeta,
    OutBuf, RVRP_MAGIC, RawFrame, RecvItem, RpcError, StatusCode, SyncClientConn, UnaryCall,
    WireBuf, WireCursor, build_client_tls_config, build_server_tls_config, data_method_id,
    decode_end_stream_payload, decode_open_payload, decode_open_payload_with_flags,
    effective_read_cap_per_tick, encode_end_stream_payload, encode_open_payload,
};
