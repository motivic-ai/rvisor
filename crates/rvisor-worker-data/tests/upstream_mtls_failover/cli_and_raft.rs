use super::*;

#[test]
fn cli_validation_fails_closed() {
    let dir = TempTestDir::new("cli-validation");

    // 1. Multi --data-addr comma + repeated parsing, deduplication preserving order.
    let parsed = parse_cli_args(&s(&[
        "--listen",
        "unix:///tmp/ignore.sock",
        "--data-addr",
        "127.0.0.1:7001, tcp://127.0.0.1:7002",
        "--data-addr=127.0.0.1:7003,127.0.0.1:7001",
    ]))
    .expect("valid multi --data-addr");
    match parsed {
        CliParseOutcome::Run(cli) => {
            assert_eq!(
                cli.data_endpoints,
                vec![
                    UpstreamEndpoint::Tcp("127.0.0.1:7001".into()),
                    UpstreamEndpoint::Tcp("127.0.0.1:7002".into()),
                    UpstreamEndpoint::Tcp("127.0.0.1:7003".into()),
                ]
            );
            assert!(cli.tls.is_none());
        }
        other => panic!("expected Run, got {other:?}"),
    }

    // Empty entry or unsupported scheme in --data-addr rejected.
    assert!(parse_endpoint_list(&s(&["127.0.0.1:7001,,127.0.0.1:7002"])).is_err());
    assert!(parse_endpoint_list(&s(&["http://127.0.0.1:7001"])).is_err());
    assert!(parse_endpoint_list(&s(&["127.0.0.1:0"])).is_err());

    // 2. --tls-* without --data-addr rejected.
    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen",
            "unix:///tmp/ignore.sock",
            "--tls-cert",
            "/a.pem",
            "--tls-key",
            "/b.pem",
            "--tls-trust-bundle",
            "/c.pem",
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));

    // 3. Partial --tls-* flags rejected (missing each required flag in turn).
    let full_tls = [
        ("--tls-cert", "/a.pem"),
        ("--tls-key", "/b.pem"),
        ("--tls-trust-bundle", "/c.pem"),
        ("--tls-trust-domain", TRUST_DOMAIN),
        ("--tls-region", REGION),
    ];
    for omit in 0..full_tls.len() {
        let mut argv = s(&[
            "--listen",
            "unix:///tmp/ignore.sock",
            "--data-addr",
            "127.0.0.1:7001",
        ]);
        for (idx, (k, v)) in full_tls.iter().enumerate() {
            if idx != omit {
                argv.push((*k).to_owned());
                argv.push((*v).to_owned());
            }
        }
        assert!(
            matches!(
                parse_cli_args(&argv),
                Err(WorkerDataError::InvalidConfig(_))
            ),
            "omitting {} must fail closed",
            full_tls[omit].0
        );
    }

    // 4. --tls-* with unix:// --data-addr rejected (solo and mixed with TCP).
    for addr in [
        "unix:///var/run/data.sock",
        "127.0.0.1:7001,unix:///var/run/data.sock",
    ] {
        assert!(matches!(
            parse_cli_args(&s(&[
                "--listen",
                "unix:///tmp/ignore.sock",
                "--data-addr",
                addr,
                "--tls-cert",
                "/a.pem",
                "--tls-key",
                "/b.pem",
                "--tls-trust-bundle",
                "/c.pem",
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-region",
                REGION,
            ])),
            Err(WorkerDataError::InvalidConfig(_))
        ));
    }

    // 5. Empty --tls-shard, --tls-trust-domain, --tls-region, or invalid --tls-server-name rejected.
    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--data-addr=127.0.0.1:7001",
            "--tls-cert=/a.pem",
            "--tls-key=/b.pem",
            "--tls-trust-bundle=/c.pem",
            "--tls-trust-domain=rvisor.test",
            "--tls-region=us-west",
            "--tls-shard=   ",
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));
    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--data-addr=127.0.0.1:7001",
            "--tls-cert=/a.pem",
            "--tls-key=/b.pem",
            "--tls-trust-bundle=/c.pem",
            "--tls-trust-domain=rvisor.test",
            "--tls-region=us-west",
            "--tls-server-name=not a valid host!",
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));

    // 6. Full valid mTLS CLI parses with defaults for shard, server_name, and reload_interval_ms.
    let valid = parse_cli_args(&s(&[
        "--listen=unix:///tmp/ignore.sock",
        "--data-addr=127.0.0.1:7001,127.0.0.1:7002",
        "--tls-cert=/a.pem",
        "--tls-key=/b.pem",
        "--tls-trust-bundle=/c.pem",
        "--tls-trust-domain=rvisor.test",
        "--tls-region=us-west",
    ]))
    .expect("valid mTLS CLI");
    match valid {
        CliParseOutcome::Run(cli) => {
            let tls = cli.tls.expect("tls present");
            assert_eq!(tls.shard, DEFAULT_DATA_SVID_SHARD);
            assert_eq!(tls.server_name, DEFAULT_DATA_TLS_SERVER_NAME);
            assert_eq!(tls.reload_interval_ms, DEFAULT_SVID_RELOAD_INTERVAL_MS);
        }
        other => panic!("expected Run, got {other:?}"),
    }

    for (raw, expected) in [("250", 250u64), ("0", 0u64)] {
        let parsed = parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--data-addr=127.0.0.1:7001",
            "--tls-cert=/a.pem",
            "--tls-key=/b.pem",
            "--tls-trust-bundle=/c.pem",
            "--tls-trust-domain=rvisor.test",
            "--tls-region=us-west",
            &format!("--tls-reload-interval-ms={raw}"),
        ]))
        .expect("valid --tls-reload-interval-ms");
        match parsed {
            CliParseOutcome::Run(cli) => {
                assert_eq!(cli.tls.expect("tls").reload_interval_ms, expected);
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    for bad in ["not-a-number", "-1", ""] {
        assert!(matches!(
            parse_cli_args(&s(&[
                "--listen=unix:///tmp/ignore.sock",
                "--data-addr=127.0.0.1:7001",
                "--tls-cert=/a.pem",
                "--tls-key=/b.pem",
                "--tls-trust-bundle=/c.pem",
                "--tls-trust-domain=rvisor.test",
                "--tls-region=us-west",
                "--tls-reload-interval-ms",
                bad,
            ])),
            Err(WorkerDataError::InvalidConfig(_))
        ));
    }

    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--data-addr=127.0.0.1:7001",
            "--tls-reload-interval-ms=250",
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));
    assert!(matches!(
        parse_cli_args(&s(&[
            "--listen=unix:///tmp/ignore.sock",
            "--tls-reload-interval-ms=250",
        ])),
        Err(WorkerDataError::InvalidConfig(_))
    ));

    // 7. Fail-closed canonical PEM loader & SocketDataUpstreamRelay::with_tls_config on unix://.
    let auth = new_authority(TRUST_DOMAIN);
    let other_auth = new_authority(TRUST_DOMAIN);
    let bundle = auth.trust_bundle_store().current();
    let other_bundle = other_auth.trust_bundle_store().current();
    let leaf1 = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "w1"));
    let leaf2 = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "w2"));
    let paths1 = pem_paths(dir.path(), "w1", TRUST_DOMAIN);
    let paths2 = pem_paths(dir.path(), "w2", TRUST_DOMAIN);
    let other_paths = pem_paths(dir.path(), "other", TRUST_DOMAIN);
    write_svid_pem_files(&paths1, &leaf1, &bundle).expect("write w1");
    write_svid_pem_files(&paths2, &leaf2, &bundle).expect("write w2");
    write_svid_pem_files(
        &other_paths,
        &issue_leaf(&other_auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "w3")),
        &other_bundle,
    )
    .expect("write other");

    let loaded = load_svid_from_pem_files(&paths1).expect("valid PEM load");
    assert_eq!(loaded.svid_id.trust_domain, TRUST_DOMAIN);

    assert!(
        load_svid_from_pem_files(&SvidPemPaths::new(
            &paths1.cert_chain,
            &paths2.private_key,
            &paths1.trust_bundle,
            TRUST_DOMAIN,
        ))
        .is_err()
    );
    assert!(
        load_svid_from_pem_files(&SvidPemPaths::new(
            &paths1.cert_chain,
            &paths1.private_key,
            &other_paths.trust_bundle,
            TRUST_DOMAIN,
        ))
        .is_err()
    );
    assert!(
        load_svid_from_pem_files(&SvidPemPaths::new(
            &paths1.cert_chain,
            &paths1.private_key,
            &paths1.trust_bundle,
            "other.test",
        ))
        .is_err()
    );

    let missing_cert = dir.path().join("missing-cert.pem");
    let err = run_data_relay_main(&s(&[
        &format!(
            "--listen=unix://{}",
            dir.path().join("unused.sock").display()
        ),
        "--data-addr=127.0.0.1:7001",
        &format!("--tls-cert={}", missing_cert.display()),
        &format!("--tls-key={}", paths1.private_key.display()),
        &format!("--tls-trust-bundle={}", paths1.trust_bundle.display()),
        "--tls-trust-domain=rvisor.test",
        "--tls-region=us-west",
    ]))
    .expect_err("missing cert must fail closed");
    match err {
        WorkerDataError::InvalidConfig(msg) => {
            assert!(
                msg.contains(&missing_cert.display().to_string()),
                "error message should preserve offending path: {msg}"
            );
        }
        other => panic!("expected InvalidConfig, got {other:?}"),
    }

    // SocketDataUpstreamRelay::with_tls_config rejects unix:// endpoints.
    let client_tls = build_data_upstream_client_tls(
        Arc::clone(&loaded.resolver),
        loaded.trust_bundle.clone(),
        TRUST_DOMAIN,
        REGION,
        Some(DEFAULT_DATA_SVID_SHARD),
    )
    .expect("build_data_upstream_client_tls");
    let unix_relay = SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Unix(
        dir.path().join("data.sock"),
    )])
    .expect("unix relay");
    assert!(matches!(
        unix_relay.with_tls_config(
            client_tls,
            parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap()
        ),
        Err(WorkerDataError::InvalidConfig(_))
    ));
}

struct RaftNodeSlot {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    raft_log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>,
    server: Option<DataServerHandle>,
    client_addr: SocketAddr,
}

struct MtlsRaftCluster {
    authority: TwoLoopAuthority,
    nodes: HashMap<NodeId, RaftNodeSlot>,
}

impl MtlsRaftCluster {
    fn start_3node() -> Self {
        let authority = new_authority(TRUST_DOMAIN);
        let ids: [NodeId; 3] = [1, 2, 3];

        let mut bounds = Vec::with_capacity(3);
        let mut raft_addrs = Vec::with_capacity(3);
        let mut server_cfgs = HashMap::new();

        for &id in &ids {
            let role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, format!("node-{id}"));
            let leaf = issue_leaf(&authority, TRUST_DOMAIN, &role);
            let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("resolver"));

            let raft_mtls = DataRaftPeerMtlsConfig::new(
                TRUST_DOMAIN,
                REGION,
                Arc::clone(&resolver),
                authority.trust_bundle_store(),
            )
            .build()
            .expect("build DataRaftPeerMtlsConfig");

            let rvdt_server_cfg = build_mtls_server_config(
                resolver,
                authority.trust_bundle_store(),
                PeerPolicy::roles_in_region(
                    TRUST_DOMAIN,
                    REGION,
                    [SvidRoleKind::Worker, SvidRoleKind::Log],
                ),
            )
            .expect("build RVDT server mTLS config");

            let bound = BoundRaftNode::bind_ephemeral_with_mtls(raft_mtls.clone())
                .expect("bind_ephemeral_with_mtls");
            raft_addrs.push((id, bound.addr));
            bounds.push((id, bound, raft_mtls));
            server_cfgs.insert(id, rvdt_server_cfg);
        }

        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);
        let mut spawned = Vec::with_capacity(3);
        for (id, bound, raft_mtls) in bounds {
            let mut rcfg = RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, None);
            rcfg.heartbeat_interval_ms = 50;
            rcfg.election_timeout_min_ms = 150;
            rcfg.election_timeout_max_ms = 300;
            rcfg.check_quorum_timeout_ms = 400;
            rcfg.default_timeout = Duration::from_secs(10);
            rcfg.lease_reads = true;
            rcfg = rcfg.with_peer_mtls(raft_mtls);

            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION, 1), Some(bound))
                    .expect("spawn RaftNode"),
            );
            spawned.push((id, node));
        }

        let mut nodes = HashMap::new();
        let mut peer_client_addrs: HashMap<NodeId, String> = HashMap::new();
        for (id, raft) in spawned {
            let raft_log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
            let svc_cfg = DataServiceConfig {
                region_name: REGION.into(),
                region_id: 1,
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    svc_cfg,
                    Arc::clone(&raft_log),
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .expect("DataService::with_raft_log"),
            );
            let server =
                DataServer::bind_tcp_tls("127.0.0.1:0", svc, Arc::clone(&server_cfgs[&id]))
                    .expect("DataServer::bind_tcp_tls")
                    .spawn();
            let client_addr = tcp_addr(server.bound_addr());
            peer_client_addrs.insert(id, client_addr.to_string());
            nodes.insert(
                id,
                RaftNodeSlot {
                    raft,
                    raft_log,
                    server: Some(server),
                    client_addr,
                },
            );
        }

        for slot in nodes.values() {
            for (&pid, addr) in &peer_client_addrs {
                slot.raft_log.set_peer_addr(pid, addr.clone());
            }
        }

        let cluster = Self { authority, nodes };
        cluster
            .wait_for_leader(Duration::from_secs(20), None)
            .expect("initial 3-node mTLS Raft leader elected");
        cluster
    }

    fn wait_for_leader(&self, timeout: Duration, exclude: Option<NodeId>) -> Option<NodeId> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let best = self
                .nodes
                .iter()
                .filter(|&(&id, n)| {
                    Some(id) != exclude && !n.raft.is_stopped() && n.raft.is_leader()
                })
                .max_by_key(|(_, n)| n.raft.leader_term())
                .map(|(&id, _)| id);
            if let Some(lid) = best
                && self.nodes[&lid].raft.read_index().is_ok()
            {
                return Some(lid);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }

    fn stop_node(&mut self, id: NodeId) {
        if let Some(slot) = self.nodes.get_mut(&id) {
            if let Some(server) = slot.server.take() {
                server.shutdown();
            }
            slot.raft.kill();
        }
    }
}

impl Drop for MtlsRaftCluster {
    fn drop(&mut self) {
        for slot in self.nodes.values_mut() {
            if let Some(server) = slot.server.take() {
                server.shutdown();
            }
            slot.raft.shutdown();
        }
    }
}

#[test]
fn upstream_relay_3node_mtls_raft_redirect_and_leader_failover() {
    let dir = TempTestDir::new("raft-failover");
    let mut cluster = MtlsRaftCluster::start_3node();

    let initial_leader = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("initial leader");

    // Put a FOLLOWER first in the endpoint list so the very first write MUST hit NotLeader and
    // redirect to the real leader.
    let mut ordered_ids: Vec<NodeId> = cluster
        .nodes
        .keys()
        .copied()
        .filter(|&id| id != initial_leader)
        .collect();
    ordered_ids.sort_unstable();
    ordered_ids.push(initial_leader);

    let endpoints: Vec<UpstreamEndpoint> = ordered_ids
        .iter()
        .map(|id| UpstreamEndpoint::Tcp(cluster.nodes[id].client_addr.to_string()))
        .collect();
    let expected_leader_idx = ordered_ids.len() - 1;

    let worker_leaf = issue_leaf(
        &cluster.authority,
        TRUST_DOMAIN,
        &SvidRole::worker(REGION, "worker-1"),
    );
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).expect("worker resolver"));
    let client_tls = build_data_upstream_client_tls(
        worker_resolver,
        cluster.authority.trust_bundle_store(),
        TRUST_DOMAIN,
        REGION,
        Some(DEFAULT_DATA_SVID_SHARD),
    )
    .expect("build_data_upstream_client_tls");

    let relay = Arc::new(
        SocketDataUpstreamRelay::new_cluster(endpoints)
            .expect("new_cluster")
            .with_failover_timeout(Duration::from_secs(10))
            .with_max_redirect_hops(24)
            .with_tls_config(
                client_tls,
                parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap(),
            )
            .expect("with_tls_config"),
    );
    assert!(relay.is_tls());
    assert_eq!(relay.preferred_leader_index(), 0);

    let sock_path = dir.path().join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("WorkerDataDaemon::new")
        .with_upstream_relay(Arc::clone(&relay) as Arc<dyn UpstreamDataRelay>);
    let daemon_handle = daemon.start_unix(&sock_path).expect("start_unix");

    let mut client =
        WardenDataClient::connect_unix(&sock_path, JobId::new(0, 42)).expect("connect_unix");

    // 1. Hello over mTLS 1.3 via WorkerDataDaemon -> SocketDataUpstreamRelay.
    let hello_reply = client
        .upstream_relay(0, &build_hello_frame(1))
        .expect("Hello");
    let (hdr, _) = decode_rvdt_response(&hello_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);

    // 2. CreateOrOpenObject(Dict) — hits follower at index 0 first, redirects via NotLeader to leader!
    let create_dict_reply = client
        .upstream_relay(0, &build_create_object_frame(2, ObjectKind::Dict, "cfg"))
        .expect("CreateOrOpenObject(Dict)");
    let (hdr, body) = decode_rvdt_response(&create_dict_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let mut r = BinReader::new(body);
    let dict_id = r.read_u64().expect("dict_id");
    assert_eq!(
        relay.preferred_leader_index(),
        expected_leader_idx,
        "relay should have learned the real leader index after NotLeader redirect"
    );

    // 3. DictPut + DictGet.
    let put_reply = client
        .upstream_relay(dict_id, &build_dict_put_frame(3, dict_id, b"k1", b"v1"))
        .expect("DictPut");
    let (hdr, _) = decode_rvdt_response(&put_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);

    let get_reply = client
        .upstream_relay(dict_id, &build_dict_get_frame(4, dict_id, b"k1"))
        .expect("DictGet");
    let (hdr, body) = decode_rvdt_response(&get_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let mut r = BinReader::new(body);
    assert_eq!(r.read_u32().unwrap(), 1);
    assert_eq!(r.read_u8().unwrap(), 1);
    let _ver = r.read_u64().unwrap();
    assert_eq!(r.read_bytes_vec().unwrap(), b"v1");

    // 4. CreateOrOpenObject(Counter) + CounterAdd(10) + CounterGet.
    let create_cnt_reply = client
        .upstream_relay(
            0,
            &build_create_object_frame(5, ObjectKind::Counter, "hits"),
        )
        .expect("CreateOrOpenObject(Counter)");
    let (hdr, body) = decode_rvdt_response(&create_cnt_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let counter_id = BinReader::new(body).read_u64().expect("counter_id");

    let add_reply = client
        .upstream_relay(counter_id, &build_counter_add_frame(6, counter_id, 10))
        .expect("CounterAdd(10)");
    let (hdr, body) = decode_rvdt_response(&add_reply);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 10);

    // 5. Kill the current Raft leader and verify automatic mTLS failover with zero data loss!
    cluster.stop_node(initial_leader);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(15), Some(initial_leader))
        .expect("new Raft leader elected after killing initial leader");
    assert_ne!(new_leader, initial_leader);

    // Read previously committed Dict key from the new leader.
    let get_after = client
        .upstream_relay(dict_id, &build_dict_get_frame(7, dict_id, b"k1"))
        .expect("DictGet after leader failover");
    let (hdr, body) = decode_rvdt_response(&get_after);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    let mut r = BinReader::new(body);
    assert_eq!(r.read_u32().unwrap(), 1);
    assert_eq!(r.read_u8().unwrap(), 1);
    let _ver = r.read_u64().unwrap();
    assert_eq!(r.read_bytes_vec().unwrap(), b"v1");

    // Verify relay moved preferred_leader_index off the stopped leader.
    assert_ne!(relay.preferred_leader_index(), expected_leader_idx);

    // Write new data on the new leader and read back both Counter and Dict.
    let add_after = client
        .upstream_relay(counter_id, &build_counter_add_frame(8, counter_id, 5))
        .expect("CounterAdd(5) after failover");
    let (hdr, body) = decode_rvdt_response(&add_after);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 15);

    let get_cnt = client
        .upstream_relay(counter_id, &build_counter_get_frame(9, counter_id))
        .expect("CounterGet after failover");
    let (hdr, body) = decode_rvdt_response(&get_cnt);
    assert_eq!(hdr.status, DataStatusCode::Ok as u16);
    assert_eq!(BinReader::new(body).read_i64().unwrap(), 15);

    drop(client);
    daemon_handle.shutdown();
}
