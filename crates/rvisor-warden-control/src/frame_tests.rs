use std::io::Cursor;

use rvisor_protocol::{PROTOCOL_VERSION, RuntimeStatus, RuntimeTerminate};

use super::*;

/// Hands out `fast` bytes at once, then one byte or one `Interrupted` per 10 ms.
struct Slow {
    wire: Vec<u8>,
    at: usize,
    fast: usize,
    interrupts: usize,
}

impl Read for Slow {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut n = buf.len().min(self.fast.saturating_sub(self.at));
        if n == 0 {
            std::thread::sleep(Duration::from_millis(10));
            if self.interrupts > 0 {
                self.interrupts -= 1;
                return Err(io::ErrorKind::Interrupted.into());
            }
            n = 1.min(self.wire.len() - self.at);
        }
        buf[..n].copy_from_slice(&self.wire[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

#[test]
fn frame_deadline_holds_without_a_read_timeout() {
    let mut wire = Vec::new();
    let msg = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 2500 });
    write_frame(&mut wire, 7, &msg).unwrap();
    assert!(wire.len() > FrameHeader::WIRE_LEN);
    let read = |fast, interrupts, limit| {
        let mut slow = Slow {
            wire: wire.clone(),
            at: 0,
            fast,
            interrupts,
        };
        let r = read_frame_cancellable(&mut slow, 1024, Duration::from_millis(limit), || false);
        (r, slow.interrupts)
    };
    fn timed_out<T>(r: Result<T, FrameError>, cid: Option<u64>) -> bool {
        matches!(r, Err(FrameError::ReadTimeout { correlation_id }) if correlation_id == cid)
    }

    // No read of `Slow` ever times out.
    assert!(timed_out(read(1, 0, 100).0, None));
    assert!(timed_out(read(FrameHeader::WIRE_LEN, 0, 5).0, Some(7)));
    for (fast, cid) in [(1, None), (FrameHeader::WIRE_LEN, Some(7))] {
        let (r, interrupts_left) = read(fast, 30, 100);
        assert!(timed_out(r, cid) && interrupts_left > 0);
    }
    assert!(matches!(read(1, 2, 60_000).0, Ok(Some((h, m))) if h.correlation_id == 7 && m == msg));
}

#[test]
fn roundtrip_and_clean_eof() {
    let mut wire = Vec::new();
    write_frame(&mut wire, 42, &RuntimeControlMessage::QueryStatus).unwrap();
    write_frame(
        &mut wire,
        99,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 2500 }),
    )
    .unwrap();

    let mut cursor = Cursor::new(wire);
    let (h1, m1) = read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .unwrap()
        .unwrap();
    assert_eq!(h1.correlation_id, 42);
    assert_eq!(m1, RuntimeControlMessage::QueryStatus);

    let (h2, m2) = read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .unwrap()
        .unwrap();
    assert_eq!(h2.correlation_id, 99);
    assert_eq!(
        m2,
        RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 2500 })
    );

    assert!(
        read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
            .unwrap()
            .is_none()
    );
}

#[test]
fn rejects_oversized_payload_before_reading_body() {
    let hdr = FrameHeader {
        version: PROTOCOL_VERSION,
        msg_type: 104,
        payload_len: u32::MAX,
        correlation_id: 777,
    };
    let mut cursor = Cursor::new(hdr.encode().to_vec());
    let err = read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap_err();
    assert!(matches!(
        err,
        FrameError::PayloadTooLarge {
            correlation_id: 777,
            payload_len: u32::MAX,
            max_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN
        }
    ));
    assert!(!err.framing_intact());
}

#[test]
fn rejects_bad_magic_and_unsupported_version() {
    let mut bad_magic = FrameHeader {
        version: PROTOCOL_VERSION,
        msg_type: 104,
        payload_len: 0,
        correlation_id: 55,
    }
    .encode();
    bad_magic[0..4].copy_from_slice(b"NOPE");
    let err = read_frame(&mut Cursor::new(bad_magic), 1024).unwrap_err();
    assert!(matches!(
        err,
        FrameError::InvalidHeader {
            correlation_id: 0,
            source: WireError::InvalidMagic(_)
        }
    ));

    let bad_ver = FrameHeader {
        version: PROTOCOL_VERSION + 99,
        msg_type: 104,
        payload_len: 0,
        correlation_id: 55,
    }
    .encode();
    let err = read_frame(&mut Cursor::new(bad_ver), 1024).unwrap_err();
    assert!(matches!(
        err,
        FrameError::InvalidHeader {
            correlation_id: 55,
            source: WireError::UnsupportedVersion(_)
        }
    ));
}

#[test]
fn rejects_truncated_header_and_payload() {
    let mut cursor = Cursor::new(vec![b'R', b'V', b'S']);
    let err = read_frame(&mut cursor, 1024).unwrap_err();
    assert!(matches!(
        err,
        FrameError::Truncated {
            correlation_id: None,
            expected: FrameHeader::WIRE_LEN,
            actual: 3
        }
    ));

    let hdr = FrameHeader {
        version: PROTOCOL_VERSION,
        msg_type: 103,
        payload_len: 4,
        correlation_id: 123,
    };
    let mut bytes = hdr.encode().to_vec();
    bytes.extend_from_slice(&[1, 2]);
    let err = read_frame(&mut Cursor::new(bytes), 1024).unwrap_err();
    assert!(matches!(
        err,
        FrameError::Truncated {
            correlation_id: Some(123),
            expected: 24,
            actual: 22
        }
    ));
}

#[test]
fn invalid_payload_keeps_framing_intact() {
    let bad_hdr = FrameHeader {
        version: PROTOCOL_VERSION,
        msg_type: 999,
        payload_len: 3,
        correlation_id: 88,
    };
    let mut wire = bad_hdr.encode().to_vec();
    wire.extend_from_slice(&[1, 2, 3]);
    write_frame(
        &mut wire,
        89,
        &RuntimeControlMessage::Status(RuntimeStatus::Running),
    )
    .unwrap();

    let mut cursor = Cursor::new(wire);
    let err = read_frame(&mut cursor, 1024).unwrap_err();
    assert!(err.framing_intact());
    assert_eq!(err.correlation_id(), 88);

    let (hdr, msg) = read_frame(&mut cursor, 1024).unwrap().unwrap();
    assert_eq!(hdr.correlation_id, 89);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Running));
}

#[test]
fn worst_case_wave2b_fs_entries_and_exec_output_fit_default_frame_limit() {
    use rvisor_protocol::{
        MAX_EXEC_OUTPUT_BYTES, MAX_FS_DIR_ENTRIES, MAX_FS_NAME_BYTES, RuntimeExecOutputSlice,
        RuntimeFsDirEntry, RuntimeFsFileKind, RuntimeFsResponse,
    };

    let max_entries: Vec<RuntimeFsDirEntry> = (0..MAX_FS_DIR_ENTRIES)
        .map(|i| RuntimeFsDirEntry {
            name: "a".repeat(MAX_FS_NAME_BYTES),
            kind: RuntimeFsFileKind::Regular,
            ino: i as u64 + 1,
            size: 4096,
            mode: 0o644,
            mtime_ns: 1_700_000_000,
        })
        .collect();
    let entries_msg = RuntimeControlMessage::FsResponse(RuntimeFsResponse::Entries(max_entries));
    let mut wire = Vec::new();
    write_frame(&mut wire, 101, &entries_msg).unwrap();
    let mut cursor = Cursor::new(wire);
    let (hdr, decoded) = read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .unwrap()
        .unwrap();
    assert_eq!(hdr.correlation_id, 101);
    assert!(hdr.payload_len as usize <= DEFAULT_MAX_FRAME_PAYLOAD_LEN);
    assert_eq!(decoded, entries_msg);

    let max_slice = RuntimeControlMessage::ExecOutputSlice(RuntimeExecOutputSlice {
        exec_id: 7,
        stdout: vec![b'x'; MAX_EXEC_OUTPUT_BYTES],
        stdout_offset: 0,
        stdout_next_offset: MAX_EXEC_OUTPUT_BYTES as u64,
        stderr: vec![b'y'; MAX_EXEC_OUTPUT_BYTES],
        stderr_offset: 0,
        stderr_next_offset: MAX_EXEC_OUTPUT_BYTES as u64,
        done: true,
    });
    let mut wire = Vec::new();
    write_frame(&mut wire, 102, &max_slice).unwrap();
    let mut cursor = Cursor::new(wire);
    let (hdr, decoded) = read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
        .unwrap()
        .unwrap();
    assert_eq!(hdr.correlation_id, 102);
    assert!(hdr.payload_len as usize <= DEFAULT_MAX_FRAME_PAYLOAD_LEN);
    assert_eq!(decoded, max_slice);
}
