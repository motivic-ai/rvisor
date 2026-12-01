#![forbid(unsafe_code)]

//! End-to-end integration tests for polling real `rvisor-infra-data` `QueueStatsV2`
//! into [`PoolLoad::Function`], [`PoolSignals`], and [`PoolAutoscaler`].

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_infra_autoscaler::{
    CapacityPool, ClassSignals, FleetSignals, FunctionPoolTarget, FunctionQueueSource,
    PoolAutoscaler, PoolLoad, PoolReason, PoolScalerConfig, PoolSignals, PoolSpec,
    QueueSignalPoller, ShapeClassSpec,
};
use rvisor_infra_data::proto::{encode_error_payload, read_raw_frame, write_frame};
use rvisor_infra_data::{
    BinWriter, CreateOrOpenReq, DataClient, DataError, DataServer, DataServerHandle, DataService,
    DataServiceConfig, DurabilityMode, FrameHeader, ListenEndpoint, LocalWalDataLog, ObjectKind,
    QueueStatsResp, StatusCode, SystemClock,
};
use rvisor_protocol::{HostArch, ShapeClassId};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-autoscaler-queue-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct TestDataServer {
    _tmp: TempDirGuard,
    handle: DataServerHandle,
}

impl TestDataServer {
    fn start(tag: &str) -> Self {
        let tmp = TempDirGuard::new(tag);
        let log = Arc::new(
            LocalWalDataLog::open(tmp.path().join("wal"), DurabilityMode::WalBuffered)
                .expect("open wal"),
        );
        let blob_store =
            Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
        let svc = Arc::new(
            DataService::open(
                DataServiceConfig::default(),
                log,
                blob_store as Arc<dyn BlobStore>,
                Arc::new(SystemClock::new()),
            )
            .expect("open data service"),
        );
        let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind data server")
            .spawn();
        Self { _tmp: tmp, handle }
    }

    fn addr_string(&self) -> String {
        self.handle.bound_addr().to_string()
    }

    fn client(&self) -> DataClient {
        DataClient::connect(self.handle.bound_addr()).expect("connect test client")
    }
}

fn class_spec(id: ShapeClassId) -> ShapeClassSpec {
    ShapeClassSpec {
        id,
        name: "x86-fn".to_owned(),
        arch: HostArch::X86_64,
        requires_kvm: false,
        gpu: None,
        pool: CapacityPool::OnDemand,
        worker_cpu_millis: 4_000,
        worker_memory_mib: 8_192,
        default_notice_ms: 0,
        instance_type: "c7i.xlarge".to_owned(),
        min_workers: 0,
        max_workers: 8,
    }
}

fn fleet_with(id: ShapeClassId) -> FleetSignals {
    let mut fleet = FleetSignals::new(0);
    fleet.insert_class(class_spec(id), ClassSignals::empty(id));
    fleet
}

fn pool_spec(config: PoolScalerConfig, class: ShapeClassId) -> PoolSpec {
    PoolSpec {
        config,
        shape_class: class,
        replica_cpu_millis: 1_000,
        replica_memory_mib: 1_024,
    }
}

#[test]
fn pool_load_from_queue_stats_maps_fields() {
    let resp = QueueStatsResp {
        queued: 7,
        in_flight: 3,
        total_enqueued: 100,
        total_acked: 90,
        total_redelivered: 2,
        single_reader: false,
        oldest_queued_age: Some(Duration::from_millis(250)),
        total_expired: 0,
    };
    assert_eq!(
        PoolLoad::from_queue_stats(&resp),
        PoolLoad::Function {
            queued: 7,
            in_flight: 3,
            oldest_queued_age: Some(Duration::from_millis(250)),
        }
    );
}

#[test]
fn real_queue_stats_v2_drives_scale_from_zero_queue_age_and_scaledown() {
    let srv = TestDataServer::start("lifecycle");
    let mut admin = srv.client();
    let queue = admin
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "fn-app",
            "resize-jobs",
        ))
        .expect("create queue");
    let queue_id = queue.object_id;

    let mut poller = QueueSignalPoller::connect(srv.addr_string()).expect("connect poller");

    // 1. Empty queue poll.
    let before = Instant::now();
    let (empty_load, sampled_at) = poller.poll_queue(queue_id).expect("poll empty queue");
    let after = Instant::now();
    assert!(sampled_at >= before && sampled_at <= after);
    assert_eq!(
        empty_load,
        PoolLoad::Function {
            queued: 0,
            in_flight: 0,
            oldest_queued_age: None,
        }
    );

    let class = 10;
    let config = PoolScalerConfig {
        target_concurrency: 10,
        min_replicas: 0,
        max_replicas: 8,
        scaleup_window: Duration::ZERO,
        scaledown_window: Duration::from_millis(60),
        stale_after: Duration::from_secs(5),
        queue_age_target: Some(Duration::from_millis(80)),
        ..PoolScalerConfig::default()
    };
    let mut autoscaler = PoolAutoscaler::new();
    autoscaler
        .upsert_pool("fn-resize", pool_spec(config, class))
        .expect("upsert pool");

    // 2. Enqueue 1 message while at 0 replicas -> immediate ScaleFromZero.
    admin
        .queue_put_batch(queue_id, &[b"job-1".as_slice()], false)
        .expect("enqueue job-1");

    let target_zero = FunctionPoolTarget {
        queue_object_id: queue_id,
        ready_replicas: 0,
        starting_replicas: 0,
        draining_replicas: 0,
    };
    let sig_zero = poller.poll_pool(target_zero).expect("poll at 0 replicas");
    assert!(matches!(
        sig_zero.load,
        PoolLoad::Function {
            queued: 1,
            in_flight: 0,
            oldest_queued_age: Some(_),
        }
    ));

    let mut fleet = fleet_with(class);
    let decisions = autoscaler.tick(
        sig_zero.sampled_at,
        &BTreeMap::from([("fn-resize".to_owned(), sig_zero)]),
        &mut fleet,
    );
    let d0 = decisions["fn-resize"];
    assert_eq!(d0.desired_replicas, 1);
    assert_eq!(d0.replicas_to_start(), 1);
    assert_eq!(d0.reason, PoolReason::ScaleFromZero);
    assert_eq!(fleet.classes[&class].queue_depth, 1);

    // 3. With 1 ready replica and target_concurrency = 10, 1 queued message is well below the
    //    concurrency target; after waiting >80ms, real oldest_queued_age >= 80ms must scale 1 -> 2.
    thread::sleep(Duration::from_millis(100));
    let target_one = FunctionPoolTarget {
        queue_object_id: queue_id,
        ready_replicas: 1,
        starting_replicas: 0,
        draining_replicas: 0,
    };
    let sig_aged = poller.poll_pool(target_one).expect("poll aged queue");
    match sig_aged.load {
        PoolLoad::Function {
            queued,
            in_flight,
            oldest_queued_age,
        } => {
            assert_eq!(queued, 1);
            assert_eq!(in_flight, 0);
            let age = oldest_queued_age.expect("oldest_queued_age present");
            assert!(
                age >= Duration::from_millis(80),
                "expected oldest_queued_age >= 80ms, got {age:?}"
            );
        }
        other => panic!("expected PoolLoad::Function, got {other:?}"),
    }

    let mut fleet = fleet_with(class);
    let d1 = autoscaler.tick(
        sig_aged.sampled_at,
        &BTreeMap::from([("fn-resize".to_owned(), sig_aged)]),
        &mut fleet,
    )["fn-resize"];
    assert_eq!(d1.current_replicas, 1);
    assert_eq!(d1.desired_replicas, 2);
    assert_eq!(d1.replicas_to_start(), 1);
    assert_eq!(d1.reason, PoolReason::ScaleUp);

    // 4. Pull (queue_get) -> queued == 0, in_flight == 1, oldest_queued_age == None.
    let deliveries = admin
        .queue_get(queue_id, "worker-1", 10, 0, 30_000, false)
        .expect("queue_get");
    assert_eq!(deliveries.len(), 1);

    let (in_flight_load, _) = poller.poll_queue(queue_id).expect("poll in-flight");
    assert_eq!(
        in_flight_load,
        PoolLoad::Function {
            queued: 0,
            in_flight: 1,
            oldest_queued_age: None,
        }
    );

    // 5. Ack (queue_ack) -> queued == 0, in_flight == 0, oldest_queued_age == None -> scale down
    //    after scaledown_window.
    let acked = admin
        .queue_ack(queue_id, &[deliveries[0].delivery_id], false)
        .expect("queue_ack");
    assert_eq!(acked, 1);

    let target_two = FunctionPoolTarget {
        queue_object_id: queue_id,
        ready_replicas: 2,
        starting_replicas: 0,
        draining_replicas: 0,
    };
    let sig_idle_1 = poller.poll_pool(target_two).expect("poll idle 1");
    assert_eq!(
        sig_idle_1.load,
        PoolLoad::Function {
            queued: 0,
            in_flight: 0,
            oldest_queued_age: None,
        }
    );

    let mut fleet = fleet_with(class);
    let d_hold = autoscaler.tick(
        sig_idle_1.sampled_at,
        &BTreeMap::from([("fn-resize".to_owned(), sig_idle_1)]),
        &mut fleet,
    )["fn-resize"];
    assert_eq!(d_hold.desired_replicas, 2);
    assert_eq!(d_hold.reason, PoolReason::HeldByScaleDownWindow);

    thread::sleep(Duration::from_millis(80));
    let sig_idle_2 = poller.poll_pool(target_two).expect("poll idle 2");
    assert_eq!(
        sig_idle_2.load,
        PoolLoad::Function {
            queued: 0,
            in_flight: 0,
            oldest_queued_age: None,
        }
    );

    let mut fleet = fleet_with(class);
    let d_down = autoscaler.tick(
        sig_idle_2.sampled_at,
        &BTreeMap::from([("fn-resize".to_owned(), sig_idle_2)]),
        &mut fleet,
    )["fn-resize"];
    assert_eq!(d_down.desired_replicas, 0);
    assert_eq!(d_down.replicas_to_stop(), 2);
    assert_eq!(d_down.reason, PoolReason::ScaleDown);
}

#[test]
fn per_pool_error_isolation_and_stale_signal_fallback() {
    let srv = TestDataServer::start("error-isolation");
    let mut admin = srv.client();

    let good_q = admin
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "fn-app",
            "good-queue",
        ))
        .expect("create good queue")
        .object_id;
    let doomed_q = admin
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "fn-app",
            "doomed-queue",
        ))
        .expect("create doomed queue")
        .object_id;

    let class = 20;
    let config = PoolScalerConfig {
        target_concurrency: 2,
        stale_after: Duration::from_millis(60),
        scaledown_window: Duration::from_millis(30),
        ..PoolScalerConfig::default()
    };
    let mut autoscaler = PoolAutoscaler::new();
    autoscaler
        .upsert_pool("good", pool_spec(config.clone(), class))
        .expect("upsert good");
    autoscaler
        .upsert_pool("doomed", pool_spec(config, class))
        .expect("upsert doomed");

    let mut poller = QueueSignalPoller::new(srv.addr_string());

    // Both pools start healthy and polled into the live signal map.
    let mut signals: BTreeMap<String, PoolSignals> = BTreeMap::new();
    let targets = BTreeMap::from([
        (
            "good".to_owned(),
            FunctionPoolTarget {
                queue_object_id: good_q,
                ready_replicas: 0,
                starting_replicas: 0,
                draining_replicas: 0,
            },
        ),
        (
            "doomed".to_owned(),
            FunctionPoolTarget {
                queue_object_id: doomed_q,
                ready_replicas: 2,
                starting_replicas: 0,
                draining_replicas: 0,
            },
        ),
    ]);
    let errs = poller.poll_into(&targets, &mut signals);
    assert!(errs.is_empty(), "expected no errors on healthy tick");
    let mut fleet = fleet_with(class);
    autoscaler.tick(Instant::now(), &signals, &mut fleet);

    // Delete `doomed_q` and enqueue work on `good_q`.
    assert!(admin.delete_object(doomed_q).expect("delete doomed queue"));
    admin
        .queue_put_batch(
            good_q,
            &[b"a".as_slice(), b"b".as_slice(), b"c".as_slice()],
            false,
        )
        .expect("enqueue good");

    // Batch poll isolates the NotFound error while `good` still succeeds.
    let batch = poller.poll_batch(&targets);
    assert!(matches!(
        batch.errors.get("doomed"),
        Some(DataError::NotFound(_))
    ));
    assert!(!batch.errors.contains_key("good"));
    assert!(matches!(
        batch.signals.get("good").map(|s| s.load),
        Some(PoolLoad::Function {
            queued: 3,
            in_flight: 0,
            oldest_queued_age: Some(_),
        })
    ));

    // Wait past `stale_after`, then poll_into: `good` gets fresh signals and scales from zero,
    // while `doomed` keeps its old sample and falls back to `PoolReason::StaleSignals`.
    thread::sleep(Duration::from_millis(80));
    let errs = poller.poll_into(&targets, &mut signals);
    assert!(matches!(errs.get("doomed"), Some(DataError::NotFound(_))));
    assert!(!errs.contains_key("good"));

    let mut fleet = fleet_with(class);
    let decisions = autoscaler.tick(Instant::now(), &signals, &mut fleet);
    assert_eq!(decisions["good"].desired_replicas, 2);
    assert_eq!(decisions["good"].reason, PoolReason::ScaleFromZero);
    assert_eq!(decisions["doomed"].desired_replicas, 2);
    assert_eq!(decisions["doomed"].reason, PoolReason::StaleSignals);
}

#[test]
fn poller_follows_not_leader_redirect_and_reuses_leader_connection() {
    let leader = TestDataServer::start("redirect-leader");
    let leader_addr = leader.addr_string();
    let mut admin = leader.client();
    let queue_id = admin
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "fn-app",
            "redirected",
        ))
        .expect("create queue")
        .object_id;
    admin
        .queue_put_batch(queue_id, &[b"x".as_slice(), b"y".as_slice()], false)
        .expect("enqueue");

    // Spawn a minimal one-shot TCP responder that replies `NotLeader` with `leader_addr`.
    let follower_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock follower");
    let follower_addr = follower_listener.local_addr().expect("follower local_addr");
    let redirect_target = leader_addr.clone();
    let follower_thread = thread::spawn(move || {
        let (mut stream, _) = follower_listener.accept().expect("accept follower conn");
        let mut req_buf = Vec::new();
        let raw = read_raw_frame(&mut stream, &mut req_buf)
            .expect("read req frame")
            .expect("non-eof");
        let req_hdr = raw.validate(false).expect("validate req header");
        let mut err_payload = BinWriter::new();
        encode_error_payload(
            &DataError::NotLeader {
                leader_addr: redirect_target,
                msg: "follow leader".into(),
            },
            &mut err_payload,
        );
        let resp_hdr = FrameHeader::response(
            req_hdr.opcode,
            StatusCode::NotLeader,
            req_hdr.stream_id,
            err_payload.len() as u32,
        );
        write_frame(&mut stream, &resp_hdr, err_payload.as_slice()).expect("write redirect");
        stream.flush().expect("flush redirect");
    });

    let mut poller = QueueSignalPoller::new(follower_addr.to_string())
        .with_timeout(Some(Duration::from_secs(5)));
    let (load, _) = FunctionQueueSource::poll_queue(&mut poller, queue_id)
        .expect("poll should redirect to leader");
    assert_eq!(poller.endpoint(), leader_addr);
    assert!(matches!(
        load,
        PoolLoad::Function {
            queued: 2,
            in_flight: 0,
            oldest_queued_age: Some(_),
        }
    ));

    follower_thread.join().expect("join mock follower");

    // Subsequent poll reuses the redirected leader directly (mock follower is already gone).
    let (load2, _) = poller.poll_queue(queue_id).expect("poll leader directly");
    assert!(matches!(
        load2,
        PoolLoad::Function {
            queued: 2,
            in_flight: 0,
            oldest_queued_age: Some(_),
        }
    ));
}
