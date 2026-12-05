//! Authentication of requests a peer sends to a worker's `--listen` port.
//!
//! The API and the worker share one operator-provisioned key (`--peer-key-file`). A request
//! that carries a [`PeerAuth`] field is signed with HMAC-SHA256 under that key over the bytes
//! [`WorkerMessage::peer_auth_input`] returns:
//!
//! ```text
//! PEER_AUTH_DOMAIN ("rvisor.peer.v1", 14 bytes)
//! msg_type: u16 LE        the frame header's message type
//! payload                 the message's payload as encoded, with its auth field all zeros
//! ```
//!
//! The key never crosses the wire, and a captured request verifies only as itself. The frame
//! header's version and correlation id are not covered; neither changes what is asked. This
//! crate defines the bytes; the API and the worker compute and check the MAC.
//!
//! Carried by [`crate::ConsoleAttachRequest`], [`crate::ConsoleReadRequest`],
//! [`crate::AuthenticatedTerminateRequest`], and [`crate::AuthenticatedSnapshotRequest`]
//! (the last 32 bytes of their payload). A sender without a key sends zeros.

use crate::WorkerMessage;

/// Bytes of a [`PeerAuth`] field.
pub const PEER_AUTH_LEN: usize = 32;

/// HMAC-SHA256 tag over [`WorkerMessage::peer_auth_input`].
pub type PeerAuth = [u8; PEER_AUTH_LEN];

/// Domain separation prefix of every signed input.
pub const PEER_AUTH_DOMAIN: &[u8] = b"rvisor.peer.v1";

/// The key in a `--peer-key-file`: one token, surrounding whitespace trimmed, none inside.
pub fn parse_peer_key(text: &str) -> Option<Vec<u8>> {
    let key = text.trim();
    (!key.is_empty() && !key.contains(char::is_whitespace)).then(|| key.as_bytes().to_vec())
}

impl WorkerMessage {
    /// The request's auth field, for messages that carry one.
    pub fn peer_auth(&self) -> Option<PeerAuth> {
        match self {
            Self::ExecRequest(m) => Some(m.auth),
            Self::ExecHandleRequest(m) => Some(m.auth),
            Self::FsRequest(m) => Some(m.auth),
            Self::ConsoleAttachRequest(m) => Some(m.auth),
            Self::ConsoleReadRequest(m) => Some(m.auth),
            Self::AuthenticatedTerminateRequest(m) => Some(m.auth),
            Self::AuthenticatedSnapshotRequest(m) => Some(m.auth),
            Self::JobSeriesRequest(m) => Some(m.auth),
            _ => None,
        }
    }

    /// Set the auth field; `false` for a message without one.
    pub fn set_peer_auth(&mut self, auth: PeerAuth) -> bool {
        match self {
            Self::ExecRequest(m) => m.auth = auth,
            Self::ExecHandleRequest(m) => m.auth = auth,
            Self::FsRequest(m) => m.auth = auth,
            Self::ConsoleAttachRequest(m) => m.auth = auth,
            Self::ConsoleReadRequest(m) => m.auth = auth,
            Self::AuthenticatedTerminateRequest(m) => m.auth = auth,
            Self::AuthenticatedSnapshotRequest(m) => m.auth = auth,
            Self::JobSeriesRequest(m) => m.auth = auth,
            _ => return false,
        }
        true
    }

    /// The bytes a peer MAC covers (see the module docs); `None` for a message without one.
    pub fn peer_auth_input(&self) -> Option<Vec<u8>> {
        self.peer_auth()?;
        let mut zeroed = self.clone();
        zeroed.set_peer_auth([0; PEER_AUTH_LEN]);
        let frame = zeroed
            .encode_frame_with_version(crate::PROTOCOL_VERSION, 0)
            .ok()?;
        let mut out = PEER_AUTH_DOMAIN.to_vec();
        out.extend_from_slice(&frame[6..8]);
        out.extend_from_slice(&frame[crate::FrameHeader::WIRE_LEN..]);
        Some(out)
    }
}
