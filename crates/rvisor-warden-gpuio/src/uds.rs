//! Framed `AF_UNIX` `SOCK_STREAM` reader/writer with `SCM_RIGHTS` FD passing.

use std::collections::VecDeque;
use std::os::fd::{OwnedFd, RawFd};

use crate::error::{BrokerError, Result};
use crate::protocol::FrameHeader;
use crate::sys;

/// Sends a framed message and optional `SCM_RIGHTS` file descriptors over `sock_fd`.
pub fn send_frame(
    sock_fd: RawFd,
    header: &FrameHeader,
    payload: &[u8],
    fds: &[RawFd],
) -> Result<()> {
    let expected = header.expected_fds()?;
    if expected != fds.len() {
        return Err(BrokerError::Internal(format!(
            "send_frame fd count mismatch: header flags expect {expected}, got {}",
            fds.len()
        )));
    }
    let hdr_bytes = header.encode();
    sys::send_with_fds(sock_fd, &hdr_bytes, payload, fds)
}

/// Buffered reader for framed `AF_UNIX` control messages with `SCM_RIGHTS` support.
///
/// Always reads via `recvmsg(..., MSG_CMSG_CLOEXEC)` so ancillary file descriptors
/// are never dropped or leaked even when frames are pipelined back-to-back.
pub struct UdsFrameReader {
    sock_fd: RawFd,
    buf: Vec<u8>,
    pos: usize,
    fds: VecDeque<OwnedFd>,
}

impl UdsFrameReader {
    /// Creates a buffered reader over an open `AF_UNIX` stream socket descriptor.
    pub fn new(sock_fd: RawFd) -> Self {
        Self {
            sock_fd,
            buf: Vec::with_capacity(4096),
            pos: 0,
            fds: VecDeque::new(),
        }
    }

    fn buffered_len(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn compact(&mut self) {
        if self.pos == 0 {
            return;
        }
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= 4096 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    fn fill_until(&mut self, needed: usize) -> Result<()> {
        let mut tmp = [0u8; 4096];
        let mut received_fds = Vec::new();
        while self.buffered_len() < needed {
            received_fds.clear();
            let n = sys::recv_with_fds(self.sock_fd, &mut tmp, &mut received_fds)?;
            if n == 0 {
                return Err(BrokerError::Closed);
            }
            self.buf.extend_from_slice(&tmp[..n]);
            self.fds.extend(received_fds.drain(..));
        }
        Ok(())
    }

    /// Reads the next complete frame `(FrameHeader, payload, attached_fds)`.
    pub fn recv_frame(&mut self) -> Result<(FrameHeader, Vec<u8>, Vec<OwnedFd>)> {
        self.compact();
        self.fill_until(FrameHeader::WIRE_LEN)?;

        let hdr_bytes: [u8; FrameHeader::WIRE_LEN] = self.buf
            [self.pos..self.pos + FrameHeader::WIRE_LEN]
            .try_into()
            .unwrap();
        let header = FrameHeader::decode(&hdr_bytes)?;
        let expected_fds = header.expected_fds()?;
        let total = FrameHeader::WIRE_LEN + header.payload_len as usize;

        self.fill_until(total)?;
        let payload = self.buf[self.pos + FrameHeader::WIRE_LEN..self.pos + total].to_vec();
        self.pos += total;
        self.compact();

        if self.fds.len() < expected_fds {
            return Err(BrokerError::Protocol(format!(
                "frame expected {expected_fds} SCM_RIGHTS fd(s), but only {} arrived",
                self.fds.len()
            )));
        }
        let mut frame_fds = Vec::with_capacity(expected_fds);
        for _ in 0..expected_fds {
            frame_fds.push(self.fds.pop_front().unwrap());
        }
        Ok((header, payload, frame_fds))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{FLAG_HAS_ONE_FD, FLAG_HAS_TWO_FDS, PROTOCOL_VERSION, msg_type};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn pipelined_frames_with_mixed_scm_rights_preserve_fd_alignment() {
        let (a, b) = UnixStream::pair().unwrap();
        let m1 = sys::create_memfd("t1", 4096).unwrap();
        let m2 = sys::create_memfd("t2", 4096).unwrap();
        let m3 = sys::create_memfd("t3", 4096).unwrap();

        let id1 = sys::fstat_identity(m1.as_raw_fd()).unwrap();
        let id2 = sys::fstat_identity(m2.as_raw_fd()).unwrap();
        let id3 = sys::fstat_identity(m3.as_raw_fd()).unwrap();

        // Pipeline 4 frames back-to-back: 0 fds, 1 fd, 0 fds, 2 fds.
        let h0 = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: msg_type::PING,
            flags: 0,
            payload_len: 4,
            correlation_id: 1,
        };
        let h1 = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: msg_type::IMPORT_FD,
            flags: FLAG_HAS_ONE_FD,
            payload_len: 4,
            correlation_id: 2,
        };
        let h2 = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: msg_type::PING,
            flags: 0,
            payload_len: 4,
            correlation_id: 3,
        };
        let h3 = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: msg_type::ATTACH_REPLY,
            flags: FLAG_HAS_TWO_FDS,
            payload_len: 4,
            correlation_id: 4,
        };

        send_frame(a.as_raw_fd(), &h0, b"aaaa", &[]).unwrap();
        send_frame(a.as_raw_fd(), &h1, b"bbbb", &[m1.as_raw_fd()]).unwrap();
        send_frame(a.as_raw_fd(), &h2, b"cccc", &[]).unwrap();
        send_frame(
            a.as_raw_fd(),
            &h3,
            b"dddd",
            &[m2.as_raw_fd(), m3.as_raw_fd()],
        )
        .unwrap();

        let mut reader = UdsFrameReader::new(b.as_raw_fd());

        let (rh0, rp0, rf0) = reader.recv_frame().unwrap();
        assert_eq!(
            (rh0.correlation_id, rp0.as_slice(), rf0.len()),
            (1, &b"aaaa"[..], 0)
        );

        let (rh1, rp1, rf1) = reader.recv_frame().unwrap();
        assert_eq!(
            (rh1.correlation_id, rp1.as_slice(), rf1.len()),
            (2, &b"bbbb"[..], 1)
        );
        assert_eq!(sys::fstat_identity(rf1[0].as_raw_fd()).unwrap(), id1);

        let (rh2, rp2, rf2) = reader.recv_frame().unwrap();
        assert_eq!(
            (rh2.correlation_id, rp2.as_slice(), rf2.len()),
            (3, &b"cccc"[..], 0)
        );

        let (rh3, rp3, rf3) = reader.recv_frame().unwrap();
        assert_eq!(
            (rh3.correlation_id, rp3.as_slice(), rf3.len()),
            (4, &b"dddd"[..], 2)
        );
        assert_eq!(sys::fstat_identity(rf3[0].as_raw_fd()).unwrap(), id2);
        assert_eq!(sys::fstat_identity(rf3[1].as_raw_fd()).unwrap(), id3);
    }
}
