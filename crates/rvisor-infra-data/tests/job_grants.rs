#![forbid(unsafe_code)]

//! A worker acting for a job is held to the job's signed grant (#1606): `GrantPresent`, the grant
//! handle on each request, and the check of every operation against the grant's entries.

#[path = "support/pause_on_wal_cmd.rs"]
mod pause_on_wal_cmd;
use pause_on_wal_cmd::PauseOnWalCmdLog;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinWriter, BoundAddress, Consistency, CreateOrOpenReq, DEFAULT_DATA_CLIENT_ROLES,
    DEFAULT_DATA_SVID_SHARD, DataClient, DataError, DataLog, DataServer, DataServerHandle,
    DataService, DataServiceConfig, DurabilityMode, FLAG_DURABLE, FLAG_GRANT, GrantRefusals,
    JobFence, JobId, LocalWalDataLog, LockMode, ObjectKind, Opcode, SystemClock,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, DataGrantIssuer,
    DataGrantKeyPair, DataGrantVerifier, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
};
use rvisor_protocol::{
    Attempt, DATA_GRANT_OP_DELETE, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DataGrant,
    DataGrantEntry, PlacementEpoch,
};

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-west";
const AUDIENCE: &str = "rvisor.test/data";
const NS: &str = "tenant-a";
const HOUR_MS: u64 = 3_600_000;
/// The worker [`Node::worker`] connects as and [`Node::grant`] names as the holder.
const WORKER: &str = "i-0abc";

fn worker_uri(region: &str, id: &str) -> String {
    SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(region, id))
        .unwrap()
        .to_spiffe_uri()
}

fn server_cfg(authority: &TwoLoopAuthority, region: &str) -> Arc<ServerConfig> {
    let role = SvidRole::log(region, DEFAULT_DATA_SVID_SHARD, "node-grants");
    let svid = SvidId::from_role(TRUST_DOMAIN, &role).unwrap();
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    build_mtls_server_config(
        Arc::new(RotatingSvidStore::new(&leaf).unwrap()),
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, DEFAULT_DATA_CLIENT_ROLES),
    )
    .unwrap()
}

fn client_cfg(authority: &TwoLoopAuthority, role: &SvidRole) -> Arc<ClientConfig> {
    let svid = SvidId::from_role(TRUST_DOMAIN, role).unwrap();
    let leaf = authority
        .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&leaf).unwrap()),
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
    )
    .unwrap()
}

/// A data node on loopback mTLS that checks grants signed by `issuer`, with a clock the test moves.
struct Node {
    authority: TwoLoopAuthority,
    issuer: DataGrantIssuer,
    clock: Arc<SystemClock>,
    svc: Arc<DataService>,
    addr: SocketAddr,
    peer_frames: Arc<AtomicU64>,
    _handle: DataServerHandle,
}

impl Node {
    fn start() -> Self {
        Self::start_on(LocalWalDataLog::in_memory())
    }

    fn start_on(log: LocalWalDataLog) -> Self {
        Self::start_in_arc(
            DataServiceConfig {
                region_name: REGION.into(),
                ..DataServiceConfig::default()
            },
            Arc::new(log),
        )
    }

    fn start_arc(log: Arc<dyn DataLog>) -> Self {
        Self::start_in_arc(
            DataServiceConfig {
                region_name: REGION.into(),
                ..DataServiceConfig::default()
            },
            log,
        )
    }

    fn start_in(config: DataServiceConfig, log: LocalWalDataLog) -> Self {
        Self::start_in_arc(config, Arc::new(log))
    }

    fn start_in_arc(config: DataServiceConfig, log: Arc<dyn DataLog>) -> Self {
        let authority = TwoLoopAuthority::new(
            TRUST_DOMAIN,
            now_unix_secs(),
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .unwrap();
        let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(7).unwrap());
        let clock = Arc::new(SystemClock::new());
        let svc = Arc::new(
            DataService::open(
                config,
                log,
                Arc::new(MemoryStore::new()),
                Arc::clone(&clock) as _,
            )
            .unwrap(),
        );
        assert!(svc.require_grants(
            DataGrantVerifier::new([issuer.active_public_key()]),
            AUDIENCE
        ));
        let peer_frames = Arc::new(AtomicU64::new(0));
        let handle = DataServer::bind_tcp_tls(
            "127.0.0.1:0",
            Arc::clone(&svc),
            server_cfg(&authority, &svc.config().region_name),
        )
        .unwrap()
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .with_peer_operation_counter(Arc::clone(&peer_frames))
        .spawn();
        let addr = match handle.bound_addr() {
            BoundAddress::Tcp(addr) => *addr,
            #[cfg(unix)]
            BoundAddress::Unix(path) => panic!("expected TCP, got {}", path.display()),
        };
        Self {
            authority,
            issuer,
            clock,
            svc,
            addr,
            peer_frames,
            _handle: handle,
        }
    }

    fn connect(&self, role: &SvidRole) -> DataClient {
        let client =
            DataClient::connect_tcp_tls_default_name(self.addr, client_cfg(&self.authority, role))
                .unwrap();
        let timeout = Some(std::time::Duration::from_secs(10));
        client.set_timeouts(timeout, timeout).unwrap();
        client
    }

    fn api(&self) -> DataClient {
        self.connect(&SvidRole::api(REGION, "api-1"))
    }

    fn worker(&self) -> DataClient {
        self.connect(&SvidRole::worker(REGION, WORKER))
    }

    /// A grant for job `(0, 5)` at incarnation 1, epoch 1, in [`NS`], good for an hour.
    fn grant(&self, entries: &[(u64, ObjectKind, u8)]) -> DataGrant {
        let mut entries: Vec<_> = entries
            .iter()
            .map(|&(id, kind, ops)| DataGrantEntry::new(id, kind as u8, ops))
            .collect();
        entries.sort_by_key(|e| (e.object_id, e.kind));
        DataGrant {
            kid: 7,
            job_id: JobId::new(0, 5),
            incarnation: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            worker_id: 9,
            not_after_unix_ms: unix_ms() + HOUR_MS,
            ephemeral_kinds: 0,
            audience: AUDIENCE.into(),
            namespace: NS.into(),
            holder: worker_uri(REGION, WORKER),
            entries,
        }
    }

    fn stop(self) {
        self._handle.shutdown();
    }

    /// Returns once the request sent as `stream` has been admitted and has registered to wait,
    /// and has had time to reach its wait.
    fn wait_until_waiting(&self, stream: u64) {
        let until = Instant::now() + Duration::from_secs(10);
        while self.svc.inflight_streams_with_id(stream) == 0 {
            assert!(Instant::now() < until, "stream {stream} never waited");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    /// A worker connection that sends everything under `grant`.
    fn job(&self, grant: &DataGrant) -> DataClient {
        let mut worker = self.worker();
        let handle = worker
            .present_grant(&self.issuer.issue(grant).unwrap())
            .expect("present grant");
        worker.act_under_grant(Some(handle));
        worker
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn named(api: &mut DataClient, kind: ObjectKind, namespace: &str, name: &str) -> u64 {
    api.create_or_open(&CreateOrOpenReq::named(kind, namespace, name))
        .unwrap()
        .object_id
}

fn is_unauthorized(err: &DataError) -> bool {
    matches!(err, DataError::Unauthorized(_))
}

fn is_not_found(err: &DataError) -> bool {
    matches!(err, DataError::NotFound(_))
}

#[test]
fn grant_forwards_authorized_operations_across_regions_with_home_ids() {
    const HOME: &str = "us-east";
    let home = Node::start_in(
        DataServiceConfig {
            region_name: HOME.into(),
            ..DataServiceConfig::default()
        },
        LocalWalDataLog::in_memory(),
    );
    let shared_pub = home.issuer.active_public_key();
    let proxy_authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now_unix_secs(),
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let proxy_clock = Arc::new(SystemClock::new());
    let proxy_svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: REGION.into(),
                region_id: 2,
                remote_regions: [(HOME.into(), home.addr.to_string())].into(),
                peer_tls_config: Some(client_cfg(
                    &home.authority,
                    &SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "proxy"),
                )),
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::clone(&proxy_clock) as _,
        )
        .unwrap(),
    );
    assert!(proxy_svc.require_grants(DataGrantVerifier::new([shared_pub]), AUDIENCE));
    let proxy_handle = DataServer::bind_tcp_tls(
        "127.0.0.1:0",
        Arc::clone(&proxy_svc),
        server_cfg(&proxy_authority, REGION),
    )
    .unwrap()
    .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
    .spawn();
    let proxy_addr = match proxy_handle.bound_addr() {
        BoundAddress::Tcp(addr) => *addr,
        #[cfg(unix)]
        BoundAddress::Unix(path) => panic!("expected TCP, got {}", path.display()),
    };
    let proxy_connect = |role: &SvidRole| {
        let client = DataClient::connect_tcp_tls_default_name(
            proxy_addr,
            client_cfg(&proxy_authority, role),
        )
        .unwrap();
        let timeout = Some(Duration::from_secs(10));
        client.set_timeouts(timeout, timeout).unwrap();
        client
    };

    let mut direct = home.api();
    let mut api = proxy_connect(&SvidRole::api(REGION, "api-1"));
    let mut global = |kind, name| {
        let mut req = CreateOrOpenReq::named(kind, NS, name);
        req.consistency = Consistency::Global;
        req.home_region = HOME.into();
        let proxy_id = api.create_or_open(&req).unwrap().object_id;
        let home_id = direct.open_object(NS, name, Some(kind)).unwrap().object_id;
        (proxy_id, home_id)
    };
    let (counter, home_counter) = global(ObjectKind::Counter, "counter");
    let (queue, home_queue) = global(ObjectKind::Queue, "queue");
    let (dict, home_dict) = global(ObjectKind::Dict, "dict");
    direct.counter_add(home_counter, 11, false).unwrap();
    direct
        .queue_put_batch(home_queue, &[b"item"], false)
        .unwrap();

    // A grant naming proxy alias IDs (instead of authoritative home IDs) is refused with NotFound.
    let alias_grant = home.grant(&[(counter, ObjectKind::Counter, DATA_GRANT_OP_READ)]);
    let mut alias_job = proxy_connect(&SvidRole::worker(REGION, WORKER));
    let h = alias_job
        .present_grant(&home.issuer.issue(&alias_grant).unwrap())
        .unwrap();
    alias_job.act_under_grant(Some(h));
    assert!(is_not_found(
        &alias_job.counter_get(counter, false).unwrap_err()
    ));

    // A grant naming authoritative home IDs forwards through the proxy with home verification.
    let mut grant = home.grant(&[
        (
            home_counter,
            ObjectKind::Counter,
            DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE | DATA_GRANT_OP_DELETE,
        ),
        (home_queue, ObjectKind::Queue, DATA_GRANT_OP_READ),
        (home_dict, ObjectKind::Dict, DATA_GRANT_OP_WRITE),
    ]);
    grant.job_id = JobId::new(0, 6);
    let mut job = proxy_connect(&SvidRole::worker(REGION, WORKER));
    let h = job
        .present_grant(&home.issuer.issue(&grant).unwrap())
        .unwrap();
    job.act_under_grant(Some(h));

    let after_setup = home.peer_frames.load(Ordering::Relaxed);
    assert_eq!(after_setup, 3);
    assert_eq!(job.counter_get(counter, false).unwrap(), 11);
    assert_eq!(job.counter_add(counter, 7, false).unwrap(), 18);
    assert_eq!(direct.counter_get(home_counter, false).unwrap(), 18);
    let taken = job.queue_get(queue, "consumer", 1, 0, 0, true).unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].payload, b"item");
    assert_eq!(direct.queue_stats(home_queue).unwrap().queued, 0);
    assert_eq!(job.dict_put(dict, &[(b"k", b"v")], false).unwrap().1, 1);
    assert!(job.delete_object(counter).unwrap());
    // 1 GrantPresentForwarded + 5 forwarded ops (cached handle reused on the pooled connection).
    assert_eq!(home.peer_frames.load(Ordering::Relaxed), after_setup + 6);
    assert!(is_not_found(
        &direct.counter_get(home_counter, false).unwrap_err()
    ));
    proxy_handle.shutdown();
}

/// The case #1606 asks for: two objects of one kind in one namespace, read granted on one.
#[test]
fn read_on_one_dict_reaches_neither_its_sibling_nor_a_write_nor_another_primitive() {
    let node = Node::start();
    let mut api = node.api();
    let granted = named(&mut api, ObjectKind::Dict, NS, "granted");
    let sibling = named(&mut api, ObjectKind::Dict, NS, "sibling");
    api.dict_put(granted, &[(b"k", b"v")], false).unwrap();
    api.dict_put(sibling, &[(b"k", b"v")], false).unwrap();

    let mut job = node.job(&node.grant(&[(granted, ObjectKind::Dict, DATA_GRANT_OP_READ)]));

    let got = job.dict_get(granted, &[b"k"], false).expect("granted read");
    assert_eq!(got[0].as_ref().unwrap().value, b"v");
    assert_eq!(job.dict_len(granted, false).unwrap(), 1);

    // The sibling answers as an id that does not exist.
    let err = job.dict_get(sibling, &[b"k"], false).unwrap_err();
    assert!(is_not_found(&err), "{err:?}");
    assert_eq!(
        err.to_string(),
        job.dict_get(u64::MAX - 1, &[b"k"], false)
            .unwrap_err()
            .to_string()
            .replace(&(u64::MAX - 1).to_string(), &sibling.to_string())
    );

    // A write to the granted object lacks the bit.
    let err = job.dict_put(granted, &[(b"k", b"w")], false).unwrap_err();
    assert!(is_unauthorized(&err), "{err:?}");
    assert_eq!(
        api.dict_get(granted, &[b"k"], false).unwrap()[0]
            .as_ref()
            .unwrap()
            .value,
        b"v"
    );

    // Another primitive called with the granted id is refused.
    assert!(job.counter_get(granted, false).is_err());
    assert!(job.queue_stats(granted).is_err());
}

#[test]
fn a_grant_stops_at_its_expiry_without_being_presented_again() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    let mut job = node.job(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)]));
    assert_eq!(job.dict_len(dict, false).unwrap(), 0);

    node.clock.advance_ms((HOUR_MS + 5_000) as i64);
    let err = job.dict_len(dict, false).unwrap_err();
    assert!(
        is_unauthorized(&err) && err.to_string().contains("expired"),
        "{err:?}"
    );

    // Nor is a grant past its expiry accepted at presentation.
    let stale = node
        .issuer
        .issue(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)]))
        .unwrap();
    let err = node.worker().present_grant(&stale).unwrap_err();
    assert!(is_unauthorized(&err), "{err:?}");
}

#[test]
fn a_job_opens_by_name_only_what_its_grant_names_and_creates_nothing() {
    let node = Node::start();
    let mut api = node.api();
    let granted = named(&mut api, ObjectKind::Queue, NS, "inbox");
    named(&mut api, ObjectKind::Queue, NS, "other");
    let mut job = node.job(&node.grant(&[(granted, ObjectKind::Queue, DATA_GRANT_OP_WRITE)]));

    for opened in [
        job.create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, NS, "inbox")),
        job.open_object(NS, "inbox", Some(ObjectKind::Queue)),
    ] {
        let opened = opened.expect("open the granted queue");
        assert_eq!((opened.object_id, opened.created), (granted, false));
    }
    for name in ["other", "absent"] {
        let err = job
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Queue, NS, name))
            .unwrap_err();
        assert!(is_not_found(&err), "{name}: {err:?}");
        let err = job.open_object(NS, name, None).unwrap_err();
        assert!(is_not_found(&err), "{name}: {err:?}");
    }
    assert!(is_not_found(
        &api.open_object(NS, "absent", None).unwrap_err()
    ));

    let err = job
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, NS, 0))
        .unwrap_err();
    assert!(is_unauthorized(&err), "{err:?}");

    // A producer reads the backlog, and takes nothing.
    job.queue_put_batch(granted, &[b"m"], false).unwrap();
    assert_eq!(job.queue_stats(granted).unwrap().queued, 1);
    let err = job.queue_get(granted, "c", 1, 0, 1_000, false).unwrap_err();
    assert!(is_unauthorized(&err), "{err:?}");
}

#[test]
fn what_no_job_may_call_is_refused_under_any_grant() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    let all = DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE;
    let mut job = node.job(&node.grant(&[(dict, ObjectKind::Dict, all)]));

    assert!(is_unauthorized(&job.list_objects(NS, None).unwrap_err()));
    assert!(is_unauthorized(&job.open_session(60_000, "s").unwrap_err()));
    assert!(is_unauthorized(
        &job.session_open_fenced(60_000, JobId::new(0, 5), 1, 1)
            .unwrap_err()
    ));

    // Delete needs its own bit; without an entry the object looks absent and stays.
    assert!(is_unauthorized(&job.delete_object(dict).unwrap_err()));
    let other = named(&mut api, ObjectKind::Dict, NS, "other");
    assert!(!job.delete_object(other).unwrap());
    assert_eq!(api.dict_len(other, false).unwrap(), 0);

    let mut deleter = node.job(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_DELETE)]));
    assert!(deleter.delete_object(dict).unwrap());
    assert!(is_not_found(&api.dict_len(dict, false).unwrap_err()));
}

#[test]
fn a_worker_without_a_grant_reaches_no_object_and_only_a_worker_presents_one() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    let signed = node
        .issuer
        .issue(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)]))
        .unwrap();

    let mut worker = node.worker();
    worker.ping(1).expect("ping needs no grant");
    assert!(is_unauthorized(&worker.dict_len(dict, false).unwrap_err()));
    assert!(is_unauthorized(
        &worker
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, NS, "new"))
            .unwrap_err()
    ));

    // A handle the connection was never given.
    worker.act_under_grant(Some(3));
    assert!(is_unauthorized(&worker.dict_len(dict, false).unwrap_err()));
    worker.act_under_grant(None);

    // Handles belong to the connection that presented the grant.
    let handle = worker.present_grant(&signed).unwrap();
    let mut second = node.worker();
    second.act_under_grant(Some(handle));
    assert!(is_unauthorized(&second.dict_len(dict, false).unwrap_err()));

    assert!(is_unauthorized(&api.present_grant(&signed).unwrap_err()));
    assert_eq!(api.dict_len(dict, false).unwrap(), 0);
}

#[test]
fn a_grant_is_refused_at_presentation_for_its_signature_audience_namespace_or_age() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    let entries = [(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)];
    let mut worker = node.worker();

    let mut tampered = node.issuer.issue(&node.grant(&entries)).unwrap();
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    assert!(is_unauthorized(
        &worker.present_grant(&tampered).unwrap_err()
    ));

    let other_signer = DataGrantIssuer::new(DataGrantKeyPair::generate(8).unwrap());
    let mut unknown_kid = node.grant(&entries);
    unknown_kid.kid = 8;
    let signed = other_signer.issue(&unknown_kid).unwrap();
    assert!(is_unauthorized(&worker.present_grant(&signed).unwrap_err()));

    let mut elsewhere = node.grant(&entries);
    elsewhere.audience = "rvisor.test/other".into();
    let signed = node.issuer.issue(&elsewhere).unwrap();
    assert!(is_unauthorized(&worker.present_grant(&signed).unwrap_err()));

    let mut reserved = node.grant(&entries);
    reserved.namespace = "rvisor.control".into();
    let signed = node.issuer.issue(&reserved).unwrap();
    assert!(is_unauthorized(&worker.present_grant(&signed).unwrap_err()));

    let err = worker.present_grant(b"not a grant").unwrap_err();
    assert!(matches!(err, DataError::InvalidArgument(_)), "{err:?}");

    // A grant in another namespace names the id and still does not reach the object.
    let mut wrong_ns = node.grant(&entries);
    wrong_ns.namespace = "tenant-b".into();
    let mut job = node.job(&wrong_ns);
    assert!(is_not_found(&job.dict_len(dict, false).unwrap_err()));
}

/// The grant names its holder's whole identity (#2116): another worker that has the bytes gets
/// no handle from them and moves nothing, however current the grant is.
#[test]
fn a_grant_is_of_no_use_to_a_worker_other_than_its_holder() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    api.dict_put(dict, &[(b"k", b"v")], false).unwrap();
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)];

    let first = node.grant(&read);
    assert_eq!(first.holder, worker_uri(REGION, WORKER));
    let mut holder = node.job(&first);
    let fence = node.svc.highest_fence(first.job_id);

    // The job's next placement is the same worker's; the bytes reach two others first.
    let mut next = node.grant(&read);
    next.epoch = PlacementEpoch(2);
    let signed = node.issuer.issue(&next).unwrap();
    for (region, id) in [(REGION, "i-0abcd"), ("eu-west", WORKER)] {
        let mut other = node.connect(&SvidRole::worker(region, id));
        let err = other.present_grant(&signed).unwrap_err();
        assert!(is_unauthorized(&err), "{region}/{id}: {err:?}");
        let text = err.to_string();
        assert!(
            text.contains(&next.holder) && text.contains(&worker_uri(region, id)),
            "{text}"
        );
        other.act_under_grant(Some(0));
        assert!(is_unauthorized(
            &other.dict_get(dict, &[b"k"], false).unwrap_err()
        ));
    }
    // Refused ahead of the fence: the placement that holds a handle keeps it.
    assert_eq!(node.svc.highest_fence(first.job_id), fence);
    holder.dict_get(dict, &[b"k"], false).unwrap();
    assert_eq!(node.svc.grant_refusals(), GrantRefusals::default());

    let handle = holder.present_grant(&signed).unwrap();
    holder.act_under_grant(Some(handle));
    holder.dict_get(dict, &[b"k"], false).unwrap();
}

/// The whole identity is compared, trust domain included: a grant for the same region and
/// instance under another domain is not this worker's.
#[test]
fn a_grant_for_the_same_worker_name_in_another_trust_domain_is_refused() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    api.dict_put(dict, &[(b"k", b"v")], false).unwrap();
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)];

    let first = node.grant(&read);
    let mut worker = node.job(&first);
    let fence = node.svc.highest_fence(first.job_id);

    let mut foreign = node.grant(&read);
    foreign.epoch = PlacementEpoch(2);
    foreign.holder = first.holder.replace(TRUST_DOMAIN, "rvisor.other");
    assert_ne!(foreign.holder, first.holder);
    let err = worker
        .present_grant(&node.issuer.issue(&foreign).unwrap())
        .unwrap_err();
    assert!(is_unauthorized(&err), "{err:?}");

    assert_eq!(node.svc.highest_fence(first.job_id), fence);
    assert_eq!(node.svc.grant_refusals(), GrantRefusals::default());
    worker.dict_get(dict, &[b"k"], false).unwrap();
}

/// The holder is an identity and not a certificate: the same grant is presented again from a
/// connection made with the worker's next certificate.
#[test]
fn the_holder_presents_its_grant_again_after_its_certificate_rotates() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    api.dict_put(dict, &[(b"k", b"v")], false).unwrap();
    let signed = node
        .issuer
        .issue(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)]))
        .unwrap();

    let svid = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, WORKER)).unwrap();
    let issue = || {
        node.authority
            .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
            .unwrap()
    };
    let (before, after) = (issue(), issue());
    assert_ne!(before.cert_chain_der[0], after.cert_chain_der[0]);
    assert_ne!(before.private_key_pkcs8_der, after.private_key_pkcs8_der);

    // A client configuration per certificate, so the second connection resumes nothing of the
    // first and the node sees the new certificate.
    let present = |leaf| {
        let cfg = build_mtls_client_config(
            Arc::new(RotatingSvidStore::new(leaf).unwrap()),
            node.authority.trust_bundle_store(),
            PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
        )
        .unwrap();
        let mut worker = DataClient::connect_tcp_tls_default_name(node.addr, cfg).unwrap();
        let handle = worker.present_grant(&signed).expect("present grant");
        worker.act_under_grant(Some(handle));
        worker
    };

    let mut old_conn = present(&before);
    old_conn.dict_get(dict, &[b"k"], false).unwrap();
    let mut new_conn = present(&after);
    new_conn.dict_get(dict, &[b"k"], false).unwrap();
    // The connection made before the rotation keeps its handle.
    old_conn.dict_get(dict, &[b"k"], false).unwrap();
    assert_eq!(node.svc.grant_refusals(), GrantRefusals::default());
}

#[test]
fn a_newer_grant_for_a_job_takes_the_handle_and_an_older_one_is_refused() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)];
    let write = [(
        dict,
        ObjectKind::Dict,
        DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE,
    )];

    let mut worker = node.worker();
    let first = node.grant(&read);
    let handle = worker
        .present_grant(&node.issuer.issue(&first).unwrap())
        .unwrap();
    worker.act_under_grant(Some(handle));
    assert!(is_unauthorized(
        &worker.dict_put(dict, &[(b"k", b"v")], false).unwrap_err()
    ));

    let mut next = node.grant(&write);
    next.epoch = PlacementEpoch(2);
    let again = worker
        .present_grant(&node.issuer.issue(&next).unwrap())
        .unwrap();
    assert_eq!(again, handle);
    worker.dict_put(dict, &[(b"k", b"v")], false).unwrap();

    let err = worker
        .present_grant(&node.issuer.issue(&first).unwrap())
        .unwrap_err();
    assert!(matches!(err, DataError::FencingTokenStale(_)), "{err:?}");
    worker.dict_put(dict, &[(b"k", b"w")], false).unwrap();
}

fn is_fenced(err: &DataError) -> bool {
    matches!(err, DataError::FencingTokenStale(_))
}

/// The superseded placement: its handle is on another connection and its grant has not expired.
#[test]
fn a_newer_placements_grant_stops_the_older_handle_on_another_connection() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    api.dict_put(dict, &[(b"k", b"v")], false).unwrap();
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)];

    let older = node.grant(&read);
    let mut old_worker = node.job(&older);
    old_worker.dict_get(dict, &[b"k"], false).unwrap();
    assert_eq!(node.svc.grant_refusals(), GrantRefusals::default());

    let mut newer = node.grant(&read);
    newer.epoch = PlacementEpoch(2);
    let mut new_worker = node.job(&newer);

    let before = api.dict_get(dict, &[b"k"], false).unwrap();
    let err = old_worker.dict_get(dict, &[b"k"], false).unwrap_err();
    assert!(is_fenced(&err), "{err:?}");
    let hello = old_worker.hello("old placement").unwrap();
    assert_eq!(hello, api.hello("observer").unwrap());
    assert_eq!(old_worker.ping(123).unwrap().0, 123);
    assert!(is_fenced(&old_worker.cancel_stream(17).unwrap_err()));
    assert_eq!(api.dict_get(dict, &[b"k"], false).unwrap(), before);
    let mut cancel = 123u64.to_le_bytes().to_vec();
    cancel.extend_from_slice(&0u32.to_le_bytes()); // first handle on old_worker's connection
    old_worker
        .send_pipelined(
            Opcode::Ping,
            FLAG_GRANT | rvisor_infra_data::FLAG_CANCEL,
            &cancel,
        )
        .unwrap();
    old_worker.flush().unwrap();
    assert!(is_fenced(&old_worker.recv_raw().unwrap_err()));
    // Nor does it get a handle again, on this connection or a new one.
    let signed = node.issuer.issue(&older).unwrap();
    assert!(is_fenced(&old_worker.present_grant(&signed).unwrap_err()));
    assert!(is_fenced(
        &node.worker().present_grant(&signed).unwrap_err()
    ));
    assert_eq!(
        node.svc.grant_refusals(),
        GrantRefusals {
            expired: 0,
            fenced: 5
        }
    );

    new_worker.dict_get(dict, &[b"k"], false).unwrap();
    // The same placement on a second connection raises nothing and is not fenced.
    node.job(&newer).dict_get(dict, &[b"k"], false).unwrap();
    new_worker.dict_get(dict, &[b"k"], false).unwrap();
    // Another job's fence is its own.
    let mut other = node.grant(&read);
    other.job_id = JobId::new(0, 6);
    node.job(&other).dict_get(dict, &[b"k"], false).unwrap();
    new_worker.dict_get(dict, &[b"k"], false).unwrap();
    assert_eq!(node.svc.grant_refusals().fenced, 5);
}

#[test]
fn a_later_incarnation_fences_every_epoch_of_the_one_before() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)];

    let mut before = node.grant(&read);
    before.epoch = PlacementEpoch(9);
    let mut old_worker = node.job(&before);

    let mut resumed = node.grant(&read);
    resumed.incarnation = 2;
    resumed.epoch = PlacementEpoch(1);
    let mut new_worker = node.job(&resumed);

    assert!(is_fenced(&old_worker.dict_len(dict, false).unwrap_err()));
    new_worker.dict_len(dict, false).unwrap();
    assert_eq!(
        node.svc.highest_fence(JobId::new(0, 5)),
        Some(JobFence {
            incarnation: 2,
            epoch: 1
        })
    );
}

/// A grant fences what a fenced session of the same job does: the older placement's session
/// goes, with what it owned.
#[test]
fn presenting_a_newer_grant_revokes_the_older_placements_session() {
    let node = Node::start();
    let mut api = node.api();
    let (session, _) = api
        .session_open_fenced(60_000, JobId::new(0, 5), 1, 1)
        .unwrap();
    api.heartbeat_session(session, 60_000).unwrap();
    let owned = api
        .create_or_open(&CreateOrOpenReq::ephemeral(ObjectKind::Dict, NS, session))
        .unwrap()
        .object_id;
    api.dict_len(owned, false).unwrap();

    let mut newer = node.grant(&[]);
    newer.epoch = PlacementEpoch(2);
    let _job = node.job(&newer);

    let err = api.heartbeat_session(session, 60_000).unwrap_err();
    assert!(is_fenced(&err), "{err:?}");
    assert!(is_not_found(&api.dict_len(owned, false).unwrap_err()));
    // And a session cannot bring the older placement back.
    let err = api
        .session_open_fenced(60_000, JobId::new(0, 5), 1, 1)
        .unwrap_err();
    assert!(is_fenced(&err), "{err:?}");
}

#[test]
fn a_request_refused_for_an_expired_grant_is_counted() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    let mut job = node.job(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)]));
    job.dict_len(dict, false).unwrap();
    node.clock.advance_ms((HOUR_MS + 60_000) as i64);
    assert!(is_unauthorized(&job.dict_len(dict, false).unwrap_err()));
    assert!(is_unauthorized(&job.dict_len(dict, false).unwrap_err()));
    assert_eq!(
        node.svc.grant_refusals(),
        GrantRefusals {
            expired: 2,
            fenced: 0
        }
    );
}

/// The raise is in the log, so the superseded placement stays out after the node restarts.
#[test]
fn the_fence_a_grant_raised_is_there_after_a_restart() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-data-grants-")
        .tempdir()
        .expect("create temp dir");
    let open =
        || LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit).unwrap();
    {
        let node = Node::start_on(open());
        let mut newer = node.grant(&[]);
        newer.epoch = PlacementEpoch(2);
        let _job = node.job(&newer);
        node.stop();
    }

    let node = Node::start_on(open());
    assert_eq!(
        node.svc.highest_fence(JobId::new(0, 5)),
        Some(JobFence {
            incarnation: 1,
            epoch: 2
        })
    );
    let older = node.issuer.issue(&node.grant(&[])).unwrap();
    assert!(is_fenced(&node.worker().present_grant(&older).unwrap_err()));
    let mut current = node.grant(&[]);
    current.epoch = PlacementEpoch(2);
    node.job(&current).ping(1).unwrap();
}

/// Durable frames sent in one write are not batched across grants: each runs under the handle
/// it carries, so one job's frame between two of another's is checked against its own grant.
#[test]
fn pipelined_durable_frames_each_run_under_their_own_grant() {
    let node = Node::start();
    let mut api = node.api();
    let ring_a = named(&mut api, ObjectKind::Ring, NS, "a");
    let ring_b = named(&mut api, ObjectKind::Ring, NS, "b");
    let mut worker = node.worker();
    let grant_a = node.grant(&[(ring_a, ObjectKind::Ring, DATA_GRANT_OP_WRITE)]);
    let mut grant_b = node.grant(&[(ring_b, ObjectKind::Ring, DATA_GRANT_OP_WRITE)]);
    grant_b.job_id = JobId::new(0, 6);
    let h_a = worker
        .present_grant(&node.issuer.issue(&grant_a).unwrap())
        .unwrap();
    let h_b = worker
        .present_grant(&node.issuer.issue(&grant_b).unwrap())
        .unwrap();
    assert_ne!(h_a, h_b);

    for (item, handle) in [
        (&b"a1"[..], h_a),
        (&b"intruder"[..], h_b),
        (&b"a2"[..], h_a),
    ] {
        let mut frame = BinWriter::with_capacity(64);
        frame.write_u64(ring_a);
        frame.write_u32(1);
        frame.write_bytes(item);
        frame.write_u32(handle);
        worker
            .send_pipelined(
                Opcode::RingAppend,
                FLAG_DURABLE | FLAG_GRANT,
                frame.as_slice(),
            )
            .unwrap();
    }
    worker.flush().unwrap();
    let results: Vec<_> = (0..3).map(|_| worker.recv_raw().map(|_| ())).collect();
    assert!(results[0].is_ok() && results[2].is_ok(), "{results:?}");
    assert!(
        matches!(results[1], Err(DataError::NotFound(_))),
        "{results:?}"
    );
    let fetched = api.ring_fetch(ring_a, "", 0, 10, 1 << 20, 0).unwrap();
    assert_eq!(fetched.items.len(), 2);
}

/// A grant is newer by `(incarnation, epoch)` in that order, not by its epoch.
#[test]
fn a_later_incarnation_with_a_lower_epoch_takes_the_handle() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    let mut worker = node.worker();
    let mut held = node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)]);
    held.epoch = PlacementEpoch(2);
    let handle = worker
        .present_grant(&node.issuer.issue(&held).unwrap())
        .unwrap();

    let mut next = node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)]);
    next.incarnation = 2;
    next.epoch = PlacementEpoch(1);
    let again = worker
        .present_grant(&node.issuer.issue(&next).unwrap())
        .unwrap();
    assert_eq!(again, handle);

    let err = worker
        .present_grant(&node.issuer.issue(&held).unwrap())
        .unwrap_err();
    assert!(matches!(err, DataError::FencingTokenStale(_)), "{err:?}");
}

#[test]
fn a_futures_write_token_is_answered_only_with_bit_1() {
    let node = Node::start();
    let mut api = node.api();
    let fut = named(&mut api, ObjectKind::Future, NS, "f");
    let by_api = api.open_object(NS, "f", Some(ObjectKind::Future)).unwrap();
    assert!(by_api.read_token != 0 && by_api.write_token != 0);

    let mut reader = node.job(&node.grant(&[(fut, ObjectKind::Future, DATA_GRANT_OP_READ)]));
    let opened = reader
        .open_object(NS, "f", Some(ObjectKind::Future))
        .unwrap();
    assert_eq!(opened.read_token, by_api.read_token);
    assert_eq!(opened.write_token, 0);

    let mut writer = node.job(&node.grant(&[(fut, ObjectKind::Future, DATA_GRANT_OP_WRITE)]));
    let opened = writer
        .open_object(NS, "f", Some(ObjectKind::Future))
        .unwrap();
    assert_eq!(opened.write_token, by_api.write_token);
}

/// Open by name has its own comparison of the grant's namespace.
#[test]
fn open_by_name_is_refused_under_a_grant_for_another_namespace() {
    let node = Node::start();
    let mut api = node.api();
    let dict = named(&mut api, ObjectKind::Dict, NS, "d");
    let mut wrong_ns = node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_READ)]);
    wrong_ns.namespace = "tenant-b".into();
    let mut job = node.job(&wrong_ns);
    assert!(is_not_found(&job.open_object(NS, "d", None).unwrap_err()));
}

/// How a waiting request's grant ends while it waits.
#[derive(Clone, Copy, Debug)]
enum Ended {
    Expired,
    Superseded,
}

impl Ended {
    /// Ends `grant` on `node` and says how many requests it expects refused for which reason.
    fn end(self, node: &Node, grant: &DataGrant) -> GrantRefusals {
        match self {
            Self::Expired => {
                node.clock.advance_ms(120_000);
                GrantRefusals {
                    expired: 1,
                    fenced: 0,
                }
            }
            Self::Superseded => {
                let mut next = grant.clone();
                next.epoch = PlacementEpoch(grant.epoch.0 + 1);
                node.job(&next);
                GrantRefusals {
                    expired: 0,
                    fenced: 1,
                }
            }
        }
    }

    fn refuses(self, err: &DataError) -> bool {
        match self {
            Self::Expired => is_unauthorized(err),
            Self::Superseded => is_fenced(err),
        }
    }
}

/// A grant good for a minute, so the node's clock can pass it without passing a lock's TTL.
fn short_grant(node: &Node, entries: &[(u64, ObjectKind, u8)]) -> DataGrant {
    let mut grant = node.grant(entries);
    grant.not_after_unix_ms = unix_ms() + 60_000;
    grant
}

fn wait_under_grant(
    node: &Node,
    grant: &DataGrant,
    op: Opcode,
    durable: bool,
    mut frame: BinWriter,
) -> DataClient {
    let mut worker = node.worker();
    let handle = worker
        .present_grant(&node.issuer.issue(grant).unwrap())
        .unwrap();
    frame.write_u32(handle);
    let flags = FLAG_GRANT | if durable { FLAG_DURABLE } else { 0 };
    let stream = worker.send_pipelined(op, flags, frame.as_slice()).unwrap();
    worker.flush().unwrap();
    node.wait_until_waiting(stream);
    worker
}

fn queue_wait(queue: u64, auto_ack: bool, wait_ms: u32) -> BinWriter {
    let mut frame = BinWriter::with_capacity(64);
    frame.write_u64(queue);
    frame.write_str("job");
    frame.write_u32(1);
    frame.write_u32(wait_ms);
    frame.write_u64(HOUR_MS);
    frame.write_u8(u8::from(auto_ack));
    frame
}

fn lock_wait(lock: u64, wait_ms: u32) -> BinWriter {
    let mut frame = BinWriter::with_capacity(64);
    frame.write_u64(lock);
    frame.write_str("job");
    frame.write_u8(LockMode::Exclusive as u8);
    frame.write_u64(600_000);
    frame.write_u32(wait_ms);
    frame
}

fn assert_refused(node: &Node, worker: &mut DataClient, ended: Ended, refused: GrantRefusals) {
    let err = worker.recv_raw().unwrap_err();
    assert!(ended.refuses(&err), "{ended:?}: {err:?}");
    assert_eq!(node.svc.grant_refusals(), refused, "{ended:?}");
}

fn take_original(api: &mut DataClient, queue: u64) {
    let left = api
        .queue_get_with_durability(queue, "other", 1, 0, 0, true, true)
        .unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].payload, b"m");
    assert_eq!(left[0].attempts, 1);
}

/// A request that waited is held to its grant again before it is served: a lock is not granted
/// to a waiter whose grant expired, or whose placement was superseded, while it waited.
#[test]
fn a_lock_is_not_granted_to_a_waiter_whose_grant_ended_while_it_waited() {
    for ended in [Ended::Expired, Ended::Superseded] {
        let node = Node::start();
        let mut api = node.api();
        let lock = named(&mut api, ObjectKind::Lock, NS, "l");
        let held = api
            .lock_acquire(lock, "other", LockMode::Exclusive, 600_000, 0)
            .unwrap();
        let grant = short_grant(&node, &[(lock, ObjectKind::Lock, DATA_GRANT_OP_WRITE)]);
        let mut worker = wait_under_grant(
            &node,
            &grant,
            Opcode::LockAcquire,
            true,
            lock_wait(lock, 30_000),
        );

        let refused = ended.end(&node, &grant);
        // The request was admitted and is waiting, not turned away when it arrived.
        assert_eq!(
            node.svc.grant_refusals(),
            GrantRefusals::default(),
            "{ended:?}"
        );

        api.lock_release(lock, "other", held.fencing_token).unwrap();
        assert_refused(&node, &mut worker, ended, refused);
        // Nobody holds the lock for the waiter.
        api.lock_acquire(lock, "other", LockMode::Exclusive, 1_000, 0)
            .unwrap();
    }
}

/// The same for a durable `QueueGet` that removes what it returns: the message that arrives
/// after the grant ended stays in the queue.
#[test]
fn a_message_is_not_removed_for_a_waiter_whose_grant_ended_while_it_waited() {
    for ended in [Ended::Expired, Ended::Superseded] {
        let node = Node::start();
        let mut api = node.api();
        let queue = named(&mut api, ObjectKind::Queue, NS, "q");
        let grant = short_grant(&node, &[(queue, ObjectKind::Queue, DATA_GRANT_OP_READ)]);
        let mut worker = wait_under_grant(
            &node,
            &grant,
            Opcode::QueueGet,
            true,
            queue_wait(queue, true, 30_000),
        );

        let refused = ended.end(&node, &grant);
        assert_eq!(
            node.svc.grant_refusals(),
            GrantRefusals::default(),
            "{ended:?}"
        );

        api.queue_put_batch(queue, &[b"m"], true).unwrap();
        assert_refused(&node, &mut worker, ended, refused);
        take_original(&mut api, queue);
    }
}

#[test]
fn a_queue_get_blocked_by_a_wal_writer_leaves_the_message_when_its_grant_ends() {
    const WAL_CMD_QUEUE_PUT_V2: u8 = 25;
    for ended in [Ended::Expired, Ended::Superseded] {
        let log = Arc::new(PauseOnWalCmdLog::new());
        let node = Node::start_arc(log.clone());
        let mut api = node.api();
        let queue = named(&mut api, ObjectKind::Queue, NS, "q");
        let grant = short_grant(&node, &[(queue, ObjectKind::Queue, DATA_GRANT_OP_READ)]);
        // Settle the placement's first-touch handoff barrier before pausing the writer so the
        // QueueGet reaches handle_queue_get and registers its wait before blocking on durable_gate.
        node.job(&grant).queue_stats(queue).unwrap();
        let mut writer = node.api();
        log.arm(WAL_CMD_QUEUE_PUT_V2);
        let put = std::thread::spawn(move || writer.queue_put_batch(queue, &[b"m"], true));
        log.wait_until_paused(Duration::from_secs(8));
        let mut worker = wait_under_grant(
            &node,
            &grant,
            Opcode::QueueGet,
            true,
            queue_wait(queue, true, 30_000),
        );
        let refused = ended.end(&node, &grant);
        log.release();
        put.join().unwrap().unwrap();
        assert_refused(&node, &mut worker, ended, refused);
        take_original(&mut api, queue);
    }
}

#[test]
fn a_lock_acquire_blocked_by_a_wal_writer_leaves_the_lock_free_when_its_grant_ends() {
    const WAL_CMD_LOCK_RELEASE: u8 = 16;
    for ended in [Ended::Expired, Ended::Superseded] {
        let log = Arc::new(PauseOnWalCmdLog::new());
        let node = Node::start_arc(log.clone());
        let mut api = node.api();
        let lock = named(&mut api, ObjectKind::Lock, NS, "l");
        let held = api
            .lock_acquire(lock, "owner", LockMode::Exclusive, 600_000, 0)
            .unwrap();
        let grant = short_grant(&node, &[(lock, ObjectKind::Lock, DATA_GRANT_OP_WRITE)]);
        // Settle the placement's first-touch handoff barrier before pausing the writer so the
        // LockAcquire reaches handle_lock_acquire and registers its wait before blocking on
        // durable_gate.
        assert!(
            node.job(&grant)
                .lock_acquire(lock, "job", LockMode::Exclusive, 1_000, 0)
                .is_err()
        );
        let mut writer = node.api();
        log.arm(WAL_CMD_LOCK_RELEASE);
        let release =
            std::thread::spawn(move || writer.lock_release(lock, "owner", held.fencing_token));
        log.wait_until_paused(Duration::from_secs(8));
        let mut worker = wait_under_grant(
            &node,
            &grant,
            Opcode::LockAcquire,
            true,
            lock_wait(lock, 30_000),
        );
        let refused = ended.end(&node, &grant);
        log.release();
        release.join().unwrap().unwrap();
        assert_refused(&node, &mut worker, ended, refused);
        api.lock_acquire(lock, "other", LockMode::Exclusive, 1_000, 0)
            .unwrap();
    }
}

#[test]
fn a_first_touch_blocked_in_settle_before_is_refused_when_its_grant_ends() {
    const WAL_CMD_QUEUE_PUT_V2: u8 = 25;
    for ended in [Ended::Expired, Ended::Superseded] {
        let log = Arc::new(PauseOnWalCmdLog::new());
        let node = Node::start_arc(log.clone());
        let mut api = node.api();
        let queue = named(&mut api, ObjectKind::Queue, NS, "q");
        let grant = short_grant(&node, &[(queue, ObjectKind::Queue, DATA_GRANT_OP_READ)]);
        let mut writer = node.api();
        log.arm(WAL_CMD_QUEUE_PUT_V2);
        let put = std::thread::spawn(move || writer.queue_put_batch(queue, &[b"m"], true));
        log.wait_until_paused(Duration::from_secs(8));
        // Present the grant while the writer holds durable_gate, then send a first-touch read
        // (QueueStats) that blocks inside lookup_object::settle_before.
        let mut worker = node.worker();
        let handle = worker
            .present_grant(&node.issuer.issue(&grant).unwrap())
            .unwrap();
        let mut frame = BinWriter::with_capacity(16);
        frame.write_u64(queue);
        frame.write_u32(handle);
        worker
            .send_pipelined(Opcode::QueueStats, FLAG_GRANT, frame.as_slice())
            .unwrap();
        worker.flush().unwrap();
        // Give the server thread time to enter settle_before on durable_gate.
        std::thread::sleep(Duration::from_millis(100));
        let refused = ended.end(&node, &grant);
        log.release();
        put.join().unwrap().unwrap();
        assert_refused(&node, &mut worker, ended, refused);
        take_original(&mut api, queue);
    }
}

#[test]
fn a_first_open_blocked_in_settle_before_is_refused_when_its_grant_ends() {
    const WAL_CMD_QUEUE_PUT_V2: u8 = 25;
    for ended in [Ended::Expired, Ended::Superseded] {
        let log = Arc::new(PauseOnWalCmdLog::new());
        let node = Node::start_arc(log.clone());
        let mut api = node.api();
        let queue = named(&mut api, ObjectKind::Queue, NS, "q");
        let grant = short_grant(&node, &[(queue, ObjectKind::Queue, DATA_GRANT_OP_READ)]);
        let mut writer = node.api();
        log.arm(WAL_CMD_QUEUE_PUT_V2);
        let put = std::thread::spawn(move || writer.queue_put_batch(queue, &[b"m"], true));
        log.wait_until_paused(Duration::from_secs(8));
        // Present the grant while the writer holds durable_gate, then send a first-touch
        // OpenObject that blocks inside handle_open_object::settle_before.
        let mut worker = node.worker();
        let handle = worker
            .present_grant(&node.issuer.issue(&grant).unwrap())
            .unwrap();
        let mut frame = BinWriter::with_capacity(32);
        frame.write_str(NS);
        frame.write_str("q");
        frame.write_u8(ObjectKind::Queue as u8);
        frame.write_u32(handle);
        worker
            .send_pipelined(Opcode::OpenObject, FLAG_GRANT, frame.as_slice())
            .unwrap();
        worker.flush().unwrap();
        // Give the server thread time to enter settle_before on durable_gate.
        std::thread::sleep(Duration::from_millis(100));
        let refused = ended.end(&node, &grant);
        log.release();
        put.join().unwrap().unwrap();
        assert_refused(&node, &mut worker, ended, refused);
        take_original(&mut api, queue);
    }
}

#[test]
fn a_sleeping_get_whose_grant_ended_neither_removes_nor_claims_the_next_message() {
    for ended in [Ended::Expired, Ended::Superseded] {
        for (durable, auto_ack) in [(false, true), (true, false)] {
            let node = Node::start();
            let mut api = node.api();
            let queue = named(&mut api, ObjectKind::Queue, NS, "q");
            let grant = short_grant(&node, &[(queue, ObjectKind::Queue, DATA_GRANT_OP_READ)]);
            let mut worker = wait_under_grant(
                &node,
                &grant,
                Opcode::QueueGet,
                durable,
                queue_wait(queue, auto_ack, 30_000),
            );
            let refused = ended.end(&node, &grant);
            api.queue_put_batch(queue, &[b"m"], true).unwrap();
            assert_refused(&node, &mut worker, ended, refused);
            take_original(&mut api, queue);
        }
    }
}

#[test]
fn a_sleeping_get_whose_grant_ended_leaves_a_redelivery_for_another_consumer() {
    let node = Node::start();
    let mut api = node.api();
    let queue = named(&mut api, ObjectKind::Queue, NS, "q");
    api.queue_put_batch(queue, &[b"m"], true).unwrap();
    let initial = api.queue_get(queue, "first", 1, 0, 30_000, false).unwrap();
    assert_eq!(initial[0].payload, b"m");
    let grant = short_grant(&node, &[(queue, ObjectKind::Queue, DATA_GRANT_OP_READ)]);
    let mut worker = wait_under_grant(
        &node,
        &grant,
        Opcode::QueueGet,
        true,
        queue_wait(queue, false, 30_000),
    );
    let refused = Ended::Superseded.end(&node, &grant);
    node.clock.advance_ms(30_001);
    // The higher placement is still the only reason for refusal when visibility expires.
    assert_refused(&node, &mut worker, Ended::Superseded, refused);
    let redelivered = api.queue_get(queue, "other", 1, 0, 0, true).unwrap();
    assert_eq!(redelivered[0].payload, b"m");
    assert_eq!(redelivered[0].attempts, 2);
}

#[test]
fn a_timed_out_queue_or_lock_waiter_is_refused_if_its_grant_expired() {
    for kind in [ObjectKind::Queue, ObjectKind::Lock] {
        let node = Node::start();
        let mut api = node.api();
        let id = named(&mut api, kind, NS, "waiting");
        let (op, bit, frame) = if kind == ObjectKind::Lock {
            api.lock_acquire(id, "other", LockMode::Exclusive, 600_000, 0)
                .unwrap();
            (
                Opcode::LockAcquire,
                DATA_GRANT_OP_WRITE,
                lock_wait(id, 1_000),
            )
        } else {
            (
                Opcode::QueueGet,
                DATA_GRANT_OP_READ,
                queue_wait(id, true, 1_000),
            )
        };
        let grant = short_grant(&node, &[(id, kind, bit)]);
        let mut worker = wait_under_grant(&node, &grant, op, true, frame);
        let refused = Ended::Expired.end(&node, &grant);
        assert_refused(&node, &mut worker, Ended::Expired, refused);
    }
}

#[test]
fn a_sleeping_ring_fetch_whose_grant_ended_leaves_the_reader_cursor_in_place() {
    let node = Node::start();
    let mut api = node.api();
    let ring = named(&mut api, ObjectKind::Ring, NS, "r");
    let grant = short_grant(&node, &[(ring, ObjectKind::Ring, DATA_GRANT_OP_READ)]);
    let mut frame = BinWriter::new();
    frame.write_u64(ring);
    frame.write_str("reader");
    frame.write_u64(u64::MAX);
    frame.write_u32(1);
    frame.write_u32(0);
    frame.write_u32(30_000);
    let mut worker = wait_under_grant(&node, &grant, Opcode::RingFetch, false, frame);
    let refused = Ended::Superseded.end(&node, &grant);
    api.ring_append_batch(ring, &[b"m"], false).unwrap();
    assert_refused(&node, &mut worker, Ended::Superseded, refused);
    let read = api.ring_fetch(ring, "reader", u64::MAX, 1, 0, 0).unwrap();
    assert_eq!(read.items[0].payload, b"m");
}

#[test]
fn a_future_waiter_whose_grant_ended_is_refused_the_resolution() {
    for op in [Opcode::FutureAwait, Opcode::FutureSubscribe] {
        let node = Node::start();
        let mut api = node.api();
        let fut = api
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Future, NS, "f"))
            .unwrap();
        let grant = short_grant(
            &node,
            &[(fut.object_id, ObjectKind::Future, DATA_GRANT_OP_READ)],
        );
        let mut frame = BinWriter::new();
        frame.write_u64(fut.object_id);
        frame.write_u128(fut.read_token);
        if op == Opcode::FutureSubscribe {
            frame.write_str("subscriber");
        }
        frame.write_u32(30_000);
        let mut worker = wait_under_grant(&node, &grant, op, false, frame);
        let refused = Ended::Expired.end(&node, &grant);
        api.future_resolve(fut.object_id, fut.write_token, false, 0, b"result")
            .unwrap();
        assert_refused(&node, &mut worker, Ended::Expired, refused);
    }
}

#[test]
fn failed_presentation_on_full_connection_does_not_fence_live_handle() {
    let node = Node::start();
    let counter = named(&mut node.api(), ObjectKind::Counter, NS, "full");
    let mut grant = node.grant(&[(counter, ObjectKind::Counter, DATA_GRANT_OP_READ)]);
    let mut live = node.job(&grant);
    let mut full = node.worker();
    // Pipeline independent, unflagged presentations to fill all real handle slots.
    for batch in 0..64 {
        for offset in 0..64 {
            let mut other = grant.clone();
            other.job_id = JobId::new(9, batch * 64 + offset);
            full.send_pipelined(Opcode::GrantPresent, 0, &node.issuer.issue(&other).unwrap())
                .unwrap();
        }
        full.flush().unwrap();
        for _ in 0..64 {
            full.recv_raw().unwrap();
        }
    }
    grant.epoch = PlacementEpoch(2);
    let rejected = full
        .present_grant(&node.issuer.issue(&grant).unwrap())
        .unwrap_err();
    assert!(matches!(rejected, DataError::InvalidArgument(_)));
    assert_eq!(node.svc.highest_fence(grant.job_id).unwrap().epoch, 1);
    assert_eq!(live.counter_get(counter, false).unwrap(), 0);
    grant.job_id = JobId::new(9, 17);
    assert_eq!(
        full.present_grant(&node.issuer.issue(&grant).unwrap())
            .unwrap(),
        17
    );
    assert_eq!(node.svc.highest_fence(grant.job_id).unwrap().epoch, 2);
}

#[test]
fn expired_presentation_is_counted() {
    let node = Node::start();
    let mut g = node.grant(&[]);
    g.not_after_unix_ms = unix_ms() - 1;
    let result = node.worker().present_grant(&node.issuer.issue(&g).unwrap());
    assert!(is_unauthorized(&result.unwrap_err()));
    assert_eq!(node.svc.grant_refusals().expired, 1);
}

#[test]
fn flagged_presentation_cannot_raise_a_fence() {
    let node = Node::start();
    let grant = node.grant(&[]);
    let signed = node.issuer.issue(&grant).unwrap();
    let mut worker = node.worker();
    for bytes in [
        signed.clone(),
        [signed, 0u32.to_le_bytes().to_vec()].concat(),
    ] {
        worker
            .send_pipelined(Opcode::GrantPresent, FLAG_GRANT, &bytes)
            .unwrap();
        worker.flush().unwrap();
        assert!(matches!(worker.recv_raw(), Err(DataError::InvalidFrame(_))));
        assert_eq!(node.svc.highest_fence(grant.job_id), None);
    }
}

#[test]
fn a_committed_add_can_deliver_its_reply_after_the_raise() {
    let node = Node::start();
    let mut api = node.api();
    let counter = named(&mut api, ObjectKind::Counter, NS, "delayed-reply");
    let mut grant = node.grant(&[(
        counter,
        ObjectKind::Counter,
        DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE,
    )]);
    let mut old = node.worker();
    let handle = old
        .present_grant(&node.issuer.issue(&grant).unwrap())
        .unwrap();
    let mut add = BinWriter::new();
    add.write_u64(counter);
    add.write_i64(7);
    add.write_u32(handle);
    let stream = old
        .send_pipelined(
            Opcode::CounterAdd,
            FLAG_DURABLE | FLAG_GRANT,
            add.as_slice(),
        )
        .unwrap();
    old.flush().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while api.counter_get(counter, false).unwrap() != 7 {
        assert!(std::time::Instant::now() < deadline, "add did not commit");
        std::thread::yield_now();
    }
    grant.epoch = PlacementEpoch(2);
    let mut current = node.job(&grant);
    assert_eq!(current.counter_get(counter, false).unwrap(), 7);
    let (header, reply) = old.recv_raw().unwrap();
    assert_eq!(header.stream_id, stream);
    assert_eq!(reply, 7i64.to_le_bytes());
}

struct AdvanceClockOnBarrierLog {
    inner: LocalWalDataLog,
    clock: std::sync::Mutex<Option<Arc<SystemClock>>>,
    advance_on_barrier_ms: AtomicU64,
    advance_on_check_leader_ms: AtomicU64,
}

impl AdvanceClockOnBarrierLog {
    fn new() -> Self {
        let inner = LocalWalDataLog::in_memory();
        inner
            .advance_leader_term(rvisor_protocol::LeaderTerm(1))
            .unwrap();
        Self {
            inner,
            clock: std::sync::Mutex::new(None),
            advance_on_barrier_ms: AtomicU64::new(0),
            advance_on_check_leader_ms: AtomicU64::new(0),
        }
    }

    fn attach_clock(&self, clock: Arc<SystemClock>) {
        *self.clock.lock().unwrap() = Some(clock);
    }

    fn arm_barrier(&self, advance_ms: u64) {
        self.advance_on_barrier_ms
            .store(advance_ms, Ordering::Release);
    }

    fn arm_check_leader(&self, advance_ms: u64) {
        self.advance_on_check_leader_ms
            .store(advance_ms, Ordering::Release);
    }

    fn fire(&self, slot: &AtomicU64) {
        let ms = slot.swap(0, Ordering::AcqRel);
        if ms != 0
            && let Some(clock) = self.clock.lock().unwrap().as_ref()
        {
            clock.advance_ms(i64::try_from(ms).unwrap());
        }
    }
}

impl DataLog for AdvanceClockOnBarrierLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        self.inner.append(payload)
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.inner.append_batch(payloads)
    }

    fn replay_from(
        &self,
        from_index: u64,
    ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
        self.inner.replay_from(from_index)
    }

    fn leader_term(&self) -> rvisor_protocol::LeaderTerm {
        self.inner.leader_term()
    }

    fn advance_leader_term(
        &self,
        term: rvisor_protocol::LeaderTerm,
    ) -> Result<rvisor_protocol::LeaderTerm, DataError> {
        self.inner.advance_leader_term(term)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        self.inner.compact_up_to(up_to_index)
    }

    fn flush(&self) -> Result<(), DataError> {
        self.inner.flush()
    }

    fn is_replicated(&self) -> bool {
        true
    }

    fn check_leader(&self) -> Result<(), DataError> {
        self.fire(&self.advance_on_check_leader_ms);
        Ok(())
    }

    fn linearize_barrier(&self) -> Result<u64, DataError> {
        self.fire(&self.advance_on_barrier_ms);
        Ok(self.inner.last_index())
    }
}

#[test]
fn a_grant_that_expires_during_a_read_answers_unauthorized_for_both_existing_and_absent_ids() {
    use rvisor_infra_data::Clock as _;

    let log = Arc::new(AdvanceClockOnBarrierLog::new());
    let node = Node::start_arc(Arc::clone(&log) as Arc<dyn DataLog>);
    log.attach_clock(Arc::clone(&node.clock));

    let mut api = node.api();
    let existing_counter = named(&mut api, ObjectKind::Counter, NS, "unnamed-counter");
    let existing_dict = named(&mut api, ObjectKind::Dict, NS, "unnamed-dict");
    let absent_id = u64::MAX - 1;

    let next_job = |id: u64| {
        let mut grant = node.grant(&[]);
        grant.job_id = JobId::new(10, id);
        grant.not_after_unix_ms = node.clock.now_unix_ms() + HOUR_MS;
        node.job(&grant)
    };

    // CounterGet: existing unnamed id vs absent id.
    for (idx, target) in [existing_counter, absent_id].into_iter().enumerate() {
        let mut job = next_job(idx as u64);
        let before = node.svc.grant_refusals().expired;
        log.arm_barrier(HOUR_MS + 1);
        let err = job.counter_get(target, false).unwrap_err();
        assert_eq!(
            log.advance_on_barrier_ms.load(Ordering::Acquire),
            0,
            "expiry must happen inside linearize_barrier"
        );
        assert!(
            is_unauthorized(&err),
            "CounterGet({target}) after mid-barrier expiry must answer Unauthorized, got {err:?}"
        );
        assert_eq!(node.svc.grant_refusals().expired, before + 1);
    }

    // DictGet: existing unnamed id vs absent id.
    for (idx, target) in [existing_dict, absent_id].into_iter().enumerate() {
        let mut job = next_job(10 + idx as u64);
        let before = node.svc.grant_refusals().expired;
        log.arm_barrier(HOUR_MS + 1);
        let err = job.dict_get(target, &[b"k"], false).unwrap_err();
        assert_eq!(log.advance_on_barrier_ms.load(Ordering::Acquire), 0);
        assert!(
            is_unauthorized(&err),
            "DictGet({target}) after mid-barrier expiry must answer Unauthorized, got {err:?}"
        );
        assert_eq!(node.svc.grant_refusals().expired, before + 1);
    }

    // DeleteObject: existing unnamed id vs absent id.
    for (idx, target) in [existing_counter, absent_id].into_iter().enumerate() {
        let mut job = next_job(20 + idx as u64);
        let before = node.svc.grant_refusals().expired;
        log.arm_check_leader(HOUR_MS + 1);
        let err = job.delete_object(target).unwrap_err();
        assert_eq!(log.advance_on_check_leader_ms.load(Ordering::Acquire), 0);
        assert!(
            is_unauthorized(&err),
            "DeleteObject({target}) after mid-dispatch expiry must answer Unauthorized, got {err:?}"
        );
        assert_eq!(node.svc.grant_refusals().expired, before + 1);
    }
}

#[test]
fn a_grant_that_expires_during_open_object_answers_unauthorized_for_both_existing_and_absent_names()
{
    use rvisor_infra_data::Clock as _;

    let log = Arc::new(AdvanceClockOnBarrierLog::new());
    let node = Node::start_arc(Arc::clone(&log) as Arc<dyn DataLog>);
    log.attach_clock(Arc::clone(&node.clock));

    let mut api = node.api();
    let _existing = named(&mut api, ObjectKind::Counter, NS, "existing-unnamed");

    let next_job = |id: u64| {
        let mut grant = node.grant(&[]);
        grant.job_id = JobId::new(11, id);
        grant.not_after_unix_ms = node.clock.now_unix_ms() + HOUR_MS;
        node.job(&grant)
    };

    // OpenObject: existing unnamed name vs absent name.
    for (idx, name) in ["existing-unnamed", "absent-name"].into_iter().enumerate() {
        let mut job = next_job(idx as u64);
        let before = node.svc.grant_refusals().expired;
        log.arm_barrier(HOUR_MS + 1);
        let err = job
            .open_object(NS, name, Some(ObjectKind::Counter))
            .unwrap_err();
        assert_eq!(
            log.advance_on_barrier_ms.load(Ordering::Acquire),
            0,
            "expiry must happen inside linearize_barrier"
        );
        assert!(
            is_unauthorized(&err),
            "OpenObject({name}) after mid-barrier expiry must answer Unauthorized, got {err:?}"
        );
        assert_eq!(node.svc.grant_refusals().expired, before + 1);
    }

    // CreateOrOpenObject by name under a grant also routes through open_named.
    for (idx, name) in ["existing-unnamed", "absent-name"].into_iter().enumerate() {
        let mut job = next_job(10 + idx as u64);
        let before = node.svc.grant_refusals().expired;
        log.arm_check_leader(HOUR_MS + 1);
        let err = job
            .create_or_open(&CreateOrOpenReq::named(ObjectKind::Counter, NS, name))
            .unwrap_err();
        assert_eq!(log.advance_on_check_leader_ms.load(Ordering::Acquire), 0);
        assert!(
            is_unauthorized(&err),
            "CreateOrOpenObject({name}) after mid-dispatch expiry must answer Unauthorized, got {err:?}"
        );
        assert_eq!(node.svc.grant_refusals().expired, before + 1);
    }
}

#[test]
fn a_futures_read_token_is_answered_only_with_bit_0() {
    let node = Node::start();
    let mut api = node.api();
    let fut = named(&mut api, ObjectKind::Future, NS, "f-read-gated");
    let by_api = api
        .open_object(NS, "f-read-gated", Some(ObjectKind::Future))
        .unwrap();
    assert!(by_api.read_token != 0 && by_api.write_token != 0);

    // A write-only grant must not leak `read_token` via `OpenObject` or `CreateOrOpenObject`,
    // yet still receives `write_token`, can resolve, and cannot await.
    let mut writer = node.job(&node.grant(&[(fut, ObjectKind::Future, DATA_GRANT_OP_WRITE)]));
    let opened = writer
        .open_object(NS, "f-read-gated", Some(ObjectKind::Future))
        .unwrap();
    assert_eq!(opened.read_token, 0);
    assert_eq!(opened.write_token, by_api.write_token);

    let opened_co = writer
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Future,
            NS,
            "f-read-gated",
        ))
        .unwrap();
    assert_eq!(opened_co.read_token, 0);
    assert_eq!(opened_co.write_token, by_api.write_token);

    writer
        .future_resolve(fut, opened.write_token, false, 0, b"resolved-value")
        .expect("write-only grant can resolve with write_token");
    let await_err = writer
        .future_await(fut, by_api.read_token, 0)
        .expect_err("write-only grant must not be allowed to await");
    assert!(is_unauthorized(&await_err), "{await_err:?}");

    // A grant with both READ and WRITE receives both non-zero tokens.
    let mut rw_grant = node.grant(&[(
        fut,
        ObjectKind::Future,
        DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE,
    )]);
    rw_grant.job_id = JobId::new(12, 1);
    let mut rw = node.job(&rw_grant);
    let opened_rw = rw
        .open_object(NS, "f-read-gated", Some(ObjectKind::Future))
        .unwrap();
    assert_eq!(opened_rw.read_token, by_api.read_token);
    assert_eq!(opened_rw.write_token, by_api.write_token);
    let awaited = rw
        .future_await(fut, opened_rw.read_token, 0)
        .expect("read+write grant can await with read_token");
    assert!(awaited.resolved);
    assert_eq!(awaited.payload, b"resolved-value");
}
