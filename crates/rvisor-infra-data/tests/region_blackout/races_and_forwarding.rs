use super::*;

// ---------------------------------------------------------------------------
// Test 6: Regression — no TOCTOU race between SessionOpenFenced and
//         concurrent session-bound LockAcquire / LockRenew
// ---------------------------------------------------------------------------

#[test]
fn session_open_fenced_races_concurrent_lock_acquire_and_renew_without_toctou() {
    const WAL_CMD_LOCK_GRANT: u8 = 14;
    const WAL_CMD_LOCK_RENEW: u8 = 15;

    let pause_log = Arc::new(PauseOnWalCmdLog::new());
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&pause_log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    let addr = srv.bound_addr().to_string();

    let mut cli_main = connect_client(&addr);
    let job = JobId::new(7, 77);
    let lock = cli_main
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "race",
            "fenced-lock",
        ))
        .unwrap();

    // Part 1: Deterministic pause inside LockAcquire WAL append while SessionOpenFenced(epoch=2)
    // races concurrently. Without `fenced_session_gate` around LockAcquire, epoch=2 would return
    // while LockAcquire is mid-flight, and LockAcquire would then commit and leave epoch=1 holding
    // the lock (blocking epoch=2 with LockContended).
    let (sid1, _) = cli_main.session_open_fenced(60_000, job, 1, 1).unwrap();
    let h1 = session_holder_id(sid1);

    pause_log.arm(WAL_CMD_LOCK_GRANT);
    let addr_a = addr.clone();
    let h1_a = h1.clone();
    let t_acquire = thread::spawn(move || {
        let mut cli = connect_client(&addr_a);
        cli.lock_acquire(lock.object_id, &h1_a, LockMode::Exclusive, 60_000, 0)
    });

    pause_log.wait_until_paused(Duration::from_secs(5));

    let epoch2_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let epoch2_done_bg = Arc::clone(&epoch2_done);
    let addr_b = addr.clone();
    let t_open2 = thread::spawn(move || {
        let mut cli = connect_client(&addr_b);
        let res = cli.session_open_fenced(60_000, job, 1, 2);
        epoch2_done_bg.store(true, Ordering::Release);
        res
    });

    // SessionOpenFenced(epoch=2) must serialize behind the in-flight LockAcquire critical section.
    thread::sleep(Duration::from_millis(30));
    assert!(
        !epoch2_done.load(Ordering::Acquire),
        "SessionOpenFenced(epoch=2) must wait for in-flight session-bound LockAcquire"
    );

    pause_log.release();

    let g1 = t_acquire
        .join()
        .expect("acquire thread panicked")
        .expect("epoch=1 acquire committed before epoch=2 revocation");
    let (sid2, _) = t_open2
        .join()
        .expect("open2 thread panicked")
        .expect("epoch=2 SessionOpenFenced succeeded");

    // Once epoch=2 succeeds, epoch=1 must NOT hold the lock and epoch=2 must acquire immediately
    // with wait_ms=0 (never LockContended).
    assert!(
        cli_main
            .lock_check(lock.object_id, &h1, g1.fencing_token)
            .is_err(),
        "epoch=1 must no longer hold the lock after epoch=2 SessionOpenFenced"
    );
    let h2 = session_holder_id(sid2);
    let g2 = cli_main
        .lock_acquire(lock.object_id, &h2, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=2 must acquire lock immediately without LockContended");
    assert!(g2.fencing_token > g1.fencing_token);
    assert!(matches!(
        cli_main.lock_renew(lock.object_id, &h1, g1.fencing_token, 60_000),
        Err(DataError::FencingTokenStale(_))
    ));
    assert!(matches!(
        cli_main.lock_acquire(lock.object_id, &h1, LockMode::Exclusive, 60_000, 0),
        Err(DataError::FencingTokenStale(_))
    ));

    // Part 2: Deterministic pause inside LockRenew WAL append while SessionOpenFenced(epoch=3)
    // races concurrently.
    pause_log.arm(WAL_CMD_LOCK_RENEW);
    let addr_a = addr.clone();
    let h2_a = h2.clone();
    let g2_tok = g2.fencing_token;
    let t_renew = thread::spawn(move || {
        let mut cli = connect_client(&addr_a);
        cli.lock_renew(lock.object_id, &h2_a, g2_tok, 60_000)
    });

    pause_log.wait_until_paused(Duration::from_secs(5));

    let epoch3_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let epoch3_done_bg = Arc::clone(&epoch3_done);
    let addr_b = addr.clone();
    let t_open3 = thread::spawn(move || {
        let mut cli = connect_client(&addr_b);
        let res = cli.session_open_fenced(60_000, job, 1, 3);
        epoch3_done_bg.store(true, Ordering::Release);
        res
    });

    thread::sleep(Duration::from_millis(30));
    assert!(
        !epoch3_done.load(Ordering::Acquire),
        "SessionOpenFenced(epoch=3) must wait for in-flight session-bound LockRenew"
    );

    pause_log.release();

    let _ = t_renew
        .join()
        .expect("renew thread panicked")
        .expect("epoch=2 renew committed before epoch=3 revocation");
    let (sid3, _) = t_open3
        .join()
        .expect("open3 thread panicked")
        .expect("epoch=3 SessionOpenFenced succeeded");

    assert!(
        cli_main
            .lock_check(lock.object_id, &h2, g2.fencing_token)
            .is_err(),
        "epoch=2 must no longer hold the lock after epoch=3 SessionOpenFenced"
    );
    let h3 = session_holder_id(sid3);
    let g3 = cli_main
        .lock_acquire(lock.object_id, &h3, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=3 must acquire lock immediately without LockContended");
    assert!(g3.fencing_token > g2.fencing_token);
    cli_main
        .lock_release(lock.object_id, &h3, g3.fencing_token)
        .unwrap();

    // Part 3: Contention waiter (`wait_ms > 0`) MUST drop `fenced_session_gate` before parking in
    // `wait_until_retryable` so `SessionOpenFenced(epoch=4)` does not deadlock and the waking
    // epoch=3 waiter fails closed with `FencingTokenStale`.
    let ext = cli_main
        .lock_acquire(
            lock.object_id,
            "external-holder",
            LockMode::Exclusive,
            60_000,
            0,
        )
        .unwrap();
    let addr_a = addr.clone();
    let h3_wait = h3.clone();
    let t_waiter = thread::spawn(move || {
        let mut cli = connect_client(&addr_a);
        cli.lock_acquire(lock.object_id, &h3_wait, LockMode::Exclusive, 60_000, 5_000)
    });
    thread::sleep(Duration::from_millis(40));

    let (sid4, _) = cli_main
        .session_open_fenced(60_000, job, 1, 4)
        .expect("SessionOpenFenced(epoch=4) must not deadlock against parked LockAcquire waiter");
    cli_main
        .lock_release(lock.object_id, "external-holder", ext.fencing_token)
        .unwrap();
    let waiter_res = t_waiter.join().expect("waiter thread panicked");
    assert!(
        matches!(waiter_res, Err(DataError::FencingTokenStale(_))),
        "waking revoked waiter must fail with FencingTokenStale, got {waiter_res:?}"
    );
    let h4 = session_holder_id(sid4);
    let g4 = cli_main
        .lock_acquire(lock.object_id, &h4, LockMode::Exclusive, 60_000, 0)
        .expect("epoch=4 acquires lock cleanly after external holder releases");
    cli_main
        .lock_release(lock.object_id, &h4, g4.fencing_token)
        .unwrap();

    // Part 4: Multi-round concurrent barrier stress race between SessionOpenFenced(epoch=k+1)
    // and LockAcquire / LockRenew from epoch=k.
    let mut cur_sid = sid4;
    let mut cur_epoch = 4u64;
    for _ in 0..24 {
        let next_epoch = cur_epoch + 1;
        let cur_holder = session_holder_id(cur_sid);
        let barrier = Arc::new(std::sync::Barrier::new(3));

        let b1 = Arc::clone(&barrier);
        let addr1 = addr.clone();
        let h_acq = cur_holder.clone();
        let t1 = thread::spawn(move || {
            let mut cli = connect_client(&addr1);
            b1.wait();
            if let Ok(g) = cli.lock_acquire(lock.object_id, &h_acq, LockMode::Exclusive, 60_000, 0)
            {
                let _ = cli.lock_renew(lock.object_id, &h_acq, g.fencing_token, 60_000);
            }
        });

        let b2 = Arc::clone(&barrier);
        let addr2 = addr.clone();
        let t2 = thread::spawn(move || {
            let mut cli = connect_client(&addr2);
            b2.wait();
            cli.session_open_fenced(60_000, job, 1, next_epoch)
                .expect("next epoch SessionOpenFenced succeeds")
        });

        barrier.wait();
        let (next_sid, _) = t2.join().expect("open thread panicked");
        t1.join().expect("acquire/renew thread panicked");

        let next_holder = session_holder_id(next_sid);
        let g_next = cli_main
            .lock_acquire(lock.object_id, &next_holder, LockMode::Exclusive, 60_000, 0)
            .expect("new epoch must NEVER see LockContended after SessionOpenFenced succeeds");
        cli_main
            .lock_release(lock.object_id, &next_holder, g_next.fencing_token)
            .unwrap();

        cur_sid = next_sid;
        cur_epoch = next_epoch;
    }

    srv.shutdown();
}

// ---------------------------------------------------------------------------
// Test 7: The outcome a forwarding region reports when the home region's answer is lost
// ---------------------------------------------------------------------------

/// Carries bytes between a region and its peer's socket. While `drop_answers` is set, it closes a
/// connection when the peer's answer arrives instead of passing it back.
struct AnswerDroppingRelay {
    sock_path: PathBuf,
    drop_answers: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<Vec<Pump>>>,
}

impl AnswerDroppingRelay {
    fn spawn(sock_path: &Path, upstream: &Path) -> Self {
        let listener = UnixListener::bind(sock_path).expect("bind relay socket");
        let drop_answers = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let drop_answers = Arc::clone(&drop_answers);
            let stop = Arc::clone(&stop);
            let upstream = upstream.to_path_buf();
            thread::spawn(move || {
                let mut pumps = Vec::new();
                for down in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(down) = down else { break };
                    let Ok(up) = UnixStream::connect(&upstream) else {
                        continue;
                    };
                    let clone = |s: &UnixStream| s.try_clone().expect("clone relay stream");
                    let (mut down_read, mut up_write) = (clone(&down), clone(&up));
                    pumps.push((
                        clone(&down),
                        thread::spawn(move || {
                            let _ = std::io::copy(&mut down_read, &mut up_write);
                            let _ = up_write.shutdown(Shutdown::Both);
                        }),
                    ));
                    let drop_answers = Arc::clone(&drop_answers);
                    pumps.push((
                        clone(&up),
                        thread::spawn(move || {
                            let (mut up, mut down) = (up, down);
                            let mut buf = [0u8; 16 * 1024];
                            loop {
                                match up.read(&mut buf) {
                                    Ok(n) if n > 0 && !drop_answers.load(Ordering::SeqCst) => {
                                        if down.write_all(&buf[..n]).is_err() {
                                            break;
                                        }
                                    }
                                    _ => break,
                                }
                            }
                            let _ = down.shutdown(Shutdown::Both);
                            let _ = up.shutdown(Shutdown::Both);
                        }),
                    ));
                }
                pumps
            })
        };
        Self {
            sock_path: sock_path.to_path_buf(),
            drop_answers,
            stop,
            accept: Some(accept),
        }
    }
}

impl Drop for AnswerDroppingRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.sock_path);
        let pumps = self.accept.take().and_then(|accept| accept.join().ok());
        let pumps: Vec<Pump> = pumps.into_iter().flatten().collect();
        for (stream, _) in &pumps {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for (_, pump) in pumps {
            let _ = pump.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

#[test]
fn forwarded_write_whose_answer_is_lost_is_timeout_and_was_applied() {
    let dir = TempDirGuard::new("forward-outcome");
    let east_sock = dir.path().join("us-east.sock");
    let west_sock = dir.path().join("us-west.sock");
    let relay_sock = dir.path().join("relay.sock");
    let east_uri = format!("unix://{}", east_sock.display());
    let west_uri = format!("unix://{}", west_sock.display());
    let relay_uri = format!("unix://{}", relay_sock.display());

    let (_east_svc, east_srv) = spawn_wal_region(
        "us-east",
        1,
        &dir.path().join("east-wal"),
        &east_sock,
        HashMap::new(),
        3,
    );
    let relay = AnswerDroppingRelay::spawn(&relay_sock, &east_sock);
    // The server's own probe of the region goes through the relay too; a threshold that is
    // never reached keeps its lost answers from putting the region into blackout.
    let (_west_svc, west_srv) = spawn_wal_region(
        "us-west",
        2,
        &dir.path().join("west-wal"),
        &west_sock,
        HashMap::from([("us-east".into(), relay_uri)]),
        u32::MAX,
    );

    let mut west_cli = connect_client(&west_uri);
    let mut ctr_req = CreateOrOpenReq::named(ObjectKind::Counter, "global-ns", "quota");
    ctr_req.consistency = Consistency::Global;
    ctr_req.durable_default = true;
    ctr_req.home_region = "us-east".into();
    let west_ctr = west_cli.create_or_open(&ctr_req).unwrap();
    assert_eq!(
        west_cli.counter_add(west_ctr.object_id, 100, true).unwrap(),
        100
    );

    // The home region applies the add and answers; the answer never reaches the forwarding region.
    relay.drop_answers.store(true, Ordering::SeqCst);
    let lost = west_cli
        .counter_add(west_ctr.object_id, 1, true)
        .unwrap_err();
    assert!(
        matches!(lost, DataError::Timeout(_)) && lost.outcome_unknown(),
        "an add whose answer was lost may have been applied, got {lost:?}"
    );

    let mut east_cli = connect_client(&east_uri);
    let east_ctr = east_cli.create_or_open(&ctr_req).unwrap();
    assert_eq!(
        east_cli.counter_get(east_ctr.object_id, false).unwrap(),
        101,
        "the home region applied the add whose answer was lost"
    );

    west_srv.shutdown();
    drop(relay);
    east_srv.shutdown();
}

fn direct_dict_put(svc: &DataService, object_id: u64, key: &[u8], value: &[u8], durable: bool) {
    let mut w = BinWriter::with_capacity(24 + key.len() + value.len());
    w.write_u64(object_id);
    w.write_u32(1);
    w.write_bytes(key);
    w.write_bytes(value);
    let flags = if durable { FLAG_DURABLE } else { 0 };
    let mut out = BinWriter::new();
    let (res, _) = svc.dispatch_frame(Opcode::DictPut, flags, 1, w.into_vec(), &mut out);
    res.expect("direct DictPut succeeds");
}

#[test]
fn oversized_regional_dict_batches_across_frames_and_converges_on_recovery() {
    let dir = TempDirGuard::new("oversized-dict-batch");
    let east_wal = dir.path().join("east-wal");
    let west_wal = dir.path().join("west-wal");
    let west_sock = dir.path().join("us-west.sock");
    let west_uri = format!("unix://{}", west_sock.display());

    let (_west_svc, west_srv) =
        spawn_wal_region("us-west", 2, &west_wal, &west_sock, HashMap::new(), 3);

    // Open `us-east` without a background reaper so every sync pass is driven explicitly.
    let east_log = Arc::new(
        LocalWalDataLog::open(&east_wal, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let east_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                remote_regions: HashMap::from([("us-west".into(), west_uri.clone())]),
                blackout_failure_threshold: 3,
                ..DataServiceConfig::default()
            },
            east_log as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open east DataService"),
    );
    east_svc.start_serving().unwrap();

    let mut dict_req = CreateOrOpenReq::named(ObjectKind::Dict, "app", "large-dict");
    dict_req.consistency = Consistency::Regional;
    dict_req.durable_default = true;
    let east_dict = east_svc.create_or_open_internal(dict_req.clone()).unwrap();

    // Two 9 MiB values in one regional dict (> 16 MiB MAX_DATA_FRAME_LEN combined).
    let val_a = vec![0x11u8; 9 * 1024 * 1024];
    let val_b = vec![0x22u8; 9 * 1024 * 1024];
    direct_dict_put(&east_svc, east_dict.object_id, b"k1", &val_a, true);
    direct_dict_put(&east_svc, east_dict.object_id, b"k2", &val_b, true);

    // Phase A: Full-export anti-entropy sync during `Recovering` must split across frames and
    // complete recovery to `Healthy`.
    east_svc.set_remote_region_health("us-west", RegionHealth::Recovering);
    assert_eq!(east_svc.sync_cross_region_once(), 1);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Healthy)
    );
    // Dirty markers were cleared once all batches succeeded.
    assert_eq!(east_svc.sync_cross_region_once(), 0);

    let mut west_cli = connect_client(&west_uri);
    let west_dict = west_cli.create_or_open(&dict_req).unwrap();
    let got_a = west_cli
        .dict_get(west_dict.object_id, &[b"k1"], false)
        .unwrap();
    assert_eq!(got_a[0].as_ref().map(|i| &i.value), Some(&val_a));
    let got_b = west_cli
        .dict_get(west_dict.object_id, &[b"k2"], false)
        .unwrap();
    assert_eq!(got_b[0].as_ref().map(|i| &i.value), Some(&val_b));

    // Phase B: Dirty-delta sync while `Healthy` also batches across frames.
    let val_c = vec![0x33u8; 9 * 1024 * 1024];
    let val_d = vec![0x44u8; 9 * 1024 * 1024];
    direct_dict_put(&east_svc, east_dict.object_id, b"k3", &val_c, true);
    direct_dict_put(&east_svc, east_dict.object_id, b"k4", &val_d, true);
    assert_eq!(east_svc.sync_cross_region_once(), 1);
    assert_eq!(east_svc.sync_cross_region_once(), 0);

    let got_c = west_cli
        .dict_get(west_dict.object_id, &[b"k3"], false)
        .unwrap();
    assert_eq!(got_c[0].as_ref().map(|i| &i.value), Some(&val_c));
    let got_d = west_cli
        .dict_get(west_dict.object_id, &[b"k4"], false)
        .unwrap();
    assert_eq!(got_d[0].as_ref().map(|i| &i.value), Some(&val_d));

    drop(west_cli);
    west_srv.shutdown();
}

#[test]
fn recovering_peer_with_only_local_sync_failures_still_probes_to_blackout() {
    let dir = TempDirGuard::new("local-fail-probe");
    let east_wal = dir.path().join("east-wal");
    let west_wal = dir.path().join("west-wal");
    let west_sock = dir.path().join("us-west.sock");
    let west_uri = format!("unix://{}", west_sock.display());

    let (_west_svc, west_srv) =
        spawn_wal_region("us-west", 2, &west_wal, &west_sock, HashMap::new(), 3);

    // Drive `us-east` directly without a background reaper for deterministic per-pass assertions.
    let east_log = Arc::new(
        LocalWalDataLog::open(&east_wal, DurabilityMode::WalFdatasyncGroupCommit).unwrap(),
    );
    let east_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "us-east".into(),
                region_id: 1,
                remote_regions: HashMap::from([("us-west".into(), west_uri)]),
                blackout_failure_threshold: 3,
                ..DataServiceConfig::default()
            },
            east_log as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open east DataService"),
    );
    east_svc.start_serving().unwrap();

    // A single entry with value length = MAX_SINGLE_ITEM_PAYLOAD_LEN (16 MiB - 64) and a 100-byte
    // dict name fits in DictPut, but its SyncDictDelta frame exceeds MAX_DATA_FRAME_LEN locally
    // before any connection attempt.
    let long_name = "x".repeat(100);
    let mut dict_req = CreateOrOpenReq::named(ObjectKind::Dict, "app", long_name);
    dict_req.consistency = Consistency::Regional;
    dict_req.durable_default = false;
    let east_dict = east_svc.create_or_open_internal(dict_req).unwrap();
    let max_val = vec![0xABu8; MAX_SINGLE_ITEM_PAYLOAD_LEN];
    direct_dict_put(&east_svc, east_dict.object_id, b"k", &max_val, false);

    // While the peer is online, a local send failure still prevents false completion to `Healthy`.
    east_svc.set_remote_region_health("us-west", RegionHealth::Recovering);
    assert_eq!(east_svc.sync_cross_region_once(), 0);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Recovering)
    );

    // Take `us-west` offline. Even though every send fails locally before connecting, Phase 2 must
    // still probe `us-west` so it transitions `Recovering -> Degraded -> Blackout` instead of
    // staying `Recovering` forever.
    west_srv.shutdown();
    east_svc.set_remote_region_health("us-west", RegionHealth::Recovering);

    assert_eq!(east_svc.sync_cross_region_once(), 0);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Degraded)
    );
    assert_eq!(east_svc.sync_cross_region_once(), 0);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Degraded)
    );
    assert_eq!(east_svc.sync_cross_region_once(), 0);
    assert_eq!(
        east_svc.remote_region_health("us-west"),
        Some(RegionHealth::Blackout)
    );
}
