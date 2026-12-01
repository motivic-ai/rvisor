#![forbid(unsafe_code)]

//! Smoke and unit tests for the `volume_saturation` benchmark harness logic.
//!
//! Includes `benches/volume_saturation/core.rs` directly so record framing, percentile math,
//! scenario runners, and post-run verification stay tested under `cargo test --workspace`.

#[allow(dead_code)]
#[path = "../benches/volume_saturation/core.rs"]
mod volsat_core;

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    BoundAddress, ListenEndpoint, LocalWalVolumeLog, ROOT_INODE, SystemClock, VolumeConfig,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeServer, VolumeServerHandle,
    VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, PlacementEpoch};

use volsat_core::{
    COUNTER_RECORD_LEN, PAGE_BYTES, RecordHeader, RunParams, ScenarioKind,
    decode_and_verify_counter_record, decode_and_verify_page_record,
    decode_and_verify_subpage_record, encode_counter_record, encode_page_record,
    encode_subpage_record, median_f64, min_max_f64, now_unix_ns, open_tcp_mount, percentile_ns,
    run_observer, run_verifier, run_writer, summarize_tto,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-volsat-smoke-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct InProcessVolumeServer {
    _tmp: TempDir,
    blob_dir: PathBuf,
    service: Arc<VolumeService>,
    _server: VolumeServerHandle,
    addr: SocketAddr,
    volume_id: u64,
}

impl InProcessVolumeServer {
    fn start(label: &str, volume_id: u64) -> Self {
        let tmp = TempDir::new(label);
        let blob_dir = tmp.path().join("blobs");
        let wal_dir = tmp.path().join("wal");
        fs::create_dir_all(&blob_dir).expect("create blob dir");
        fs::create_dir_all(&wal_dir).expect("create wal dir");

        let store: Arc<dyn BlobStore> =
            Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
        let wal = Arc::new(LocalWalVolumeLog::open(&wal_dir).expect("open LocalWalVolumeLog"));
        let service = Arc::new(
            VolumeService::open(
                store,
                wal,
                Arc::new(SystemClock),
                None,
                VolumeServiceConfig::default(),
            )
            .expect("open VolumeService"),
        );
        service
            .create_volume(volume_id, VolumeConfig::default())
            .expect("create volume");

        let server = VolumeServer::bind(
            ListenEndpoint::Tcp("127.0.0.1:0".into()),
            Arc::clone(&service),
        )
        .expect("bind in-process VolumeServer")
        .spawn();
        let addr = match *server.bound_addr() {
            BoundAddress::Tcp(sa) => sa,
            #[cfg(unix)]
            BoundAddress::Unix(ref p) => panic!("expected TCP listener, got {}", p.display()),
        };

        Self {
            _tmp: tmp,
            blob_dir,
            service,
            _server: server,
            addr,
            volume_id,
        }
    }

    fn create_shared_file(&self, name: &str) -> u64 {
        let (sid, _, _) = self
            .service
            .open_session(self.volume_id, JobId::new(1, 1), PlacementEpoch(1), vec![])
            .expect("open admin session");
        match self
            .service
            .execute(VolumeRequestEnvelope {
                session_id: sid,
                seq: 1,
                request: VolumeRequest::Create {
                    parent: ROOT_INODE,
                    name: name.to_owned(),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    exclusive: true,
                },
            })
            .expect("create shared file")
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected Create response: {other:?}"),
        }
    }
}

#[test]
fn record_checksum_roundtrip_and_corruption_detection() {
    let hdr = RecordHeader::new(7, 42, 1_700_000_000_000, 4096);
    let raw = hdr.encode();
    let decoded = RecordHeader::decode_and_verify(&raw, 4096).expect("valid header");
    assert_eq!(decoded, hdr);

    // Wrong context (offset/counter mismatch) must fail checksum.
    assert!(RecordHeader::decode_and_verify(&raw, 8192).is_err());

    // Single bit flip in payload must fail checksum.
    let mut flipped = raw;
    flipped[10] ^= 0x01;
    assert!(RecordHeader::decode_and_verify(&flipped, 4096).is_err());

    // Bad magic must fail.
    let mut bad_magic = raw;
    bad_magic[0] ^= 0xff;
    assert!(RecordHeader::decode_and_verify(&bad_magic, 4096).is_err());

    // Full 4 KiB page record detects torn trailer.
    let mut page = [0u8; PAGE_BYTES];
    let phdr = encode_page_record(&mut page, 3, 99, 123456, 0);
    assert_eq!(
        decode_and_verify_page_record(&page, 0).expect("valid page"),
        phdr
    );
    page[PAGE_BYTES - 1] ^= 0x80;
    assert!(decode_and_verify_page_record(&page, 0).is_err());

    // Sub-page 64-byte slot record detects torn trailer.
    let mut slot = [0u8; 64];
    let shdr = encode_subpage_record(&mut slot, 5, 11, 999, 320);
    assert_eq!(
        decode_and_verify_subpage_record(&slot, 320).expect("valid subpage"),
        shdr
    );
    slot[63] ^= 0x01;
    assert!(decode_and_verify_subpage_record(&slot, 320).is_err());

    // Counter record hashes the counter value into the checksum.
    let mut counter_rec = encode_counter_record(123, 2, 17, 555_555);
    assert_eq!(counter_rec.len(), COUNTER_RECORD_LEN);
    let (val, chdr) = decode_and_verify_counter_record(&counter_rec).expect("valid counter record");
    assert_eq!(val, 123);
    assert_eq!(chdr.unwrap().writer_id, 2);
    assert_eq!(chdr.unwrap().seq, 17);
    counter_rec[0] ^= 0x01;
    assert!(decode_and_verify_counter_record(&counter_rec).is_err());
}

#[test]
fn percentile_and_summary_math() {
    assert_eq!(percentile_ns(&[], 0.99), 0);
    assert_eq!(percentile_ns(&[42], 0.50), 42);
    assert_eq!(percentile_ns(&[42], 0.99), 42);

    let vals: Vec<u64> = (1..=100).rev().map(|x| x * 1_000_000).collect();
    assert_eq!(percentile_ns(&vals, 0.0), 1_000_000);
    assert_eq!(percentile_ns(&vals, 0.50), 51_000_000);
    assert_eq!(percentile_ns(&vals, 0.95), 95_000_000);
    assert_eq!(percentile_ns(&vals, 0.99), 99_000_000);
    assert_eq!(percentile_ns(&vals, 1.0), 100_000_000);

    let summary = summarize_tto(&vals);
    assert_eq!(summary.count, 100);
    assert!((summary.p50_ms - 51.0).abs() < 1e-9);
    assert!((summary.p95_ms - 95.0).abs() < 1e-9);
    assert!((summary.p99_ms - 99.0).abs() < 1e-9);
    assert!((summary.max_ms - 100.0).abs() < 1e-9);

    assert!((median_f64(&[10.0, 30.0, 20.0]) - 20.0).abs() < 1e-9);
    assert!((median_f64(&[10.0, 40.0, 20.0, 30.0]) - 25.0).abs() < 1e-9);
    assert_eq!(min_max_f64(&[5.0, 1.0, 9.0, 3.0]), (1.0, 9.0));
}

#[test]
fn verifier_detects_hand_made_lost_write() {
    let srv = InProcessVolumeServer::start("lost-write", 9101);
    let subpage_ino = srv.create_shared_file("hot_subpage.bin");
    let counter_ino = srv.create_shared_file("counter.bin");

    // 1. Sub-page lost write: writer 0 publishes seq=1, writer 1 never publishes,
    //    but verifier expects writer 0 at seq=2 and writer 1 at seq=1.
    let writer = open_tcp_mount(srv.addr, &srv.blob_dir, srv.volume_id, JobId::new(2, 1))
        .expect("mount writer");
    let h = writer
        .open(subpage_ino, rvisor_warden_volume::OpenFlags::SHARED_WRITE)
        .expect("open subpage");
    let mut slot = [0u8; 64];
    encode_subpage_record(&mut slot, 0, 1, now_unix_ns(), 0);
    writer.write(h, 0, &slot).expect("write subpage");
    writer.fsync(h).expect("fsync subpage");
    writer.close(h).expect("close subpage");

    let verifier = open_tcp_mount(srv.addr, &srv.blob_dir, srv.volume_id, JobId::new(3, 1))
        .expect("mount verifier");
    let subpage_params = RunParams {
        scenario: ScenarioKind::HotExtentSubpage,
        writer_count: 2,
        op_size_bytes: 64,
        shared_inode: subpage_ino,
        start_unix_ns: 0,
        warmup_ms: 0,
        window_ms: 0,
    };
    let ok_rep = run_verifier(&verifier, &subpage_params, &[(0, 1), (1, 0)]).expect("verify ok");
    assert_eq!(ok_rep.lost_count, 0, "expected clean verify: {ok_rep:?}");

    let lost_rep =
        run_verifier(&verifier, &subpage_params, &[(0, 2), (1, 1)]).expect("verify lost");
    assert_eq!(
        lost_rep.lost_count, 2,
        "expected 2 lost writes: {lost_rep:?}"
    );
    assert_eq!(lost_rep.details.len(), 2);

    // 2. Counter lost increment: file holds counter=5, verifier expects 7.
    let ch = writer
        .open(counter_ino, rvisor_warden_volume::OpenFlags::SHARED_WRITE)
        .expect("open counter");
    let rec = encode_counter_record(5, 0, 5, now_unix_ns());
    writer.write(ch, 0, &rec).expect("write counter");
    writer.fsync(ch).expect("fsync counter");
    writer.close(ch).expect("close counter");

    let counter_params = RunParams {
        scenario: ScenarioKind::LockedCounter,
        writer_count: 2,
        op_size_bytes: 8,
        shared_inode: counter_ino,
        start_unix_ns: 0,
        warmup_ms: 0,
        window_ms: 0,
    };
    let lost_counter =
        run_verifier(&verifier, &counter_params, &[(0, 5), (1, 2)]).expect("verify lost counter");
    assert_eq!(
        lost_counter.lost_count, 2,
        "expected diff of 2 lost increments: {lost_counter:?}"
    );
    assert!(!lost_counter.details.is_empty());
}

#[test]
fn smoke_locked_counter_zero_lost_writes() {
    let srv = InProcessVolumeServer::start("smoke-counter", 9201);
    let shared_inode = srv.create_shared_file("counter.bin");
    let writers = 2u32;
    let params = RunParams {
        scenario: ScenarioKind::LockedCounter,
        writer_count: writers,
        op_size_bytes: 8,
        shared_inode,
        start_unix_ns: now_unix_ns().saturating_add(40_000_000),
        warmup_ms: 50,
        window_ms: 250,
    };

    let (writer_reports, observer_report) = thread::scope(|s| {
        let w_handles: Vec<_> = (0..writers)
            .map(|wid| {
                let p = params.clone();
                let addr = srv.addr;
                let blob_dir = srv.blob_dir.clone();
                let vol_id = srv.volume_id;
                s.spawn(move || {
                    let m =
                        open_tcp_mount(addr, &blob_dir, vol_id, JobId::new(2, 10 + u64::from(wid)))
                            .expect("open writer mount");
                    run_writer(&m, wid, &p).expect("run locked_counter writer")
                })
            })
            .collect();

        let obs_handle = {
            let p = params.clone();
            let addr = srv.addr;
            let blob_dir = srv.blob_dir.clone();
            let vol_id = srv.volume_id;
            s.spawn(move || {
                let m = open_tcp_mount(addr, &blob_dir, vol_id, JobId::new(2, 100))
                    .expect("open observer mount");
                run_observer(&m, 0, &p).expect("run locked_counter observer")
            })
        };

        let w_reps: Vec<_> = w_handles.into_iter().map(|h| h.join().unwrap()).collect();
        let o_rep = obs_handle.join().unwrap();
        (w_reps, o_rep)
    });

    let total_measured: u64 = writer_reports.iter().map(|w| w.measured_ops).sum();
    assert!(
        total_measured > 0,
        "expected > 0 acknowledged locked_counter ops, got 0: {writer_reports:?}"
    );
    assert_eq!(
        observer_report.corrupt_records, 0,
        "observer saw corrupt counter records: {:?}",
        observer_report.corrupt_details
    );

    let expected: Vec<(u32, u64)> = writer_reports
        .iter()
        .map(|w| (w.writer_id, w.total_acked_seq))
        .collect();
    let verifier_mount = open_tcp_mount(srv.addr, &srv.blob_dir, srv.volume_id, JobId::new(3, 1))
        .expect("open verifier mount");
    let vrep = run_verifier(&verifier_mount, &params, &expected).expect("run verifier");
    assert_eq!(
        vrep.lost_count, 0,
        "locked_counter smoke reported lost writes: {vrep:?}"
    );
}

#[test]
fn smoke_hot_extent_subpage_zero_lost_writes() {
    let srv = InProcessVolumeServer::start("smoke-subpage", 9202);
    let shared_inode = srv.create_shared_file("hot_subpage.bin");
    let writers = 4u32;
    let params = RunParams {
        scenario: ScenarioKind::HotExtentSubpage,
        writer_count: writers,
        op_size_bytes: 64,
        shared_inode,
        start_unix_ns: now_unix_ns().saturating_add(40_000_000),
        warmup_ms: 50,
        window_ms: 250,
    };

    let (writer_reports, observer_report) = thread::scope(|s| {
        let w_handles: Vec<_> = (0..writers)
            .map(|wid| {
                let p = params.clone();
                let addr = srv.addr;
                let blob_dir = srv.blob_dir.clone();
                let vol_id = srv.volume_id;
                s.spawn(move || {
                    let m =
                        open_tcp_mount(addr, &blob_dir, vol_id, JobId::new(2, 20 + u64::from(wid)))
                            .expect("open writer mount");
                    run_writer(&m, wid, &p).expect("run hot_extent_subpage writer")
                })
            })
            .collect();

        let obs_handle = {
            let p = params.clone();
            let addr = srv.addr;
            let blob_dir = srv.blob_dir.clone();
            let vol_id = srv.volume_id;
            s.spawn(move || {
                let m = open_tcp_mount(addr, &blob_dir, vol_id, JobId::new(2, 200))
                    .expect("open observer mount");
                run_observer(&m, 0, &p).expect("run hot_extent_subpage observer")
            })
        };

        let w_reps: Vec<_> = w_handles.into_iter().map(|h| h.join().unwrap()).collect();
        let o_rep = obs_handle.join().unwrap();
        (w_reps, o_rep)
    });

    let total_measured: u64 = writer_reports.iter().map(|w| w.measured_ops).sum();
    assert!(
        total_measured > 0,
        "expected > 0 acknowledged hot_extent_subpage ops, got 0: {writer_reports:?}"
    );
    assert_eq!(
        observer_report.corrupt_records, 0,
        "observer saw corrupt subpage records: {:?}",
        observer_report.corrupt_details
    );

    let expected: Vec<(u32, u64)> = writer_reports
        .iter()
        .map(|w| (w.writer_id, w.total_acked_seq))
        .collect();
    let verifier_mount = open_tcp_mount(srv.addr, &srv.blob_dir, srv.volume_id, JobId::new(3, 1))
        .expect("open verifier mount");
    let vrep = run_verifier(&verifier_mount, &params, &expected).expect("run verifier");
    assert_eq!(
        vrep.lost_count, 0,
        "hot_extent_subpage smoke reported lost writes: {vrep:?}"
    );
}
