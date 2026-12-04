#![forbid(unsafe_code)]

//! Who may make a request on the worker's `--listen` port that carries a peer MAC
//! (`rvisor_protocol::peer_auth`): with a key, a request whose MAC verifies; without one, a
//! loopback peer only. Covers the console requests, `AuthenticatedTerminateRequest`, and
//! `AuthenticatedSnapshotRequest` (issue #419).

use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::Path;

use ring::hmac;
use rvisor_protocol::WorkerMessage;
use rvisor_protocol::peer_auth::parse_peer_key;

/// The key shared with the API.
#[derive(Clone)]
pub struct PeerKey(hmac::Key);

impl PeerKey {
    pub fn new(key: &[u8]) -> Self {
        Self(hmac::Key::new(hmac::HMAC_SHA256, key))
    }

    /// Read a `--peer-key-file`: one token, no whitespace inside. Errors name the path,
    /// never the content.
    pub fn read(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("cannot read --peer-key-file `{}`: {err}", path.display()),
            )
        })?;
        let key = parse_peer_key(&text).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "--peer-key-file `{}` must hold one key without whitespace",
                    path.display()
                ),
            )
        })?;
        Ok(Self::new(&key))
    }
}

/// Whether an inbound peer at `peer` may make `msg`. The MAC is checked in constant time.
pub fn peer_authorized(key: Option<&PeerKey>, peer: IpAddr, msg: &WorkerMessage) -> bool {
    match key {
        Some(PeerKey(key)) => match (msg.peer_auth(), msg.peer_auth_input()) {
            (Some(tag), Some(input)) => hmac::verify(key, &input, &tag).is_ok(),
            _ => false,
        },
        None => peer.to_canonical().is_loopback(),
    }
}

#[cfg(test)]
#[path = "peer_auth_test.rs"]
mod tests;
