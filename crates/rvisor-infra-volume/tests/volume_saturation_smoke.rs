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
    BlockDeviceSysfs, COUNTER_RECORD_LEN, PAGE_BYTES, RecordHeader, RunParams, ScenarioKind,
    decode_and_verify_counter_record, decode_and_verify_page_record,
    decode_and_verify_subpage_record, derive_storage_label_with_lookup, encode_counter_record,
    encode_page_record, encode_subpage_record, format_host_counts, host_label, median_f64,
    min_max_f64, normalize_s3_run_prefix, now_unix_ns, open_tcp_mount, parent_block_device_name,
    percentile_ns, plan_host_placement, run_observer, run_verifier, run_writer, summarize_tto,
    summarize_tto_i64,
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

#[test]
fn host_placement_round_robin_and_verifier_separation() {
    // 1 host: everything lands on host 0.
    let p1 = plan_host_placement(1, 4, 2);
    assert_eq!(p1.writer_hosts, vec![0, 0, 0, 0]);
    assert_eq!(p1.reader_hosts, vec![0, 0]);
    assert_eq!(p1.writers_per_host, vec![4]);
    assert_eq!(p1.readers_per_host, vec![2]);
    assert_eq!(p1.verifier_host, 0);
    assert_eq!(format_host_counts(&p1.writers_per_host), "4");
    assert_eq!(format_host_counts(&p1.readers_per_host), "2");

    // 2 hosts: writers start at host A (0), readers start at host B (1), verifier on host B (1).
    let p2_single = plan_host_placement(2, 1, 1);
    assert_eq!(p2_single.writer_hosts, vec![0]);
    assert_eq!(p2_single.reader_hosts, vec![1]);
    assert_eq!(format_host_counts(&p2_single.writers_per_host), "1/0");
    assert_eq!(format_host_counts(&p2_single.readers_per_host), "0/1");
    assert_ne!(p2_single.verifier_host, p2_single.writer_hosts[0]);

    let p2 = plan_host_placement(2, 5, 4);
    assert_eq!(p2.writer_hosts, vec![0, 1, 0, 1, 0]);
    assert_eq!(p2.reader_hosts, vec![1, 0, 1, 0]);
    assert_eq!(format_host_counts(&p2.writers_per_host), "3/2");
    assert_eq!(format_host_counts(&p2.readers_per_host), "2/2");
    assert_eq!(p2.verifier_host, 1);
    // Every writer has at least one reader on a different host.
    for &wh in &p2.writer_hosts {
        assert!(p2.reader_hosts.iter().any(|&rh| rh != wh));
    }

    // 3 hosts.
    let p3 = plan_host_placement(3, 4, 3);
    assert_eq!(p3.writer_hosts, vec![0, 1, 2, 0]);
    assert_eq!(p3.reader_hosts, vec![1, 2, 0]);
    assert_eq!(format_host_counts(&p3.writers_per_host), "2/1/1");
    assert_eq!(format_host_counts(&p3.readers_per_host), "1/1/1");
    assert_eq!(p3.verifier_host, 1);
    assert_eq!(host_label(0), "hostA");
    assert_eq!(host_label(1), "hostB");
}

#[test]
fn storage_label_derivation_from_proc_mounts() {
    let sample_mounts = "\
/dev/root / ext4 rw,relatime,discard,errors=remount-ro,commit=30 0 0
tmpfs /dev/shm tmpfs rw,nosuid,nodev 0 0
/dev/md0 /data/nvme xfs rw,noatime,inode64 0 0
/dev/nvme0n1p1 /data ext4 rw,noatime 0 0
";

    let lookup = |dev: &str| -> BlockDeviceSysfs {
        match dev {
            "md0" => BlockDeviceSysfs {
                model: None,
                md_level: Some("raid0".to_owned()),
                slaves: vec![
                    "nvme1n1".to_owned(),
                    "nvme2n1".to_owned(),
                    "nvme3n1".to_owned(),
                ],
            },
            "nvme1n1" | "nvme2n1" | "nvme3n1" => BlockDeviceSysfs {
                model: Some("Amazon EC2 NVMe Instance Storage".to_owned()),
                md_level: None,
                slaves: Vec::new(),
            },
            "nvme0n1" => BlockDeviceSysfs {
                model: Some("Amazon Elastic Block Store".to_owned()),
                md_level: None,
                slaves: Vec::new(),
            },
            _ => BlockDeviceSysfs::default(),
        }
    };

    assert_eq!(parent_block_device_name("nvme0n1p1"), "nvme0n1");
    assert_eq!(parent_block_device_name("sda1"), "sda");
    assert_eq!(parent_block_device_name("md0"), "md0");

    let md_label = derive_storage_label_with_lookup(
        sample_mounts,
        Path::new("/data/nvme/volsat/run1"),
        None,
        lookup,
    );
    assert_eq!(md_label, "xfs on md raid0 of NVMe instance storage");
    assert!(!md_label.contains('/'));

    let root_label = derive_storage_label_with_lookup(
        sample_mounts,
        Path::new("/tmp/volsat"),
        Some("nvme0n1"),
        lookup,
    );
    assert_eq!(root_label, "ext4 on network block storage");
    assert!(!root_label.contains('/'));

    let part_label =
        derive_storage_label_with_lookup(sample_mounts, Path::new("/data/state"), None, lookup);
    assert_eq!(part_label, "ext4 on network block storage");

    let tmpfs_label =
        derive_storage_label_with_lookup(sample_mounts, Path::new("/dev/shm/sub"), None, lookup);
    assert_eq!(tmpfs_label, "tmpfs (memory)");
}

#[test]
fn s3_run_prefix_normalization_and_signed_tto() {
    assert_eq!(
        normalize_s3_run_prefix("bench/volsat", "run-1"),
        "bench/volsat/run-1/"
    );
    assert_eq!(
        normalize_s3_run_prefix("bench/volsat/", "run-1"),
        "bench/volsat/run-1/"
    );
    assert_eq!(
        normalize_s3_run_prefix("/bench/volsat///", "/run-1/"),
        "bench/volsat/run-1/"
    );
    assert_eq!(normalize_s3_run_prefix("", "run-1"), "run-1/");
    assert_eq!(normalize_s3_run_prefix("///", "run-1"), "run-1/");

    // Signed TTO counts negative samples without clamping them to zero.
    let signed = summarize_tto_i64(&[-2_000_000, -500_000, 1_000_000, 4_000_000, 10_000_000]);
    assert_eq!(signed.count, 5);
    assert_eq!(signed.neg_count, 2);
    assert!((signed.p50_ms - 1.0).abs() < 1e-9);
    assert!((signed.max_ms - 10.0).abs() < 1e-9);

    let all_neg = summarize_tto_i64(&[-3_000_000, -1_000_000]);
    assert_eq!(all_neg.count, 2);
    assert_eq!(all_neg.neg_count, 2);
    assert!(all_neg.max_ms < 0.0);
}
