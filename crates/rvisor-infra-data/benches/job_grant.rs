#![forbid(unsafe_code)]

//! What checking a job's grant costs (#1606).
//!
//! ```sh
//! cargo bench -p rvisor-infra-data --bench job_grant
//! cargo bench -p rvisor-infra-data --bench job_grant -- --rounds 60
//! ```
//!
//! Six parts, each comparing its variants in the same run, a round at a time and, in (a) to (e),
//! in an order that rotates:
//!
//! - **(a) the check alone**, in process: one clock read and one `JobGrant::check_object`, for a
//!   grant of 1 entry and one of 64 (the most a grant holds), and with the look at the job's fence
//!   that every request under a presented grant also makes.
//! - **(b) a request**, over loopback mTLS: `DictGet` of one key, non-durable `RingAppend` of 64
//!   bytes, and durable `RingAppend` of 64 bytes (exercising the per-job WAL handoff lock and
//!   fence comparison), sent by an `api` peer (no grant, no check) and by a `worker` peer under a
//!   grant of 2 and of 64 entries.
//! - **(c) taking up a job**: `GrantPresent` on a connection that is already open, against the
//!   alternative of one connection per job (a TLS handshake and a `Ping`). Each grant is a job's
//!   first, so it raises the job's fence, here on a log kept in memory.
//! - **(d) what the fence costs a presentation**, on a local log that syncs every commit: a job's
//!   first `GrantPresent` (one commit), the same grant presented again (none), and a durable
//!   `DictPut` (one commit) for scale.
//! - **(e) equal-pair admission on a Raft leader**, over an existing mTLS connection.
//! - **(f) the first read after a handoff**, in process. A placement's first read of an object
//!   waits for what the log ordered on it before the job's fence rose. On counters nobody
//!   writes: the first `CounterGet` of each by a new placement against its second and third and
//!   against a caller with no grant. On a counter with a durable add always in flight, on a
//!   local log that syncs every commit: the read made at once after the raise, against the same
//!   read of a counter nobody writes, which takes that position on every other handoff.

use std::hint::black_box;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinWriter, BoundAddress, Caller, Clock, CreateOrOpenReq, DEFAULT_DATA_CLIENT_ROLES,
    DEFAULT_DATA_SVID_SHARD, DataClient, DataLog, DataRaftStateMachine, DataServer,
    DataServerHandle, DataService, DataServiceConfig, DurabilityMode, FLAG_DURABLE, FLAG_GRANT,
    FenceCell, JobGrant, JobId, LocalWalDataLog, ObjectKind, Opcode, RaftDataLog, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, DataGrantIssuer,
    DataGrantKeyPair, DataGrantVerifier, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
};
use rvisor_protocol::{
    Attempt, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DataGrant, DataGrantEntry,
    MAX_DATA_GRANT_ENTRIES, PlacementEpoch,
};

const TRUST_DOMAIN: &str = "rvisor.bench";
const REGION: &str = "us-west";
const AUDIENCE: &str = "rvisor.bench/data";
const NS: &str = "tenant-a";
const DEFAULT_ROUNDS: usize = 30;
const CHECKS_PER_ROUND: u64 = 2_000_000;
const REQUESTS_PER_ROUND: u64 = 5_000;
const JOBS_PER_ROUND: u64 = 50;
const REPEAT_PASSES: u64 = 10;
const HANDOFFS_PER_ROUND: u64 = 50;

struct Node {
    authority: TwoLoopAuthority,
    issuer: DataGrantIssuer,
    addr: SocketAddr,
    _handle: DataServerHandle,
}

fn server_cfg(authority: &TwoLoopAuthority) -> Arc<ServerConfig> {
    let role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "node-bench");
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

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rvisor-data-bench-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create bench dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

impl Node {
    fn start() -> Self {
        Self::start_on(LocalWalDataLog::in_memory())
    }

    fn start_on(log: impl DataLog + 'static) -> Self {
        let authority = TwoLoopAuthority::new(
            TRUST_DOMAIN,
            now_unix_secs(),
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .unwrap();
        let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                Arc::new(log),
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        svc.require_grants(
            DataGrantVerifier::new([issuer.active_public_key()]),
            AUDIENCE,
        );
        let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, server_cfg(&authority))
            .unwrap()
            .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
            .spawn();
        let addr = match handle.bound_addr() {
            BoundAddress::Tcp(addr) => *addr,
            #[cfg(unix)]
            BoundAddress::Unix(path) => panic!("expected TCP, got {}", path.display()),
        };
        Self {
            authority,
            issuer,
            addr,
            _handle: handle,
        }
    }

    fn client_cfg(&self, role: &SvidRole) -> Arc<ClientConfig> {
        let svid = SvidId::from_role(TRUST_DOMAIN, role).unwrap();
        let leaf = self
            .authority
            .issue_leaf(&svid, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        build_mtls_client_config(
            Arc::new(RotatingSvidStore::new(&leaf).unwrap()),
            self.authority.trust_bundle_store(),
            PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
        )
        .unwrap()
    }

    fn connect(&self, cfg: &Arc<ClientConfig>) -> DataClient {
        DataClient::connect_tcp_tls_default_name(self.addr, Arc::clone(cfg)).unwrap()
    }
}

/// A grant for job `(0, sequence)` naming `dict` and `ring` with both bits, padded with entries
/// for objects that do not exist up to `entries` in all. The two real ids sort first, so a
/// binary search over a padded grant takes its longest path to them.
fn grant(sequence: u64, dict: u64, ring: u64, entries: usize) -> DataGrant {
    let both = DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE;
    let mut list = vec![
        DataGrantEntry::new(dict, ObjectKind::Dict as u8, both),
        DataGrantEntry::new(ring, ObjectKind::Ring as u8, both),
    ];
    let mut filler = dict.max(ring) + 1_000;
    while list.len() < entries {
        list.push(DataGrantEntry::new(filler, ObjectKind::Dict as u8, both));
        filler += 1;
    }
    list.truncate(entries.max(1));
    list.sort_by_key(|e| (e.object_id, e.kind));
    DataGrant {
        kid: 1,
        job_id: JobId::new(0, sequence),
        incarnation: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        not_after_unix_ms: SystemClock::new().now_ms() + 3_600_000,
        ephemeral_kinds: 0,
        audience: AUDIENCE.into(),
        namespace: NS.into(),
        holder: SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "i-0abc"))
            .unwrap()
            .to_spiffe_uri(),
        entries: list,
    }
}

/// Median and range of one variant's rounds.
fn summarise(samples: &mut [f64]) -> (f64, f64, f64) {
    samples.sort_by(f64::total_cmp);
    (
        samples[samples.len() / 2],
        samples[0],
        samples[samples.len() - 1],
    )
}

fn print_rows(unit: &str, rows: &mut [(String, Vec<f64>)]) {
    let base = summarise(&mut rows[0].1.clone()).0;
    for (label, samples) in rows.iter_mut() {
        let (median, min, max) = summarise(samples);
        println!(
            "  {label:<44} {median:>10.1} {unit}  [{min:.1} to {max:.1}]  {:+.1}% of the first row's median",
            (median - base) / base * 100.0
        );
    }
}

/// A row's label and the closure that runs one round of it.
type Variant<'a> = (String, Box<dyn FnMut() -> f64 + 'a>);

/// Run every variant once a round, starting one further along each round.
fn rounds(rounds: usize, variants: &mut [Variant<'_>]) -> Vec<(String, Vec<f64>)> {
    let n = variants.len();
    let mut out: Vec<(String, Vec<f64>)> = variants
        .iter()
        .map(|(label, _)| (label.clone(), Vec::with_capacity(rounds)))
        .collect();
    for round in 0..rounds {
        for k in 0..n {
            let at = (round + k) % n;
            out[at].1.push((variants[at].1)());
        }
    }
    out
}

fn part_a(n_rounds: usize) {
    println!(
        "(a) the check alone: one clock read and one JobGrant::check_object, {CHECKS_PER_ROUND} a round"
    );
    let clock = SystemClock::new();
    let one = JobGrant::new(grant(1, 10, 11, 1));
    let full = JobGrant::new(grant(1, 10, 11, MAX_DATA_GRANT_ENTRIES));
    let time = |grant: &JobGrant| {
        let began = Instant::now();
        for _ in 0..CHECKS_PER_ROUND {
            let now = clock.now_ms();
            black_box(
                grant
                    .check_object(
                        black_box(Opcode::DictGet),
                        black_box(10),
                        ObjectKind::Dict,
                        NS,
                        now,
                    )
                    .is_ok(),
            );
        }
        began.elapsed().as_nanos() as f64 / CHECKS_PER_ROUND as f64
    };
    let fenced = JobGrant::fenced(grant(1, 10, 11, 1), Arc::new(FenceCell::default()), 0, 0);
    let time_fenced = || {
        let began = Instant::now();
        for _ in 0..CHECKS_PER_ROUND {
            let now = clock.now_ms();
            black_box(black_box(&fenced).fence_moves().is_none());
            black_box(
                fenced
                    .check_object(
                        black_box(Opcode::DictGet),
                        black_box(10),
                        ObjectKind::Dict,
                        NS,
                        now,
                    )
                    .is_ok(),
            );
        }
        began.elapsed().as_nanos() as f64 / CHECKS_PER_ROUND as f64
    };
    let clock_only = || {
        let began = Instant::now();
        for _ in 0..CHECKS_PER_ROUND {
            black_box(clock.now_ms());
        }
        began.elapsed().as_nanos() as f64 / CHECKS_PER_ROUND as f64
    };
    let mut variants: Vec<Variant<'_>> = vec![
        ("the clock read alone".into(), Box::new(clock_only)),
        (
            "clock + check, grant of 1 entry".into(),
            Box::new(|| time(&one)),
        ),
        (
            "clock + check, grant of 64 entries".into(),
            Box::new(|| time(&full)),
        ),
        (
            "clock + check + fence, grant of 1 entry".into(),
            Box::new(time_fenced),
        ),
    ];
    print_rows("ns", &mut rounds(n_rounds, &mut variants));
}

fn part_b(n_rounds: usize, node: &Node) {
    println!("(b) a request over loopback mTLS, {REQUESTS_PER_ROUND} a round, one connection each");
    let api_cfg = node.client_cfg(&SvidRole::api(REGION, "api-1"));
    let worker_cfg = node.client_cfg(&SvidRole::worker(REGION, "i-0abc"));
    let mut api = node.connect(&api_cfg);
    let dict = api
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, NS, "d"))
        .unwrap()
        .object_id;
    let ring = api
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, NS, "r"))
        .unwrap()
        .object_id;
    api.dict_put(dict, &[(b"k", [7u8; 64])], false).unwrap();

    let under = |entries: usize, sequence: u64| {
        let mut worker = node.connect(&worker_cfg);
        let signed = node
            .issuer
            .issue(&grant(sequence, dict, ring, entries))
            .unwrap();
        let handle = worker.present_grant(&signed).unwrap();
        worker.act_under_grant(Some(handle));
        worker
    };
    let mut one = under(1 + 1, 1);
    let mut full = under(MAX_DATA_GRANT_ENTRIES, 2);

    let get = |client: &mut DataClient| {
        let began = Instant::now();
        for _ in 0..REQUESTS_PER_ROUND {
            black_box(client.dict_get(dict, &[b"k"], false).unwrap());
        }
        began.elapsed().as_nanos() as f64 / REQUESTS_PER_ROUND as f64 / 1_000.0
    };
    let append = |client: &mut DataClient| {
        let payload = [9u8; 64];
        let began = Instant::now();
        for _ in 0..REQUESTS_PER_ROUND {
            black_box(client.ring_append_batch(ring, &[payload], false).unwrap());
        }
        began.elapsed().as_nanos() as f64 / REQUESTS_PER_ROUND as f64 / 1_000.0
    };
    let append_durable = |client: &mut DataClient| {
        let payload = [9u8; 64];
        let began = Instant::now();
        for _ in 0..REQUESTS_PER_ROUND {
            black_box(client.ring_append_batch(ring, &[payload], true).unwrap());
        }
        began.elapsed().as_nanos() as f64 / REQUESTS_PER_ROUND as f64 / 1_000.0
    };

    for (name, op) in [
        ("DictGet", &get as &dyn Fn(&mut DataClient) -> f64),
        ("RingAppend", &append),
        ("RingAppend (durable)", &append_durable),
    ] {
        // Warm every connection before the first measured round.
        for client in [&mut api, &mut one, &mut full] {
            op(client);
        }
        let mut variants: Vec<Variant<'_>> = vec![
            (
                format!("{name}, api peer, no grant"),
                Box::new(|| op(&mut api)),
            ),
            (
                format!("{name}, worker under a grant of 2 entries"),
                Box::new(|| op(&mut one)),
            ),
            (
                format!("{name}, worker under a grant of 64 entries"),
                Box::new(|| op(&mut full)),
            ),
        ];
        print_rows("us", &mut rounds(n_rounds, &mut variants));
    }
}

fn part_c(n_rounds: usize, node: &Node) {
    println!("(c) taking up a job, {JOBS_PER_ROUND} a round");
    let api_cfg = node.client_cfg(&SvidRole::api(REGION, "api-1"));
    let worker_cfg = node.client_cfg(&SvidRole::worker(REGION, "i-0abc"));
    let mut api = node.connect(&api_cfg);
    let dict = api
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, NS, "c"))
        .unwrap()
        .object_id;
    // One signed grant a job, each for a different job, so each takes a new handle.
    let total = (n_rounds as u64 + 1) * JOBS_PER_ROUND;
    let signed: Vec<Vec<u8>> = (0..total)
        .map(|i| {
            node.issuer
                .issue(&grant(100 + i, dict, dict + 1, 8))
                .unwrap()
        })
        .collect();
    let mut next = 0usize;
    let mut pooled = node.connect(&worker_cfg);

    let mut present = || {
        // A connection holds 4,096 grants; start another before this one is full.
        if next > 0 && next.is_multiple_of(4_000) {
            pooled = node.connect(&worker_cfg);
        }
        let began = Instant::now();
        for grant in &signed[next..next + JOBS_PER_ROUND as usize] {
            black_box(pooled.present_grant(grant).unwrap());
        }
        next += JOBS_PER_ROUND as usize;
        began.elapsed().as_nanos() as f64 / JOBS_PER_ROUND as f64 / 1_000.0
    };
    let connect = || {
        let began = Instant::now();
        for i in 0..JOBS_PER_ROUND {
            let mut conn = node.connect(&worker_cfg);
            black_box(conn.ping(i).unwrap());
        }
        began.elapsed().as_nanos() as f64 / JOBS_PER_ROUND as f64 / 1_000.0
    };
    present();
    connect();
    let mut variants: Vec<Variant<'_>> = vec![
        (
            "GrantPresent on an open connection".into(),
            Box::new(&mut present),
        ),
        ("a new mTLS connection and a Ping".into(), Box::new(connect)),
    ];
    print_rows("us", &mut rounds(n_rounds, &mut variants));
}

fn part_d(n_rounds: usize) {
    println!(
        "(d) what the fence costs a presentation, local log with fdatasync, {JOBS_PER_ROUND} a round"
    );
    let dir = TempDirGuard::new("job-grant");
    let node = Node::start_on(
        LocalWalDataLog::open(&dir.path, DurabilityMode::WalFdatasyncGroupCommit)
            .expect("open the bench log"),
    );
    let api_cfg = node.client_cfg(&SvidRole::api(REGION, "api-1"));
    let worker_cfg = node.client_cfg(&SvidRole::worker(REGION, "i-0abc"));
    let mut api = node.connect(&api_cfg);
    let dict = api
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, NS, "d"))
        .unwrap()
        .object_id;
    let total = (n_rounds as u64 + 1) * JOBS_PER_ROUND;
    let signed: Vec<Vec<u8>> = (0..total)
        .map(|i| {
            node.issuer
                .issue(&grant(100 + i, dict, dict + 1, 8))
                .unwrap()
        })
        .collect();
    let mut next = 0usize;
    let mut firsts = node.connect(&worker_cfg);
    let mut repeats = node.connect(&worker_cfg);

    let mut first = || {
        if next > 0 && next.is_multiple_of(4_000) {
            firsts = node.connect(&worker_cfg);
        }
        let began = Instant::now();
        for grant in &signed[next..next + JOBS_PER_ROUND as usize] {
            black_box(firsts.present_grant(grant).unwrap());
        }
        next += JOBS_PER_ROUND as usize;
        began.elapsed().as_nanos() as f64 / JOBS_PER_ROUND as f64 / 1_000.0
    };
    // The warm-up round of `first` raised these jobs' fences; presenting them again raises none.
    let mut again = || {
        let began = Instant::now();
        for _ in 0..REPEAT_PASSES {
            for grant in &signed[..JOBS_PER_ROUND as usize] {
                black_box(repeats.present_grant(grant).unwrap());
            }
        }
        began.elapsed().as_nanos() as f64 / (REPEAT_PASSES * JOBS_PER_ROUND) as f64 / 1_000.0
    };
    let mut put = || {
        let began = Instant::now();
        for _ in 0..JOBS_PER_ROUND {
            black_box(api.dict_put(dict, &[(b"k", [7u8; 64])], true).unwrap());
        }
        began.elapsed().as_nanos() as f64 / JOBS_PER_ROUND as f64 / 1_000.0
    };
    first();
    again();
    put();
    let mut variants: Vec<Variant<'_>> = vec![
        (
            "a job's first GrantPresent (raises its fence)".into(),
            Box::new(&mut first),
        ),
        (
            format!(
                "the same grant presented again, {} a round",
                REPEAT_PASSES * JOBS_PER_ROUND
            ),
            Box::new(&mut again),
        ),
        ("a durable DictPut, api peer".into(), Box::new(&mut put)),
    ];
    print_rows("us", &mut rounds(n_rounds, &mut variants));
}

fn part_e(n_rounds: usize) {
    println!("(e) repeated equal-pair presentation on a one-voter Raft leader");
    let bound = BoundRaftNode::bind_ephemeral().unwrap();
    let cfg = RaftConfig::new(
        1,
        ClusterConfig::voters_only(vec![(1, bound.addr)]),
        WalDurability::InMemory,
        None,
    );
    let raft =
        Arc::new(RaftNode::spawn(cfg, DataRaftStateMachine::new(REGION, 1), Some(bound)).unwrap());
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while !raft.is_leader() || raft.read_index().is_err() {
        assert!(Instant::now() < deadline, "Raft leader election timed out");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let node = Node::start_on(RaftDataLog::from_node(raft.clone()));
    let mut worker = node.connect(&node.client_cfg(&SvidRole::worker(REGION, "i-0abc")));
    let signed = node.issuer.issue(&grant(1, 10, 11, 1)).unwrap();
    worker.present_grant(&signed).unwrap();
    let mut variants: Vec<Variant<'_>> = vec![(
        "equal GrantPresent on the Raft leader".into(),
        Box::new(|| {
            let began = Instant::now();
            for _ in 0..JOBS_PER_ROUND {
                black_box(worker.present_grant(&signed).unwrap());
            }
            began.elapsed().as_secs_f64() * 1e6 / JOBS_PER_ROUND as f64
        }),
    )];
    print_rows("us", &mut rounds(n_rounds, &mut variants));
    drop(variants);
    drop(worker);
    drop(node);
    raft.shutdown();
}

/// A service to call in process, and the issuer of the grants it accepts.
fn handoff_service(log: impl DataLog + 'static) -> (DataService, DataGrantIssuer) {
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    let svc = DataService::open(
        DataServiceConfig::default(),
        Arc::new(log),
        Arc::new(MemoryStore::new()),
        Arc::new(SystemClock::new()),
    )
    .unwrap();
    svc.start_serving().unwrap();
    svc.require_grants(
        DataGrantVerifier::new([issuer.active_public_key()]),
        AUDIENCE,
    );
    (svc, issuer)
}

fn counter(svc: &DataService, name: &str) -> u64 {
    svc.create_or_open_internal(CreateOrOpenReq::named(ObjectKind::Counter, NS, name))
        .unwrap()
        .object_id
}

/// One job's grant at `epoch`, naming `counters` with both bits, signed.
fn placement(issuer: &DataGrantIssuer, epoch: u64, counters: &[u64]) -> Vec<u8> {
    let both = DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE;
    let mut grant = grant(9_000_000, 0, 0, 1);
    grant.epoch = PlacementEpoch(epoch);
    grant.entries = counters
        .iter()
        .map(|&id| DataGrantEntry::new(id, ObjectKind::Counter as u8, both))
        .collect();
    grant.entries.sort_by_key(|e| (e.object_id, e.kind));
    issuer.issue(&grant).unwrap()
}

/// One request in process, its payload buffer kept from call to call.
fn call(
    svc: &DataService,
    caller: Caller<'_>,
    opcode: Opcode,
    flags: u16,
    body: &[u8],
    payload: &mut Vec<u8>,
    out: &mut BinWriter,
) {
    payload.clear();
    payload.extend_from_slice(body);
    out.clear();
    let (res, back) =
        svc.dispatch_frame_for_caller(0, caller, opcode, flags, 1, std::mem::take(payload), out);
    res.unwrap();
    *payload = back;
}

fn part_f(n_rounds: usize) {
    println!(
        "(f) the first read after a handoff, CounterGet in process, {HANDOFFS_PER_ROUND} handoffs a round"
    );
    part_f_idle(n_rounds);
    part_f_written(n_rounds);
}

/// Counters nobody writes: what the first read of each pays for looking, against the reads
/// after it and against a caller with no grant.
fn part_f_idle(n_rounds: usize) {
    let (svc, issuer) = handoff_service(LocalWalDataLog::in_memory());
    let counters: Vec<u64> = (0..MAX_DATA_GRANT_ENTRIES)
        .map(|i| counter(&svc, &format!("f-{i}")))
        .collect();
    let (mut payload, mut out) = (Vec::new(), BinWriter::new());
    // One read of every counter; the mean for a read.
    let mut pass = |caller: Caller<'_>, flags: u16| {
        let began = Instant::now();
        for id in &counters {
            call(
                &svc,
                caller,
                Opcode::CounterGet,
                flags,
                &id.to_le_bytes(),
                &mut payload,
                &mut out,
            );
        }
        began.elapsed().as_nanos() as f64 / counters.len() as f64
    };
    let mut rows: Vec<(String, Vec<f64>)> = [
        "no grant",
        "a placement's first read of a counter",
        "its second read of it",
        "its third read of it",
    ]
    .into_iter()
    .map(|label| (label.to_string(), Vec::with_capacity(n_rounds)))
    .collect();
    let holder = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "i-0abc"))
        .unwrap()
        .to_spiffe_uri();
    let mut epoch = 0u64;
    // The round before the first measured one warms the paths.
    for round in 0..=n_rounds {
        let mut sums = [0f64; 4];
        for _ in 0..HANDOFFS_PER_ROUND {
            epoch += 1;
            // The ungranted pass runs before the raise and after the granted passes in turn.
            if epoch.is_multiple_of(2) {
                sums[0] += pass(Caller::None, 0);
            }
            let grant = svc
                .verify_grant(&placement(&issuer, epoch, &counters), &holder)
                .unwrap();
            for sum in &mut sums[1..] {
                *sum += pass(Caller::Job(&grant), FLAG_GRANT);
            }
            if !epoch.is_multiple_of(2) {
                sums[0] += pass(Caller::None, 0);
            }
        }
        if round > 0 {
            for (row, sum) in rows.iter_mut().zip(sums) {
                row.1.push(sum / HANDOFFS_PER_ROUND as f64);
            }
        }
    }
    println!(
        "  {} counters nobody writes, log in memory, the mean for a read",
        counters.len()
    );
    print_rows("ns", &mut rows);
}

/// A counter with a durable add always in flight: the read made at once after the raise, on
/// it and, in the same position on every other handoff, on a counter nobody writes.
fn part_f_written(n_rounds: usize) {
    let dir = TempDirGuard::new("job-grant-handoff");
    let (svc, issuer) = handoff_service(
        LocalWalDataLog::open(&dir.path, DurabilityMode::WalFdatasyncGroupCommit)
            .expect("open the bench log"),
    );
    let (written, idle) = (counter(&svc, "f-written"), counter(&svc, "f-idle"));
    let add = |id: u64| {
        let mut body = id.to_le_bytes().to_vec();
        body.extend_from_slice(&1i64.to_le_bytes());
        body
    };
    let (mut payload, mut out) = (Vec::new(), BinWriter::new());
    for id in [written, idle] {
        call(
            &svc,
            Caller::None,
            Opcode::CounterAdd,
            FLAG_DURABLE,
            &add(id),
            &mut payload,
            &mut out,
        );
    }
    let mut rows: Vec<(String, Vec<f64>)> = [
        "the first read, a counter nobody writes",
        "the first read, the counter being written",
        "the writer's durable CounterAdd, for scale",
    ]
    .into_iter()
    .map(|label| (label.to_string(), Vec::with_capacity(n_rounds)))
    .collect();
    let stop = AtomicBool::new(false);
    let (adds, add_ns) = (AtomicU64::new(0), AtomicU64::new(0));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (mut payload, mut out) = (Vec::new(), BinWriter::new());
            let body = add(written);
            while !stop.load(Ordering::Relaxed) {
                let began = Instant::now();
                call(
                    &svc,
                    Caller::None,
                    Opcode::CounterAdd,
                    FLAG_DURABLE,
                    &body,
                    &mut payload,
                    &mut out,
                );
                add_ns.fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
                adds.fetch_add(1, Ordering::Relaxed);
            }
        });
        let holder = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "i-0abc"))
            .unwrap()
            .to_spiffe_uri();
        let mut epoch = 0u64;
        for round in 0..=n_rounds {
            let mut sums = [0f64; 2];
            let before = (adds.load(Ordering::Relaxed), add_ns.load(Ordering::Relaxed));
            for _ in 0..HANDOFFS_PER_ROUND {
                epoch += 1;
                let order = if epoch.is_multiple_of(2) {
                    [idle, written]
                } else {
                    [written, idle]
                };
                let grant = svc
                    .verify_grant(&placement(&issuer, epoch, &order), &holder)
                    .unwrap();
                let began = Instant::now();
                call(
                    &svc,
                    Caller::Job(&grant),
                    Opcode::CounterGet,
                    FLAG_GRANT,
                    &order[0].to_le_bytes(),
                    &mut payload,
                    &mut out,
                );
                sums[usize::from(order[0] == written)] +=
                    began.elapsed().as_nanos() as f64 / 1_000.0;
            }
            if round == 0 {
                continue;
            }
            // Each counter is read first on every other handoff.
            for (row, sum) in rows.iter_mut().zip(sums) {
                row.1.push(sum / (HANDOFFS_PER_ROUND / 2) as f64);
            }
            let done = (adds.load(Ordering::Relaxed) - before.0).max(1);
            rows[2]
                .1
                .push((add_ns.load(Ordering::Relaxed) - before.1) as f64 / done as f64 / 1_000.0);
        }
        stop.store(true, Ordering::Relaxed);
    });
    println!(
        "  one writer on one counter, local log with fdatasync, the read made at once after the raise"
    );
    print_rows("us", &mut rows);
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();
    let n_rounds = match args.as_slice() {
        [] => DEFAULT_ROUNDS,
        [flag, n] if flag == "--rounds" => n.parse().expect("--rounds <n>"),
        _ => {
            eprintln!("usage: job_grant [--rounds <n>]");
            std::process::exit(1);
        }
    };
    assert!(n_rounds > 0, "--rounds must be at least 1");
    println!(
        "job_grant: {n_rounds} rounds; each row is the median of its rounds [fastest to slowest]"
    );
    part_a(n_rounds);
    let node = Node::start();
    part_b(n_rounds, &node);
    part_c(n_rounds, &node);
    part_d(n_rounds);
    part_e(n_rounds);
    part_f(n_rounds);
}
