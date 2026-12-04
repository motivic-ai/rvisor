use super::*;

use crate::PagerClient;
use rvisor_blob::{BlobClass, BlobError, BlobMeta, BlobStore, MemoryStore};
use rvisor_ring::MemfdRegion;
use tempfile::TempDir;

struct PanicOnRead {
    store: MemoryStore,
    blob: BlobId,
}

impl BlobStore for PanicOnRead {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.store.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        assert_ne!(*id, self.blob, "injected blob read panic");
        self.store.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        assert_ne!(*id, self.blob, "injected blob read panic");
        self.store.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.store.head(id)
    }

    fn delete(&self, id: &BlobId, version: Option<&str>) -> Result<bool, BlobError> {
        self.store.delete(id, version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.store.list(class)
    }
}

impl PagerBlobStore for PanicOnRead {}

fn panic_test_daemon(dir: &TempDir, job: JobId) -> (PagerDaemon, BlobId, BlobId) {
    let store = MemoryStore::new();
    let (healthy, _) = store.put_data(b"healthy").unwrap();
    let (fault, _) = store.put_data(b"fault").unwrap();
    let daemon = PagerDaemon::new(
        PagerConfig::new(dir.path()),
        Arc::new(PanicOnRead { store, blob: fault }),
    )
    .unwrap();
    daemon
        .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
        .unwrap();
    (daemon, healthy, fault)
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(60);

fn join<T>(thread: JoinHandle<T>) -> thread::Result<T> {
    let deadline = Instant::now() + PROBE_TIMEOUT;
    while !thread.is_finished() {
        assert!(Instant::now() < deadline, "thread did not finish");
        thread::sleep(Duration::from_millis(1));
    }
    thread.join()
}

struct TestSession {
    client: PagerClient,
    server: JoinHandle<()>,
}

impl TestSession {
    fn connect(daemon: &PagerDaemon, job: JobId) -> Self {
        let (client, server) = RingPair::create(default_pager_ring_config()).unwrap();
        let shared = Arc::clone(&daemon.shared);
        let server = thread::spawn(move || serve_session(shared, Some(job), server));
        let client = PagerClient::connect_endpoint(job, client)
            .unwrap()
            .with_timeout(Some(RECEIVE_TIMEOUT));
        Self { client, server }
    }

    fn end(mut self, fault: Option<BlobId>) {
        if let Some(fault) = fault {
            let err = self.client.resolve_blob(fault, 0, 1).unwrap_err();
            assert!(err.is_closed(), "expected closed session, got {err:?}");
            assert!(join(self.server).is_err(), "handler did not panic");
        } else {
            self.client.close();
            join(self.server).unwrap();
        }
    }
}

fn hold_resources(client: &mut PagerClient, blob: BlobId) {
    client.resolve_blob(blob, 0, 1).unwrap();
    let fd = MemfdRegion::create("session-transfer", 1).unwrap();
    client.peer_serve("transfer", &fd, 1).unwrap();
}

fn assert_job_state(daemon: &PagerDaemon, job: JobId, blob: BlobId, live: Option<usize>) {
    assert_eq!(
        (
            daemon.cache().is_pinned(&blob),
            daemon.peers().len(),
            daemon
                .shared
                .active_sessions
                .lock()
                .unwrap()
                .get(&job)
                .copied()
        ),
        (live.is_some(), usize::from(live.is_some()), live),
        "(blob pinned, peer transfers, registered sessions)"
    );
}

fn live_predecessor(panic: bool) {
    let dir = tempfile::tempdir().unwrap();
    let job = JobId::new(1, 2);
    let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
    let mut a = TestSession::connect(&daemon, job);
    hold_resources(&mut a.client, healthy);
    assert_job_state(&daemon, job, healthy, Some(1));

    let mut b = TestSession::connect(&daemon, job);
    b.client.prefetch(&[]).unwrap();
    b.end(panic.then_some(fault));
    assert_job_state(&daemon, job, healthy, Some(1));
    a.client.prefetch(&[]).unwrap();
    a.end(None);
    assert_job_state(&daemon, job, healthy, None);
}

#[test]
fn session_close_preserves_live_predecessor() {
    live_predecessor(false);
}

#[test]
fn session_panic_preserves_live_predecessor() {
    live_predecessor(true);
}

fn oldest_ends_last(panic: bool) {
    let dir = tempfile::tempdir().unwrap();
    let job = JobId::new(1, 2);
    let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
    let mut a = TestSession::connect(&daemon, job);
    hold_resources(&mut a.client, healthy);
    let mut b = TestSession::connect(&daemon, job);
    b.client.prefetch(&[]).unwrap();
    let mut c = TestSession::connect(&daemon, job);
    c.client.prefetch(&[]).unwrap();

    let fault = panic.then_some(fault);
    c.end(fault);
    b.end(fault);
    // An older handler can still acquire resources after both newer handlers have left.
    hold_resources(&mut a.client, healthy);
    a.end(fault);
    assert_job_state(&daemon, job, healthy, None);
}

#[test]
fn session_oldest_closes_last_releases_job() {
    oldest_ends_last(false);
}

#[test]
fn session_oldest_panics_last_releases_job() {
    oldest_ends_last(true);
}

#[test]
fn session_delayed_registration_counts_both_acknowledged_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let job = JobId::new(1, 2);
    let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
    let active = daemon.shared.active_sessions.lock().unwrap();
    let mut first = TestSession::connect(&daemon, job);
    let mut second = TestSession::connect(&daemon, job);
    drop(active);

    first.client.prefetch(&[]).unwrap();
    hold_resources(&mut second.client, healthy);
    assert_job_state(&daemon, job, healthy, Some(2));
    first.end(Some(fault));
    assert_job_state(&daemon, job, healthy, Some(1));
    second.end(None);
    assert_job_state(&daemon, job, healthy, None);
}

#[test]
fn session_failed_ack_preserves_current_session() {
    let dir = tempfile::tempdir().unwrap();
    let job = JobId::new(1, 2);
    let (daemon, healthy, _) = panic_test_daemon(&dir, job);
    let socket = daemon.bind_unix(dir.path().join("pager.sock")).unwrap();
    let mut current = PagerClient::connect_unix(job, &socket)
        .unwrap()
        .with_timeout(Some(RECEIVE_TIMEOUT));
    hold_resources(&mut current, healthy);
    assert_job_state(&daemon, job, healthy, Some(1));

    let (mut client, server) = RingPair::create(default_pager_ring_config()).unwrap();
    let version = current.negotiated_version();
    let hello = crate::proto::encode_request(
        version,
        1,
        &PagerRequest::Hello {
            min_version: version,
            max_version: version,
            job_id: job,
        },
    )
    .unwrap();
    client.try_send(&hello).unwrap();
    client.close();
    let shared = Arc::clone(&daemon.shared);
    join(thread::spawn(move || {
        serve_session(shared, Some(job), server)
    }))
    .unwrap();
    assert_job_state(&daemon, job, healthy, Some(1));
}

#[test]
fn session_panic_releases_job_resources() {
    let dir = tempfile::tempdir().unwrap();
    let job = JobId::new(1, 2);
    let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
    let mut session = TestSession::connect(&daemon, job);
    hold_resources(&mut session.client, healthy);
    assert_job_state(&daemon, job, healthy, Some(1));
    assert_eq!(daemon.cache_stats().pinned_blobs, 1);
    session.end(Some(fault));
    assert_job_state(&daemon, job, healthy, None);
    assert_eq!(daemon.cache_stats().pinned_blobs, 0);

    let socket = daemon.bind_unix(dir.path().join("pager.sock")).unwrap();
    let mut replacement = PagerClient::connect_unix(job, &socket)
        .unwrap()
        .with_timeout(Some(RECEIVE_TIMEOUT));
    replacement.resolve_blob(healthy, 0, 1).unwrap();
    assert_eq!(daemon.cache_stats().pinned_blobs, 1);
}

#[test]
fn session_panic_preserves_reconnecting_sessions_pin() {
    let dir = tempfile::tempdir().unwrap();
    let job = JobId::new(1, 2);
    let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
    let socket = daemon.bind_unix(dir.path().join("pager.sock")).unwrap();
    let mut old = TestSession::connect(&daemon, job);
    let fd = MemfdRegion::create("reconnect", 1).unwrap();
    old.client.peer_serve("transfer", &fd, 1).unwrap();
    let active = &daemon.shared.active_sessions;

    let transfers = daemon.peers().hold_transfers();
    let retiring = thread::spawn(move || old.end(Some(fault)));
    let deadline = Instant::now() + PROBE_TIMEOUT;
    while active
        .try_lock()
        .is_ok_and(|table| table.contains_key(&job))
    {
        assert!(
            Instant::now() < deadline,
            "old session did not begin cleanup"
        );
        thread::yield_now();
    }
    let (ack, acknowledged) = std::sync::mpsc::channel();
    let reconnect = thread::spawn(move || {
        let mut replacement = PagerClient::connect_unix(job, socket)
            .unwrap()
            .with_timeout(Some(RECEIVE_TIMEOUT));
        ack.send(()).unwrap();
        replacement.resolve_blob(healthy, 0, 1).unwrap();
        replacement
    });
    acknowledged.recv_timeout(RECEIVE_TIMEOUT).unwrap();
    let registration_blocked =
        matches!(active.try_lock(), Err(std::sync::TryLockError::WouldBlock));
    drop(transfers);

    join(retiring).unwrap();
    let _replacement = join(reconnect).unwrap();
    assert!(
        registration_blocked,
        "registration lock released during job cleanup"
    );
    assert_eq!(active.lock().unwrap().get(&job), Some(&1));
    assert!(daemon.peers().is_empty());
    assert!(
        daemon.cache().is_pinned(&healthy),
        "replacement lost its pin"
    );
}

#[test]
fn stats_round_trip_every_field() {
    let s = CacheStats {
        cached_blobs: 1,
        pinned_blobs: 2,
        accounted_bytes: 3,
        max_cache_bytes: 4,
        cache_hits: 5,
        cache_misses: 6,
        inflight_coalesced: 7,
        upstream_fetches: 8,
        upstream_bytes_fetched: 9,
        verify_failures: 10,
        lazy_verify_failures: 11,
        evictions: 12,
        evicted_bytes: 13,
        held_blobs: 14,
        held_bytes: 15,
        quota_denials: 18,
        tenant_budget_rejections: 20,
        active_tenants: 21,
        metadata_entries: 19,
        recovered_blobs: 16,
        recovered_units: 17,
        boot_cache_discarded: true,
    };
    assert_eq!(decode_stats(&encode_stats(&s)).unwrap(), s);
}

#[test]
fn admin_peer_expectations_and_working_set_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(rvisor_blob::MemoryStore::new());
    let daemon = PagerDaemon::new(PagerConfig::new(dir.path()), store).unwrap();
    let shared = &daemon.shared;
    let job = JobId {
        shard: 1,
        sequence: 2,
    };

    assert_eq!(
        dispatch_admin_line("REGISTER 1 2 3 4 - uid=5 pid=6", shared),
        "OK"
    );
    let reg = shared.lookup_sandbox(job).unwrap();
    assert_eq!(
        (reg.expected_peer_uid, reg.expected_peer_pid),
        (Some(5), Some(6))
    );
    assert!(dispatch_admin_line("REGISTER 1 2 3 4 - gid=5", shared).starts_with("ERR"));
    assert!(dispatch_admin_line("REGISTER 1 2 3 4 - uid=x", shared).starts_with("ERR"));

    assert!(dispatch_admin_line("SAVE 1 2", shared).starts_with("ERR"));
    assert_eq!(dispatch_admin_line("RECORD 1 2", shared), "OK");
    let blob = rvisor_blob::hash_data(b"blob");
    shared.record_fault_if_active(job, blob, 0, 4096);
    shared.record_fault_if_active(job, blob, 0, 4096);
    shared.record_fault_if_active(job, blob, 262_144, 4096);
    let saved = dispatch_admin_line("SAVE 1 2", shared);
    let (id, n) = saved.strip_prefix("OK ").unwrap().split_once(' ').unwrap();
    assert_eq!(n, "2");
    let ws = WorkingSetList::load_from(
        shared.cache.store().as_ref(),
        &parse_blob_id_hex(id).unwrap(),
    )
    .unwrap();
    assert_eq!(ws.entries.len(), 2);
    assert_eq!(ws.entries[1].offset, 262_144);
    assert_eq!(
        dispatch_admin_line(&format!("PREFETCH {id}"), shared),
        "OK 2"
    );
    assert!(dispatch_admin_line("PREFETCH 00", shared).starts_with("ERR"));
    assert_eq!(dispatch_admin_line("READY", shared), "OK");
    assert_eq!(dispatch_admin_line("READY", shared), "OK");
    assert!(dispatch_admin_line("READY extra", shared).starts_with("ERR"));
    daemon.shutdown();
}

#[test]
fn cli_rejects_s3_secret_argv_flags_and_supports_flag_equals_syntax() {
    let dir = tempfile::tempdir().unwrap();

    let err_ak = run_pager_main(&[
        format!("--cache-dir={}", dir.path().display()),
        "--s3-access-key".into(),
        "ak".into(),
    ])
    .unwrap_err();
    assert!(err_ak.to_string().contains("unknown CLI argument"));

    let err_sk = run_pager_main(&[
        format!("--cache-dir={}", dir.path().display()),
        "--s3-secret-key=sk".into(),
    ])
    .unwrap_err();
    assert!(err_sk.to_string().contains("unknown CLI argument"));

    let err_bool = run_pager_main(&[
        format!("--cache-dir={}", dir.path().display()),
        "--sparse-accounting=true".into(),
    ])
    .unwrap_err();
    assert!(err_bool.to_string().contains("does not take a value"));

    let err_orphan_creds = run_pager_main(&[
        format!("--cache-dir={}", dir.path().display()),
        "--s3-credentials-file=/nonexistent/creds".into(),
    ])
    .unwrap_err();
    assert!(
        err_orphan_creds
            .to_string()
            .contains("--s3-credentials-file requires --s3-endpoint and --s3-bucket")
    );

    // --flag=value works end-to-end with short --exit-after-ms.
    run_pager_main(&[
        format!("--cache-dir={}", dir.path().display()),
        "--max-cache-bytes=16777216".into(),
        "--exit-after-ms=1".into(),
    ])
    .expect("pager --flag=value run");
}

#[test]
fn parse_s3_credentials_file_formats_and_errors() {
    let p = Path::new("/tmp/s3.creds");
    let (ak, sk) = parse_s3_credentials_file(
        "# comment\n\nAWS_ACCESS_KEY_ID = my-ak \nAWS_SECRET_ACCESS_KEY=my-sk\n",
        p,
    )
    .unwrap();
    assert_eq!(ak, "my-ak");
    assert_eq!(sk, "my-sk");

    let (ak2, sk2) =
        parse_s3_credentials_file("access_key_id=ak2\nsecret_access_key=sk2\n", p).unwrap();
    assert_eq!(ak2, "ak2");
    assert_eq!(sk2, "sk2");

    assert!(parse_s3_credentials_file("AWS_ACCESS_KEY_ID=only-ak\n", p).is_err());
    assert!(
        parse_s3_credentials_file("AWS_ACCESS_KEY_ID=\nAWS_SECRET_ACCESS_KEY=sk\n", p).is_err()
    );
    assert!(
        parse_s3_credentials_file("AWS_ACCESS_KEY_ID=ak\nAWS_SECRET_ACCESS_KEY=\n", p).is_err()
    );
    assert!(parse_s3_credentials_file("BAD_LINE_NO_EQUALS\n", p).is_err());
    assert!(parse_s3_credentials_file("UNKNOWN_KEY=1\n", p).is_err());
}
