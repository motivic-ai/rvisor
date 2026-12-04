//! Unified 16-byte `RVRP` binary wire framing, primitive codecs, `mio` + `rustls` TLS 1.3
//! transport, and multiplexed client connection engine.

mod client;
mod frame;
mod sync_client;
mod transport;

#[cfg(test)]
mod tests;

pub use client::{ClientConn, ClientConnectConfig, ClientShared, ClientStream, RecvItem};
pub use frame::{
    CURRENT_PROTOCOL_VERSION, CallOptions, DATA_METHOD_BASE, DEFAULT_CONN_WINDOW,
    DEFAULT_MAX_MSG_BYTES, DEFAULT_STREAM_WINDOW, EDGE_METHOD_MAX, EDGE_METHOD_MIN, FLAG_ACK,
    FLAG_DURABLE, FLAG_END_STREAM, FLAG_HALF_CLOSE, FLAG_HAS_DETAILS, FLAG_NO_META, FLAG_STALE_OK,
    FRAME_CANCEL, FRAME_DATA, FRAME_END_STREAM, FRAME_GOAWAY, FRAME_HEADER_LEN, FRAME_HELLO,
    FRAME_OPEN, FRAME_PING, FRAME_WINDOW_UPDATE, FrameHeader, HelloPayload, KNOWN_FLAGS_MASK,
    MAX_HARD_FRAME_PAYLOAD, MAX_OPEN_METADATA_ENTRIES, MIN_PROTOCOL_VERSION, OpenMeta, RVRP_MAGIC,
    RawFrame, RpcError, StatusCode, StreamEvent, StreamInbox, StreamState, WireBuf, WireCursor,
    data_method_id, decode_end_stream_payload, decode_open_payload, decode_open_payload_with_flags,
    encode_end_stream_payload, encode_open_payload, enqueue_frame, enqueue_frame_parts,
    enqueue_window_update,
};
pub use sync_client::{SyncClientConn, UnaryCall};
pub use transport::{
    ADAPTIVE_READ_CAP_CEILING, MAX_READ_BYTES_PER_TICK, MioTransport, OutBuf,
    build_client_tls_config, build_server_tls_config, effective_read_cap_per_tick,
};
