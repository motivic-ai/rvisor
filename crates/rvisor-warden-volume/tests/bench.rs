//! Reproducible benchmarks for `rvisor-warden-volume` (M9 V2 + V3).
//!
//! Run optimised benchmarks with:
//! ```sh
//! cargo test --release -p rvisor-warden-volume --test bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Automatically scales iteration counts down under debug builds so
//! `cargo xtask test rvisor-warden-volume` (`--include-ignored`) completes rapidly.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, HashAlgorithm, JobId, LeaderTerm, PlacementEpoch,
};
use rvisor_ring::{RingConfig, RingPair, RingPairConfig};
use rvisor_warden_volume::{
    BlobReader, BlobUploader, DirBatchOp, DirLeaseConfig, DirLeaseEpoch, Extent, FileKind,
    InodeAttr, InodeId, LeaseEpoch, LeaseMode, LocalLockTable, LockKind, MountConfig, OpenFlags,
    ROOT_INODE, RingVolumePeer, RingVolumeTransport, SessionId, SharedVolumeMount,
    VolumeClientError, VolumeFsyncMode, VolumeId, VolumeRequest, VolumeRequestEnvelope,
    VolumeResponse,
};

// ---------------------------------------------------------------------------
// Minimal zero-overhead in-memory relay backend for benchmark harness
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BenchBlobs {
    next: AtomicUsize,
}

impl BlobUploader for BenchBlobs {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed) as u64 + 1;
        let mut digest = [0u8; 32];
        digest[0..8].copy_from_slice(&id.to_le_bytes());
        Ok((
            BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
                digest,
            ),
            0,
            bytes.len() as u32,
        ))
    }
}

impl BlobReader for BenchBlobs {
    fn read_extent(
        &self,
        _blob: &BlobId,
        _offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        Ok(vec![0u8; len as usize])
    }
}

struct BenchInode {
    attr: InodeAttr,
    extents: BTreeMap<u64, Extent>,
    children: BTreeMap<String, InodeId>,
    locks: LocalLockTable,
}

struct BenchServiceState {
    next_sid: SessionId,
    next_ino: InodeId,
    next_epoch: LeaseEpoch,
    sessions: HashMap<SessionId, JobId>,
    inodes: HashMap<InodeId, BenchInode>,
    file_leases: HashMap<InodeId, HashMap<JobId, (LeaseMode, LeaseEpoch)>>,
    dir_leases: HashMap<InodeId, (JobId, DirLeaseEpoch, BTreeSet<InodeId>)>,
}

impl BenchServiceState {
    fn new() -> Self {
        let mut inodes = HashMap::new();
        inodes.insert(
            ROOT_INODE,
            BenchInode {
                attr: InodeAttr {
                    inode: ROOT_INODE,
                    parent: ROOT_INODE,
                    kind: FileKind::Directory,
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    mtime_unix_ms: 1,
                    atime_unix_ms: 1,
                    nlink: 2,
                },
                extents: BTreeMap::new(),
                children: BTreeMap::new(),
                locks: LocalLockTable::new(),
            },
        );
        Self {
            next_sid: 1,
            next_ino: 10,
            next_epoch: 1,
            sessions: HashMap::new(),
            inodes,
            file_leases: HashMap::new(),
            dir_leases: HashMap::new(),
        }
    }
}

struct BenchService {
    state: Mutex<BenchServiceState>,
    rpcs: AtomicUsize,
}

impl BenchService {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(BenchServiceState::new()),
            rpcs: AtomicUsize::new(0),
        })
    }

    fn rpc_count(&self) -> usize {
        self.rpcs.load(Ordering::Acquire)
    }

    fn handle(&self, env: VolumeRequestEnvelope) -> Result<VolumeResponse, VolumeClientError> {
        self.rpcs.fetch_add(1, Ordering::Relaxed);
        let mut st = self.state.lock().unwrap();
        match env.request {
            VolumeRequest::OpenSession { job_id, .. } => {
                let sid = st.next_sid;
                st.next_sid += 1;
                st.sessions.insert(sid, job_id);
                Ok(VolumeResponse::SessionOpened {
                    session_id: sid,
                    leader_term: LeaderTerm(1),
                    revoked_leases: Vec::new(),
                })
            }
            VolumeRequest::Getattr { inode } => {
                let n = st
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                Ok(VolumeResponse::Getattr {
                    attr: n.attr.clone(),
                    extents: n.extents.values().cloned().collect(),
                })
            }
            VolumeRequest::Create {
                parent,
                name,
                mode,
                uid,
                gid,
                ..
            } => {
                let ino = st.next_ino;
                st.next_ino += 1;
                let attr = InodeAttr {
                    inode: ino,
                    parent,
                    kind: FileKind::Regular,
                    mode,
                    uid,
                    gid,
                    size: 0,
                    mtime_unix_ms: 1,
                    atime_unix_ms: 1,
                    nlink: 1,
                };
                st.inodes.insert(
                    ino,
                    BenchInode {
                        attr: attr.clone(),
                        extents: BTreeMap::new(),
                        children: BTreeMap::new(),
                        locks: LocalLockTable::new(),
                    },
                );
                st.inodes
                    .get_mut(&parent)
                    .unwrap()
                    .children
                    .insert(name, ino);
                Ok(VolumeResponse::Attr { attr })
            }
            VolumeRequest::Mkdir {
                parent,
                name,
                mode,
                uid,
                gid,
            } => {
                let ino = st.next_ino;
                st.next_ino += 1;
                let attr = InodeAttr {
                    inode: ino,
                    parent,
                    kind: FileKind::Directory,
                    mode,
                    uid,
                    gid,
                    size: 0,
                    mtime_unix_ms: 1,
                    atime_unix_ms: 1,
                    nlink: 2,
                };
                st.inodes.insert(
                    ino,
                    BenchInode {
                        attr: attr.clone(),
                        extents: BTreeMap::new(),
                        children: BTreeMap::new(),
                        locks: LocalLockTable::new(),
                    },
                );
                st.inodes
                    .get_mut(&parent)
                    .unwrap()
                    .children
                    .insert(name, ino);
                Ok(VolumeResponse::Attr { attr })
            }
            VolumeRequest::AcquireLease { inode, mode } => {
                let job_id = st.sessions[&env.session_id];
                let epoch = st.next_epoch;
                st.next_epoch += 1;
                st.file_leases
                    .entry(inode)
                    .or_default()
                    .insert(job_id, (mode, epoch));
                let n = &st.inodes[&inode];
                Ok(VolumeResponse::LeaseGranted {
                    epoch,
                    extent_versions: n
                        .extents
                        .values()
                        .map(|e| (e.file_offset, e.version))
                        .collect(),
                    size: n.attr.size,
                    extents: n.extents.values().cloned().collect(),
                })
            }
            VolumeRequest::ReleaseLease { inode, .. } => {
                let job_id = st.sessions[&env.session_id];
                if let Some(m) = st.file_leases.get_mut(&inode) {
                    m.remove(&job_id);
                }
                Ok(VolumeResponse::Unit)
            }
            VolumeRequest::Publish {
                inode,
                deltas,
                mtime_unix_ms,
                ..
            } => {
                let n = st.inodes.get_mut(&inode).unwrap();
                let mut vers = Vec::with_capacity(deltas.len());
                let mut max_end = n.attr.size;
                for d in deltas {
                    let prev = n
                        .extents
                        .get(&d.file_offset)
                        .map(|e| e.version)
                        .unwrap_or(0);
                    let nv = prev + 1;
                    max_end = max_end.max(d.file_offset + d.len);
                    let off = d.file_offset;
                    n.extents.insert(
                        off,
                        Extent {
                            file_offset: off,
                            len: d.len,
                            backing: d.backing,
                            version: nv,
                        },
                    );
                    vers.push((off, nv));
                }
                n.attr.size = n.attr.size.max(max_end);
                n.attr.mtime_unix_ms = mtime_unix_ms.max(n.attr.mtime_unix_ms);
                Ok(VolumeResponse::Publish {
                    new_size: n.attr.size,
                    committed_versions: vers,
                })
            }
            VolumeRequest::Lock {
                inode,
                owner,
                kind,
                start,
                len,
            } => {
                let n = st.inodes.get_mut(&inode).unwrap();
                let result = n.locks.lock(owner, kind, start, len);
                let vers = n
                    .extents
                    .values()
                    .map(|e| (e.file_offset, e.version))
                    .collect();
                Ok(VolumeResponse::Lock {
                    result,
                    revalidated_size: n.attr.size,
                    extent_versions: vers,
                })
            }
            VolumeRequest::AcquireDirLease {
                dir_inode,
                reserved_ino_count,
            } => {
                let job_id = st.sessions[&env.session_id];
                let epoch = st.next_epoch;
                st.next_epoch += 1;
                let ino_start = st.next_ino;
                st.next_ino += u64::from(reserved_ino_count);
                st.dir_leases
                    .insert(dir_inode, (job_id, epoch, BTreeSet::new()));
                Ok(VolumeResponse::DirLeaseGranted {
                    epoch,
                    ino_start,
                    ino_count: reserved_ino_count,
                })
            }
            VolumeRequest::ReleaseDirLease { dir_inode, .. } => {
                st.dir_leases.remove(&dir_inode);
                Ok(VolumeResponse::Unit)
            }
            VolumeRequest::PublishDirBatch { dir_inode, ops, .. } => {
                let mut applied = 0u32;
                for op in ops {
                    match op {
                        DirBatchOp::CreateFile {
                            parent,
                            inode,
                            name,
                            mode,
                            uid,
                            gid,
                            size,
                            mtime_unix_ms,
                            ..
                        } => {
                            st.inodes.insert(
                                inode,
                                BenchInode {
                                    attr: InodeAttr {
                                        inode,
                                        parent,
                                        kind: FileKind::Regular,
                                        mode,
                                        uid,
                                        gid,
                                        size,
                                        mtime_unix_ms,
                                        atime_unix_ms: mtime_unix_ms,
                                        nlink: 1,
                                    },
                                    extents: BTreeMap::new(),
                                    children: BTreeMap::new(),
                                    locks: LocalLockTable::new(),
                                },
                            );
                            st.inodes
                                .get_mut(&parent)
                                .unwrap()
                                .children
                                .insert(name, inode);
                            applied += 1;
                        }
                        DirBatchOp::Mkdir {
                            parent,
                            inode,
                            name,
                            mode,
                            uid,
                            gid,
                            mtime_unix_ms,
                        } => {
                            st.inodes.insert(
                                inode,
                                BenchInode {
                                    attr: InodeAttr {
                                        inode,
                                        parent,
                                        kind: FileKind::Directory,
                                        mode,
                                        uid,
                                        gid,
                                        size: 0,
                                        mtime_unix_ms,
                                        atime_unix_ms: mtime_unix_ms,
                                        nlink: 2,
                                    },
                                    extents: BTreeMap::new(),
                                    children: BTreeMap::new(),
                                    locks: LocalLockTable::new(),
                                },
                            );
                            st.inodes
                                .get_mut(&parent)
                                .unwrap()
                                .children
                                .insert(name, inode);
                            if let Some((_, _, nested)) = st.dir_leases.get_mut(&dir_inode) {
                                nested.insert(inode);
                            }
                            applied += 1;
                        }
                        DirBatchOp::Unlink { parent, name, .. } => {
                            if let Some(ino) = st
                                .inodes
                                .get_mut(&parent)
                                .and_then(|p| p.children.remove(&name))
                            {
                                st.inodes.remove(&ino);
                            }
                            applied += 1;
                        }
                        DirBatchOp::Setattr { .. } => {
                            applied += 1;
                        }
                    }
                }
                Ok(VolumeResponse::PublishDirBatch { applied })
            }
            _ => Ok(VolumeResponse::Unit),
        }
    }
}

fn spawn_ring_relay_with_spin(
    srv: Arc<BenchService>,
    spin_iters: u32,
) -> (Arc<RingVolumeTransport>, thread::JoinHandle<()>) {
    let cfg = RingPairConfig::symmetric(
        RingConfig::new(512 * 1024, 128 * 1024)
            .unwrap()
            .with_spin_iters(spin_iters),
    );
    let (client_ep, peer_ep) = RingPair::create(cfg).unwrap();
    let transport = Arc::new(RingVolumeTransport::with_timeout(
        client_ep,
        Some(Duration::from_secs(10)),
    ));
    let handle = thread::spawn(move || {
        let mut peer = RingVolumePeer::new(peer_ep);
        while let Ok(true) = peer.serve_one(Some(Duration::from_secs(10)), |env| srv.handle(env)) {}
    });
    assert_eq!(transport.handshake().unwrap(), 1);
    (transport, handle)
}

fn spawn_ring_relay(srv: Arc<BenchService>) -> (Arc<RingVolumeTransport>, thread::JoinHandle<()>) {
    spawn_ring_relay_with_spin(srv, 4096)
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-warden-volume --test bench -- --ignored --nocapture --test-threads=1"]
fn bench_exclusive_lease_local_io_vs_shared_write_rpc() {
    let tx_count: usize = if cfg!(debug_assertions) { 100 } else { 5_000 };
    let page = [0x5Au8; 4096];

    let srv = BenchService::new();
    let (transport, relay) = spawn_ring_relay(Arc::clone(&srv));
    let blobs = Arc::new(BenchBlobs::default());

    let mount = SharedVolumeMount::mount(
        MountConfig::new(1 as VolumeId, JobId::new(0, 1), PlacementEpoch(1))
            .with_fsync_mode(VolumeFsyncMode::LocalOnly),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Arm A: Exclusive lease (local POSIX lock + 4 KiB write + local unlock; publish on close).
    let f_ex = mount.create(ROOT_INODE, "ex.db", 0o644, 0, 0).unwrap();
    let h_ex = mount.open(f_ex.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let rpcs_ex_start = srv.rpc_count();
    let t0 = Instant::now();
    for i in 0..tx_count {
        let off = ((i % 64) as u64) * 4096;
        mount
            .lock(f_ex.inode, 1, LockKind::Exclusive, off, 4096)
            .unwrap();
        mount.write(h_ex, off, &page).unwrap();
        mount.unlock(f_ex.inode, 1, off, 4096).unwrap();
    }
    let ex_loop_elapsed = t0.elapsed();
    let ex_loop_rpcs = srv.rpc_count() - rpcs_ex_start;
    mount.close(h_ex).unwrap();
    let ex_total_elapsed = t0.elapsed();
    let ex_total_rpcs = srv.rpc_count() - rpcs_ex_start;

    // Arm B: SharedWrite lease (service lock + local write + publish-on-unlock + service unlock).
    let f_sw = mount.create(ROOT_INODE, "sw.db", 0o644, 0, 0).unwrap();
    let h_sw = mount.open(f_sw.inode, OpenFlags::SHARED_WRITE).unwrap();
    let rpcs_sw_start = srv.rpc_count();
    let t1 = Instant::now();
    for i in 0..tx_count {
        let off = ((i % 64) as u64) * 4096;
        mount
            .lock(f_sw.inode, 1, LockKind::Exclusive, off, 4096)
            .unwrap();
        mount.write(h_sw, off, &page).unwrap();
        mount.unlock(f_sw.inode, 1, off, 4096).unwrap();
    }
    let sw_total_elapsed = t1.elapsed();
    let sw_total_rpcs = srv.rpc_count() - rpcs_sw_start;
    mount.close(h_sw).unwrap();

    let ex_ns_per_tx = ex_loop_elapsed.as_nanos() as f64 / tx_count as f64;
    let ex_total_ns = ex_total_elapsed.as_nanos() as f64 / tx_count as f64;
    let sw_ns_per_tx = sw_total_elapsed.as_nanos() as f64 / tx_count as f64;
    let speedup = sw_total_elapsed.as_secs_f64() / ex_total_elapsed.as_secs_f64();

    println!(
        "\n=== rvisor-warden-volume SQLite-Style Lock+Write+Unlock (4 KiB, n={tx_count}, RingPair) ==="
    );
    println!(
        "  exclusive-lease (loop)  | {ex_ns_per_tx:8.1} ns/tx | {:9.0} tx/s | rpcs={ex_loop_rpcs:5} | elapsed={:.4}s",
        tx_count as f64 / ex_loop_elapsed.as_secs_f64(),
        ex_loop_elapsed.as_secs_f64()
    );
    println!(
        "  exclusive-lease (+close)| {ex_total_ns:8.1} ns/tx | {:9.0} tx/s | rpcs={ex_total_rpcs:5} | elapsed={:.4}s",
        tx_count as f64 / ex_total_elapsed.as_secs_f64(),
        ex_total_elapsed.as_secs_f64()
    );
    println!(
        "  shared-write (per-tx)   | {sw_ns_per_tx:8.1} ns/tx | {:9.0} tx/s | rpcs={sw_total_rpcs:5} | elapsed={:.4}s",
        tx_count as f64 / sw_total_elapsed.as_secs_f64(),
        sw_total_elapsed.as_secs_f64()
    );
    println!("  speedup (exclusive+close vs shared-write): {speedup:.1}x");

    assert_eq!(ex_loop_rpcs, 0);
    transport.close();
    relay.join().unwrap();
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-warden-volume --test bench -- --ignored --nocapture --test-threads=1"]
fn bench_dir_lease_1000_creates_batched_vs_unbatched() {
    let file_count: usize = if cfg!(debug_assertions) { 200 } else { 1_000 };
    let subdir_count: usize = 10;

    let srv = BenchService::new();
    let (transport, relay) = spawn_ring_relay(Arc::clone(&srv));
    let blobs = Arc::new(BenchBlobs::default());

    let mount = SharedVolumeMount::mount(
        MountConfig::new(2 as VolumeId, JobId::new(0, 2), PlacementEpoch(1)).with_dir_lease_config(
            DirLeaseConfig {
                reserved_ino_count: 2048,
                max_batch_ops: 256,
                max_batch_age: Duration::from_secs(10),
            },
        ),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Arm A: V3 Directory lease batching (10 nested subdirs + N files + final recall flush).
    let dir_batched = mount
        .mkdir(ROOT_INODE, "batched", 0o755, 0, 0)
        .unwrap()
        .inode;
    let rpcs_a_start = srv.rpc_count();
    let t_a = Instant::now();
    let ep = mount.acquire_dir_lease(dir_batched).unwrap();
    let mut subs_a = Vec::with_capacity(subdir_count);
    for d in 0..subdir_count {
        subs_a.push(
            mount
                .mkdir(dir_batched, &format!("s_{d}"), 0o755, 0, 0)
                .unwrap()
                .inode,
        );
    }
    for i in 0..file_count {
        mount
            .create(subs_a[i % subdir_count], &format!("f_{i}.rs"), 0o644, 0, 0)
            .unwrap();
    }
    mount.handle_dir_recall(dir_batched, ep).unwrap();
    let elapsed_a = t_a.elapsed();
    let rpcs_a = srv.rpc_count() - rpcs_a_start;

    // Arm B: Unbatched per-op RPCs (10 mkdirs + N creates directly over RingPair).
    let dir_unbatched = mount
        .mkdir(ROOT_INODE, "unbatched", 0o755, 0, 0)
        .unwrap()
        .inode;
    let rpcs_b_start = srv.rpc_count();
    let t_b = Instant::now();
    let mut subs_b = Vec::with_capacity(subdir_count);
    for d in 0..subdir_count {
        subs_b.push(
            mount
                .mkdir(dir_unbatched, &format!("s_{d}"), 0o755, 0, 0)
                .unwrap()
                .inode,
        );
    }
    for i in 0..file_count {
        mount
            .create(subs_b[i % subdir_count], &format!("f_{i}.rs"), 0o644, 0, 0)
            .unwrap();
    }
    let elapsed_b = t_b.elapsed();
    let rpcs_b = srv.rpc_count() - rpcs_b_start;

    let total_ops = file_count + subdir_count;
    let speedup = elapsed_b.as_secs_f64() / elapsed_a.as_secs_f64();
    println!(
        "\n=== rvisor-warden-volume Directory Create Tree ({total_ops} ops, {subdir_count} subdirs, RingPair) ==="
    );
    println!(
        "  dir-lease batched (cap=256) | {:7.1} ns/op | {:9.0} ops/s | rpcs={rpcs_a:4} | elapsed={:.4}s",
        elapsed_a.as_nanos() as f64 / total_ops as f64,
        total_ops as f64 / elapsed_a.as_secs_f64(),
        elapsed_a.as_secs_f64()
    );
    println!(
        "  unbatched per-op RPC        | {:7.1} ns/op | {:9.0} ops/s | rpcs={rpcs_b:4} | elapsed={:.4}s",
        elapsed_b.as_nanos() as f64 / total_ops as f64,
        total_ops as f64 / elapsed_b.as_secs_f64(),
        elapsed_b.as_secs_f64()
    );
    println!(
        "  speedup (dir-lease batching vs unbatched): {speedup:.1}x (RPC reduction: {rpcs_b} -> {rpcs_a})"
    );

    transport.close();
    relay.join().unwrap();
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-warden-volume --test bench -- --ignored --nocapture --test-threads=1"]
fn bench_ring_volume_rpc_rtt() {
    let iters: usize = if cfg!(debug_assertions) { 200 } else { 20_000 };

    println!("\n=== rvisor-warden-volume RingVolumeTransport Getattr RTT (n={iters}) ===");
    for spin_iters in [1024u32, 4096u32, 8192u32] {
        let srv = BenchService::new();
        let (transport, relay) = spawn_ring_relay_with_spin(Arc::clone(&srv), spin_iters);
        let blobs = Arc::new(BenchBlobs::default());

        let mount = SharedVolumeMount::mount(
            MountConfig::new(3 as VolumeId, JobId::new(0, 3), PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let f = mount.create(ROOT_INODE, "probe.txt", 0o644, 0, 0).unwrap();

        for _ in 0..50 {
            let _ = mount.getattr(f.inode).unwrap();
        }

        let mut samples = Vec::with_capacity(iters);
        let total_t0 = Instant::now();
        for _ in 0..iters {
            let t = Instant::now();
            let _ = mount.getattr(f.inode).unwrap();
            samples.push(t.elapsed().as_nanos() as u64);
        }
        let total_elapsed = total_t0.elapsed();
        samples.sort_unstable();
        let mean = samples.iter().sum::<u64>() as f64 / samples.len() as f64;
        let p50 = samples[samples.len() / 2];
        let p95 = samples[(samples.len() * 95) / 100];
        let p99 = samples[(samples.len() * 99) / 100];

        println!(
            "  RingVolumeTransport (spin={spin_iters:4}) | mean={mean:7.1} ns | p50={p50:6} ns | p95={p95:6} ns | p99={p99:6} ns | {:9.0} rpcs/s",
            iters as f64 / total_elapsed.as_secs_f64()
        );

        transport.close();
        relay.join().unwrap();
    }
}
