//! Phase 2 Step 5 (`#687`, `#689`, `#799`): Direct Interactive Attach Proxy.
//!
//! Terminates short-lived Ed25519-signed [`AttachTicket`](rvisor_infra_svid::AttachTicketClaims)
//! handshakes on a dedicated edge listener (`AttachProxy` / `rvisor-infra-edge attach-proxy`),
//! verifying tickets fail-closed via [`AttachTicketVerifier`](rvisor_infra_svid::AttachTicketVerifier)
//! and routing authenticated PTY/exec byte streams directly to the target sandbox's isolated
//! control prefix (`fd00:7276:0001::/48 + JobId`) — bypassing `rvisor-infra-api` completely on
//! the byte stream.
//!
//! Preserves exact `(session_id, offset)` byte-stream resumption across both edge/client
//! reconnects and live sandbox moves (placement epoch cutovers) with zero lost and zero
//! duplicated bytes.

mod client;
mod config;
mod handshake;
mod server;
#[cfg(test)]
mod tests;

pub use client::{AttachHandshakeAck, DirectAttachClient, DirectAttachError};
pub use config::{
    AttachHandshakeMode, AttachProxyConfig, AttachProxyStats, AttachProxyStatsSnapshot,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_HANDSHAKE_HEADER_BYTES, DEFAULT_MAX_TRACKED_SESSIONS,
    EXPECTED_JOB_ID_HEADER, EXPECTED_KIND_HEADER, EXPECTED_SESSION_ID_HEADER, RAW_ATTACH_MAGIC,
    RESP_SERVER_ACK_OFFSET_HEADER, RESP_SERVER_SEND_OFFSET_HEADER, RESP_SESSION_ID_HEADER,
    RESUME_OFFSET_HEADER, SEND_OFFSET_HEADER,
};
pub use handshake::parse_job_id_str;
pub use server::AttachProxy;
