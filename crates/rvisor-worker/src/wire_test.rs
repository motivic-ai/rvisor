use super::*;
use std::io::Cursor;

struct ChunkedReader {
    data: Vec<u8>,
    pos: usize,
    step: usize,
    timeout_every: usize,
    calls: usize,
}

impl Read for ChunkedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.calls += 1;
        if self.timeout_every > 0 && self.calls.is_multiple_of(self.timeout_every) {
            return Err(io::Error::new(ErrorKind::TimedOut, "simulated timeout"));
        }
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let n = self.step.min(self.data.len() - self.pos).min(buf.len());
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn warden_frame_reader_survives_partial_reads_and_timeouts() {
    let mut wire = Vec::new();
    write_warden_frame(&mut wire, &RuntimeControlMessage::Ready, 7).unwrap();
    write_warden_frame(
        &mut wire,
        &RuntimeControlMessage::Error {
            code: 42,
            message: "boom".into(),
        },
        8,
    )
    .unwrap();

    let mut src = ChunkedReader {
        data: wire,
        pos: 0,
        step: 3,
        timeout_every: 2,
        calls: 0,
    };
    let mut reader = WardenFrameReader::new();
    let mut frames = Vec::new();
    loop {
        match reader.read_next(&mut src).unwrap() {
            FrameRead::Frame(h, m) => frames.push((h.correlation_id, m)),
            FrameRead::Timeout => continue,
            FrameRead::Eof => break,
        }
    }
    assert_eq!(
        frames,
        vec![
            (7, RuntimeControlMessage::Ready),
            (
                8,
                RuntimeControlMessage::Error {
                    code: 42,
                    message: "boom".into()
                }
            ),
        ]
    );
}

#[test]
fn warden_frame_reader_read_once_returns_after_partial_read_and_preserves_bytes() {
    let mut wire = Vec::new();
    write_warden_frame(&mut wire, &RuntimeControlMessage::Ready, 11).unwrap();
    write_warden_frame(&mut wire, &RuntimeControlMessage::RenewLeaseAck, 12).unwrap();

    let mut src = ChunkedReader {
        data: wire,
        pos: 0,
        step: 3,
        timeout_every: 0,
        calls: 0,
    };
    let mut reader = WardenFrameReader::new();
    let mut frames = Vec::new();
    let mut partial_ticks = 0usize;
    loop {
        let calls_before = src.calls;
        match reader.read_once(&mut src).unwrap() {
            FrameRead::Frame(h, m) => {
                assert!(
                    src.calls - calls_before <= 1,
                    "read_once must perform at most one underlying read per pass"
                );
                frames.push((h.correlation_id, m));
            }
            FrameRead::Timeout => {
                assert_eq!(
                    src.calls - calls_before,
                    1,
                    "partial read must return after exactly one read"
                );
                partial_ticks += 1;
            }
            FrameRead::Eof => break,
        }
    }
    assert!(
        partial_ticks > 0,
        "expected partial reads to yield control back to caller"
    );
    assert_eq!(
        frames,
        vec![
            (11, RuntimeControlMessage::Ready),
            (12, RuntimeControlMessage::RenewLeaseAck),
        ]
    );
}

#[test]
fn worker_frame_roundtrip_eof() {
    let mut buf = Vec::new();
    let msg = WorkerMessage::ExitAck {
        job_id: rvisor_protocol::JobId::new(2, 99),
        attempt: rvisor_protocol::Attempt(1),
        epoch: rvisor_protocol::PlacementEpoch(3),
    };
    write_worker_frame(&mut buf, &msg, 55).unwrap();
    let mut cur = Cursor::new(buf);
    let (hdr, decoded) = read_worker_frame(&mut cur).unwrap().unwrap();
    assert_eq!(hdr.correlation_id, 55);
    assert_eq!(decoded, msg);
    assert!(read_worker_frame(&mut cur).unwrap().is_none());
}
