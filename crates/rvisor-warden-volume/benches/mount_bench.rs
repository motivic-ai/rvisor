//! Reproducible benchmarks for `rvisor-warden-volume`.
//!
//! Run optimised benchmarks with:
//! ```sh
//! cargo bench -p rvisor-warden-volume --bench mount_bench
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
    BlobReader, BlobUploader, DirBatchOp, DirLeaseConfig, DirLeaseEpoch, Extent,
    ExtentConflictPolicy, FileKind, InodeAttr, InodeId, LeaseEpoch, LeaseMode, LocalLockTable,
    LockKind, LockResult, MountConfig, OpenFlags, ROOT_INODE, RingVolumePeer, RingVolumeTransport,
    SessionId, SharedVolumeMount, VolumeClientError, VolumeFsyncMode, VolumeId, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse,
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
                    symlink_target: None,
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
                    has_more_extents: false,
                })
            }
            VolumeRequest::GetExtents {
                inode,
                after_offset,
                ..
            } => {
                let n = st
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                let extents = n
                    .extents
                    .values()
                    .filter(|e| after_offset.is_none_or(|off| e.file_offset > off))
                    .cloned()
                    .collect();
                Ok(VolumeResponse::Extents {
                    size: n.attr.size,
                    extents,
                    has_more: false,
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
                    symlink_target: None,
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
                    symlink_target: None,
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
                    size: n.attr.size,
                    extents: n.extents.values().cloned().collect(),
                    has_more_extents: false,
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
                expected_base_versions,
                ..
            } => {
                let n = st.inodes.get_mut(&inode).unwrap();
                if let Some(expected_vers) = expected_base_versions {
                    for (off, expected) in expected_vers {
                        let actual = n.extents.get(&off).map(|e| e.version).unwrap_or(0);
                        if actual != expected {
                            return Err(VolumeClientError::ExtentVersionConflict {
                                inode,
                                file_offset: off,
                                expected,
                                actual,
                            });
                        }
                    }
                }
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
                    extent_versions_truncated: false,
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
                    ownership: Default::default(),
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
                                        symlink_target: None,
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
                                        symlink_target: None,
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
                        DirBatchOp::Symlink { .. } => {
                            unreachable!("benchmark does not create symlinks")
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
            VolumeRequest::Rename {
                old_parent,
                old_name,
                new_parent,
                new_name,
            } => {
                let moved_ino = *st
                    .inodes
                    .get(&old_parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {old_parent}")))?
                    .children
                    .get(&old_name)
                    .ok_or_else(|| {
                        VolumeClientError::NotFound(format!("{old_parent}/{old_name}"))
                    })?;
                if !st.inodes.contains_key(&new_parent) {
                    return Err(VolumeClientError::NotFound(format!("inode {new_parent}")));
                }
                st.inodes
                    .get_mut(&old_parent)
                    .unwrap()
                    .children
                    .remove(&old_name);
                let replaced = st
                    .inodes
                    .get_mut(&new_parent)
                    .unwrap()
                    .children
                    .insert(new_name, moved_ino)
                    .filter(|&r| r != moved_ino);
                if let Some(replaced_ino) = replaced {
                    st.inodes.remove(&replaced_ino);
                }
                let node = st.inodes.get_mut(&moved_ino).unwrap();
                node.attr.parent = new_parent;
                Ok(VolumeResponse::Renamed {
                    attr: node.attr.clone(),
                    replaced_inode: replaced,
                })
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
    assert_eq!(
        transport.handshake().unwrap(),
        rvisor_warden_volume::VOLUME_PROTO_VERSION
    );
    (transport, handle)
}

fn spawn_ring_relay(srv: Arc<BenchService>) -> (Arc<RingVolumeTransport>, thread::JoinHandle<()>) {
    spawn_ring_relay_with_spin(srv, 4096)
}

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

#[derive(Default)]
struct VerifyBenchBlobs {
    blobs: Mutex<HashMap<BlobId, Vec<u8>>>,
    next: AtomicUsize,
}

impl BlobUploader for VerifyBenchBlobs {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed) as u64 + 1;
        let mut digest = [0u8; 32];
        digest[0..8].copy_from_slice(&id.to_le_bytes());
        let blob_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            digest,
        );
        self.blobs.lock().unwrap().insert(blob_id, bytes.to_vec());
        Ok((blob_id, 0, bytes.len() as u32))
    }
}

impl BlobReader for VerifyBenchBlobs {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        let guard = self.blobs.lock().unwrap();
        let data = guard
            .get(blob)
            .ok_or_else(|| VolumeClientError::BlobIo(format!("missing blob {blob:?}")))?;
        let start = offset as usize;
        let end = start + len as usize;
        Ok(data[start..end].to_vec())
    }
}

fn bench_concurrent_subpage_extent_conflict_policies() {
    let uncontended_iters: usize = if cfg!(debug_assertions) { 100 } else { 2_000 };
    let rounds_2w: usize = if cfg!(debug_assertions) { 20 } else { 500 };
    let rounds_4w: usize = if cfg!(debug_assertions) { 15 } else { 250 };
    let policies = [
        ("LastPublishWins", ExtentConflictPolicy::LastPublishWins),
        ("FailClosed     ", ExtentConflictPolicy::FailClosed),
        ("RebaseSubPage  ", ExtentConflictPolicy::RebaseSubPage),
    ];

    // Arm 1: Uncontended single-writer SharedWrite (4 KiB writes) overhead check.
    println!(
        "\n=== rvisor-warden-volume ExtentConflictPolicy: Uncontended Single-Writer SharedWrite (4 KiB, n={uncontended_iters}) ==="
    );
    let page_payload = vec![0x5Au8; 4096];
    for (label, policy) in policies {
        let srv = BenchService::new();
        let (transport, relay) = spawn_ring_relay(Arc::clone(&srv));
        let blobs = Arc::new(VerifyBenchBlobs::default());
        let mount = SharedVolumeMount::mount(
            MountConfig::new(40 as VolumeId, JobId::new(0, 40), PlacementEpoch(1))
                .with_fsync_mode(VolumeFsyncMode::LocalOnly)
                .with_extent_conflict_policy(policy),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let f = mount.create(ROOT_INODE, "single.bin", 0o644, 0, 0).unwrap();
        let h = mount.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
        let rpcs_start = srv.rpc_count();
        let t0 = Instant::now();
        for _ in 0..uncontended_iters {
            assert_eq!(
                mount
                    .lock(f.inode, 1, LockKind::Exclusive, 0, 4096)
                    .unwrap(),
                LockResult::Acquired
            );
            mount.write(h, 0, &page_payload).unwrap();
            mount.unlock(f.inode, 1, 0, 4096).unwrap();
        }
        let elapsed = t0.elapsed();
        let rpcs = srv.rpc_count() - rpcs_start;
        mount.close(h).unwrap();
        transport.close();
        relay.join().unwrap();
        println!(
            "  {label} | {:7.1} ns/tx | {:9.0} tx/s | rpcs={rpcs:5} | elapsed={:.4}s",
            elapsed.as_nanos() as f64 / uncontended_iters as f64,
            uncontended_iters as f64 / elapsed.as_secs_f64(),
            elapsed.as_secs_f64()
        );
    }

    // Arms 2 & 3: Concurrent 2-writer and 4-writer disjoint 256 B slots inside page 0.
    // Every writer holds its own disjoint POSIX byte-range lock, writes its 256 B slot
    // against the same page 0 base version, then publishes simultaneously in lockstep rounds.
    let run_contended = |writers: usize, rounds: usize| {
        println!(
            "\n=== rvisor-warden-volume ExtentConflictPolicy: {writers}-Sandbox Concurrent Sub-Page Writes (256 B slots in page 0, rounds={rounds}, RingPair) ==="
        );
        for (label, policy) in policies {
            let srv = BenchService::new();
            let blobs = Arc::new(VerifyBenchBlobs::default());

            // Seed file of `writers * 256` bytes.
            let (seed_tr, seed_relay) = spawn_ring_relay(Arc::clone(&srv));
            let seed = SharedVolumeMount::mount(
                MountConfig::new(50 as VolumeId, JobId::new(0, 1), PlacementEpoch(1))
                    .with_fsync_mode(VolumeFsyncMode::LocalOnly),
                Arc::clone(&seed_tr),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            let f = seed
                .create(ROOT_INODE, "contended.bin", 0o644, 0, 0)
                .unwrap();
            let h_seed = seed.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            seed.write(h_seed, 0, &vec![0u8; writers * 256]).unwrap();
            seed.close(h_seed).unwrap();

            // Spawn one RingVolumeTransport + SharedVolumeMount per sandbox.
            let mut mounts = Vec::with_capacity(writers);
            let mut transports = Vec::with_capacity(writers);
            let mut relays = Vec::with_capacity(writers);
            let mut handles = Vec::with_capacity(writers);
            for w in 0..writers {
                let (tr, rl) = spawn_ring_relay(Arc::clone(&srv));
                let m = SharedVolumeMount::mount(
                    MountConfig::new(
                        50 as VolumeId,
                        JobId::new(0, 10 + w as u64),
                        PlacementEpoch(1),
                    )
                    .with_fsync_mode(VolumeFsyncMode::LocalOnly)
                    .with_extent_conflict_policy(policy),
                    Arc::clone(&tr),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();
                let h = m.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
                mounts.push(m);
                transports.push(tr);
                relays.push(rl);
                handles.push(h);
            }

            let mut conflict_errors = 0usize;
            let mut lost_writes = 0usize;
            let mut succeeded_writes = 0usize;
            let mut expected_slots = vec![0u8; writers];
            let mut total_elapsed = Duration::ZERO;
            let mut total_rpcs = 0usize;

            for round in 1..=rounds {
                let round_tag = ((round % 251) + 1) as u8;
                let rpcs_round_start = srv.rpc_count();
                let round_t0 = Instant::now();

                // Phase 1: Every sandbox acquires its disjoint lock and writes its 256 B slot
                // locally based on the SAME initial extent version (simulating concurrent writers).
                for w in 0..writers {
                    let off = (w * 256) as u64;
                    assert_eq!(
                        mounts[w]
                            .lock(f.inode, 100 + w as u64, LockKind::Exclusive, off, 256)
                            .unwrap(),
                        LockResult::Acquired
                    );
                    let tag = round_tag.wrapping_add((w as u8).wrapping_mul(31));
                    mounts[w].write(handles[w], off, &vec![tag; 256]).unwrap();
                }

                // Phase 2: All sandboxes publish & unlock in order `0..writers`.
                let mut round_attempted_ok = vec![false; writers];
                let mut failed_writers = Vec::new();
                for w in 0..writers {
                    let off = (w * 256) as u64;
                    let tag = round_tag.wrapping_add((w as u8).wrapping_mul(31));
                    match mounts[w].unlock(f.inode, 100 + w as u64, off, 256) {
                        Ok(()) => {
                            succeeded_writes += 1;
                            round_attempted_ok[w] = true;
                            expected_slots[w] = tag;
                        }
                        Err(VolumeClientError::ExtentVersionConflict { .. }) => {
                            conflict_errors += 1;
                            failed_writers.push(w);
                        }
                        Err(err) => panic!("unexpected publish error under {label}: {err:?}"),
                    }
                }
                total_elapsed += round_t0.elapsed();
                total_rpcs += srv.rpc_count() - rpcs_round_start;

                // Clean up failed FailClosed writers outside the timed window so each round starts cleanly.
                for w in failed_writers {
                    let off = (w * 256) as u64;
                    let _ = srv.handle(VolumeRequestEnvelope {
                        session_id: mounts[w].session_info().session_id,
                        seq: 0,
                        request: VolumeRequest::Lock {
                            inode: f.inode,
                            owner: 100 + w as u64,
                            kind: LockKind::Unlock,
                            start: off,
                            len: 256,
                        },
                    });
                }

                // Phase 3 (outside timed/RPC window): Verify authoritative server bytes against
                // every write that returned Ok(()).
                let hr = seed.open(f.inode, OpenFlags::READ_ONLY).unwrap();
                let actual = seed.read(hr, 0, writers * 256).unwrap();
                seed.close(hr).unwrap();
                for w in 0..writers {
                    if round_attempted_ok[w] {
                        let slot = &actual[w * 256..(w + 1) * 256];
                        if slot.iter().any(|&b| b != expected_slots[w]) {
                            lost_writes += 1;
                        }
                    }
                }
            }
            let elapsed = total_elapsed;
            let rpcs = total_rpcs;
            let total_writes = writers * rounds;

            println!(
                "  {label} | {:7.1} us/round | rpcs={rpcs:6} | ok={succeeded_writes:4}/{total_writes} | conflicts={conflict_errors:4} | silent_clobbers={lost_writes:4} | elapsed={:.4}s",
                elapsed.as_micros() as f64 / rounds as f64,
                elapsed.as_secs_f64()
            );

            match policy {
                ExtentConflictPolicy::RebaseSubPage => {
                    assert_eq!(
                        conflict_errors, 0,
                        "RebaseSubPage must have 0 conflict errors"
                    );
                    assert_eq!(lost_writes, 0, "RebaseSubPage must have 0 silent clobbers");
                    assert_eq!(succeeded_writes, total_writes);
                }
                ExtentConflictPolicy::FailClosed => {
                    assert_eq!(lost_writes, 0, "FailClosed must have 0 silent clobbers");
                    assert!(conflict_errors > 0, "FailClosed should report conflicts");
                }
                ExtentConflictPolicy::LastPublishWins => {
                    assert_eq!(conflict_errors, 0);
                    assert!(
                        lost_writes > 0,
                        "LastPublishWins should exhibit silent clobbers under same-page contention"
                    );
                }
            }

            for w in 0..writers {
                let _ = mounts[w].close(handles[w]);
                transports[w].close();
            }
            for rl in relays {
                rl.join().unwrap();
            }
            seed_tr.close();
            seed_relay.join().unwrap();
        }
    };

    run_contended(2, rounds_2w);
    run_contended(4, rounds_4w);
}

fn main() {
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let benchmarks: [(&str, fn()); 4] = [
        (
            "bench_exclusive_lease_local_io_vs_shared_write_rpc",
            bench_exclusive_lease_local_io_vs_shared_write_rpc,
        ),
        (
            "bench_dir_lease_1000_creates_batched_vs_unbatched",
            bench_dir_lease_1000_creates_batched_vs_unbatched,
        ),
        ("bench_ring_volume_rpc_rtt", bench_ring_volume_rpc_rtt),
        (
            "bench_concurrent_subpage_extent_conflict_policies",
            bench_concurrent_subpage_extent_conflict_policies,
        ),
    ];
    let mut ran = 0usize;
    for (name, func) in benchmarks {
        if filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())) {
            println!("running {name} ...");
            func();
            ran += 1;
        }
    }
    if ran == 0 {
        eprintln!("no benchmarks matched filters: {filters:?}");
    }
}
