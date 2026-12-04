use super::*;

struct ChildGuard {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stderr_path: PathBuf,
}

impl ChildGuard {
    fn spawn_relay(
        sock_path: &Path,
        data_addr: SocketAddr,
        paths: &SvidPemPaths,
        reload_interval_ms: u64,
        stderr_path: PathBuf,
    ) -> Self {
        let stderr_file = fs::File::create(&stderr_path).expect("create stderr file");
        let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor-worker-data"))
            .arg(format!("--listen=unix://{}", sock_path.display()))
            .arg(format!("--data-addr={data_addr}"))
            .arg(format!("--tls-cert={}", paths.cert_chain.display()))
            .arg(format!("--tls-key={}", paths.private_key.display()))
            .arg(format!(
                "--tls-trust-bundle={}",
                paths.trust_bundle.display()
            ))
            .arg(format!("--tls-trust-domain={TRUST_DOMAIN}"))
            .arg(format!("--tls-region={REGION}"))
            .arg(format!("--tls-reload-interval-ms={reload_interval_ms}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn rvisor-worker-data binary");
        let stdin = child.stdin.take();
        Self {
            child: Some(child),
            stdin,
            stderr_path,
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child running").id()
    }

    #[cfg(unix)]
    fn send_sighup(&self) {
        let status = Command::new("kill")
            .arg("-HUP")
            .arg(self.pid().to_string())
            .status()
            .expect("send SIGHUP to tracked child pid");
        assert!(
            status.success(),
            "kill -HUP {} failed: {status}",
            self.pid()
        );
    }

    fn stderr_contents(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn wait_for_stderr(&self, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let content = self.stderr_contents();
            if content.contains(needle) {
                return content;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!(
            "timed out waiting for {needle:?} in stderr; got:\n{}",
            self.stderr_contents()
        );
    }

    fn close_stdin_and_wait(&mut self, timeout: Duration) -> ExitStatus {
        let _ = self.stdin.take();
        let child = self.child.as_mut().expect("child running");
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.child = None;
                return status;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!(
            "child did not exit cleanly after closing stdin; stderr:\n{}",
            self.stderr_contents()
        );
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn connect_unix_with_retry(sock_path: &Path, job_id: JobId, timeout: Duration) -> WardenDataClient {
    let deadline = Instant::now() + timeout;
    let mut last_err = None;
    while Instant::now() < deadline {
        match WardenDataClient::connect_unix(sock_path, job_id) {
            Ok(client) => return client,
            Err(err) => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
    panic!(
        "failed to connect to {} within {timeout:?}: {last_err:?}",
        sock_path.display()
    );
}

#[test]
fn svid_rotation_presents_new_leaf_and_evicts_idle_pool() {
    let dir = TempTestDir::new("svid-rotation");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let serial_a = leaf_serial(&leaf_a);
    let serial_b = leaf_serial(&leaf_b);
    assert_ne!(serial_a, serial_b);

    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");
    let (relay, reloader) = build_reloading_relay(addr, &paths);

    let reply_a = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(1, 10))
        .expect("ping A");
    assert_eq!(
        decode_rvdt_response(&reply_a).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0], (leaf_a.svid_id.clone(), serial_a.clone()));
    }

    write_svid_pem_files(&paths, &leaf_b, &bundle).expect("write leaf B");
    let reloaded_id = reloader.reload_now().expect("reload leaf B");
    assert_eq!(reloaded_id, leaf_b.svid_id);
    assert_eq!(reloader.reloads_succeeded(), 1);
    relay.evict_idle_connections();

    let reply_b1 = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(2, 20))
        .expect("ping B1");
    assert_eq!(
        decode_rvdt_response(&reply_b1).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (leaf_b.svid_id.clone(), serial_b.clone()));
    }

    let reply_b2 = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(3, 30))
        .expect("ping B2");
    assert_eq!(
        decode_rvdt_response(&reply_b2).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(observed.lock().unwrap().len(), 2);

    server.shutdown();
}

#[test]
fn svid_trust_bundle_rotation_fails_closed() {
    let dir = TempTestDir::new("bundle-rotation");
    let ca_a = new_authority(TRUST_DOMAIN);
    let ca_b = new_authority(TRUST_DOMAIN);
    let bundle_a = ca_a.trust_bundle_store().current();
    let bundle_b = ca_b.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&ca_a);

    let leaf_a = issue_leaf(&ca_a, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&ca_b, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle_a).expect("write CA A");
    let (relay, reloader) = build_reloading_relay(addr, &paths);

    let create_reply = relay
        .forward(
            JobId::new(0, 1),
            0,
            &build_create_object_frame(1, ObjectKind::Counter, "guard"),
        )
        .expect("create counter");
    let (hdr, body) = decode_rvdt_response(&create_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let counter_id = BinReader::new(body).read_u64().expect("counter_id");

    let add_reply = relay
        .forward(
            JobId::new(0, 1),
            counter_id,
            &build_counter_add_frame(2, counter_id, 7),
        )
        .expect("initial CounterAdd");
    let (hdr, body) = decode_rvdt_response(&add_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 7);
    assert_eq!(observed.lock().unwrap().len(), 1);

    write_svid_pem_files(&paths, &leaf_b, &bundle_b).expect("write CA B without CA A");
    reloader.reload_now().expect("reload CA B bundle");
    relay.evict_idle_connections();

    let failed = relay.forward(
        JobId::new(0, 1),
        counter_id,
        &build_counter_add_frame(3, counter_id, 100),
    );
    match failed {
        Err(WorkerDataError::UpstreamUnavailable(msg)) => {
            assert!(
                msg.contains("handshake"),
                "expected TLS handshake refusal, got: {msg}"
            );
        }
        other => panic!("expected handshake UpstreamUnavailable, got {other:?}"),
    }
    assert_eq!(observed.lock().unwrap().len(), 1);

    let checker_paths = pem_paths(dir.path(), "checker", TRUST_DOMAIN);
    write_svid_pem_files(&checker_paths, &leaf_a, &bundle_a).expect("write checker PEMs");
    let (checker_relay, _) = build_reloading_relay(addr, &checker_paths);
    let get_reply = checker_relay
        .forward(
            JobId::new(0, 1),
            counter_id,
            &build_counter_get_frame(4, counter_id),
        )
        .expect("check counter via trusted client");
    let (hdr, body) = decode_rvdt_response(&get_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 7);

    server.shutdown();
}

#[test]
fn svid_failed_reload_preserves_active_identity() {
    let dir = TempTestDir::new("failed-reload");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let serial_a = leaf_serial(&leaf_a);

    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");
    let (relay, reloader) = build_reloading_relay(addr, &paths);

    let reply_1 = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(1, 1))
        .expect("ping 1");
    assert_eq!(
        decode_rvdt_response(&reply_1).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[(leaf_a.svid_id.clone(), serial_a.clone())]
    );

    fs::write(
        &paths.cert_chain,
        b"-----BEGIN CERTIFICATE-----\ncorrupt!!!\n",
    )
    .expect("corrupt cert PEM");
    let err = reloader.reload_now().expect_err("corrupt PEM must fail");
    assert!(matches!(err, PemSvidError::InvalidPem { .. }));
    assert_eq!(reloader.reloads_failed(), 1);
    assert_eq!(reloader.reloads_succeeded(), 0);

    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("restore leaf A");
    fs::write(&paths.private_key, leaf_b.private_key_pem()).expect("write mismatched key");
    let err = reloader.reload_now().expect_err("mismatched key must fail");
    assert!(matches!(err, PemSvidError::KeyCertMismatch { .. }));
    assert_eq!(reloader.reloads_failed(), 2);
    assert_eq!(reloader.reloads_succeeded(), 0);

    relay.evict_idle_connections();
    let reply_2 = relay
        .forward(JobId::new(0, 1), 0, &build_ping_frame(2, 2))
        .expect("ping 2 on old leaf");
    assert_eq!(
        decode_rvdt_response(&reply_2).0.status,
        DataStatusCode::Ok as u16
    );
    let seen = observed.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1], (leaf_a.svid_id, serial_a));

    server.shutdown();
}

#[test]
fn svid_rotation_counter_add_exactly_once() {
    let dir = TempTestDir::new("counter-exactly-once");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let leaf_c = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-c"));
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");
    let (relay, reloader) = build_reloading_relay(addr, &paths);

    let sock_path = dir.path().join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("WorkerDataDaemon::new")
        .with_upstream_relay(Arc::clone(&relay) as Arc<dyn UpstreamDataRelay>);
    let daemon_handle = daemon.start_unix(&sock_path).expect("start_unix");
    let mut client =
        WardenDataClient::connect_unix(&sock_path, JobId::new(0, 7)).expect("connect_unix");

    let create_reply = client
        .upstream_relay(
            0,
            &build_create_object_frame(1, ObjectKind::Counter, "rot-hits"),
        )
        .expect("create counter");
    let (hdr, body) = decode_rvdt_response(&create_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let counter_id = BinReader::new(body).read_u64().expect("counter_id");

    let mut acked = 0i64;
    let mut stream_id = 2u64;
    for next_leaf in [None, Some(&leaf_b), Some(&leaf_c)] {
        if let Some(leaf) = next_leaf {
            write_svid_pem_files(&paths, leaf, &bundle).expect("write rotated leaf");
            reloader.reload_now().expect("reload rotated leaf");
            relay.evict_idle_connections();
        }
        for _ in 0..5 {
            let reply = client
                .upstream_relay(
                    counter_id,
                    &build_counter_add_frame(stream_id, counter_id, 1),
                )
                .expect("CounterAdd");
            stream_id += 1;
            let (hdr, body) = decode_rvdt_response(&reply);
            assert_eq!(hdr.status, DataStatusCode::Ok as u16);
            acked += 1;
            assert_eq!(BinReader::new(body).read_i64().unwrap(), acked);
        }
    }

    let get_reply = client
        .upstream_relay(counter_id, &build_counter_get_frame(stream_id, counter_id))
        .expect("CounterGet");
    let (hdr, body) = decode_rvdt_response(&get_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), acked);
    assert_eq!(acked, 15);

    let seen: Vec<SvidId> = observed
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(seen, vec![leaf_a.svid_id, leaf_b.svid_id, leaf_c.svid_id]);

    drop(client);
    daemon_handle.shutdown();
    server.shutdown();
}

#[cfg(unix)]
#[test]
fn cli_binary_sighup_hot_rotates_client_svid() {
    let dir = TempTestDir::new("cli-sighup");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let serial_a = leaf_serial(&leaf_a);
    let serial_b = leaf_serial(&leaf_b);
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");

    let sock_path = dir.path().join("relay.sock");
    let stderr_path = dir.path().join("relay-stderr.log");
    let mut child = ChildGuard::spawn_relay(&sock_path, addr, &paths, 0, stderr_path);
    let mut client = connect_unix_with_retry(&sock_path, JobId::new(0, 9), Duration::from_secs(10));

    let reply_a = client
        .upstream_relay(0, &build_ping_frame(1, 100))
        .expect("ping A via binary");
    assert_eq!(
        decode_rvdt_response(&reply_a).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[(leaf_a.svid_id.clone(), serial_a)]
    );

    fs::write(&paths.cert_chain, b"not valid pem\n").expect("corrupt cert PEM");
    child.send_sighup();
    let stderr_after_fail = child.wait_for_stderr("SVID reload failed", Duration::from_secs(10));
    assert!(
        !stderr_after_fail.contains("BEGIN PRIVATE KEY"),
        "stderr must not leak private key material"
    );

    let reply_still_a = client
        .upstream_relay(0, &build_ping_frame(2, 101))
        .expect("ping after failed reload");
    assert_eq!(
        decode_rvdt_response(&reply_still_a).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(observed.lock().unwrap().len(), 1);

    write_svid_pem_files(&paths, &leaf_b, &bundle).expect("write leaf B");
    child.send_sighup();
    child.wait_for_stderr(&leaf_b.svid_id.to_spiffe_uri(), Duration::from_secs(10));

    let reply_b = client
        .upstream_relay(0, &build_ping_frame(3, 102))
        .expect("ping B via binary after SIGHUP");
    assert_eq!(
        decode_rvdt_response(&reply_b).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (leaf_b.svid_id.clone(), serial_b));
    }

    drop(client);
    let status = child.close_stdin_and_wait(Duration::from_secs(10));
    assert!(status.success(), "expected clean exit, got {status}");
    server.shutdown();
}

#[test]
fn cli_binary_interval_hot_rotates_client_svid() {
    let dir = TempTestDir::new("cli-interval");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let leaf_b = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-b"));
    let serial_a = leaf_serial(&leaf_a);
    let serial_b = leaf_serial(&leaf_b);
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");

    let sock_path = dir.path().join("relay.sock");
    let stderr_path = dir.path().join("relay-stderr.log");
    let mut child = ChildGuard::spawn_relay(&sock_path, addr, &paths, 50, stderr_path);
    let mut client =
        connect_unix_with_retry(&sock_path, JobId::new(0, 11), Duration::from_secs(10));

    let reply_a = client
        .upstream_relay(0, &build_ping_frame(1, 200))
        .expect("ping A via binary");
    assert_eq!(
        decode_rvdt_response(&reply_a).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[(leaf_a.svid_id.clone(), serial_a)]
    );

    thread::sleep(Duration::from_millis(400));
    let reply_unchanged = client
        .upstream_relay(0, &build_ping_frame(2, 201))
        .expect("ping after ticks over unchanged files");
    assert_eq!(
        decode_rvdt_response(&reply_unchanged).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(observed.lock().unwrap().len(), 1);
    assert!(!child.stderr_contents().contains("reloaded SVID"));

    write_svid_pem_files(&paths, &leaf_b, &bundle).expect("write leaf B");
    child.wait_for_stderr(&leaf_b.svid_id.to_spiffe_uri(), Duration::from_secs(10));

    let reply_b = client
        .upstream_relay(0, &build_ping_frame(3, 202))
        .expect("ping B via binary after interval reload");
    assert_eq!(
        decode_rvdt_response(&reply_b).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (leaf_b.svid_id.clone(), serial_b));
    }

    drop(client);
    let status = child.close_stdin_and_wait(Duration::from_secs(10));
    assert!(status.success(), "expected clean exit, got {status}");
    server.shutdown();
}

#[cfg(unix)]
#[test]
fn cli_binary_sighup_unchanged_reloads_and_long_interval_exits_promptly() {
    let dir = TempTestDir::new("cli-sighup-unchanged");
    let auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let (server, addr, observed) = spawn_recording_mtls_data_server(&auth);

    let leaf_a = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let serial_a = leaf_serial(&leaf_a);
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write leaf A");

    let sock_path = dir.path().join("relay.sock");
    let stderr_path = dir.path().join("relay-stderr.log");
    let mut child = ChildGuard::spawn_relay(&sock_path, addr, &paths, 60_000, stderr_path);
    let mut client =
        connect_unix_with_retry(&sock_path, JobId::new(0, 13), Duration::from_secs(10));

    let reply_1 = client
        .upstream_relay(0, &build_ping_frame(1, 300))
        .expect("ping 1");
    assert_eq!(
        decode_rvdt_response(&reply_1).0.status,
        DataStatusCode::Ok as u16
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        &[(leaf_a.svid_id.clone(), serial_a.clone())]
    );

    // SIGHUP always attempts a reload even when files are unchanged, evicting the idle pool.
    child.send_sighup();
    child.wait_for_stderr("reloaded SVID", Duration::from_secs(10));

    let reply_2 = client
        .upstream_relay(0, &build_ping_frame(2, 301))
        .expect("ping 2 after unchanged SIGHUP");
    assert_eq!(
        decode_rvdt_response(&reply_2).0.status,
        DataStatusCode::Ok as u16
    );
    {
        let seen = observed.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (leaf_a.svid_id, serial_a));
    }

    // RAII reload handle wakes and joins promptly despite the 60s interval.
    drop(client);
    let status = child.close_stdin_and_wait(Duration::from_secs(10));
    assert!(status.success(), "expected clean exit, got {status}");
    server.shutdown();
}

#[test]
fn malformed_unary_headers_cannot_answer_a_mutation_or_a_read() {
    let mut open = BinWriter::new();
    open.write_str("ns");
    open.write_str("existing");
    open.write_u8(0);
    for (request, mutation) in [
        (build_counter_add_frame(1, 7, 1), true),
        (build_dict_get_frame(1, 7, b"k"), false),
        (
            encode_rvdt_request(Opcode::OpenObject, 1, open.as_slice()),
            false,
        ),
    ] {
        let opcode = u16::from_le_bytes([request[8], request[9]]);
        for (flags, status) in [
            (FLAG_RESPONSE | FLAG_STREAM_END | 0x8000, 0u16),
            (FLAG_RESPONSE, 0),
            (FLAG_RESPONSE | FLAG_STREAM_END, 22),
        ] {
            let mut reply = encode_mock_ok_reply(1, opcode, &[]);
            reply[6..8].copy_from_slice(&flags.to_le_bytes());
            reply[10..12].copy_from_slice(&status.to_le_bytes());
            let (addr, requests, upstream) = spawn_upstream_answering(reply);
            let err =
                SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
                    .unwrap()
                    .forward(JobId::new(0, 1), 7, &request)
                    .unwrap_err();
            upstream.join().unwrap();
            assert_eq!(requests.load(Ordering::SeqCst), 1);
            if mutation {
                assert!(
                    matches!(err, WorkerDataError::UpstreamOutcomeUnknown(_)),
                    "{err}"
                );
            } else {
                assert!(matches!(err, WorkerDataError::Protocol(_)), "{err}");
            }
        }
    }
}
