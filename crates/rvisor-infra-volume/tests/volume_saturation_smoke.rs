#![forbid(unsafe_code)]

//! Smoke and unit tests for the `volume_saturation` benchmark harness logic.
//!
//! Includes `benches/volume_saturation/core.rs` directly so record framing, percentile math,
//! scenario runners, and post-run verification stay tested under `cargo test --workspace`.

#[allow(dead_code)]
#[path = "../benches/volume_saturation/core.rs"]
mod volsat_core;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use rvisor_blob::{BlobError, BlobStore, LocalDirStore};
use rvisor_infra_volume::{
    BoundAddress, ListenEndpoint, LocalWalVolumeLog, ROOT_INODE, SystemClock, VolumeConfig,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeServer, VolumeServerHandle,
    VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{JobId, PlacementEpoch};

use volsat_core::{
    BlockDeviceSysfs, COUNTER_RECORD_LEN, ClockOffsetSample, DISJOINT_SMALL_PAGES_PER_FILE,
    ExpectedWriterState, LARGE_CHUNK_BYTES, ObserverReport, PAGE_BYTES, RecordHeader, RunParams,
    ScenarioKind, WaitTracker, compute_clock_offset_from_pings, decode_and_verify_counter_record,
    decode_and_verify_large_chunk, decode_and_verify_page_record, decode_and_verify_subpage_record,
    derive_storage_label_with_lookup, disjoint_large_file_name, disjoint_small_file_name,
    encode_counter_record, encode_large_chunk, encode_page_record, encode_subpage_record,
    format_host_counts, host_label, median_f64, min_max_f64, normalize_s3_run_prefix, now_unix_ns,
    open_s3_store_from_env, open_tcp_mount_with_store, parent_block_device_name,
    parse_disjoint_large_name, plan_host_placement, run_observer, run_verifier, run_writer,
    sanitize_s3_error, split_tto_samples_by_host, summarize_tto_i64, validate_s3_deletion_prefix,
};

fn open_tcp_mount(
    addr: SocketAddr,
    blob_dir: &Path,
    volume_id: u64,
    job_id: JobId,
) -> Result<volsat_core::TcpMount, String> {
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(blob_dir).map_err(|e| format!("open blob store: {e}"))?);
    open_tcp_mount_with_store(addr, store, volume_id, job_id, false)
}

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
            .open_session(
                self.volume_id,
                0,
                JobId::new(1, 1),
                PlacementEpoch(1),
                vec![],
            )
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

    // Full 4 KiB page record detects torn trailer and middle-body bit flips.
    let mut page = [0u8; PAGE_BYTES];
    let phdr = encode_page_record(&mut page, 3, 99, 123456, 0);
    assert_eq!(
        decode_and_verify_page_record(&page, 0).expect("valid page"),
        phdr
    );
    let mut mid_flip = page;
    mid_flip[PAGE_BYTES / 2] ^= 0x04;
    assert!(decode_and_verify_page_record(&mid_flip, 0).is_err());
    page[PAGE_BYTES - 1] ^= 0x80;
    assert!(decode_and_verify_page_record(&page, 0).is_err());

    // Sub-page 64-byte slot record detects torn trailer and middle-body bit flips.
    let mut slot = [0u8; 64];
    let shdr = encode_subpage_record(&mut slot, 5, 11, 999, 320);
    assert_eq!(
        decode_and_verify_subpage_record(&slot, 320).expect("valid subpage"),
        shdr
    );
    let mut slot_mid = slot;
    slot_mid[40] ^= 0x02;
    assert!(decode_and_verify_subpage_record(&slot_mid, 320).is_err());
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
fn large_chunk_checksum_detects_aliasing_zeroing_and_flips() {
    let file_len = 2 * LARGE_CHUNK_BYTES as u64;
    let mut chunk0 = vec![0u8; LARGE_CHUNK_BYTES];
    let mut chunk1 = vec![0u8; LARGE_CHUNK_BYTES];
    let h0 = encode_large_chunk(&mut chunk0, 4, 17, 9_000_000, file_len, 0).expect("encode c0");
    let h1 = encode_large_chunk(&mut chunk1, 4, 17, 9_000_000, file_len, 1).expect("encode c1");

    assert_eq!(
        decode_and_verify_large_chunk(&chunk0, file_len, 0).expect("valid chunk 0"),
        h0
    );
    assert_eq!(
        decode_and_verify_large_chunk(&chunk1, file_len, 1).expect("valid chunk 1"),
        h1
    );

    // Chunk aliasing (swapping chunk 0 into chunk 1 position) must fail.
    assert!(decode_and_verify_large_chunk(&chunk0, file_len, 1).is_err());
    assert!(decode_and_verify_large_chunk(&chunk1, file_len, 0).is_err());

    // Wrong file_len context must fail.
    assert!(decode_and_verify_large_chunk(&chunk0, file_len + 4096, 0).is_err());

    // Zeroed chunk must fail.
    let zeroed = vec![0u8; LARGE_CHUNK_BYTES];
    assert!(decode_and_verify_large_chunk(&zeroed, file_len, 0).is_err());

    // Single bit flip in the interior of the 1 MiB chunk must fail whole-body checksum.
    chunk1[LARGE_CHUNK_BYTES / 2] ^= 0x10;
    assert!(decode_and_verify_large_chunk(&chunk1, file_len, 1).is_err());
}

#[test]
fn percentile_and_summary_math() {
    let empty = summarize_tto_i64(&[]);
    assert_eq!(empty.count, 0);
    assert_eq!(empty.p50_ms, 0.0);
    assert_eq!(empty.p99_ms, 0.0);

    let single = summarize_tto_i64(&[42_000_000]);
    assert_eq!(single.count, 1);
    assert!((single.p50_ms - 42.0).abs() < 1e-9);
    assert!((single.p99_ms - 42.0).abs() < 1e-9);

    let vals: Vec<i64> = (1..=100).rev().map(|x| x * 1_000_000).collect();
    let summary = summarize_tto_i64(&vals);
    assert_eq!(summary.count, 100);
    assert_eq!(summary.neg_count, 0);
    assert!((summary.p50_ms - 51.0).abs() < 1e-9);
    assert!((summary.p95_ms - 95.0).abs() < 1e-9);
    assert!((summary.p99_ms - 99.0).abs() < 1e-9);
    assert!((summary.max_ms - 100.0).abs() < 1e-9);

    assert!((median_f64(&[10.0, 30.0, 20.0]) - 20.0).abs() < 1e-9);
    assert!((median_f64(&[10.0, 40.0, 20.0, 30.0]) - 25.0).abs() < 1e-9);
    assert_eq!(min_max_f64(&[5.0, 1.0, 9.0, 3.0]), (1.0, 9.0));
}

fn exact_writer(writer_id: u32, total_acked_seq: u64) -> ExpectedWriterState {
    ExpectedWriterState {
        writer_id,
        total_acked_seq,
        maybe_unacked_seq: None,
    }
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
    let ok_rep = run_verifier(
        &verifier,
        &subpage_params,
        &[exact_writer(0, 1), exact_writer(1, 0)],
    )
    .expect("verify ok");
    assert_eq!(ok_rep.lost_count, 0, "expected clean verify: {ok_rep:?}");

    let lost_rep = run_verifier(
        &verifier,
        &subpage_params,
        &[exact_writer(0, 2), exact_writer(1, 1)],
    )
    .expect("verify lost");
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
    let lost_counter = run_verifier(
        &verifier,
        &counter_params,
        &[exact_writer(0, 5), exact_writer(1, 2)],
    )
    .expect("verify lost counter");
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

    let expected: Vec<ExpectedWriterState> = writer_reports
        .iter()
        .map(|w| ExpectedWriterState {
            writer_id: w.writer_id,
            total_acked_seq: w.total_acked_seq,
            maybe_unacked_seq: w.maybe_unacked_seq,
        })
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

    let expected: Vec<ExpectedWriterState> = writer_reports
        .iter()
        .map(|w| ExpectedWriterState {
            writer_id: w.writer_id,
            total_acked_seq: w.total_acked_seq,
            maybe_unacked_seq: w.maybe_unacked_seq,
        })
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
fn s3_run_prefix_safety_and_signed_tto() {
    assert_eq!(
        normalize_s3_run_prefix("bench/volsat", "run-1").expect("valid prefix"),
        "bench/volsat/run-1/"
    );
    assert_eq!(
        normalize_s3_run_prefix("bench/volsat/", "run-1").expect("valid prefix"),
        "bench/volsat/run-1/"
    );
    assert_eq!(
        normalize_s3_run_prefix("/bench/volsat///", "/run-1/").expect("valid prefix"),
        "bench/volsat/run-1/"
    );
    assert_eq!(
        normalize_s3_run_prefix("", "run-1").expect("valid prefix"),
        "run-1/"
    );
    assert_eq!(
        normalize_s3_run_prefix("///", "run-1").expect("valid prefix"),
        "run-1/"
    );

    // Empty, slash-only, multi-segment, and parent-ref run IDs must be refused.
    assert!(normalize_s3_run_prefix("bench/volsat", "").is_err());
    assert!(normalize_s3_run_prefix("bench/volsat", "///").is_err());
    assert!(normalize_s3_run_prefix("bench/volsat", "a/b").is_err());
    assert!(normalize_s3_run_prefix("bench/volsat", "..").is_err());
    assert!(normalize_s3_run_prefix("bench/volsat", ".").is_err());
    assert!(open_s3_store_from_env("").is_err());

    // Deletion prefix check requires exact `<prefix><run-id>/` suffix with non-empty run-id.
    assert!(validate_s3_deletion_prefix("bench/volsat/run-1/", "run-1").is_ok());
    assert!(validate_s3_deletion_prefix("run-1/", "run-1").is_ok());
    assert!(validate_s3_deletion_prefix("bench/volsat/", "run-1").is_err());
    assert!(validate_s3_deletion_prefix("bench/volsat/other-run/", "run-1").is_err());
    assert!(validate_s3_deletion_prefix("", "run-1").is_err());
    assert!(validate_s3_deletion_prefix("bench/volsat/run-1/", "").is_err());
    assert!(validate_s3_deletion_prefix("bench/volsat/xrun-1/", "run-1").is_err());

    // Sanitized S3 error messages must never expose endpoint, bucket, or HTTP response body.
    let cfg_err = sanitize_s3_error(
        "s3 config",
        &BlobError::InvalidConfig(
            "endpoint https://secret.example.internal bucket secret-bucket".into(),
        ),
    );
    assert!(!cfg_err.contains("secret.example.internal"));
    assert!(!cfg_err.contains("secret-bucket"));
    let http_err = sanitize_s3_error(
        "s3 list",
        &BlobError::HttpStatus {
            status: 403,
            message: "<Error><BucketName>secret-bucket</BucketName></Error>".into(),
        },
    );
    assert!(http_err.contains("403"));
    assert!(!http_err.contains("secret-bucket"));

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

#[test]
fn clock_offset_from_ping_samples_picks_min_rtt() {
    assert_eq!(compute_clock_offset_from_pings(&[]), None);

    // Round 1: rtt = 200 us, mid = 1_000_100, peer = 1_000_600 -> offset = +500 ns
    // Round 2: rtt = 100 us (min), mid = 2_000_050, peer = 2_000_300 -> offset = +250 ns
    // Round 3: rtt = 400 us, mid = 3_000_200, peer = 3_001_000 -> offset = +800 ns
    let samples = [
        (1_000_000, 1_000_600, 1_000_200),
        (2_000_000, 2_000_300, 2_000_100),
        (3_000_000, 3_001_000, 3_000_400),
    ];
    assert_eq!(
        compute_clock_offset_from_pings(&samples),
        Some(ClockOffsetSample {
            offset_ns: 250,
            uncertainty_ns: 50,
            min_rtt_ns: 100,
        })
    );

    // Negative offset (peer behind driver).
    let behind = [(10_000_000, 9_999_500, 10_000_200)];
    assert_eq!(
        compute_clock_offset_from_pings(&behind),
        Some(ClockOffsetSample {
            offset_ns: -600,
            uncertainty_ns: 100,
            min_rtt_ns: 200,
        })
    );
}

#[test]
fn cross_host_tto_filtering_and_placement_coverage() {
    // 2 hosts, W=2, R=2: writers on [0, 1], observers on [1, 0].
    let p2 = plan_host_placement(2, 2, 2);
    assert!(p2.all_writers_have_cross_host_observer());

    // 2 hosts, W=2, R=1: writers on [0, 1], observer on [1] -> writer 1 has no cross-host observer.
    let p2_r1 = plan_host_placement(2, 2, 1);
    assert!(!p2_r1.all_writers_have_cross_host_observer());

    // 2 hosts, W=1, R=1: writer on [0], observer on [1] -> writer 0 has cross-host observer.
    let p2_w1_r1 = plan_host_placement(2, 1, 1);
    assert!(p2_w1_r1.all_writers_have_cross_host_observer());

    // 3 hosts, W=5, R=2: every writer has at least one observer on a different host.
    let p3_r2 = plan_host_placement(3, 5, 2);
    assert!(p3_r2.all_writers_have_cross_host_observer());

    // 1 host: never cross-host.
    let p1 = plan_host_placement(1, 2, 2);
    assert!(!p1.all_writers_have_cross_host_observer());

    let mut ack_map = HashMap::new();
    ack_map.insert((0u32, 1u64), 1_000_000u64); // writer 0 on host 0
    ack_map.insert((1u32, 1u64), 2_000_000u64); // writer 1 on host 1

    let obs_reports = vec![
        ObserverReport {
            reader_id: 0, // on host 1
            observations: vec![
                (0, 1, 1_005_000), // cross-host (+5 us)
                (1, 1, 2_001_000), // same-host (+1 us)
            ],
            skipped_records: 3,
            corrupt_records: 0,
            corrupt_details: Vec::new(),
            cpu_per_s: 0.0,
            errors: BTreeMap::new(),
        },
        ObserverReport {
            reader_id: 1, // on host 0
            observations: vec![
                (0, 1, 1_002_000), // same-host (+2 us)
                (1, 1, 2_007_000), // cross-host (+7 us)
            ],
            skipped_records: 1,
            corrupt_records: 0,
            corrupt_details: Vec::new(),
            cpu_per_s: 0.0,
            errors: BTreeMap::new(),
        },
    ];

    let split_multi = split_tto_samples_by_host(&p2, &ack_map, &obs_reports);
    assert_eq!(split_multi.primary_ns, vec![5_000, 7_000]);
    assert_eq!(split_multi.same_host_ns, vec![1_000, 2_000]);

    // On 1 host, all samples go to primary_ns and same_host_ns stays empty.
    let split_single = split_tto_samples_by_host(&p1, &ack_map, &obs_reports);
    assert_eq!(split_single.primary_ns, vec![5_000, 1_000, 2_000, 7_000]);
    assert!(split_single.same_host_ns.is_empty());
}

#[test]
fn wait_tracker_counts_retries_and_tail_wait() {
    // Zero ops during the measured window reports the full window length.
    let mut zero_ops = WaitTracker::new(1_000_000_000, 11_000_000_000);
    assert_eq!(zero_ops.finish(), 10_000_000_000);

    // Ops at +2s and +5s (after retries), then stalled until +10s -> tail wait of 5s wins.
    let mut tracker = WaitTracker::new(1_000_000_000, 11_000_000_000);
    tracker.record_ack(900_000_000); // warmup ack: ignored
    tracker.record_ack(3_000_000_000); // wait = 2s
    tracker.record_ack(6_000_000_000); // wait = 3s
    assert_eq!(tracker.finish(), 5_000_000_000);

    // Interior gap larger than tail wait wins.
    let mut interior = WaitTracker::new(1_000_000_000, 11_000_000_000);
    interior.record_ack(2_000_000_000); // wait = 1s
    interior.record_ack(9_500_000_000); // wait = 7.5s
    assert_eq!(interior.finish(), 7_500_000_000);
}

#[test]
fn disjoint_large_name_parser() {
    assert_eq!(
        parse_disjoint_large_name(&disjoint_large_file_name(0, 1)),
        Some((0, 1))
    );
    assert_eq!(
        parse_disjoint_large_name(&disjoint_large_file_name(15, 4209)),
        Some((15, 4209))
    );
    assert_eq!(parse_disjoint_large_name("w0_l0.bin"), None);
    assert_eq!(parse_disjoint_large_name("w0_s0.bin"), None);
    assert_eq!(parse_disjoint_large_name("hot_extents.bin"), None);
    assert_eq!(parse_disjoint_large_name("w0_l.bin"), None);
}

#[test]
fn verifier_accepts_maybe_unacked_and_exact_multiple_rotation() {
    let srv = InProcessVolumeServer::start("verify-edge", 9301);
    let writer = open_tcp_mount(srv.addr, &srv.blob_dir, srv.volume_id, JobId::new(2, 1))
        .expect("mount writer");
    let verifier = open_tcp_mount(srv.addr, &srv.blob_dir, srv.volume_id, JobId::new(3, 1))
        .expect("mount verifier");

    let params = RunParams {
        scenario: ScenarioKind::DisjointSmall,
        writer_count: 1,
        op_size_bytes: PAGE_BYTES as u64,
        shared_inode: 0,
        start_unix_ns: 0,
        warmup_ms: 0,
        window_ms: 0,
    };

    // 1. Write 1 valid page in w0_s0.bin.
    let a0 = writer
        .create(ROOT_INODE, &disjoint_small_file_name(0, 0), 0o644, 0, 0)
        .expect("create f0");
    let h0 = writer
        .open(a0.inode, rvisor_warden_volume::OpenFlags::SHARED_WRITE)
        .expect("open f0");
    let mut page = [0u8; PAGE_BYTES];
    encode_page_record(&mut page, 0, 1, now_unix_ns(), 0);
    writer.write(h0, 0, &page).expect("write page 1");
    writer.fsync(h0).expect("fsync f0");
    writer.close(h0).expect("close f0");

    // maybe_unacked_seq = Some(2) when seq 2 is absent passes.
    let absent_ok = run_verifier(
        &verifier,
        &params,
        &[ExpectedWriterState {
            writer_id: 0,
            total_acked_seq: 1,
            maybe_unacked_seq: Some(2),
        }],
    )
    .expect("verify maybe_unacked absent");
    assert_eq!(absent_ok.lost_count, 0, "absent maybe_unacked should pass");

    // Write valid seq 2: exact(0, 1) fails (unexpected size), while maybe_unacked_seq = Some(2)
    // accepts present-and-valid.
    let h0_again = writer
        .open(a0.inode, rvisor_warden_volume::OpenFlags::SHARED_WRITE)
        .expect("reopen f0");
    encode_page_record(&mut page, 0, 2, now_unix_ns(), PAGE_BYTES as u64);
    writer
        .write(h0_again, PAGE_BYTES as u64, &page)
        .expect("write page 2");
    writer.fsync(h0_again).expect("fsync page 2");
    writer.close(h0_again).expect("close f0");

    let exact_fail =
        run_verifier(&verifier, &params, &[exact_writer(0, 1)]).expect("verify exact fails");
    assert!(
        exact_fail.lost_count > 0,
        "unexpected extra page without maybe_unacked should fail"
    );

    let present_ok = run_verifier(
        &verifier,
        &params,
        &[ExpectedWriterState {
            writer_id: 0,
            total_acked_seq: 1,
            maybe_unacked_seq: Some(2),
        }],
    )
    .expect("verify maybe_unacked present");
    assert_eq!(
        present_ok.lost_count, 0,
        "valid present maybe_unacked should pass: {present_ok:?}"
    );

    // 2. Exact-multiple rotation: fill remaining pages of w0_s0.bin up to
    //    DISJOINT_SMALL_PAGES_PER_FILE and create an empty w0_s1.bin.
    let h0_fill = writer
        .open(a0.inode, rvisor_warden_volume::OpenFlags::SHARED_WRITE)
        .expect("reopen f0 for fill");
    let mut bulk = vec![0u8; (DISJOINT_SMALL_PAGES_PER_FILE as usize - 2) * PAGE_BYTES];
    for seq in 3..=DISJOINT_SMALL_PAGES_PER_FILE {
        let idx = (seq - 3) as usize;
        let off = (seq - 1) * PAGE_BYTES as u64;
        encode_page_record(
            (&mut bulk[idx * PAGE_BYTES..(idx + 1) * PAGE_BYTES])
                .try_into()
                .expect("page slice"),
            0,
            seq,
            now_unix_ns(),
            off,
        );
    }
    writer
        .write(h0_fill, 2 * PAGE_BYTES as u64, &bulk)
        .expect("write bulk pages");
    writer.fsync(h0_fill).expect("fsync bulk pages");
    writer.close(h0_fill).expect("close f0");

    writer
        .create(ROOT_INODE, &disjoint_small_file_name(0, 1), 0o644, 0, 0)
        .expect("create empty rotated f1");

    let rot_ok = run_verifier(
        &verifier,
        &params,
        &[exact_writer(0, DISJOINT_SMALL_PAGES_PER_FILE)],
    )
    .expect("verify exact multiple rotation");
    assert_eq!(
        rot_ok.lost_count, 0,
        "exact-multiple rotation with empty next file should pass: {rot_ok:?}"
    );
}

#[test]
fn direct_tcp_mount_publishes_large_file_in_one_directory_operation() {
    let server = InProcessVolumeServer::start("large-batch", 1);
    let mount = open_tcp_mount(server.addr, &server.blob_dir, 1, JobId::new(1, 1)).unwrap();
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let inode = mount.create(ROOT_INODE, "file", 0o644, 0, 0).unwrap().inode;
    let h = mount
        .open(inode, rvisor_warden_volume::OpenFlags::WRITE_ONLY)
        .unwrap();
    let data = vec![5; 2200 * 4096];
    mount.write(h, 0, &data).unwrap();
    assert_eq!(mount.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    assert_eq!(server.service.read_file_bytes(1, inode).unwrap(), data);
    mount.close(h).unwrap();
}
