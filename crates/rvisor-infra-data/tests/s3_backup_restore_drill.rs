#![forbid(unsafe_code)]

//! End-to-end S3 Raft snapshot backup and point-in-time restore drill (`Wave 4 PR 1 Part 1`).
//!
//! Exercises real HTTP/1.1 + AWS SigV4 traffic through [`rvisor_blob::S3Store`] against
//! [`rvisor_blob::MockS3Server`] with a full 3-node mTLS 1.3 `RaftNode<DataRaftStateMachine>`
//! + `DataService` + `DataServer` cluster covering:
//! - Plaintext `Dict` (inline + spilled >64 KiB values) and bounded/TTL retention `Dict`
//! - At-rest encrypted `Dict` (`OBJ_FLAG_ENCRYPTED` with [`KeyRing`])
//! - Billing quota `Dict` (`rvisor.control`/`rvisor.billing.quotas`) with exact-once `DictDebit`
//! - `Queue` (queued + unacked in-flight folded back to ready on crash-consistent restore)
//! - `Ring` (inline + spilled items)
//! - `Counter`, `Lock` (fencing token), `Future` (resolved payload + capability tokens)
//! - `DataGrant` per-job monotonic `(incarnation, epoch)` fences over mTLS (`GrantPresent`)
//! - Point-in-time restore drills to both T1 and T2 into brand-new 3-node mTLS Raft clusters
//! - Fail-closed tamper detection (1-byte flip in S3 snapshot & missing spilled blob)

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::{
    BlobStore, LocalDirStore, MemoryStore, MockS3Server, S3Api, S3Config, S3Credentials, format_key,
};
use rvisor_infra_data::backup::{
    BackupManifest, BackupObjectStore, S3BackupStore, export_raft_node_backup,
    export_service_backup, fetch_and_verify_backup, list_cluster_backups,
    seed_raft_dir_from_backup, select_point_in_time_backup,
};
use rvisor_infra_data::{
    BILLING_QUOTAS_DICT_NAME, BoundAddress, CONTROL_NAMESPACE, CreateOrOpenReq,
    DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD, DICT_DEBIT_FLAG_CREATE_IF_MISSING,
    DICT_DEBIT_FLAG_SATURATING, DataClient, DataError, DataRaftPeerMtlsConfig,
    DataRaftStateMachine, DataServer, DataServerHandle, DataService, DataServiceConfig,
    DictDebitItem, DictDebitStatus, JobId, KeyRing, ListenEndpoint, LocalWalDataLog, LockMode,
    OBJ_FLAG_ENCRYPTED, ObjectKind, QuotaAccountValue, RaftDataLog, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, RaftPeerMtlsConfig, ReplicatedLog,
    WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, DataGrantIssuer,
    DataGrantKeyPair, DataGrantVerifier, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
};
use rvisor_protocol::{
    Attempt, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DataGrant, DataGrantEntry, LeaderTerm,
    PlacementEpoch,
};

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-west";
const AUDIENCE: &str = "rvisor.test/data";
const WORKER_ID: &str = "w-backup-drill";
const CLUSTER_ID: &str = "data-cluster-us-west-1";
const S3_BUCKET: &str = "rvisor-data-backups";
const S3_ACCESS_KEY: &str = "AKIARVISORBACKUPTEST";
const S3_SECRET_KEY: &str = "rvisor-backup-secret-key-for-sigv4-drill";

const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(10);
const HEARTBEAT_MS: u64 = 25;
const ELECTION_MIN_MS: u64 = 500;
const ELECTION_MAX_MS: u64 = 1_000;
const CHECK_QUORUM_MS: u64 = 3_000;

const T1_MS: u64 = 1_700_000_001_000;
const T2_MS: u64 = 1_700_000_002_000;

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-data-s3-backup-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

fn key_bytes(seed: u8) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = seed.wrapping_add(i as u8).wrapping_mul(31);
    }
    out
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(sa) => *sa,
        #[cfg(unix)]
        BoundAddress::Unix(p) => panic!("expected TCP bound address, got unix://{}", p.display()),
    }
}

fn new_authority() -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now_unix_secs(),
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_resolver(authority: &TwoLoopAuthority, role: &SvidRole) -> Arc<RotatingSvidStore> {
    let svid = SvidId::from_role(TRUST_DOMAIN, role).expect("SvidId");
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .expect("issue leaf SVID");
    Arc::new(RotatingSvidStore::new(&leaf).expect("RotatingSvidStore"))
}

fn build_client_cfg(authority: &TwoLoopAuthority, role: &SvidRole) -> Arc<ClientConfig> {
    build_mtls_client_config(
        issue_resolver(authority, role),
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
    )
    .expect("build RVDT mTLS client config")
}

fn build_server_cfg(
    authority: &TwoLoopAuthority,
    node_id: NodeId,
) -> (DataRaftPeerMtlsConfig, Arc<ServerConfig>) {
    let role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, format!("node-{node_id}"));
    let resolver = issue_resolver(authority, &role);
    let raft_cfg = DataRaftPeerMtlsConfig::new(
        TRUST_DOMAIN,
        REGION,
        Arc::clone(&resolver),
        authority.trust_bundle_store(),
    );
    let rvdt_server_cfg = build_mtls_server_config(
        resolver,
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, DEFAULT_DATA_CLIENT_ROLES),
    )
    .expect("build RVDT mTLS server config");
    (raft_cfg, rvdt_server_cfg)
}

fn worker_uri() -> String {
    SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, WORKER_ID))
        .expect("worker SvidId")
        .to_spiffe_uri()
}

fn make_grant(
    job_id: JobId,
    incarnation: u64,
    epoch: u64,
    object_id: u64,
    kind: ObjectKind,
) -> DataGrant {
    DataGrant {
        kid: 7,
        job_id,
        incarnation,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        worker_id: 9,
        not_after_unix_ms: unix_ms() + 3_600_000,
        ephemeral_kinds: 0,
        audience: AUDIENCE.into(),
        namespace: "tenant-a".into(),
        holder: worker_uri(),
        entries: vec![DataGrantEntry::new(
            object_id,
            kind as u8,
            DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE,
        )],
    }
}

fn debit_item(key: &[u8], amount: i64, floor: i64, debit_id: u128, flags: u8) -> DictDebitItem {
    DictDebitItem {
        account_key: key.to_vec(),
        amount,
        floor,
        debit_id,
        flags,
    }
}

fn read_quota(client: &mut DataClient, object_id: u64, key: &[u8]) -> QuotaAccountValue {
    let items = client
        .dict_get(object_id, &[key], false)
        .expect("dict_get quota");
    let raw = items[0]
        .as_ref()
        .expect("quota account key must exist")
        .value
        .as_slice();
    QuotaAccountValue::decode(raw).expect("decode QuotaAccountValue")
}

struct Replica {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    blobs: Arc<dyn BlobStore>,
    server: Option<DataServerHandle>,
    client_addr: SocketAddr,
}

struct BackupTestCluster {
    replicas: HashMap<NodeId, Replica>,
    api_client_cfg: Arc<ClientConfig>,
    worker_client_cfg: Arc<ClientConfig>,
    _temp_dir: tempfile::TempDir,
}

impl BackupTestCluster {
    fn start(
        label: &str,
        authority: &TwoLoopAuthority,
        issuer: &DataGrantIssuer,
        key_ring: &Arc<RwLock<KeyRing>>,
        seed_from: Option<(&dyn BackupObjectStore, &BackupManifest)>,
    ) -> Self {
        let dir = temp_dir(label);
        let ids: [NodeId; 3] = [1, 2, 3];

        let mut bounds: Vec<(
            NodeId,
            BoundRaftNode<DataRaftStateMachine>,
            RaftPeerMtlsConfig,
            Arc<ServerConfig>,
        )> = Vec::with_capacity(3);
        let mut raft_addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);

        for &id in &ids {
            let (raft_mtls_cfg, rvdt_server_cfg) = build_server_cfg(authority, id);
            let peer_mtls = raft_mtls_cfg.build().expect("build DataRaftPeerMtlsConfig");
            let bound = BoundRaftNode::bind_ephemeral_with_mtls(peer_mtls.clone())
                .expect("bind_ephemeral_with_mtls");
            raft_addrs.push((id, bound.addr));
            bounds.push((id, bound, peer_mtls, rvdt_server_cfg));
        }

        let cluster_cfg = ClusterConfig::voters_only(raft_addrs);
        let mut spawned = Vec::with_capacity(3);
        for (id, bound, peer_mtls, rvdt_server_cfg) in bounds {
            let raft_dir = dir.path().join(format!("raft-{id}"));
            let blobs_dir = dir.path().join(format!("blobs-{id}"));
            let blobs: Arc<dyn BlobStore> =
                Arc::new(LocalDirStore::open(&blobs_dir).expect("open LocalDirStore"));

            if let Some((backup_store, manifest)) = seed_from {
                let stats = seed_raft_dir_from_backup(
                    backup_store,
                    manifest,
                    &raft_dir,
                    cluster_cfg.clone(),
                    blobs.as_ref(),
                )
                .expect("seed_raft_dir_from_backup");
                assert_eq!(stats.restored_index, manifest.last_applied_index);
                assert_eq!(stats.restored_term, manifest.last_applied_term);
            }

            let mut rcfg = RaftConfig::new(
                id,
                cluster_cfg.clone(),
                WalDurability::WriteOnly,
                Some(raft_dir),
            )
            .with_peer_mtls(peer_mtls);
            rcfg.heartbeat_interval_ms = HEARTBEAT_MS;
            rcfg.election_timeout_min_ms = ELECTION_MIN_MS;
            rcfg.election_timeout_max_ms = ELECTION_MAX_MS;
            rcfg.check_quorum_timeout_ms = CHECK_QUORUM_MS;
            rcfg.default_timeout = PROPOSAL_TIMEOUT;
            rcfg.lease_reads = true;

            let node = Arc::new(
                RaftNode::spawn(rcfg, DataRaftStateMachine::new(REGION, 1), Some(bound))
                    .expect("spawn RaftNode"),
            );
            spawned.push((id, node, blobs, rvdt_server_cfg));
        }

        let mut replicas = HashMap::new();
        let mut peer_client_addrs: HashMap<NodeId, String> = HashMap::new();
        let mut raft_logs: Vec<Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>> =
            Vec::with_capacity(3);

        for (id, raft, blobs, rvdt_server_cfg) in spawned {
            let raft_log = Arc::new(
                RaftDataLog::from_node(Arc::clone(&raft)).with_proposal_timeout(PROPOSAL_TIMEOUT),
            );
            let svc_cfg = DataServiceConfig {
                region_name: REGION.into(),
                region_id: 1,
                encryption_key_ring: Some(Arc::clone(key_ring)),
                ..DataServiceConfig::default()
            };
            let svc = Arc::new(
                DataService::with_raft_log(
                    svc_cfg,
                    Arc::clone(&raft_log),
                    Arc::clone(&blobs),
                    Arc::new(SystemClock::new()),
                )
                .expect("DataService::with_raft_log"),
            );
            assert!(svc.require_grants(
                DataGrantVerifier::new([issuer.active_public_key()]),
                AUDIENCE,
            ));
            let server = DataServer::bind_tcp_tls("127.0.0.1:0", svc, rvdt_server_cfg)
                .expect("DataServer::bind_tcp_tls")
                .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
                .spawn();
            let client_addr = tcp_addr(server.bound_addr());
            peer_client_addrs.insert(id, client_addr.to_string());
            raft_logs.push(raft_log);
            replicas.insert(
                id,
                Replica {
                    raft,
                    blobs,
                    server: Some(server),
                    client_addr,
                },
            );
        }

        for rlog in &raft_logs {
            for (&pid, addr) in &peer_client_addrs {
                rlog.set_peer_addr(pid, addr.clone());
            }
        }

        let api_client_cfg = build_client_cfg(authority, &SvidRole::api(REGION, "api-drill"));
        let worker_client_cfg = build_client_cfg(authority, &SvidRole::worker(REGION, WORKER_ID));

        let cluster = Self {
            replicas,
            api_client_cfg,
            worker_client_cfg,
            _temp_dir: dir,
        };
        cluster
            .wait_for_leader(Duration::from_secs(30))
            .expect("3-node Raft leader elected");
        cluster
    }

    fn wait_for_leader(&self, timeout: Duration) -> Option<NodeId> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let best = self
                .replicas
                .iter()
                .filter(|(_, r)| !r.raft.is_stopped() && r.raft.is_leader())
                .max_by_key(|(_, r)| r.raft.leader_term())
                .map(|(&id, _)| id);
            if let Some(lid) = best
                && self.replicas[&lid].raft.read_index().is_ok()
            {
                return Some(lid);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }

    fn connect_api(&self, id: NodeId) -> DataClient {
        let addr = self.replicas[&id].client_addr;
        let cli = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&self.api_client_cfg))
            .expect("connect mTLS api client");
        cli.set_timeouts(Some(PROPOSAL_TIMEOUT), Some(PROPOSAL_TIMEOUT))
            .expect("set timeouts");
        cli
    }

    fn connect_worker(&self, id: NodeId) -> DataClient {
        let addr = self.replicas[&id].client_addr;
        let cli =
            DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&self.worker_client_cfg))
                .expect("connect mTLS worker client");
        cli.set_timeouts(Some(PROPOSAL_TIMEOUT), Some(PROPOSAL_TIMEOUT))
            .expect("set timeouts");
        cli
    }
}

impl Drop for BackupTestCluster {
    fn drop(&mut self) {
        for r in self.replicas.values_mut() {
            if let Some(srv) = r.server.take() {
                srv.shutdown();
            }
        }
        for r in self.replicas.values() {
            r.raft.shutdown();
        }
    }
}

fn start_mock_s3() -> (MockS3Server, S3BackupStore) {
    let s3_server = MockS3Server::start_with_bucket(S3_BUCKET, true).expect("start MockS3Server");
    s3_server.set_require_auth(true);
    s3_server.add_credentials(S3Credentials::new(S3_ACCESS_KEY, S3_SECRET_KEY));
    let s3_cfg = S3Config::new(
        s3_server.endpoint(),
        "us-west-2",
        S3_BUCKET,
        S3_ACCESS_KEY,
        S3_SECRET_KEY,
    );
    let s3_backup = S3BackupStore::from_s3_config(s3_cfg).expect("S3BackupStore::from_s3_config");
    (s3_server, s3_backup)
}

#[test]
fn s3_raft_snapshot_backup_and_point_in_time_restore_drill_full_fidelity() {
    let (_s3_server, s3_backup) = start_mock_s3();
    let authority = new_authority();
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(7).expect("grant keypair"));
    let key_ring = Arc::new(RwLock::new(
        KeyRing::single(1, key_bytes(0x42)).expect("KeyRing"),
    ));

    // Large values exceeding DEFAULT_BLOB_SPILL_THRESHOLD (64 KiB) to exercise spilled blobs.
    let spilled_dict_val: Vec<u8> = (0..(80 * 1024)).map(|i| (i % 251) as u8).collect();
    let spilled_ring_val: Vec<u8> = (0..(72 * 1024)).map(|i| ((i * 7) % 251) as u8).collect();
    let job_id = JobId::new(0, 77);

    let (
        plain_dict_id,
        ttl_dict_id,
        secret_dict_id,
        billing_dict_id,
        queue_id,
        ring_id,
        counter_id,
        lock_id,
        t1_fencing_token,
        fut_id,
        fut_read_token,
        exported_t1_id,
        exported_t2_id,
    );

    // =========================================================================
    // Phase 1: Boot original 3-node mTLS cluster, populate T1, backup T1,
    //          mutate to T2, backup T2, then destroy original cluster.
    // =========================================================================
    {
        let cluster = BackupTestCluster::start("orig", &authority, &issuer, &key_ring, None);
        let leader_id = cluster
            .wait_for_leader(Duration::from_secs(15))
            .expect("leader");
        let mut api = cluster.connect_api(leader_id);

        // 1. Plaintext Dict (inline + spilled > 64 KiB)
        plain_dict_id = api
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                "tenant-a",
                "plain-dict",
            ))
            .expect("create plain-dict")
            .object_id;
        api.dict_put(
            plain_dict_id,
            &[
                (b"k-inline".as_slice(), b"v-inline-t1".as_slice()),
                (b"k-spilled".as_slice(), spilled_dict_val.as_slice()),
            ],
            true,
        )
        .expect("put plain-dict T1");

        // 2. Bounded + TTL retention Dict (capacity = 3, ttl_ms = 600_000)
        let mut ttl_req = CreateOrOpenReq::named(ObjectKind::Dict, "tenant-a", "ttl-dict");
        ttl_req.capacity = 3;
        ttl_req.ttl_ms = 600_000;
        ttl_req.durable_default = true;
        ttl_dict_id = api
            .create_or_open(&ttl_req)
            .expect("create ttl-dict")
            .object_id;
        for i in 0..4u32 {
            let k = format!("r{i}");
            let v = format!("val-{i}");
            api.dict_put(ttl_dict_id, &[(k.as_bytes(), v.as_bytes())], true)
                .expect("put ttl-dict");
        }
        assert_eq!(api.dict_len(ttl_dict_id, false).expect("ttl len"), 3);

        // 3. Encrypted Dict (OBJ_FLAG_ENCRYPTED)
        let mut sec_req = CreateOrOpenReq::named(ObjectKind::Dict, "tenant-a", "secret-dict");
        sec_req.obj_flags = OBJ_FLAG_ENCRYPTED;
        sec_req.durable_default = true;
        secret_dict_id = api
            .create_or_open(&sec_req)
            .expect("create secret-dict")
            .object_id;
        api.dict_put(
            secret_dict_id,
            &[(b"api-token".as_slice(), b"SECRET_T1_ALPHA".as_slice())],
            true,
        )
        .expect("put secret-dict T1");

        // 4. Billing quota Dict (rvisor.control / rvisor.billing.quotas) + DictDebit
        let mut bill_req = CreateOrOpenReq::named(
            ObjectKind::Dict,
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
        );
        bill_req.durable_default = true;
        billing_dict_id = api
            .create_or_open(&bill_req)
            .expect("create billing quotas dict")
            .object_id;
        let topup = api
            .dict_debit(
                billing_dict_id,
                &[debit_item(
                    b"tenant-billing-1",
                    -1_000,
                    0,
                    1_000,
                    DICT_DEBIT_FLAG_CREATE_IF_MISSING,
                )],
                true,
            )
            .expect("topup billing");
        assert_eq!(topup.outcomes[0].new_balance, 1_000);
        let d1 = api
            .dict_debit(
                billing_dict_id,
                &[debit_item(
                    b"tenant-billing-1",
                    250,
                    0,
                    1,
                    DICT_DEBIT_FLAG_SATURATING,
                )],
                true,
            )
            .expect("debit_id 1");
        assert_eq!(d1.outcomes[0].status, DictDebitStatus::Applied);
        assert!(!d1.outcomes[0].deduplicated);
        assert_eq!(d1.outcomes[0].new_balance, 750);

        // 5. Queue (queued + in-flight without ack)
        queue_id = api
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Queue,
                "tenant-a",
                "work-q",
            ))
            .expect("create queue")
            .object_id;
        api.queue_put_batch(queue_id, &["job-1", "job-2"], true)
            .expect("queue_put_batch T1");
        let got_q = api
            .queue_get(queue_id, "worker-t1", 1, 0, 60_000, false)
            .expect("queue_get 1 without ack");
        assert_eq!(got_q.len(), 1);
        assert_eq!(got_q[0].payload, b"job-1");

        // 6. Ring (inline + spilled item + named reader fetch)
        ring_id = api
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Ring,
                "tenant-a",
                "event-ring",
            ))
            .expect("create ring")
            .object_id;
        api.ring_append_batch(
            ring_id,
            &[b"ring-inline-t1".as_slice(), spilled_ring_val.as_slice()],
            true,
        )
        .expect("ring_append_batch T1");
        let rf = api
            .ring_fetch(ring_id, "reader-alpha", 0, 1, 1024 * 1024, 0)
            .expect("ring_fetch T1");
        assert_eq!(rf.items.len(), 1);
        assert_eq!(rf.items[0].payload, b"ring-inline-t1");

        // 7. Counter
        counter_id = api
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Counter,
                "tenant-a",
                "hits",
            ))
            .expect("create counter")
            .object_id;
        assert_eq!(
            api.counter_add(counter_id, 42, true).expect("counter T1"),
            42
        );

        // 8. Lock (acquire and record fencing token)
        lock_id = api
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Lock,
                "tenant-a",
                "coord-lock",
            ))
            .expect("create lock")
            .object_id;
        let acq = api
            .lock_acquire(lock_id, "holder-t1", LockMode::Exclusive, 120_000, 0)
            .expect("lock_acquire T1");
        t1_fencing_token = acq.fencing_token;
        assert!(t1_fencing_token > 0);

        // 9. Future (resolved with payload & tokens)
        let fut = api
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Future,
                "tenant-a",
                "result-fut",
            ))
            .expect("create future");
        fut_id = fut.object_id;
        fut_read_token = fut.read_token;
        api.future_resolve(fut_id, fut.write_token, false, 0, b"future-ok-t1")
            .expect("future_resolve T1");

        // 10. DataGrant fence raised to (incarnation=1, epoch=2) via GrantPresent over mTLS
        {
            let mut worker = cluster.connect_worker(leader_id);
            let g_t1 = make_grant(job_id, 1, 2, plain_dict_id, ObjectKind::Dict);
            let handle = worker
                .present_grant(&issuer.issue(&g_t1).expect("issue grant T1"))
                .expect("present grant (1, 2) at T1");
            worker.act_under_grant(Some(handle));
            let check = worker
                .dict_get(plain_dict_id, &[b"k-inline"], false)
                .expect("worker grant read at T1");
            assert_eq!(
                check[0].as_ref().map(|v| v.value.as_slice()),
                Some(b"v-inline-t1".as_slice())
            );
        }

        // Export T1 backup from the Raft leader to MockS3Server via S3Store.
        let leader = &cluster.replicas[&leader_id];
        let exp_t1 = export_raft_node_backup(
            &leader.raft,
            leader.blobs.as_ref(),
            &s3_backup,
            CLUSTER_ID,
            T1_MS,
        )
        .expect("export T1 backup to S3");
        assert!(
            exp_t1.spilled_blobs_uploaded >= 2,
            "expected at least 2 spilled blobs (dict + ring), got {}",
            exp_t1.spilled_blobs_uploaded
        );
        exported_t1_id = exp_t1.manifest_blob_id;

        // --- Mutate cluster for T2 ---
        api.dict_put(
            plain_dict_id,
            &[
                (b"k-inline".as_slice(), b"v-inline-t2".as_slice()),
                (b"k-t2-only".as_slice(), b"only-at-t2".as_slice()),
            ],
            true,
        )
        .expect("put plain-dict T2");
        api.dict_put(
            secret_dict_id,
            &[(b"api-token".as_slice(), b"SECRET_T2_BETA".as_slice())],
            true,
        )
        .expect("put secret-dict T2");
        let d2 = api
            .dict_debit(
                billing_dict_id,
                &[debit_item(
                    b"tenant-billing-1",
                    150,
                    0,
                    2,
                    DICT_DEBIT_FLAG_SATURATING,
                )],
                true,
            )
            .expect("debit_id 2");
        assert_eq!(d2.outcomes[0].new_balance, 600);
        api.queue_put_batch(queue_id, &["job-3"], true)
            .expect("queue_put_batch T2");
        assert_eq!(
            api.counter_add(counter_id, 100, true).expect("counter T2"),
            142
        );
        {
            let mut worker = cluster.connect_worker(leader_id);
            let g_t2 = make_grant(job_id, 1, 3, plain_dict_id, ObjectKind::Dict);
            let _handle = worker
                .present_grant(&issuer.issue(&g_t2).expect("issue grant T2"))
                .expect("present grant (1, 3) at T2");
        }

        // Export T2 backup to MockS3Server via S3Store.
        let exp_t2 = export_raft_node_backup(
            &leader.raft,
            leader.blobs.as_ref(),
            &s3_backup,
            CLUSTER_ID,
            T2_MS,
        )
        .expect("export T2 backup to S3");
        assert!(exp_t2.manifest.last_applied_index > exp_t1.manifest.last_applied_index);
        exported_t2_id = exp_t2.manifest_blob_id;

        // Verify listing returns [T1, T2] in ascending order.
        let listed = list_cluster_backups(&s3_backup, CLUSTER_ID).expect("list backups from S3");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].0, exported_t1_id);
        assert_eq!(listed[1].0, exported_t2_id);
    }
    // Original 3-node cluster is now completely destroyed.

    // =========================================================================
    // Phase 2: Point-in-time Restore Drill to T1 (target = T1 + 500)
    // =========================================================================
    {
        let (sel_id, t1_manifest) =
            select_point_in_time_backup(&s3_backup, CLUSTER_ID, T1_MS + 500)
                .expect("select T1 backup");
        assert_eq!(sel_id, exported_t1_id);
        assert_eq!(t1_manifest.taken_at_unix_ms, T1_MS);

        let restored_t1 = BackupTestCluster::start(
            "restore-t1",
            &authority,
            &issuer,
            &key_ring,
            Some((&s3_backup, &t1_manifest)),
        );
        let leader_id = restored_t1
            .wait_for_leader(Duration::from_secs(15))
            .expect("restored T1 leader");
        let mut api = restored_t1.connect_api(leader_id);

        // Plaintext Dict (inline + spilled; no T2 mutations)
        let got_plain = api
            .dict_get(
                plain_dict_id,
                &[
                    b"k-inline".as_slice(),
                    b"k-spilled".as_slice(),
                    b"k-t2-only".as_slice(),
                ],
                false,
            )
            .expect("dict_get plain T1");
        assert_eq!(
            got_plain[0].as_ref().map(|v| v.value.as_slice()),
            Some(b"v-inline-t1".as_slice())
        );
        assert_eq!(
            got_plain[1].as_ref().map(|v| v.value.as_slice()),
            Some(spilled_dict_val.as_slice())
        );
        assert!(got_plain[2].is_none(), "T2-only key must not exist at T1");

        // Bounded/TTL retention Dict
        assert_eq!(api.dict_len(ttl_dict_id, false).expect("ttl len T1"), 3);
        let got_ttl = api
            .dict_get(ttl_dict_id, &[b"r0", b"r1", b"r2", b"r3"], false)
            .expect("dict_get ttl T1");
        assert!(got_ttl[0].is_none(), "evicted r0 must remain absent");
        assert!(got_ttl[1].is_some() && got_ttl[2].is_some() && got_ttl[3].is_some());

        // Encrypted Dict decrypted with KeyRing
        let got_sec = api
            .dict_get(secret_dict_id, &[b"api-token"], false)
            .expect("dict_get secret T1");
        assert_eq!(
            got_sec[0].as_ref().map(|v| v.value.as_slice()),
            Some(b"SECRET_T1_ALPHA".as_slice())
        );

        // Billing quota Dict + zero double-debit on replaying debit_id = 1
        let q_t1 = read_quota(&mut api, billing_dict_id, b"tenant-billing-1");
        assert_eq!(q_t1.balance, 750);
        let replay_d1 = api
            .dict_debit(
                billing_dict_id,
                &[debit_item(
                    b"tenant-billing-1",
                    250,
                    0,
                    1,
                    DICT_DEBIT_FLAG_SATURATING,
                )],
                true,
            )
            .expect("replay debit_id 1");
        assert_eq!(replay_d1.outcomes[0].status, DictDebitStatus::Applied);
        assert!(
            replay_d1.outcomes[0].deduplicated,
            "debit_id=1 must be deduplicated after T1 restore"
        );
        assert_eq!(replay_d1.outcomes[0].new_balance, 750);

        // Queue (crash-consistent restore folds unacked in-flight job-1 back to ready; no job-3)
        let qstats = api.queue_stats(queue_id).expect("queue_stats T1");
        assert_eq!(qstats.queued, 2);
        assert_eq!(qstats.in_flight, 0);
        assert_eq!(qstats.total_enqueued, 2);

        // Ring (inline + spilled items intact)
        let rf_t1 = api
            .ring_fetch(ring_id, "", 0, 10, 1024 * 1024, 0)
            .expect("ring_fetch T1");
        assert_eq!(rf_t1.items.len(), 2);
        assert_eq!(rf_t1.items[0].payload, b"ring-inline-t1");
        assert_eq!(rf_t1.items[1].payload, spilled_ring_val);

        // Counter
        assert_eq!(api.counter_get(counter_id, false).expect("counter T1"), 42);

        // Lock fencing token preserved
        let lchk = api
            .lock_check(lock_id, "holder-t1", t1_fencing_token)
            .expect("lock_check T1");
        assert_eq!(lchk.fencing_token, t1_fencing_token);

        // Future resolved payload preserved
        let fresp = api
            .future_await(fut_id, fut_read_token, 0)
            .expect("future_await T1");
        assert!(fresp.resolved);
        assert!(!fresp.is_error);
        assert_eq!(fresp.payload, b"future-ok-t1");

        // DataGrant fence at T1 is (1, 2): (1, 1) refused FencingTokenStale, (1, 2) accepted!
        {
            let mut worker = restored_t1.connect_worker(leader_id);
            let stale_grant = make_grant(job_id, 1, 1, plain_dict_id, ObjectKind::Dict);
            let err = worker
                .present_grant(&issuer.issue(&stale_grant).expect("issue stale grant"))
                .expect_err("stale (1, 1) grant must be refused at T1");
            assert!(
                matches!(err, DataError::FencingTokenStale(_)),
                "expected FencingTokenStale for (1, 1), got {err:?}"
            );

            let valid_grant = make_grant(job_id, 1, 2, plain_dict_id, ObjectKind::Dict);
            let _handle = worker
                .present_grant(
                    &issuer
                        .issue(&valid_grant)
                        .expect("issue valid (1, 2) grant"),
                )
                .expect("(1, 2) grant must be accepted at T1");
        }

        // Restored 3-node cluster accepts NEW Raft-replicated writes!
        api.dict_put(
            plain_dict_id,
            &[(b"k-post-restore".as_slice(), b"raft-writable".as_slice())],
            true,
        )
        .expect("new Raft write on restored T1 cluster");
        let after_write = api
            .dict_get(plain_dict_id, &[b"k-post-restore"], false)
            .expect("read post-restore write");
        assert_eq!(
            after_write[0].as_ref().map(|v| v.value.as_slice()),
            Some(b"raft-writable".as_slice())
        );
    }

    // =========================================================================
    // Phase 3: Point-in-time Restore Drill to T2 (target = T2 + 500)
    // =========================================================================
    {
        let (sel_id, t2_manifest) =
            select_point_in_time_backup(&s3_backup, CLUSTER_ID, T2_MS + 500)
                .expect("select T2 backup");
        assert_eq!(sel_id, exported_t2_id);
        assert_eq!(t2_manifest.taken_at_unix_ms, T2_MS);

        let restored_t2 = BackupTestCluster::start(
            "restore-t2",
            &authority,
            &issuer,
            &key_ring,
            Some((&s3_backup, &t2_manifest)),
        );
        let leader_id = restored_t2
            .wait_for_leader(Duration::from_secs(15))
            .expect("restored T2 leader");
        let mut api = restored_t2.connect_api(leader_id);

        // Plaintext Dict reflects T2 mutations + preserved spilled blob
        let got_plain = api
            .dict_get(
                plain_dict_id,
                &[
                    b"k-inline".as_slice(),
                    b"k-t2-only".as_slice(),
                    b"k-spilled".as_slice(),
                ],
                false,
            )
            .expect("dict_get plain T2");
        assert_eq!(
            got_plain[0].as_ref().map(|v| v.value.as_slice()),
            Some(b"v-inline-t2".as_slice())
        );
        assert_eq!(
            got_plain[1].as_ref().map(|v| v.value.as_slice()),
            Some(b"only-at-t2".as_slice())
        );
        assert_eq!(
            got_plain[2].as_ref().map(|v| v.value.as_slice()),
            Some(spilled_dict_val.as_slice())
        );

        // Encrypted Dict reflects T2 value
        let got_sec = api
            .dict_get(secret_dict_id, &[b"api-token"], false)
            .expect("dict_get secret T2");
        assert_eq!(
            got_sec[0].as_ref().map(|v| v.value.as_slice()),
            Some(b"SECRET_T2_BETA".as_slice())
        );

        // Billing quota Dict at T2 (600) + debit_id = 2 deduplicated (zero double-debit)
        let q_t2 = read_quota(&mut api, billing_dict_id, b"tenant-billing-1");
        assert_eq!(q_t2.balance, 600);
        let replay_d2 = api
            .dict_debit(
                billing_dict_id,
                &[debit_item(
                    b"tenant-billing-1",
                    150,
                    0,
                    2,
                    DICT_DEBIT_FLAG_SATURATING,
                )],
                true,
            )
            .expect("replay debit_id 2");
        assert_eq!(replay_d2.outcomes[0].status, DictDebitStatus::Applied);
        assert!(
            replay_d2.outcomes[0].deduplicated,
            "debit_id=2 must be deduplicated after T2 restore"
        );
        assert_eq!(replay_d2.outcomes[0].new_balance, 600);

        // Queue includes job-3 (queued == 3, total_enqueued == 3)
        let qstats = api.queue_stats(queue_id).expect("queue_stats T2");
        assert_eq!(qstats.queued, 3);
        assert_eq!(qstats.total_enqueued, 3);

        // Counter == 142
        assert_eq!(api.counter_get(counter_id, false).expect("counter T2"), 142);

        // DataGrant fence at T2 is (1, 3): (1, 2) refused FencingTokenStale, (1, 3) accepted!
        {
            let mut worker = restored_t2.connect_worker(leader_id);
            let stale_grant = make_grant(job_id, 1, 2, plain_dict_id, ObjectKind::Dict);
            let err = worker
                .present_grant(&issuer.issue(&stale_grant).expect("issue stale (1, 2)"))
                .expect_err("(1, 2) grant must be refused at T2");
            assert!(
                matches!(err, DataError::FencingTokenStale(_)),
                "expected FencingTokenStale for (1, 2) at T2, got {err:?}"
            );

            let valid_grant = make_grant(job_id, 1, 3, plain_dict_id, ObjectKind::Dict);
            let _handle = worker
                .present_grant(&issuer.issue(&valid_grant).expect("issue valid (1, 3)"))
                .expect("(1, 3) grant must be accepted at T2");
        }
    }

    // Verify real HTTP S3 API traffic was recorded by S3Store::request_counter().
    let s3_counts = s3_backup.request_counter().snapshot();
    assert!(
        s3_counts.get(S3Api::PutObject) > 0,
        "expected PutObject calls against MockS3Server, got {s3_counts:?}"
    );
    assert!(
        s3_counts.get(S3Api::GetObject) > 0,
        "expected GetObject calls against MockS3Server, got {s3_counts:?}"
    );
    assert!(
        s3_counts.get(S3Api::ListObjectsV2) + s3_counts.get(S3Api::ListObjectVersions) > 0,
        "expected ListObjectsV2/ListObjectVersions calls against MockS3Server, got {s3_counts:?}"
    );
}

#[test]
fn s3_backup_tampered_snapshot_and_missing_blob_fail_closed() {
    let (s3_server, s3_backup) = start_mock_s3();
    let local_blobs: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let cfg = DataServiceConfig {
        region_name: REGION.into(),
        region_id: 1,
        blob_spill_threshold: 32,
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::clone(&local_blobs),
            Arc::new(SystemClock::new()),
        )
        .expect("open DataService"),
    );
    svc.start_serving().expect("start_serving");

    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind DataServer")
        .with_reaper(false)
        .spawn();
    let mut client = DataClient::connect(server.bound_addr()).expect("connect DataClient");
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-tamper",
            "d1",
        ))
        .expect("create dict");
    let spilled_payload = vec![0xABu8; 256];
    client
        .dict_put(
            dict.object_id,
            &[(b"big".as_slice(), spilled_payload.as_slice())],
            true,
        )
        .expect("dict_put spilled");
    drop(client);
    server.shutdown();

    let exported = export_service_backup(
        &svc,
        local_blobs.as_ref(),
        &s3_backup,
        "tamper-cluster",
        9,
        LeaderTerm(2),
        T1_MS,
    )
    .expect("export backup to MockS3Server");
    assert_eq!(exported.spilled_blobs_uploaded, 1);

    // 1. Tamper with 1 byte of the snapshot object directly in MockS3Server.
    let snap_id = exported.manifest.snapshot_blob_id;
    let snap_key = format_key(&snap_id).expect("format_key");
    let orig_snap = s3_backup.get_blob(&snap_id).expect("get original snap");
    let mut tampered = orig_snap.clone();
    tampered[0] ^= 0x01;
    s3_server
        .put_raw_object(S3_BUCKET, snap_key.clone(), tampered)
        .expect("put_raw_object tampered snapshot");

    let err = fetch_and_verify_backup(&s3_backup, &exported.manifest)
        .expect_err("tampered S3 snapshot must fail closed");
    assert!(
        matches!(err, DataError::InvalidFrame(_)),
        "expected InvalidFrame for tampered snapshot, got {err:?}"
    );

    let seed_dir = temp_dir("tamper-seed");
    let target_blobs = MemoryStore::new();
    let seed_err = seed_raft_dir_from_backup(
        &s3_backup,
        &exported.manifest,
        seed_dir.path(),
        ClusterConfig::voters_only(vec![(1, "127.0.0.1:1".parse().unwrap())]),
        &target_blobs,
    )
    .expect_err("seed_raft_dir_from_backup must fail closed on tampered snapshot");
    assert!(matches!(seed_err, DataError::InvalidFrame(_)));

    // 2. Restore valid snapshot bytes, then delete the referenced spilled blob in S3 -> NotFound.
    s3_server
        .put_raw_object(S3_BUCKET, snap_key, orig_snap)
        .expect("restore valid snapshot");
    let spilled_id = exported.manifest.referenced_blob_ids[0];
    assert!(
        s3_backup
            .delete_blob(&spilled_id)
            .expect("delete spilled blob")
    );

    let missing_err = fetch_and_verify_backup(&s3_backup, &exported.manifest)
        .expect_err("missing spilled blob in S3 must fail closed");
    assert!(
        matches!(missing_err, DataError::NotFound(_)),
        "expected NotFound for missing spilled blob, got {missing_err:?}"
    );
}
