//! Generic trait-based multiplexed `rvisor-rpc` (`RVRP`) server.
//!
//! Any rvisor service (`rvisor-infra-api`, `rvisor-infra-data`, test backends) plugs
//! directly into [`RvrpServer`] by implementing [`RpcHandler`]. Supports plaintext TCP
//! and `rustls` TLS 1.3 (`ring`), connect-time `HELLO` version negotiation, zero-thread-spawn
//! unary inline dispatch, concurrent bidirectional streams with per-stream + per-connection
//! credit flow control, deadline enforcement, far-end `CANCEL`, structured `END_STREAM`
//! details, `PING`/`PING(ACK)` keepalive, `GOAWAY` graceful drain, and non-disconnecting
//! `max_message_bytes` enforcement.

mod conn;
mod handler;
mod listener;
mod stream;

#[cfg(test)]
mod tests;

pub use handler::{
    LazyResponder, RequestContext, RpcHandler, RvrpServerConfig, UnaryAction, UnaryResponder,
};
pub use listener::RvrpServer;
pub use stream::ServerStream;
