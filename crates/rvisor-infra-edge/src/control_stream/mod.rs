//! T7c Resumable Exec & PTY Stream Router (Hazard B:F4.4).
//!
//! Responsibilities:
//! - Authenticates client session requests using HMAC-SHA256 tokens before routing.
//! - Derives each sandbox's dedicated control-plane IPv6 address under a separate
//!   `/48` control prefix (`control_prefix/48 + job_id (80 bits)`), isolated from
//!   guest data traffic and demultiplexed before any in-sandbox packet filter.
//! - Supports exact byte-offset resumable streams keyed by
//!   `(session_id, client_ack_offset, server_ack_offset)` with bounded replay buffers
//!   so clients reconnecting after a sandbox live move or an edge restart resume with
//!   zero lost bytes and zero duplicated bytes.

mod frame;
mod router;
#[cfg(test)]
mod tests;

pub use frame::{
    ControlAuthToken, ControlFrame, ControlStreamError, ControlStreamKind,
    DEFAULT_CONTROL_PREFIX_48, DEFAULT_MAX_REPLAY_BYTES, MAX_CONTROL_FRAME_PAYLOAD,
    ResumableByteStream, derive_control_ipv6, extract_sandbox_from_control_ipv6,
};
pub use router::{
    ControlRouterConfig, ControlRouterMetrics, ControlStreamRouter, DEFAULT_MAX_CONNECTIONS,
    ResumableControlClient, WardenControlEndpoint, WardenSessionState,
};
