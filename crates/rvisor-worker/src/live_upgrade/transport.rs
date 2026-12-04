//! Linux `AF_UNIX` `SCM_RIGHTS` FD-passing transport (safe `rustix`, `#![forbid(unsafe_code)]`)
//! and non-Linux Unix stubs.

#[cfg(target_os = "linux")]
use std::io::{self, IoSlice, IoSliceMut, Read, Write};
#[cfg(target_os = "linux")]
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::os::fd::{BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(target_os = "linux")]
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

#[cfg(unix)]
use super::UpgradeError;
#[cfg(unix)]
use super::wire::{HandoverAck, HandoverEnvelope};
#[cfg(target_os = "linux")]
use super::wire::{MAX_FDS_PER_BATCH, MAX_HANDOVER_ACK_BYTES, MAX_HANDOVER_ENVELOPE_BYTES};

#[cfg(target_os = "linux")]
fn send_batch_with_fds(sock: &UnixStream, fds: &[BorrowedFd<'_>]) -> Result<(), UpgradeError> {
    let hdr = (fds.len() as u32).to_le_bytes();
    let mut offset = 0usize;
    let mut fds_sent = false;
    while offset < hdr.len() {
        let iov = [IoSlice::new(&hdr[offset..])];
        let written = if !fds_sent {
            let mut cmsg_space =
                vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(fds.len()))];
            let mut cmsg_buf = SendAncillaryBuffer::new(&mut cmsg_space);
            if !cmsg_buf.push(SendAncillaryMessage::ScmRights(fds)) {
                return Err(UpgradeError::Protocol(
                    "failed to encode SCM_RIGHTS ancillary buffer".into(),
                ));
            }
            let n = loop {
                match sendmsg(sock, &iov, &mut cmsg_buf, SendFlags::NOSIGNAL) {
                    Ok(n) => break n,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => return Err(UpgradeError::Io(io::Error::from(err))),
                }
            };
            fds_sent = true;
            n
        } else {
            let mut empty = SendAncillaryBuffer::default();
            loop {
                match sendmsg(sock, &iov, &mut empty, SendFlags::NOSIGNAL) {
                    Ok(n) => break n,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => return Err(UpgradeError::Io(io::Error::from(err))),
                }
            }
        };
        if written == 0 {
            return Err(UpgradeError::Io(io::Error::new(
                io::ErrorKind::WriteZero,
                "peer closed handover Unix socket during SCM_RIGHTS send",
            )));
        }
        offset += written;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn recv_batch_with_fds(
    sock: &UnixStream,
    fds_out: &mut Vec<OwnedFd>,
) -> Result<usize, UpgradeError> {
    let mut hdr = [0u8; 4];
    let mut offset = 0usize;
    let mut batch_fds = Vec::new();
    let mut cmsg_space =
        vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS_PER_BATCH))];

    while offset < hdr.len() {
        let res = loop {
            let mut iov = [IoSliceMut::new(&mut hdr[offset..])];
            let mut cmsg_buf = RecvAncillaryBuffer::new(&mut cmsg_space);
            match recvmsg(sock, &mut iov, &mut cmsg_buf, RecvFlags::CMSG_CLOEXEC) {
                Ok(res) => {
                    // Drain ancillary messages immediately so all installed FDs are owned
                    // and closed cleanly on any error path.
                    for msg in cmsg_buf.drain() {
                        if let RecvAncillaryMessage::ScmRights(iter) = msg {
                            for fd in iter {
                                batch_fds.push(fd);
                            }
                        }
                    }
                    if res.flags.contains(ReturnFlags::CTRUNC) {
                        return Err(UpgradeError::Protocol(
                            "recvmsg(SCM_RIGHTS) ancillary data truncated (MSG_CTRUNC)".into(),
                        ));
                    }
                    break res;
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(UpgradeError::Io(io::Error::from(err))),
            }
        };
        if res.bytes == 0 {
            return Err(UpgradeError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "peer closed handover Unix socket during SCM_RIGHTS recv",
            )));
        }
        offset += res.bytes;
    }

    let declared = u32::from_le_bytes(hdr) as usize;
    if declared == 0 || declared > MAX_FDS_PER_BATCH {
        return Err(UpgradeError::Protocol(format!(
            "invalid SCM_RIGHTS batch size: {declared} (max {MAX_FDS_PER_BATCH})"
        )));
    }
    if batch_fds.len() != declared {
        return Err(UpgradeError::Protocol(format!(
            "SCM_RIGHTS batch FD count mismatch: header declared {declared}, received {}",
            batch_fds.len()
        )));
    }

    fds_out.extend(batch_fds);
    Ok(declared)
}

#[cfg(target_os = "linux")]
fn write_length_prefixed(mut sock: &UnixStream, payload: &[u8]) -> Result<(), UpgradeError> {
    let len_bytes = (payload.len() as u32).to_le_bytes();
    sock.write_all(&len_bytes)?;
    sock.write_all(payload)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn read_length_prefixed(
    mut sock: &UnixStream,
    max_len: usize,
    label: &str,
) -> Result<Vec<u8>, UpgradeError> {
    let mut len_bytes = [0u8; 4];
    sock.read_exact(&mut len_bytes)?;
    let len = u32::from_le_bytes(len_bytes) as usize;
    if len > max_len {
        return Err(UpgradeError::Protocol(format!(
            "{label} frame length {len} exceeds max ({max_len})"
        )));
    }
    let mut buf = vec![0u8; len];
    sock.read_exact(&mut buf)?;
    Ok(buf)
}

/// Send a [`HandoverEnvelope`] and all associated file descriptors over `sock` in bounded
/// `SCM_RIGHTS` batches without waiting for [`HandoverAck`].
///
/// Split from [`recv_handover_ack`] so callers performing a two-phase switch handover can run
/// Phase 1 prepare on the transferred standby switch socket before awaiting the final ack.
#[cfg(target_os = "linux")]
pub fn send_handover_request(
    sock: &UnixStream,
    envelope: &HandoverEnvelope,
    fds: &[BorrowedFd<'_>],
) -> Result<(), UpgradeError> {
    let expected_fds = envelope.expected_fd_count()?;
    if fds.len() != expected_fds {
        return Err(UpgradeError::Protocol(format!(
            "send_handover FD slice length ({}) does not match envelope expected_fd_count ({expected_fds})",
            fds.len()
        )));
    }

    let env_bytes = envelope.encode()?;
    write_length_prefixed(sock, &env_bytes)?;

    for chunk in fds.chunks(MAX_FDS_PER_BATCH) {
        send_batch_with_fds(sock, chunk)?;
    }

    Ok(())
}

/// Non-Linux stub for [`send_handover_request`].
#[cfg(all(unix, not(target_os = "linux")))]
pub fn send_handover_request(
    _sock: &UnixStream,
    _envelope: &HandoverEnvelope,
    _fds: &[BorrowedFd<'_>],
) -> Result<(), UpgradeError> {
    Err(UpgradeError::Unsupported(
        "SCM_RIGHTS live worker handover is only supported on Linux",
    ))
}

/// Read the standby worker's [`HandoverAck`] reply from `sock`.
#[cfg(target_os = "linux")]
pub fn recv_handover_ack(sock: &UnixStream) -> Result<HandoverAck, UpgradeError> {
    let ack_bytes = read_length_prefixed(sock, MAX_HANDOVER_ACK_BYTES, "handover ack")?;
    HandoverAck::decode(&ack_bytes)
}

/// Non-Linux stub for [`recv_handover_ack`].
#[cfg(all(unix, not(target_os = "linux")))]
pub fn recv_handover_ack(_sock: &UnixStream) -> Result<HandoverAck, UpgradeError> {
    Err(UpgradeError::Unsupported(
        "SCM_RIGHTS live worker handover is only supported on Linux",
    ))
}

/// Send a [`HandoverEnvelope`] and all associated file descriptors over `sock` in bounded
/// `SCM_RIGHTS` batches, then await the standby worker's [`HandoverAck`].
#[cfg(target_os = "linux")]
pub fn send_handover(
    sock: &UnixStream,
    envelope: &HandoverEnvelope,
    fds: &[BorrowedFd<'_>],
) -> Result<HandoverAck, UpgradeError> {
    send_handover_request(sock, envelope, fds)?;
    recv_handover_ack(sock)
}

/// Non-Linux stub for [`send_handover`].
#[cfg(all(unix, not(target_os = "linux")))]
pub fn send_handover(
    _sock: &UnixStream,
    _envelope: &HandoverEnvelope,
    _fds: &[BorrowedFd<'_>],
) -> Result<HandoverAck, UpgradeError> {
    Err(UpgradeError::Unsupported(
        "SCM_RIGHTS live worker handover is only supported on Linux",
    ))
}

/// Receive a [`HandoverEnvelope`] and its transferred [`OwnedFd`]s on the standby worker.
///
/// Verifies `SO_PEERCRED` against the current process effective UID before reading any
/// handover payload (fail closed on UID mismatch), and receives all FDs with
/// `MSG_CMSG_CLOEXEC`.
#[cfg(target_os = "linux")]
pub fn recv_handover(sock: &UnixStream) -> Result<(HandoverEnvelope, Vec<OwnedFd>), UpgradeError> {
    let peer = rustix::net::sockopt::socket_peercred(sock)
        .map_err(|err| UpgradeError::Io(io::Error::from(err)))?;
    let expected_uid = rustix::process::geteuid();
    if peer.uid != expected_uid {
        return Err(UpgradeError::PeerAuthFailed {
            expected_uid: expected_uid.as_raw(),
            peer_uid: peer.uid.as_raw(),
        });
    }

    let env_bytes = read_length_prefixed(sock, MAX_HANDOVER_ENVELOPE_BYTES, "handover envelope")?;
    let envelope = HandoverEnvelope::decode(&env_bytes)?;
    let expected_fds = envelope.expected_fd_count()?;

    let mut fds = Vec::with_capacity(expected_fds);
    while fds.len() < expected_fds {
        let received = recv_batch_with_fds(sock, &mut fds)?;
        if fds.len() > expected_fds {
            return Err(UpgradeError::Protocol(format!(
                "received more FDs ({}) than envelope declared ({expected_fds}) after batch of {received}",
                fds.len()
            )));
        }
    }

    Ok((envelope, fds))
}

/// Non-Linux stub for [`recv_handover`].
#[cfg(all(unix, not(target_os = "linux")))]
pub fn recv_handover(_sock: &UnixStream) -> Result<(HandoverEnvelope, Vec<OwnedFd>), UpgradeError> {
    Err(UpgradeError::Unsupported(
        "SCM_RIGHTS live worker handover is only supported on Linux",
    ))
}

/// Send a [`HandoverAck`] back to the active worker over `sock`.
#[cfg(target_os = "linux")]
pub fn send_handover_ack(sock: &UnixStream, ack: &HandoverAck) -> Result<(), UpgradeError> {
    let ack_bytes = ack.encode()?;
    write_length_prefixed(sock, &ack_bytes)
}

/// Non-Linux stub for [`send_handover_ack`].
#[cfg(all(unix, not(target_os = "linux")))]
pub fn send_handover_ack(_sock: &UnixStream, _ack: &HandoverAck) -> Result<(), UpgradeError> {
    Err(UpgradeError::Unsupported(
        "SCM_RIGHTS live worker handover is only supported on Linux",
    ))
}
