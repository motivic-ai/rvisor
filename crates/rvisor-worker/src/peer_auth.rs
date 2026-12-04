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
mod tests {
    use super::*;
    use rvisor_protocol::{
        AuthenticatedSnapshotRequest, AuthenticatedTerminateRequest, ConsoleAttachRequest, JobId,
        LeaderTerm, LeaseTerm, PlacementEpoch, SnapshotMode, SnapshotParts, SnapshotRequest,
        TerminateRequest,
    };

    fn attach(seq: u64) -> WorkerMessage {
        WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
            leader_term: LeaderTerm(4),
            lease_term: LeaseTerm(9),
            job_id: JobId::new(3, seq),
            epoch: PlacementEpoch(2),
            offset: 5,
            auth: [0; 32],
        })
    }

    fn signed(key: &[u8], mut msg: WorkerMessage) -> WorkerMessage {
        let input = msg.peer_auth_input().unwrap();
        let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), &input);
        msg.set_peer_auth(tag.as_ref().try_into().unwrap());
        msg
    }

    #[test]
    fn a_key_admits_only_requests_it_signed() {
        let key = PeerKey::new(b"test-peer-key");
        let remote: IpAddr = "10.1.2.3".parse().unwrap();
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        let good = signed(b"test-peer-key", attach(77));
        assert!(peer_authorized(Some(&key), remote, &good));
        assert!(!peer_authorized(Some(&key), local, &attach(77)), "zeros");
        assert!(!peer_authorized(
            Some(&key),
            local,
            &signed(b"other-key", attach(77))
        ));
        let mut replayed = good.clone();
        if let WorkerMessage::ConsoleAttachRequest(m) = &mut replayed {
            m.job_id = JobId::new(3, 78);
        }
        assert!(!peer_authorized(Some(&key), remote, &replayed));
        let terminate = WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(4),
            lease_term: LeaseTerm(9),
            job_id: JobId::new(3, 77),
            epoch: PlacementEpoch(2),
            grace_ms: 1,
        });
        assert!(!peer_authorized(Some(&key), local, &terminate));
    }

    #[test]
    fn authenticated_terminate_and_snapshot_verify_under_peer_key() {
        let key = PeerKey::new(b"test-peer-key");
        let remote: IpAddr = "10.1.2.3".parse().unwrap();
        let local: IpAddr = "127.0.0.1".parse().unwrap();

        let term_req = TerminateRequest {
            leader_term: LeaderTerm(4),
            lease_term: LeaseTerm(9),
            job_id: JobId::new(3, 77),
            epoch: PlacementEpoch(2),
            grace_ms: 500,
        };
        let unsigned_term =
            WorkerMessage::AuthenticatedTerminateRequest(AuthenticatedTerminateRequest {
                req: term_req,
                auth: [0; 32],
            });
        let signed_term = signed(b"test-peer-key", unsigned_term.clone());
        assert!(peer_authorized(Some(&key), remote, &signed_term));
        assert!(peer_authorized(Some(&key), local, &signed_term));
        assert!(!peer_authorized(Some(&key), local, &unsigned_term));
        assert!(!peer_authorized(
            Some(&key),
            local,
            &signed(b"other-key", unsigned_term.clone())
        ));
        assert!(!peer_authorized(
            Some(&key),
            local,
            &WorkerMessage::TerminateRequest(term_req)
        ));
        let mut tampered_term = signed_term.clone();
        if let WorkerMessage::AuthenticatedTerminateRequest(m) = &mut tampered_term {
            m.req.grace_ms = 0;
        }
        assert!(!peer_authorized(Some(&key), remote, &tampered_term));

        let snap_req = SnapshotRequest {
            leader_term: LeaderTerm(4),
            lease_term: LeaseTerm(9),
            job_id: JobId::new(3, 77),
            epoch: PlacementEpoch(2),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        };
        let unsigned_snap =
            WorkerMessage::AuthenticatedSnapshotRequest(AuthenticatedSnapshotRequest {
                req: snap_req,
                auth: [0; 32],
            });
        let signed_snap = signed(b"test-peer-key", unsigned_snap.clone());
        assert!(peer_authorized(Some(&key), remote, &signed_snap));
        assert!(peer_authorized(Some(&key), local, &signed_snap));
        assert!(!peer_authorized(Some(&key), local, &unsigned_snap));
        assert!(!peer_authorized(
            Some(&key),
            local,
            &signed(b"other-key", unsigned_snap.clone())
        ));
        assert!(!peer_authorized(
            Some(&key),
            local,
            &WorkerMessage::SnapshotRequest(snap_req)
        ));
        let mut tampered_snap = signed_snap.clone();
        if let WorkerMessage::AuthenticatedSnapshotRequest(m) = &mut tampered_snap {
            m.req.job_id = JobId::new(3, 78);
        }
        assert!(!peer_authorized(Some(&key), remote, &tampered_snap));

        // Without a key, plain and authenticated requests are admitted on loopback only.
        assert!(peer_authorized(
            None,
            local,
            &WorkerMessage::TerminateRequest(term_req)
        ));
        assert!(!peer_authorized(
            None,
            remote,
            &WorkerMessage::TerminateRequest(term_req)
        ));
        assert!(peer_authorized(
            None,
            local,
            &WorkerMessage::SnapshotRequest(snap_req)
        ));
        assert!(!peer_authorized(
            None,
            remote,
            &WorkerMessage::SnapshotRequest(snap_req)
        ));
    }

    #[test]
    fn without_a_key_only_loopback_peers_are_served() {
        let msg = attach(1);
        for peer in ["127.0.0.1", "127.9.9.9", "::1", "::ffff:127.0.0.1"] {
            assert!(peer_authorized(None, peer.parse().unwrap(), &msg), "{peer}");
        }
        for peer in [
            "10.0.0.5",
            "192.168.1.1",
            "0.0.0.0",
            "::ffff:10.0.0.5",
            "fe80::1",
        ] {
            assert!(
                !peer_authorized(None, peer.parse().unwrap(), &msg),
                "{peer}"
            );
        }
    }

    #[test]
    fn key_file_is_strict_and_names_the_path() {
        let dir = std::env::temp_dir().join(format!(
            "rvisor-peer-key-{}-{}",
            std::process::id(),
            line!()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peer.key");
        fs::write(&path, "  s3cret-key\n").unwrap();
        assert!(PeerKey::read(&path).is_ok());
        fs::write(&path, "two words\n").unwrap();
        let err = PeerKey::read(&path).err().unwrap().to_string();
        assert!(err.contains("peer.key") && !err.contains("two"), "{err}");
        let missing = PeerKey::read(&dir.join("absent"))
            .err()
            .unwrap()
            .to_string();
        assert!(missing.contains("absent"), "{missing}");
        let _ = fs::remove_dir_all(&dir);
    }
}
