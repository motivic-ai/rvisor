#![forbid(unsafe_code)]

//! A worker acting for a job is held to the job's signed grant (#1606): `GrantPresent`, the grant
//! handle on each request, and the check of every operation against the grant's entries.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinWriter, BoundAddress, Consistency, CreateOrOpenReq, DEFAULT_DATA_CLIENT_ROLES,
    DEFAULT_DATA_SVID_SHARD, DataClient, DataError, DataServer, DataServerHandle, DataService,
    DataServiceConfig, DurabilityMode, FLAG_DURABLE, FLAG_GRANT, GrantRefusals, JobFence, JobId,
    LocalWalDataLog, ObjectKind, Opcode, SystemClock,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, DataGrantIssuer,
    DataGrantKeyPair, DataGrantVerifier, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
};
use rvisor_protocol::{
    Attempt, DATA_GRANT_OP_BIT0, DATA_GRANT_OP_BIT1, DATA_GRANT_OP_DELETE, DataGrant,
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
        Self::start_in(
            DataServiceConfig {
                region_name: REGION.into(),
                ..DataServiceConfig::default()
            },
            log,
        )
    }

    fn start_in(config: DataServiceConfig, log: LocalWalDataLog) -> Self {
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
                Arc::new(log),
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
fn grant_refuses_forwarded_operations_at_the_proxy() {
    const HOME: &str = "us-east";
    let home = Node::start_in(
        DataServiceConfig {
            region_name: HOME.into(),
            ..DataServiceConfig::default()
        },
        LocalWalDataLog::in_memory(),
    );
    let proxy = Node::start_in(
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
        LocalWalDataLog::in_memory(),
    );
    let mut direct = home.api();
    let mut api = proxy.api();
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
    let (dict, _) = global(ObjectKind::Dict, "dict");
    direct.counter_add(home_counter, 11, false).unwrap();
    direct
        .queue_put_batch(home_queue, &[b"item"], false)
        .unwrap();

    let mut job = proxy.job(&proxy.grant(&[
        (
            counter,
            ObjectKind::Counter,
            DATA_GRANT_OP_BIT0 | DATA_GRANT_OP_BIT1 | DATA_GRANT_OP_DELETE,
        ),
        (queue, ObjectKind::Queue, DATA_GRANT_OP_BIT0),
        (dict, ObjectKind::Dict, DATA_GRANT_OP_BIT1),
    ]));
    let refused = |err: DataError| {
        assert!(
            matches!(&err, DataError::Unauthorized(msg)
            if msg.contains(HOME) && msg.contains("a grant cannot be used across regions yet")),
            "{err:?}"
        );
    };
    let after_setup = home.peer_frames.load(Ordering::Relaxed);
    assert_eq!(after_setup, 3);
    refused(job.counter_add(counter, 7, false).unwrap_err());
    refused(job.delete_object(counter).unwrap_err());
    refused(job.queue_get(queue, "consumer", 1, 0, 0, true).unwrap_err());
    refused(job.counter_get(counter, false).unwrap_err());
    refused(job.dict_put(dict, &[(b"k", b"v")], false).unwrap_err());
    assert_eq!(home.peer_frames.load(Ordering::Relaxed), after_setup);

    assert_eq!(direct.counter_get(home_counter, false).unwrap(), 11);
    assert_eq!(direct.queue_stats(home_queue).unwrap().queued, 1);

    assert_eq!(api.counter_get(counter, false).unwrap(), 11);
    assert_eq!(api.counter_add(counter, 7, false).unwrap(), 18);
    assert_eq!(direct.counter_get(home_counter, false).unwrap(), 18);
    let taken = api.queue_get(queue, "consumer", 1, 0, 0, true).unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].payload, b"item");
    assert_eq!(direct.queue_stats(home_queue).unwrap().queued, 0);
    assert!(api.delete_object(counter).unwrap());
    assert_eq!(api.dict_put(dict, &[(b"k", b"v")], false).unwrap().1, 1);
    assert_eq!(home.peer_frames.load(Ordering::Relaxed), after_setup + 5);
    assert!(is_not_found(
        &direct.counter_get(home_counter, false).unwrap_err()
    ));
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

    let mut job = node.job(&node.grant(&[(granted, ObjectKind::Dict, DATA_GRANT_OP_BIT0)]));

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
    let mut job = node.job(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)]));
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
        .issue(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)]))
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
    let mut job = node.job(&node.grant(&[(granted, ObjectKind::Queue, DATA_GRANT_OP_BIT1)]));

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
    let all = DATA_GRANT_OP_BIT0 | DATA_GRANT_OP_BIT1;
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
        .issue(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)]))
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
    let entries = [(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)];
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
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)];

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
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)];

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
        .issue(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)]))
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
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)];
    let write = [(
        dict,
        ObjectKind::Dict,
        DATA_GRANT_OP_BIT0 | DATA_GRANT_OP_BIT1,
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
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)];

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
    let read = [(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)];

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
    let mut job = node.job(&node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)]));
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

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-grants-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The raise is in the log, so the superseded placement stays out after the node restarts.
#[test]
fn the_fence_a_grant_raised_is_there_after_a_restart() {
    let dir = TempDir::new();
    let open = || LocalWalDataLog::open(&dir.0, DurabilityMode::WalFdatasyncGroupCommit).unwrap();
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
    let grant_a = node.grant(&[(ring_a, ObjectKind::Ring, DATA_GRANT_OP_BIT1)]);
    let mut grant_b = node.grant(&[(ring_b, ObjectKind::Ring, DATA_GRANT_OP_BIT1)]);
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
    let mut held = node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)]);
    held.epoch = PlacementEpoch(2);
    let handle = worker
        .present_grant(&node.issuer.issue(&held).unwrap())
        .unwrap();

    let mut next = node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)]);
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

    let mut reader = node.job(&node.grant(&[(fut, ObjectKind::Future, DATA_GRANT_OP_BIT0)]));
    let opened = reader
        .open_object(NS, "f", Some(ObjectKind::Future))
        .unwrap();
    assert_eq!(opened.read_token, by_api.read_token);
    assert_eq!(opened.write_token, 0);

    let mut writer = node.job(&node.grant(&[(fut, ObjectKind::Future, DATA_GRANT_OP_BIT1)]));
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
    let mut wrong_ns = node.grant(&[(dict, ObjectKind::Dict, DATA_GRANT_OP_BIT0)]);
    wrong_ns.namespace = "tenant-b".into();
    let mut job = node.job(&wrong_ns);
    assert!(is_not_found(&job.open_object(NS, "d", None).unwrap_err()));
}

#[test]
fn failed_presentation_on_full_connection_does_not_fence_live_handle() {
    let node = Node::start();
    let counter = named(&mut node.api(), ObjectKind::Counter, NS, "full");
    let mut grant = node.grant(&[(counter, ObjectKind::Counter, DATA_GRANT_OP_BIT0)]);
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
        DATA_GRANT_OP_BIT0 | DATA_GRANT_OP_BIT1,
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
