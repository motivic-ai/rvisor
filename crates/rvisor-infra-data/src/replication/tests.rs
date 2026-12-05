use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

use super::*;
use crate::proto::encode_error_payload;

thread_local! {
    pub(super) static AT_TIMEOUT_ANSWER: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(super) static AT_FORWARD_REPLY: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// What the scripted peer does with a connection once it has read one request.
enum Answer {
    Close,
    Send(Vec<u8>),
    Hold(Duration),
}

/// Serves one connection per answer, in order; joins to the number of requests it read.
fn scripted_peer(answers: Vec<Answer>) -> (String, thread::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let peer = thread::spawn(move || {
        let mut requests = 0;
        for answer in answers {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            if matches!(read_raw_frame(&mut stream, &mut buf), Ok(Some(_))) {
                requests += 1;
            }
            match answer {
                Answer::Close => {}
                Answer::Send(bytes) => stream.write_all(&bytes).unwrap(),
                Answer::Hold(for_how_long) => thread::sleep(for_how_long),
            }
        }
        requests
    });
    (addr, peer)
}

fn frame(opcode: Opcode, status: StatusCode, payload: &[u8]) -> Vec<u8> {
    let mut bytes = FrameHeader::response(opcode, status, 1, payload.len() as u32)
        .encode()
        .to_vec();
    bytes.extend_from_slice(payload);
    bytes
}

fn error_frame(opcode: Opcode, err: &DataError) -> Vec<u8> {
    let mut w = BinWriter::new();
    encode_error_payload(err, &mut w);
    frame(opcode, err.status_code(), w.as_slice())
}

fn call(addr: &str, opcode: Opcode, read_timeout: Duration) -> Result<Vec<u8>, DataError> {
    let mut conn = PersistentRpcConn::new(addr.to_owned(), None, default_tls_server_name());
    conn.call_raw_with_timeout(opcode, 0, &1u64.to_le_bytes(), read_timeout)
        .map(|(_, body)| body)
}

#[test]
fn a_write_that_fails_after_it_was_sent_is_timeout_and_is_sent_once() {
    let ok = frame(Opcode::CounterAdd, StatusCode::Ok, &7i64.to_le_bytes());
    let cut_header = ok[..10].to_vec();
    let cut_payload = ok[..ok.len() - 3].to_vec();
    for (what, answer, read_timeout) in [
        ("closed", Answer::Close, PEER_IO_TIMEOUT),
        ("header cut", Answer::Send(cut_header), PEER_IO_TIMEOUT),
        ("payload cut", Answer::Send(cut_payload), PEER_IO_TIMEOUT),
        (
            "no answer in time",
            Answer::Hold(Duration::from_millis(400)),
            Duration::from_millis(50),
        ),
    ] {
        let (addr, peer) = scripted_peer(vec![answer]);
        let err = call(&addr, Opcode::CounterAdd, read_timeout).unwrap_err();
        assert!(
            matches!(err, DataError::Timeout(_)) && err.outcome_unknown(),
            "{what}: {err:?}"
        );
        assert_eq!(peer.join().unwrap(), 1, "{what}: sent once");
    }
}

#[test]
fn a_write_that_was_never_sent_is_not_timeout() {
    let no_socket = std::env::temp_dir().join(format!("rvisor-no-peer-{}", std::process::id()));
    let addr = format!("unix://{}", no_socket.display());
    let err = call(&addr, Opcode::CounterAdd, PEER_IO_TIMEOUT).unwrap_err();
    assert!(matches!(err, DataError::Io(_)), "{err:?}");

    let mut conn = PersistentRpcConn::new(addr, None, default_tls_server_name());
    let too_long = vec![0u8; MAX_DATA_FRAME_LEN as usize + 1];
    let err = conn
        .call_raw_with_timeout(Opcode::CounterAdd, 0, &too_long, PEER_IO_TIMEOUT)
        .unwrap_err();
    assert!(matches!(err, DataError::InvalidFrame(_)), "{err:?}");
}

#[test]
fn the_peers_own_refusal_of_a_write_is_passed_on() {
    for refusal in [
        DataError::InvalidArgument("no".into()),
        DataError::InvalidFrame("bad".into()),
        DataError::Timeout("proposal".into()),
    ] {
        let (addr, peer) = scripted_peer(vec![Answer::Send(error_frame(
            Opcode::CounterAdd,
            &refusal,
        ))]);
        let err = call(&addr, Opcode::CounterAdd, PEER_IO_TIMEOUT).unwrap_err();
        assert_eq!(err.status_code(), refusal.status_code(), "{err:?}");
        assert_eq!(err.to_string(), refusal.to_string());
        assert_eq!(peer.join().unwrap(), 1);
    }
}

/// Answers one request per scripted answer, on as many connections as the caller opens: a
/// connection stays open after `Send`. Reports the number of requests it read.
fn conversing_peer(script: Vec<Answer>) -> (String, mpsc::Receiver<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (done, requests_read) = mpsc::channel();
    thread::spawn(move || {
        let mut script = script.into_iter();
        let mut requests = 0;
        let mut buf = Vec::new();
        'connections: loop {
            let (mut stream, _) = listener.accept().unwrap();
            while let Ok(Some(request)) = read_raw_frame(&mut stream, &mut buf) {
                requests += 1;
                let sent = if let Some(Answer::Send(mut bytes)) = script.next() {
                    bytes[12..20].copy_from_slice(&request.stream_id.to_le_bytes());
                    stream.write_all(&bytes).unwrap();
                    true
                } else {
                    false
                };
                if script.len() == 0 {
                    break 'connections;
                }
                if !sent {
                    break;
                }
            }
        }
        let _ = done.send(requests);
    });
    (addr, requests_read)
}

fn pool_of_one(addr: String) -> RemoteRegionPool {
    RemoteRegionPool::with_blackout_threshold(HashMap::from([("home".to_owned(), addr)]), 3)
}

fn forward_add(pool: &RemoteRegionPool) -> DataError {
    let mut add = 1u64.to_le_bytes().to_vec();
    add.extend_from_slice(&1i64.to_le_bytes());
    pool.forward_raw("home", Opcode::CounterAdd, 0, &add)
        .unwrap_err()
}

fn timeout_reply() -> Answer {
    Answer::Send(error_frame(
        Opcode::CounterAdd,
        &DataError::Timeout("proposal".into()),
    ))
}

const PEER_DONE: Duration = Duration::from_secs(5);

#[test]
fn a_peers_own_timeout_reply_does_not_count_towards_blackout() {
    let (addr, requests_read) = conversing_peer((0..4).map(|_| timeout_reply()).collect());
    let pool = pool_of_one(addr);
    for _ in 0..4 {
        let err = forward_add(&pool);
        assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
        assert_eq!(pool.region_health("home"), Some(RegionHealth::Healthy));
    }
    assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(4));
}

#[test]
fn a_peers_timeout_reply_neither_counts_nor_clears_failed_exchanges() {
    let (addr, requests_read) = conversing_peer(vec![
        Answer::Close,
        timeout_reply(),
        Answer::Close,
        timeout_reply(),
        Answer::Close,
    ]);
    let pool = pool_of_one(addr);
    for health in [
        RegionHealth::Degraded,
        RegionHealth::Degraded,
        RegionHealth::Degraded,
        RegionHealth::Degraded,
        RegionHealth::Blackout,
    ] {
        let err = forward_add(&pool);
        assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
        assert_eq!(pool.region_health("home"), Some(health));
    }
    let refused = forward_add(&pool);
    assert!(
        matches!(refused, DataError::Io(ref msg) if msg.contains("is in blackout")),
        "{refused:?}"
    );
    assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(5));
}

#[test]
fn a_recovering_regions_timeout_reply_still_counts() {
    let (addr, requests_read) =
        conversing_peer(vec![timeout_reply(), Answer::Close, Answer::Close]);
    let pool = pool_of_one(addr);
    assert!(pool.set_region_health("home", RegionHealth::Recovering));
    for health in [
        RegionHealth::Degraded,
        RegionHealth::Degraded,
        RegionHealth::Blackout,
    ] {
        let err = forward_add(&pool);
        assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
        assert_eq!(pool.region_health("home"), Some(health));
    }
    assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(3));
}

/// Health, counted failures and idle connections of the one region.
fn region_state(pool: &RemoteRegionPool) -> (RegionHealth, u32, usize) {
    let region = &pool.regions["home"];
    let failures = region.health.lock().unwrap().consecutive_failures;
    (region.health(), failures, region.idle.lock().unwrap().len())
}

#[test]
fn a_forwarded_timeout_reply_that_arrives_in_blackout_counts_and_drops_its_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (holding, held) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        let mut buf = Vec::new();
        let (mut first, _) = listener.accept().unwrap();
        let request = read_raw_frame(&mut first, &mut buf).unwrap().unwrap();
        let _ = holding.send(());
        for _ in 0..3 {
            let (mut lost, _) = listener.accept().unwrap();
            let _ = read_raw_frame(&mut lost, &mut buf);
        }
        let _ = released.recv_timeout(PEER_DONE);
        let Answer::Send(mut bytes) = timeout_reply() else {
            unreachable!()
        };
        bytes[12..20].copy_from_slice(&request.stream_id.to_le_bytes());
        first.write_all(&bytes).unwrap();
    });
    let pool = Arc::new(pool_of_one(addr));
    let late = {
        let pool = pool.clone();
        thread::spawn(move || forward_add(&pool))
    };
    let peer_holds = held.recv_timeout(PEER_DONE);
    for _ in 0..3 {
        forward_add(&pool);
    }
    let before = region_state(&pool);
    let _ = release.send(());
    let err = late.join().unwrap();
    assert!(
        peer_holds.is_ok(),
        "the peer did not read the first request"
    );
    assert_eq!(before, (RegionHealth::Blackout, 3, 0));
    assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
    assert_eq!(region_state(&pool), (RegionHealth::Blackout, 4, 0));
    peer.join().unwrap();
}

#[test]
fn a_forwarded_timeout_reply_is_classified_under_the_health_lock() {
    let (addr, requests_read) = conversing_peer(vec![timeout_reply()]);
    let pool = Arc::new(pool_of_one(addr));
    assert!(pool.set_region_health("home", RegionHealth::Recovering));
    let (reached, at_decision) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let forwarding = {
        let pool = pool.clone();
        thread::spawn(move || {
            AT_TIMEOUT_ANSWER.set(Some(Box::new(move || {
                let _ = reached.send(());
                let _ = held.recv_timeout(PEER_DONE);
            })));
            forward_add(&pool)
        })
    };
    let deciding = at_decision.recv_timeout(PEER_DONE);
    let locked = matches!(
        pool.regions["home"].health.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    );
    let _ = release.send(());
    let err = forwarding.join().unwrap();
    assert!(deciding.is_ok(), "the forward did not classify its answer");
    assert!(locked, "the decision was taken outside the health lock");
    assert!(matches!(err, DataError::Timeout(_)), "{err:?}");
    assert_eq!(region_state(&pool), (RegionHealth::Degraded, 1, 1));
    assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(1));
}

#[test]
fn timeout_replies_after_a_completed_recovery_leave_the_region_healthy() {
    let pool = RegionConnPool::new("127.0.0.1:0".into(), 3, None, default_tls_server_name());
    pool.set_health(RegionHealth::Recovering);
    assert_eq!(pool.complete_recovery(), RegionHealth::Healthy);
    for _ in 0..3 {
        assert_eq!(pool.record_timeout_answer(), RegionHealth::Healthy);
    }
}

#[test]
fn a_draining_reply_counts_towards_blackout() {
    let draining = || {
        Answer::Send(error_frame(
            Opcode::CounterAdd,
            &DataError::Draining("leaving".into()),
        ))
    };
    let (addr, requests_read) = conversing_peer(vec![draining(), draining(), draining()]);
    let pool = pool_of_one(addr);
    for health in [
        RegionHealth::Degraded,
        RegionHealth::Degraded,
        RegionHealth::Blackout,
    ] {
        let err = forward_add(&pool);
        assert!(matches!(err, DataError::Draining(_)), "{err:?}");
        assert_eq!(pool.region_health("home"), Some(health));
    }
    assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(3));
}

#[test]
fn a_read_is_retried_once_whatever_cut_the_answer() {
    let ok = frame(Opcode::CounterGet, StatusCode::Ok, &7i64.to_le_bytes());
    let cut = || Answer::Send(ok[..10].to_vec());

    let (addr, peer) = scripted_peer(vec![cut(), Answer::Send(ok.clone())]);
    let body = call(&addr, Opcode::CounterGet, PEER_IO_TIMEOUT).unwrap();
    assert_eq!(body, 7i64.to_le_bytes());
    assert_eq!(peer.join().unwrap(), 2);

    let (addr, peer) = scripted_peer(vec![cut(), Answer::Close]);
    let err = call(&addr, Opcode::CounterGet, PEER_IO_TIMEOUT).unwrap_err();
    assert!(
        matches!(err, DataError::Io(_)) && is_connectivity_error(&err),
        "{err:?}"
    );
    assert_eq!(peer.join().unwrap(), 2);
}

#[test]
fn a_request_that_moves_a_cursor_is_not_retried() {
    assert!(!is_retryable_opcode(Opcode::RingSeek));
    assert!(!is_retryable_opcode(Opcode::RingFetch));
}

#[test]
fn a_forwarded_ok_reply_that_arrives_in_blackout_does_not_undo_blackout_or_pool_its_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (holding, held) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        let mut buf = Vec::new();
        let (mut first, _) = listener.accept().unwrap();
        let request = read_raw_frame(&mut first, &mut buf).unwrap().unwrap();
        let _ = holding.send(());
        for _ in 0..3 {
            let (mut lost, _) = listener.accept().unwrap();
            let _ = read_raw_frame(&mut lost, &mut buf);
        }
        let _ = released.recv_timeout(PEER_DONE);
        let mut ok = frame(Opcode::CounterAdd, StatusCode::Ok, &7i64.to_le_bytes());
        ok[12..20].copy_from_slice(&request.stream_id.to_le_bytes());
        first.write_all(&ok).unwrap();
    });
    let pool = Arc::new(pool_of_one(addr));
    let late = {
        let pool = pool.clone();
        thread::spawn(move || {
            let mut add = 1u64.to_le_bytes().to_vec();
            add.extend_from_slice(&1i64.to_le_bytes());
            pool.forward_raw("home", Opcode::CounterAdd, 0, &add)
        })
    };
    let peer_holds = held.recv_timeout(PEER_DONE);
    for _ in 0..3 {
        let _ = forward_add(&pool);
    }
    let before = region_state(&pool);
    let _ = release.send(());
    let res = late.join().unwrap();
    assert!(
        peer_holds.is_ok(),
        "the peer did not read the first request"
    );
    assert_eq!(before, (RegionHealth::Blackout, 3, 0));
    assert!(res.is_ok(), "expected Ok reply, got {res:?}");
    assert_eq!(region_state(&pool), (RegionHealth::Blackout, 3, 0));
    peer.join().unwrap();
}

#[test]
fn a_forwarded_ok_reply_on_degraded_promotes_under_the_health_lock() {
    let ok_reply = || {
        Answer::Send(frame(
            Opcode::CounterAdd,
            StatusCode::Ok,
            &7i64.to_le_bytes(),
        ))
    };
    let (addr, requests_read) = conversing_peer(vec![Answer::Close, Answer::Close, ok_reply()]);
    let pool = Arc::new(pool_of_one(addr));
    for _ in 0..2 {
        let _ = forward_add(&pool);
    }
    assert_eq!(region_state(&pool), (RegionHealth::Degraded, 2, 0));

    let (reached, at_decision) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let forwarding = {
        let pool = pool.clone();
        thread::spawn(move || {
            AT_FORWARD_REPLY.set(Some(Box::new(move || {
                let _ = reached.send(());
                let _ = held.recv_timeout(PEER_DONE);
            })));
            let mut add = 1u64.to_le_bytes().to_vec();
            add.extend_from_slice(&1i64.to_le_bytes());
            pool.forward_raw("home", Opcode::CounterAdd, 0, &add)
        })
    };
    let deciding = at_decision.recv_timeout(PEER_DONE);
    let locked = matches!(
        pool.regions["home"].health.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    );
    let _ = release.send(());
    let res = forwarding.join().unwrap();
    assert!(
        deciding.is_ok(),
        "the forward did not classify its Ok reply"
    );
    assert!(
        locked,
        "the Degraded -> Recovering transition ran outside the health lock"
    );
    assert!(res.is_ok(), "expected Ok reply, got {res:?}");
    assert_eq!(region_state(&pool), (RegionHealth::Recovering, 0, 1));
    assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(3));
}

#[test]
fn probe_region_still_promotes_blackout_to_recovering() {
    let ping_ok = Answer::Send(frame(Opcode::Ping, StatusCode::Ok, &0u64.to_le_bytes()));
    let (addr, requests_read) = conversing_peer(vec![ping_ok]);
    let pool = pool_of_one(addr);
    assert!(pool.set_region_health("home", RegionHealth::Blackout));
    assert_eq!(region_state(&pool), (RegionHealth::Blackout, 3, 0));
    let health = pool.probe_region("home").expect("probe succeeds");
    assert_eq!(health, RegionHealth::Recovering);
    assert_eq!(region_state(&pool), (RegionHealth::Recovering, 0, 1));
    assert_eq!(requests_read.recv_timeout(PEER_DONE), Ok(1));
}

fn test_forwarded_grant(seq: u64, raw: &[u8]) -> Arc<ForwardedGrant> {
    Arc::new(ForwardedGrant {
        job_id: JobId::new(0, seq),
        holder: "spiffe://rvisor.test/role/worker/region/us-west/id/w-1".into(),
        raw_bytes: raw.into(),
    })
}

#[test]
fn forward_granted_caches_handle_and_clears_on_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let peer = thread::spawn(move || {
        let mut seen_opcodes = Vec::new();
        // Connection 1: GrantPresentForwarded -> handle 7, CounterGet (with FLAG_GRANT + handle 7),
        // CounterGet (cached handle 7), then close before 3rd op.
        let (mut s1, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        for i in 0..3 {
            let raw = read_raw_frame(&mut s1, &mut buf).unwrap().unwrap();
            let hdr = raw.validate(false).unwrap();
            seen_opcodes.push((hdr.opcode, hdr.flags));
            if i == 0 {
                assert_eq!(hdr.opcode, Opcode::GrantPresentForwarded);
                assert_eq!(hdr.flags & FLAG_GRANT, 0);
                s1.write_all(&frame(
                    Opcode::GrantPresentForwarded,
                    StatusCode::Ok,
                    &7u32.to_le_bytes(),
                ))
                .unwrap();
            } else {
                assert_eq!(hdr.opcode, Opcode::CounterGet);
                assert_ne!(hdr.flags & FLAG_GRANT, 0);
                let handle = u32::from_le_bytes(buf[buf.len() - 4..].try_into().unwrap());
                assert_eq!(handle, 7);
                s1.write_all(&frame(
                    Opcode::CounterGet,
                    StatusCode::Ok,
                    &42i64.to_le_bytes(),
                ))
                .unwrap();
            }
        }
        // Close s1 so the next retryable op sees EOF and must reconnect + re-present!
        drop(s1);

        let (mut s2, _) = listener.accept().unwrap();
        let raw = read_raw_frame(&mut s2, &mut buf).unwrap().unwrap();
        let hdr = raw.validate(false).unwrap();
        seen_opcodes.push((hdr.opcode, hdr.flags));
        assert_eq!(hdr.opcode, Opcode::GrantPresentForwarded);
        s2.write_all(&frame(
            Opcode::GrantPresentForwarded,
            StatusCode::Ok,
            &9u32.to_le_bytes(),
        ))
        .unwrap();

        let raw = read_raw_frame(&mut s2, &mut buf).unwrap().unwrap();
        let hdr = raw.validate(false).unwrap();
        seen_opcodes.push((hdr.opcode, hdr.flags));
        assert_eq!(hdr.opcode, Opcode::CounterGet);
        let handle = u32::from_le_bytes(buf[buf.len() - 4..].try_into().unwrap());
        assert_eq!(handle, 9);
        s2.write_all(&frame(
            Opcode::CounterGet,
            StatusCode::Ok,
            &99i64.to_le_bytes(),
        ))
        .unwrap();
        seen_opcodes
    });

    let pool = pool_of_one(addr);
    let grant = test_forwarded_grant(1, b"signed-grant-v1");
    let req = 1u64.to_le_bytes();

    // Op 1: cache miss -> GrantPresentForwarded + CounterGet
    let (_, r1) = pool
        .forward_granted("home", Opcode::CounterGet, 0, &req, &grant)
        .unwrap();
    assert_eq!(r1, 42i64.to_le_bytes());

    // Op 2: cache hit -> CounterGet only
    let (_, r2) = pool
        .forward_granted("home", Opcode::CounterGet, 0, &req, &grant)
        .unwrap();
    assert_eq!(r2, 42i64.to_le_bytes());

    // Op 3: s1 was closed -> retryable CounterGet disconnects (clearing cache), reconnects,
    // re-presents grant (handle 9), and succeeds.
    let (_, r3) = pool
        .forward_granted("home", Opcode::CounterGet, 0, &req, &grant)
        .unwrap();
    assert_eq!(r3, 99i64.to_le_bytes());

    let seen = peer.join().unwrap();
    assert_eq!(
        seen.iter().map(|(op, _)| *op).collect::<Vec<_>>(),
        vec![
            Opcode::GrantPresentForwarded,
            Opcode::CounterGet,
            Opcode::CounterGet,
            Opcode::GrantPresentForwarded,
            Opcode::CounterGet,
        ]
    );
}

#[test]
fn forward_granted_propagates_peer_error_without_caching_and_keeps_region_healthy() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let peer = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        // Two calls: both must send GrantPresentForwarded because the first was refused and not cached.
        for _ in 0..2 {
            let raw = read_raw_frame(&mut s, &mut buf).unwrap().unwrap();
            let hdr = raw.validate(false).unwrap();
            assert_eq!(hdr.opcode, Opcode::GrantPresentForwarded);
            s.write_all(&error_frame(
                Opcode::GrantPresentForwarded,
                &DataError::FencingTokenStale("stale".into()),
            ))
            .unwrap();
        }
    });

    let pool = pool_of_one(addr);
    let grant = test_forwarded_grant(2, b"stale-grant");
    let req = 1u64.to_le_bytes();

    for _ in 0..2 {
        let err = pool
            .forward_granted("home", Opcode::CounterAdd, 0, &req, &grant)
            .unwrap_err();
        assert!(matches!(err, DataError::FencingTokenStale(_)), "{err:?}");
        assert_eq!(pool.region_health("home"), Some(RegionHealth::Healthy));
    }
    peer.join().unwrap();
}

#[test]
fn forward_granted_uncached_mode_presents_every_time() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let peer = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut ops = Vec::new();
        for _ in 0..4 {
            let raw = read_raw_frame(&mut s, &mut buf).unwrap().unwrap();
            let hdr = raw.validate(false).unwrap();
            ops.push(hdr.opcode);
            match hdr.opcode {
                Opcode::GrantPresentForwarded => {
                    s.write_all(&frame(
                        Opcode::GrantPresentForwarded,
                        StatusCode::Ok,
                        &0u32.to_le_bytes(),
                    ))
                    .unwrap();
                }
                Opcode::CounterGet => {
                    s.write_all(&frame(
                        Opcode::CounterGet,
                        StatusCode::Ok,
                        &5i64.to_le_bytes(),
                    ))
                    .unwrap();
                }
                other => panic!("unexpected opcode {other:?}"),
            }
        }
        ops
    });

    let pool = pool_of_one(addr);
    pool.set_forwarded_grant_cache(false);
    let grant = test_forwarded_grant(3, b"uncached-grant");
    let req = 1u64.to_le_bytes();

    for _ in 0..2 {
        let (_, resp) = pool
            .forward_granted("home", Opcode::CounterGet, 0, &req, &grant)
            .unwrap();
        assert_eq!(resp, 5i64.to_le_bytes());
    }
    assert_eq!(
        peer.join().unwrap(),
        vec![
            Opcode::GrantPresentForwarded,
            Opcode::CounterGet,
            Opcode::GrantPresentForwarded,
            Opcode::CounterGet,
        ]
    );
}
