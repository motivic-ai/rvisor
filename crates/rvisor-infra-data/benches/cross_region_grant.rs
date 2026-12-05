#![forbid(unsafe_code)]

//! Latency benchmark for D10: Cross-Region `DataGrant` Forwarding (#2116, #1606).
//!
//! ```sh
//! cargo bench -p rvisor-infra-data --bench cross_region_grant
//! cargo bench -p rvisor-infra-data --bench cross_region_grant -- --rounds 30
//! ```
//!
//! Three parts, each comparing its variants in the same binary and same run with rotating
//! per-round order:
//!
//! - **(a) Non-durable `CounterAdd` & `DictPut` over loopback mTLS**:
//!   1. Local ungranted (`api -> home`)
//!   2. Local granted (`worker -> home`, `FLAG_GRANT`)
//!   3. Cross-region ungranted (`api -> proxy -> home`)
//!   4. Cross-region granted cached (`worker -> proxy -> home`, cached forwarded handle)
//!   5. Cross-region granted raw/uncached (`worker -> proxy -> home`, `GrantPresentForwarded`
//!      before every op)
//! - **(b) Durable `CounterAdd` & `DictPut` (synced local WAL) over loopback mTLS**:
//!   Same 5 variants with `FLAG_DURABLE` on a `WalFdatasyncGroupCommit` home log.
//! - **(c) First-presentation cost across regions**:
//!   New job's first forwarded durable `CounterAdd` (triggering `GrantPresentForwarded` and
//!   home's synced `WAL_CMD_FENCE_RAISE`) vs steady-state cached forwarded durable `CounterAdd`.

use std::hint::black_box;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BoundAddress, Clock, Consistency, CreateOrOpenReq, DEFAULT_DATA_CLIENT_ROLES,
    DEFAULT_DATA_SVID_SHARD, DataClient, DataLog, DataServer, DataServerHandle, DataService,
    DataServiceConfig, DurabilityMode, JobId, LocalWalDataLog, ObjectKind, SystemClock,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, DataGrantIssuer,
    DataGrantKeyPair, DataGrantVerifier, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
};
use rvisor_protocol::{
    Attempt, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DataGrant, DataGrantEntry, PlacementEpoch,
};

const TRUST_DOMAIN: &str = "rvisor.bench";
const HOME_REGION: &str = "us-east";
const PROXY_REGION: &str = "us-west";
const AUDIENCE: &str = "rvisor.bench/data";
const NS: &str = "tenant-a";
const WORKER_ID: &str = "w-bench";
const DEFAULT_ROUNDS: usize = 20;
const NONDURABLE_OPS_PER_ROUND: u64 = 1_000;
const DURABLE_OPS_PER_ROUND: u64 = 50;
const FIRST_PRESENTS_PER_ROUND: u64 = 30;

fn temp_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-xregion-grant-bench-{tag}-"))
        .tempdir()
        .expect("create bench dir")
}

fn server_cfg(authority: &TwoLoopAuthority, region: &str, id: &str) -> Arc<ServerConfig> {
    let role = SvidRole::log(region, DEFAULT_DATA_SVID_SHARD, id);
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

struct BenchNode {
    authority: Arc<TwoLoopAuthority>,
    region: String,
    svc: Arc<DataService>,
    addr: SocketAddr,
    _handle: DataServerHandle,
}

impl BenchNode {
    fn start(
        authority: Arc<TwoLoopAuthority>,
        verifier: DataGrantVerifier,
        cfg: DataServiceConfig,
        log: impl DataLog + 'static,
    ) -> Self {
        let region = cfg.region_name.clone();
        let svc = Arc::new(
            DataService::open(
                cfg,
                Arc::new(log),
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .unwrap(),
        );
        svc.require_grants(verifier, AUDIENCE);
        let handle = DataServer::bind_tcp_tls(
            "127.0.0.1:0",
            Arc::clone(&svc),
            server_cfg(&authority, &region, &format!("bench-{region}")),
        )
        .unwrap()
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
        let addr = match handle.bound_addr() {
            BoundAddress::Tcp(a) => *a,
            #[cfg(unix)]
            BoundAddress::Unix(p) => panic!("expected TCP, got {}", p.display()),
        };
        Self {
            authority,
            region,
            svc,
            addr,
            _handle: handle,
        }
    }

    fn connect(&self, role: &SvidRole) -> DataClient {
        DataClient::connect_tcp_tls_default_name(self.addr, client_cfg(&self.authority, role))
            .unwrap()
    }

    fn api(&self) -> DataClient {
        self.connect(&SvidRole::api(&self.region, "api-bench"))
    }

    fn worker(&self) -> DataClient {
        self.connect(&SvidRole::worker(&self.region, WORKER_ID))
    }
}

fn make_grant(seq: u64, region: &str, h_ctr: u64, h_dict: u64) -> DataGrant {
    let rw = DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE;
    let mut entries = vec![
        DataGrantEntry::new(h_ctr, ObjectKind::Counter as u8, rw),
        DataGrantEntry::new(h_dict, ObjectKind::Dict as u8, rw),
    ];
    entries.sort_by_key(|e| (e.object_id, e.kind));
    DataGrant {
        kid: 1,
        job_id: JobId::new(0, seq),
        incarnation: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        not_after_unix_ms: SystemClock::new().now_unix_ms() + 3_600_000,
        ephemeral_kinds: 0,
        audience: AUDIENCE.into(),
        namespace: NS.into(),
        holder: SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(region, WORKER_ID))
            .unwrap()
            .to_spiffe_uri(),
        entries,
    }
}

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
            "  {label:<46} {median:>9.1} {unit}  [{min:.1} to {max:.1}]  {:+.1}% vs row 1",
            (median - base) / base * 100.0
        );
    }
}

type Variant<'a> = (String, Box<dyn FnMut() -> f64 + 'a>);

fn rounds(n_rounds: usize, variants: &mut [Variant<'_>]) -> Vec<(String, Vec<f64>)> {
    let n = variants.len();
    let mut out: Vec<(String, Vec<f64>)> = variants
        .iter()
        .map(|(label, _)| (label.clone(), Vec::with_capacity(n_rounds)))
        .collect();
    for round in 0..n_rounds {
        for k in 0..n {
            let at = (round + k) % n;
            out[at].1.push((variants[at].1)());
        }
    }
    out
}

fn bench_five_variants(
    title: &str,
    n_rounds: usize,
    ops_per_round: u64,
    durable: bool,
    home_log: impl DataLog + 'static,
) {
    println!("{title} ({ops_per_round} ops/round, durable={durable})");
    let authority = Arc::new(
        TwoLoopAuthority::new(
            TRUST_DOMAIN,
            now_unix_secs(),
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .unwrap(),
    );
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    let pub_key = issuer.active_public_key();

    let home = BenchNode::start(
        Arc::clone(&authority),
        DataGrantVerifier::new([pub_key]),
        DataServiceConfig {
            region_name: HOME_REGION.into(),
            region_id: 1,
            ..DataServiceConfig::default()
        },
        home_log,
    );
    let proxy_cached = BenchNode::start(
        Arc::clone(&authority),
        DataGrantVerifier::new([pub_key]),
        DataServiceConfig {
            region_name: PROXY_REGION.into(),
            region_id: 2,
            remote_regions: [(HOME_REGION.into(), home.addr.to_string())].into(),
            peer_tls_config: Some(client_cfg(
                &authority,
                &SvidRole::log(PROXY_REGION, DEFAULT_DATA_SVID_SHARD, "proxy-cached"),
            )),
            ..DataServiceConfig::default()
        },
        LocalWalDataLog::in_memory(),
    );
    let proxy_uncached = BenchNode::start(
        Arc::clone(&authority),
        DataGrantVerifier::new([pub_key]),
        DataServiceConfig {
            region_name: PROXY_REGION.into(),
            region_id: 3,
            remote_regions: [(HOME_REGION.into(), home.addr.to_string())].into(),
            peer_tls_config: Some(client_cfg(
                &authority,
                &SvidRole::log(PROXY_REGION, DEFAULT_DATA_SVID_SHARD, "proxy-uncached"),
            )),
            ..DataServiceConfig::default()
        },
        LocalWalDataLog::in_memory(),
    );
    proxy_uncached.svc.set_forwarded_grant_cache(false);

    let mut home_api = home.api();
    let mut pc_api = proxy_cached.api();
    let mut pu_api = proxy_uncached.api();

    let create_global = |p_api: &mut DataClient, kind: ObjectKind, name: &str| {
        let mut req = CreateOrOpenReq::named(kind, NS, name);
        req.consistency = Consistency::Global;
        req.home_region = HOME_REGION.into();
        p_api.create_or_open(&req).unwrap().object_id
    };
    let pc_ctr = create_global(&mut pc_api, ObjectKind::Counter, "ctr");
    let pc_dict = create_global(&mut pc_api, ObjectKind::Dict, "dct");
    let pu_ctr = create_global(&mut pu_api, ObjectKind::Counter, "ctr");
    let pu_dict = create_global(&mut pu_api, ObjectKind::Dict, "dct");
    let h_ctr = home_api
        .open_object(NS, "ctr", Some(ObjectKind::Counter))
        .unwrap()
        .object_id;
    let h_dict = home_api
        .open_object(NS, "dct", Some(ObjectKind::Dict))
        .unwrap()
        .object_id;

    // Local worker on home
    let mut home_worker = home.worker();
    let h_handle = home_worker
        .present_grant(
            &issuer
                .issue(&make_grant(1, HOME_REGION, h_ctr, h_dict))
                .unwrap(),
        )
        .unwrap();
    home_worker.act_under_grant(Some(h_handle));

    // Cached cross-region worker
    let mut pc_worker = proxy_cached.worker();
    let pc_handle = pc_worker
        .present_grant(
            &issuer
                .issue(&make_grant(2, PROXY_REGION, h_ctr, h_dict))
                .unwrap(),
        )
        .unwrap();
    pc_worker.act_under_grant(Some(pc_handle));

    // Uncached cross-region worker
    let mut pu_worker = proxy_uncached.worker();
    let pu_handle = pu_worker
        .present_grant(
            &issuer
                .issue(&make_grant(3, PROXY_REGION, h_ctr, h_dict))
                .unwrap(),
        )
        .unwrap();
    pu_worker.act_under_grant(Some(pu_handle));

    // Warm up pooled connections & cached handle before timing.
    home_api.counter_add(h_ctr, 1, durable).unwrap();
    home_worker.counter_add(h_ctr, 1, durable).unwrap();
    pc_api.counter_add(pc_ctr, 1, durable).unwrap();
    pc_worker.counter_add(pc_ctr, 1, durable).unwrap();
    pu_worker.counter_add(pu_ctr, 1, durable).unwrap();

    println!("  -- CounterAdd --");
    {
        let mut variants: Vec<Variant<'_>> = vec![
            (
                "local ungranted (api -> home)".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(home_api.counter_add(h_ctr, 1, durable).unwrap());
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
            (
                "local granted (worker -> home)".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(home_worker.counter_add(h_ctr, 1, durable).unwrap());
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
            (
                "cross-region ungranted (api -> proxy -> home)".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(pc_api.counter_add(pc_ctr, 1, durable).unwrap());
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
            (
                "cross-region granted cached".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(pc_worker.counter_add(pc_ctr, 1, durable).unwrap());
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
            (
                "cross-region granted raw/uncached".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(pu_worker.counter_add(pu_ctr, 1, durable).unwrap());
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
        ];
        print_rows("us", &mut rounds(n_rounds, &mut variants));
    }

    let val = [7u8; 64];
    println!("  -- DictPut (64B value) --");
    {
        let mut variants: Vec<Variant<'_>> = vec![
            (
                "local ungranted (api -> home)".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(home_api.dict_put(h_dict, &[(b"k", &val)], durable).unwrap());
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
            (
                "local granted (worker -> home)".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(
                            home_worker
                                .dict_put(h_dict, &[(b"k", &val)], durable)
                                .unwrap(),
                        );
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
            (
                "cross-region ungranted (api -> proxy -> home)".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(pc_api.dict_put(pc_dict, &[(b"k", &val)], durable).unwrap());
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
            (
                "cross-region granted cached".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(
                            pc_worker
                                .dict_put(pc_dict, &[(b"k", &val)], durable)
                                .unwrap(),
                        );
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
            (
                "cross-region granted raw/uncached".into(),
                Box::new(|| {
                    let t0 = Instant::now();
                    for _ in 0..ops_per_round {
                        black_box(
                            pu_worker
                                .dict_put(pu_dict, &[(b"k", &val)], durable)
                                .unwrap(),
                        );
                    }
                    t0.elapsed().as_nanos() as f64 / ops_per_round as f64 / 1_000.0
                }),
            ),
        ];
        print_rows("us", &mut rounds(n_rounds, &mut variants));
    }
}

fn part_c(n_rounds: usize) {
    println!(
        "(c) first-presentation cost across regions (synced local WAL on home, {FIRST_PRESENTS_PER_ROUND} ops/round)"
    );
    let dir = temp_dir("first-present");
    let authority = Arc::new(
        TwoLoopAuthority::new(
            TRUST_DOMAIN,
            now_unix_secs(),
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .unwrap(),
    );
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    let pub_key = issuer.active_public_key();

    let home = BenchNode::start(
        Arc::clone(&authority),
        DataGrantVerifier::new([pub_key]),
        DataServiceConfig {
            region_name: HOME_REGION.into(),
            region_id: 1,
            ..DataServiceConfig::default()
        },
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit)
            .expect("open home bench wal"),
    );
    let proxy = BenchNode::start(
        Arc::clone(&authority),
        DataGrantVerifier::new([pub_key]),
        DataServiceConfig {
            region_name: PROXY_REGION.into(),
            region_id: 2,
            remote_regions: [(HOME_REGION.into(), home.addr.to_string())].into(),
            peer_tls_config: Some(client_cfg(
                &authority,
                &SvidRole::log(PROXY_REGION, DEFAULT_DATA_SVID_SHARD, "proxy-first"),
            )),
            ..DataServiceConfig::default()
        },
        LocalWalDataLog::in_memory(),
    );

    let mut home_api = home.api();
    let mut proxy_api = proxy.api();
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, NS, "ctr-first");
    req.consistency = Consistency::Global;
    req.home_region = HOME_REGION.into();
    let p_ctr = proxy_api.create_or_open(&req).unwrap().object_id;
    let h_ctr = home_api
        .open_object(NS, "ctr-first", Some(ObjectKind::Counter))
        .unwrap()
        .object_id;

    // Steady-state cached worker
    let mut steady = proxy.worker();
    let steady_h = steady
        .present_grant(
            &issuer
                .issue(&make_grant(1, PROXY_REGION, h_ctr, h_ctr + 1))
                .unwrap(),
        )
        .unwrap();
    steady.act_under_grant(Some(steady_h));
    steady.counter_add(p_ctr, 1, true).unwrap();

    // Pre-issue grants for brand-new jobs to measure first-presentation across regions.
    let total_new = (n_rounds as u64 + 1) * FIRST_PRESENTS_PER_ROUND;
    let new_grants: Vec<Vec<u8>> = (0..total_new)
        .map(|i| {
            issuer
                .issue(&make_grant(10_000 + i, PROXY_REGION, h_ctr, h_ctr + 1))
                .unwrap()
        })
        .collect();
    let mut first_worker = proxy.worker();
    let mut cursor = 0usize;

    let mut steady_round = || {
        let t0 = Instant::now();
        for _ in 0..FIRST_PRESENTS_PER_ROUND {
            black_box(steady.counter_add(p_ctr, 1, true).unwrap());
        }
        t0.elapsed().as_nanos() as f64 / FIRST_PRESENTS_PER_ROUND as f64 / 1_000.0
    };
    let mut first_round = || {
        if cursor > 0 && cursor.is_multiple_of(3_900) {
            first_worker = proxy.worker();
        }
        // Pre-present on proxy (in-memory) so timing captures home's GrantPresentForwarded +
        // synced WAL_CMD_FENCE_RAISE + durable CounterAdd.
        let mut handles = Vec::with_capacity(FIRST_PRESENTS_PER_ROUND as usize);
        for g in &new_grants[cursor..cursor + FIRST_PRESENTS_PER_ROUND as usize] {
            handles.push(first_worker.present_grant(g).unwrap());
        }
        cursor += FIRST_PRESENTS_PER_ROUND as usize;
        let t0 = Instant::now();
        for h in handles {
            first_worker.act_under_grant(Some(h));
            black_box(first_worker.counter_add(p_ctr, 1, true).unwrap());
        }
        t0.elapsed().as_nanos() as f64 / FIRST_PRESENTS_PER_ROUND as f64 / 1_000.0
    };

    // Warm up one round.
    steady_round();
    first_round();

    let mut variants: Vec<Variant<'_>> = vec![
        (
            "steady-state cached forwarded durable CounterAdd".into(),
            Box::new(&mut steady_round),
        ),
        (
            "first-present + home fence raise + durable CounterAdd".into(),
            Box::new(&mut first_round),
        ),
    ];
    print_rows("us", &mut rounds(n_rounds, &mut variants));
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
            eprintln!("usage: cross_region_grant [--rounds <n>]");
            std::process::exit(1);
        }
    };
    assert!(n_rounds > 0, "--rounds must be at least 1");
    println!(
        "cross_region_grant: {n_rounds} rounds; each row is median [min to max] over loopback mTLS"
    );

    bench_five_variants(
        "(a) non-durable CounterAdd & DictPut over loopback mTLS",
        n_rounds,
        NONDURABLE_OPS_PER_ROUND,
        false,
        LocalWalDataLog::in_memory(),
    );

    let dir = temp_dir("durable-wal");
    bench_five_variants(
        "(b) durable CounterAdd & DictPut (synced local WAL) over loopback mTLS",
        n_rounds,
        DURABLE_OPS_PER_ROUND,
        true,
        LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit)
            .expect("open durable bench wal"),
    );

    part_c(n_rounds);
}
