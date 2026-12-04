use super::*;
use std::io::Cursor;
use std::net::TcpListener;

use rvisor_protocol::{Attempt, JobId, PlacementEpoch};

fn stalled_queue() -> (Arc<WorkerOutbound>, TcpStream, WorkerMessage) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let ack = WorkerMessage::ExitAck {
        job_id: JobId::new(1, 2),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
    };
    (
        Arc::new(WorkerOutbound::new(stream, PROTOCOL_VERSION)),
        peer,
        ack,
    )
}

#[test]
fn renewal_stall_a_full_run_starts_another_entry_and_delivers_every_ack_in_order() {
    let (outbound, mut peer, ack) = stalled_queue();
    let n = MAX_RUN_BYTES.div_ceil(ack.encode_frame(0).unwrap().len()) as u64;
    for i in 0..=n {
        outbound.enqueue_all(&[(ack.clone(), i)]).unwrap();
    }
    {
        let q = outbound.queue.lock().unwrap();
        assert_eq!(q.frames.len(), 2);
        assert!(q.frames[0].len() >= MAX_RUN_BYTES);
        assert_eq!(q.frames[1], ack.encode_frame(n).unwrap());
    }
    let stream = WorkerWriteHalf::Plain(outbound.stream.try_clone().unwrap());
    thread::scope(|scope| {
        scope.spawn(|| run_outbound_writer(stream, outbound.clone(), None));
        struct Close<'a>(&'a WorkerOutbound);
        impl Drop for Close<'_> {
            fn drop(&mut self) {
                self.0.shutdown();
            }
        }
        let _close = Close(&outbound);
        for i in 0..=n {
            let mut magic = [0; 4];
            peer.read_exact(&mut magic).unwrap();
            let (hdr, msg) = read_worker_frame_after_magic(&mut peer, magic).unwrap();
            assert_eq!((hdr.correlation_id, msg), (i, ack.clone()));
        }
    });
}

#[test]
fn renewal_stall_ack_runs_overflow_and_close_a_stalled_writers_connection() {
    let (outbound, mut peer, ack) = stalled_queue();
    let n = MAX_RUN_BYTES.div_ceil(ack.encode_frame(0).unwrap().len());
    let run = vec![(ack.clone(), 1); n];
    for _ in 0..MAX_OUTBOUND_FRAMES {
        outbound.enqueue_all(&run).unwrap();
    }
    let err = outbound.enqueue_all(&[(ack, 2)]).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::WouldBlock);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn renewal_stall_an_urgent_prepend_keeps_the_tail_run_open_at_capacity() {
    let (outbound, _peer, ack) = stalled_queue();
    for i in 0..MAX_OUTBOUND_FRAMES - 2 {
        outbound.enqueue(&ack, i as u64).unwrap();
    }
    outbound.enqueue_all(&[(ack.clone(), 254)]).unwrap();
    outbound.enqueue_urgent(&ack, 255).unwrap();
    outbound.enqueue_all(&[(ack.clone(), 256)]).unwrap();
    let q = outbound.queue.lock().unwrap();
    assert_eq!(q.frames.len(), MAX_OUTBOUND_FRAMES);
    assert_eq!(q.frames.front().unwrap(), &ack.encode_frame(255).unwrap());
    assert_eq!(
        q.frames.back().unwrap(),
        &[
            ack.encode_frame(254).unwrap(),
            ack.encode_frame(256).unwrap()
        ]
        .concat()
    );
}

#[test]
fn renewal_stall_frame_write() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, addr) = listener.accept().unwrap();
    let (diagnostics, lines) = Diagnostics::channel();
    let (outbound, writer) =
        WorkerOutbound::spawn_with_diagnostics(stream, PROTOCOL_VERSION, Some(diagnostics))
            .unwrap();
    let size = 16 * 1024 * 1024;
    outbound
        .queue
        .lock()
        .unwrap()
        .frames
        .push_back(vec![1; size]);
    outbound.cv.notify_one();
    let mut data = vec![0; size];
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    peer.read_exact(&mut data[..1]).unwrap();
    // Keep the peer from draining the frame for one production threshold.
    thread::sleep(SLOW_FRAME_WRITE);
    peer.read_exact(&mut data[1..]).unwrap();
    outbound.shutdown();
    writer.join().unwrap();
    let line = lines
        .recv_timeout(Duration::from_secs(5))
        .expect("slow frame line")
        .unwrap();
    let elapsed = line
        .strip_prefix(&format!(
            "rvisor-infra-scheduler: writing a frame of {size} bytes to the worker at {addr} took "
        ))
        .unwrap();
    assert!(elapsed.strip_suffix('s').unwrap().parse::<f64>().unwrap() >= 1.0);
}

#[test]
fn read_after_magic_roundtrips_and_rejects_oversized_header() {
    let msg = WorkerMessage::ExitAck {
        job_id: JobId::new(1, 42),
        attempt: Attempt(2),
        epoch: PlacementEpoch(3),
    };
    let encoded = msg.encode_frame(99).unwrap();
    let magic: [u8; 4] = encoded[0..4].try_into().unwrap();
    let mut cursor = Cursor::new(&encoded[4..]);
    let (hdr, decoded) = read_worker_frame_after_magic(&mut cursor, magic).unwrap();
    assert_eq!(hdr.correlation_id, 99);
    assert_eq!(decoded, msg);

    // Craft an oversized payload_len header and verify immediate rejection without OOM.
    let mut bad = [0u8; FrameHeader::WIRE_LEN];
    bad[0..4].copy_from_slice(&FRAME_MAGIC);
    bad[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    bad[6..8].copy_from_slice(&1u16.to_le_bytes());
    bad[8..12].copy_from_slice(&(MAX_FRAME_PAYLOAD_LEN + 1).to_le_bytes());
    let mut bad_cursor = Cursor::new(&bad[4..]);
    let err = read_worker_frame_after_magic(&mut bad_cursor, FRAME_MAGIC).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
}

#[test]
fn handshake_deadline_rejects_silent_tcp_peer_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _silent_client = TcpStream::connect(addr).unwrap();
    let (mut server_stream, _) = listener.accept().unwrap();

    let stop = AtomicBool::new(false);
    let start = Instant::now();
    let err = read_leading_magic(
        &mut server_stream,
        &stop,
        Some(Instant::now() + Duration::from_millis(80)),
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_millis(500));
}

#[test]
fn mid_frame_deadline_rejects_slowloris_peer() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (mut server_stream, _) = listener.accept().unwrap();

    // Send magic + partial header only, then stall.
    client.write_all(&FRAME_MAGIC).unwrap();
    client.write_all(&[1, 0, 1, 0]).unwrap();

    let stop = AtomicBool::new(false);
    let dl = Instant::now() + Duration::from_millis(120);
    let magic = read_leading_magic(&mut server_stream, &stop, Some(dl))
        .unwrap()
        .unwrap();
    assert_eq!(magic, FRAME_MAGIC);

    let err =
        read_worker_frame_after_magic_deadline(&mut server_stream, magic, dl, &stop).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TimedOut);
}
