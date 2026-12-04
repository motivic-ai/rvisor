#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! End-to-end tests for Data Roadmap Step 10 (snapshot, clone, and handover hygiene):
//!
//! 1. **Clone isolation (`FencingToken` & unacked queue claim):**
//!    A cloned sandbox cannot act on its parent's `FencingToken` or unacked `Queue` delivery claim,
//!    while read-only `Ring` cursors ARE preserved and resume from the exact checkpoint sequence.
//! 2. **Open `/run/rvisor/data` across snapshot & clone:**
//!    Detaching for clone immediately severs every live host Unix socket, wakes blocked
//!    readers/pollers with `POLLHUP | POLLERR`, returns `EPIPE` on write and `ECONNRESET` -> EOF
//!    on read, clears all scoped `allowed_objects` / `allowed_sessions` / pending captures /
//!    buffered frames, and leaves zero leaked entries across 1,000 open/close cycles.
//! 3. **Warden handover with active `Lock`:**
//!    A sandbox holding an active `Lock` survives warden handover when within
//!    `wall_deadline_ms - safety_margin_ms` (failing closed with `NeedsVerification` until
//!    re-verified/renewed against a live `rvisor-infra-data` `DataServer`, then continuing
//!    monotonic expiry enforcement with its original `FencingToken`), and cleanly rejects /
//!    freezes without resurrection when the handover exceeds the lease TTL or server rejects it.

use std::fs;
use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_data::{
    BinWriter, CreateOrOpenReq, DataClient, DataServer, DataService, FLAG_RESPONSE,
    FRAME_HEADER_LEN, ListenEndpoint, LockMode, ObjectKind, Opcode, RawFrameHeader, StatusCode,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::init_host;
use rvisor_kernel_core::kind::{FsContext, Task};
use rvisor_kernel_fs::{
    FdTable, MemFs, MountFlags, OpenFlags, PollEvents, PollFd, PollOutcome, Vfs,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost};
use rvisor_kernel_table::{Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{TaskHandleSet, TaskTables};
use rvisor_protocol::JobId;
use rvisor_warden_data::{
    DATA_FILE_DIR, DATA_FILE_PATH, DataFile, DataScope, DataSessionSnapshot, DeadlineBreachEvent,
    FencingToken, HeldLeaseRecord, LeaseGuardian, LeaseKind, LocalLeaseStatus, RestoreMode,
    SnapshotQueueClaim, SnapshotRingCursor, WardenDataError,
};

const WAIT: Duration = Duration::from_secs(10);
const ECONNRESET: Errno = Errno(104);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-wdata-snap-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ensure_host() {
    static HOST: OnceLock<&'static LinuxHost> = OnceLock::new();
    HOST.get_or_init(|| {
        let host: &'static LinuxHost = Box::leak(Box::new(LinuxHost::with_registry(Arc::new(
            BackingRegistry::new(),
        ))));
        let _ = init_host(host);
        host
    });
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

struct VfsEnv {
    domain: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    thread: RegisteredThread,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    file: Arc<DataFile>,
}

impl VfsEnv {
    fn new_unscoped(socket: &Path) -> Self {
        Self::new_inner(socket, None)
    }

    fn new_scoped(socket: &Path, scope: DataScope) -> Self {
        Self::new_inner(socket, Some(scope))
    }

    fn new_inner(socket: &Path, scope: Option<DataScope>) -> Self {
        ensure_host();
        let domain = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("tasks"));
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("vfs");
        let thread = domain.register();
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
        let fds = FdTable::with_default_limit();
        let file = match scope {
            Some(s) => DataFile::install_scoped(&vfs, &thread, ctx, DATA_FILE_DIR, socket, s)
                .expect("install scoped DataFile"),
            None => DataFile::install(&vfs, &thread, ctx, DATA_FILE_DIR, socket)
                .expect("install unscoped DataFile"),
        };
        Self {
            domain,
            tasks,
            vfs,
            _root: root,
            thread,
            ctx,
            fds,
            file,
        }
    }

    /// Build a fresh cloned sandbox VFS using `parent.file.clone_for_new_sandbox(...)`.
    fn clone_from(parent: &Self, new_scope: Option<DataScope>) -> Self {
        ensure_host();
        let domain = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("tasks"));
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("vfs");
        let thread = domain.register();
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
        let fds = FdTable::with_default_limit();
        let file = parent
            .file
            .clone_for_new_sandbox(&vfs, new_scope)
            .expect("clone_for_new_sandbox");
        vfs.register_file_ops(
            rvisor_warden_data::DATA_FILE_KIND,
            Arc::clone(&file) as Arc<dyn rvisor_kernel_fs::FileOps>,
        );
        vfs.mkdir(&thread, ctx, b"/run", 0o755).unwrap();
        vfs.mkdir(&thread, ctx, DATA_FILE_DIR, 0o755).unwrap();
        let at = vfs
            .lookup_path(
                &thread,
                ctx,
                DATA_FILE_DIR,
                rvisor_kernel_fs::LookupFlags::MUST_BE_DIR,
            )
            .unwrap();
        let spec = rvisor_kernel_fs::CreateInodeSpec::char_dev(
            0o666,
            rvisor_warden_data::DATA_FILE_RDEV,
            rvisor_warden_data::DATA_FILE_KIND,
            0,
        );
        vfs.mounts()
            .get_fs_for_thread(&thread, at.mount)
            .unwrap()
            .create_entry(
                &thread,
                at.dentry,
                rvisor_warden_data::DATA_FILE_NAME,
                &spec,
                false,
            )
            .unwrap();
        vfs.unpin_path(&thread, at);
        Self {
            domain,
            tasks,
            vfs,
            _root: root,
            thread,
            ctx,
            fds,
            file,
        }
    }

    fn open(&self) -> u32 {
        self.vfs
            .open(
                &self.thread,
                self.ctx,
                &self.fds,
                DATA_FILE_PATH,
                OpenFlags::RDWR | OpenFlags::NONBLOCK,
                0,
            )
            .expect("open /run/rvisor/data")
    }

    fn close(&self, fd: u32) {
        self.vfs
            .close(&self.thread, &self.fds, fd)
            .expect("close fd");
    }

    fn read(&self, fd: u32, buf: &mut [u8]) -> Result<usize, Errno> {
        self.vfs.read(&self.thread, &self.fds, fd, buf)
    }

    fn write(&self, fd: u32, data: &[u8]) -> Result<usize, Errno> {
        self.vfs.write(&self.thread, &self.fds, fd, data)
    }

    fn ready(&self, fd: u32) -> PollEvents {
        self.vfs
            .poll_readiness(&self.thread, &self.fds, fd)
            .expect("poll_readiness")
    }

    fn write_all(&self, fd: u32, mut bytes: &[u8]) {
        let deadline = Instant::now() + WAIT;
        while !bytes.is_empty() {
            match self.vfs.write(&self.thread, &self.fds, fd, bytes) {
                Ok(n) => bytes = &bytes[n..],
                Err(Errno::EAGAIN) => {
                    assert!(Instant::now() < deadline, "write_all timed out");
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("write_all failed: {e:?}"),
            }
        }
    }

    fn read_exact(&self, fd: u32, out: &mut [u8]) {
        let deadline = Instant::now() + WAIT;
        let mut off = 0;
        while off < out.len() {
            match self.vfs.read(&self.thread, &self.fds, fd, &mut out[off..]) {
                Ok(0) => panic!("unexpected EOF after {off}/{} bytes", out.len()),
                Ok(n) => off += n,
                Err(Errno::EAGAIN) => {
                    assert!(Instant::now() < deadline, "read_exact timed out");
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("read_exact failed: {e:?}"),
            }
        }
    }

    fn call_raw(
        &self,
        fd: u32,
        opcode: Opcode,
        stream_id: u64,
        payload: &[u8],
    ) -> (RawFrameHeader, Vec<u8>) {
        let wire = encode_frame_u16(opcode as u16, stream_id, payload);
        self.write_all(fd, &wire);
        self.read_frame(fd)
    }

    fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
        let mut raw = [0u8; FRAME_HEADER_LEN];
        self.read_exact(fd, &mut raw);
        let hdr = RawFrameHeader::decode(&raw);
        assert_eq!(hdr.magic, *b"RVDT", "bad response magic: {hdr:?}");
        assert_ne!(hdr.flags & FLAG_RESPONSE, 0, "missing FLAG_RESPONSE");
        let mut body = vec![0u8; hdr.payload_len as usize];
        if !body.is_empty() {
            self.read_exact(fd, &mut body);
        }
        (hdr, body)
    }
}

impl Drop for VfsEnv {
    fn drop(&mut self) {
        self.vfs.close_all_fds(&self.thread, &self.fds);
        self.vfs.unpin_fs_context(&self.thread, self.ctx);
    }
}

fn encode_frame_u16(opcode: u16, stream_id: u64, payload: &[u8]) -> Vec<u8> {
    let hdr = RawFrameHeader {
        magic: *b"RVDT",
        version: 2,
        flags: 0,
        opcode,
        status: 0,
        stream_id,
        payload_len: payload.len() as u32,
    };
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&hdr.encode());
    out.extend_from_slice(payload);
    out
}

fn encode_create_req(kind: ObjectKind, ns: &str, name: &str, session_id: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u8(kind as u8);
    w.write_str(ns);
    w.write_str(name);
    w.write_u64(session_id);
    w.write_u8(0); // regional
    w.write_u8(0); // durable_default
    w.write_u64(0); // capacity
    w.write_u64(0); // max_bytes
    w.write_u64(0); // ttl_ms
    w.write_u32(0); // obj_flags
    w.write_opt_i64(None);
    w.write_opt_i64(None);
    w.write_str("");
    w.into_vec()
}

fn encode_lock_acquire(object_id: u64, holder: &str, mode: LockMode, ttl_ms: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(holder);
    w.write_u8(mode as u8);
    w.write_u64(ttl_ms);
    w.write_u32(0); // wait_ms
    w.into_vec()
}

fn encode_lock_renew(object_id: u64, holder: &str, token: u64, ttl_ms: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(holder);
    w.write_u64(token);
    w.write_u64(ttl_ms);
    w.into_vec()
}

fn encode_queue_ack(object_id: u64, delivery_ids: &[u64]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(delivery_ids.len() as u32);
    for &id in delivery_ids {
        w.write_u64(id);
    }
    w.into_vec()
}

fn spawn_waiter<T: Send + 'static>(
    env: &VfsEnv,
    wait: impl FnOnce(&Vfs, &FdTable, &PrivateOwner<Task>, &mut RegisteredThread) -> T + Send + 'static,
) -> thread::JoinHandle<T> {
    let (domain, tasks) = (Arc::clone(&env.domain), Arc::clone(&env.tasks));
    let (vfs, fds) = (Arc::clone(&env.vfs), Arc::clone(&env.fds));
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut reg = domain.register();
        let spawned = tasks
            .spawn_init_process(&reg, TaskHandleSet::default())
            .unwrap();
        tx.send(spawned.task).unwrap();
        let out = wait(&vfs, &fds, &spawned.owner, &mut reg);
        tasks.exit_task(spawned.owner, 0, &reg);
        out
    });
    let task = rx.recv_timeout(WAIT).unwrap();
    let deadline = Instant::now() + WAIT;
    while !env.tasks.waiters().is_in_interruptible_wait(task) {
        assert!(Instant::now() < deadline, "waiter never entered wait");
        thread::sleep(Duration::from_millis(1));
    }
    handle
}

fn join_timeout<T>(h: thread::JoinHandle<T>) -> T {
    let deadline = Instant::now() + WAIT;
    while !h.is_finished() {
        assert!(Instant::now() < deadline, "thread did not finish in time");
        thread::sleep(Duration::from_millis(1));
    }
    h.join().unwrap()
}

// ===========================================================================
// Test 1: Clone isolation — FencingToken & unacked queue claim stripped,
//         read-only Ring cursor preserved
// ===========================================================================

#[test]
fn clone_strips_fencing_token_and_unacked_queue_claim_while_preserving_ring_cursor() {
    let dir = TempDir::new("clone-iso");
    let sock = dir.0.join("data.sock");
    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Unix(sock.clone()), svc)
        .expect("start server")
        .spawn();

    // 1. Parent creates Lock, Queue, and Ring on the real DataServer.
    let mut parent_client = DataClient::connect_unix(&sock).expect("parent connect");
    let lock_obj = parent_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "ns-parent",
            "billing-lock",
        ))
        .unwrap()
        .object_id;
    let queue_obj = parent_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "ns-parent",
            "work-queue",
        ))
        .unwrap()
        .object_id;
    let ring_obj = parent_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "ns-parent",
            "events-ring",
        ))
        .unwrap()
        .object_id;

    // Parent acquires Lock -> real FencingToken, recorded in parent's LeaseGuardian.
    let lock_acq = parent_client
        .lock_acquire(lock_obj, "parent-sbx", LockMode::Exclusive, 15_000, 0)
        .expect("parent lock_acquire");
    let parent_token = FencingToken(lock_acq.fencing_token);
    let parent_guardian = LeaseGuardian::new();
    let t0 = Instant::now();
    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            lock_obj,
            "billing-lock",
            LeaseKind::Lock,
            parent_token,
            t0 + Duration::from_secs(15),
            lock_acq.expires_at_ms,
            Duration::from_millis(500),
        ))
        .unwrap();

    // Parent enqueues and claims a competing Queue message (unacked delivery_id).
    parent_client
        .queue_put_batch(queue_obj, &[b"job-payload".as_slice()], false)
        .unwrap();
    let deliveries = parent_client
        .queue_get(queue_obj, "parent-consumer", 1, 0, 30_000, false)
        .unwrap();
    assert_eq!(deliveries.len(), 1);
    let unacked_delivery_id = deliveries[0].delivery_id;
    let unacked_seq = deliveries[0].seq;

    // Parent appends 3 items to Ring and reads item 0 (checkpoint cursor = 1).
    parent_client
        .ring_append_batch(
            ring_obj,
            &[
                b"evt-0".as_slice(),
                b"evt-1".as_slice(),
                b"evt-2".as_slice(),
            ],
            false,
        )
        .unwrap();
    let fetched = parent_client
        .ring_fetch(ring_obj, "r1", 0, 1, 64 * 1024, 0)
        .unwrap();
    assert_eq!(fetched.items.len(), 1);
    assert_eq!(fetched.items[0].payload, b"evt-0");
    let checkpoint_cursor = fetched.items[0].seq + 1;

    // 2. Capture & serialize DataSessionSnapshot.
    let snap = DataSessionSnapshot::capture(
        JobId::new(0, 100),
        vec![SnapshotRingCursor {
            ring_name: "events-ring".into(),
            reader_id: 1,
            cursor: checkpoint_cursor,
        }],
        &parent_guardian,
        vec![SnapshotQueueClaim {
            queue_name: "work-queue".into(),
            delivery_id: unacked_delivery_id,
            seq: unacked_seq,
        }],
    );
    let encoded = snap.encode().expect("encode snapshot");
    let decoded = DataSessionSnapshot::decode(&encoded).expect("decode snapshot");

    // 3. Clone restores via restore_clone into a fresh LeaseGuardian.
    let clone_guardian = LeaseGuardian::new();
    let restored = decoded.restore_clone(JobId::new(0, 200), &clone_guardian);

    assert_eq!(restored.mode, RestoreMode::Clone);
    assert_eq!(restored.job_id, JobId::new(0, 200));
    // ZERO leases and ZERO unacked queue claims inherited!
    assert!(restored.leases_requiring_verification.is_empty());
    assert!(restored.in_flight_claims.is_empty());
    assert_eq!(clone_guardian.active_lease_count(), 0);
    assert_eq!(
        clone_guardian.check_local(lock_obj, "billing-lock"),
        LocalLeaseStatus::NotHeld
    );
    // Attempting to renew or verify parent's FencingToken on clone's guardian MUST fail.
    assert!(matches!(
        clone_guardian.renew_lease(
            lock_obj,
            "billing-lock",
            parent_token,
            Instant::now() + Duration::from_secs(10),
            now_unix_ms() + 10_000,
            None,
        ),
        Err(WardenDataError::LeaseNotFound { .. })
    ));
    assert!(matches!(
        clone_guardian.mark_verified(
            lock_obj,
            "billing-lock",
            parent_token,
            Instant::now() + Duration::from_secs(10),
            now_unix_ms() + 10_000,
        ),
        Err(WardenDataError::LeaseNotFound { .. })
    ));

    // 4. Scoped DataFile cloned for the new sandbox also blocks acting on parent's lock_obj
    //    (FencingToken) or parent's queue_obj (unacked delivery_id).
    let parent_vfs = VfsEnv::new_scoped(&sock, DataScope::new("ns-parent"));
    let clone_vfs = VfsEnv::clone_from(&parent_vfs, None);
    let clone_fd = clone_vfs.open();

    let (hdr_renew, _) = clone_vfs.call_raw(
        clone_fd,
        Opcode::LockRenew,
        1,
        &encode_lock_renew(lock_obj, "parent-sbx", parent_token.0, 15_000),
    );
    assert_eq!(
        hdr_renew.status,
        StatusCode::Unauthorized as u16,
        "clone must not renew parent lock_obj without its own grant"
    );

    let (hdr_ack, _) = clone_vfs.call_raw(
        clone_fd,
        Opcode::QueueAck,
        2,
        &encode_queue_ack(queue_obj, &[unacked_delivery_id]),
    );
    assert_eq!(
        hdr_ack.status,
        StatusCode::Unauthorized as u16,
        "clone must not ack parent's unacked queue delivery"
    );

    // 5. Read-only Ring cursor IS preserved and resumes from the exact checkpoint offset!
    assert_eq!(restored.ring_cursors.len(), 1);
    assert_eq!(restored.ring_cursors[0].ring_name, "events-ring");
    assert_eq!(restored.ring_cursors[0].cursor, checkpoint_cursor);

    let mut clone_ring_client = DataClient::connect_unix(&sock).expect("clone ring client");
    let clone_ring_id = clone_ring_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "ns-parent",
            "events-ring",
        ))
        .unwrap()
        .object_id;
    let remaining = clone_ring_client
        .ring_fetch(
            clone_ring_id,
            "r1-clone",
            restored.ring_cursors[0].cursor,
            10,
            64 * 1024,
            0,
        )
        .unwrap();
    assert_eq!(remaining.items.len(), 2);
    assert_eq!(remaining.items[0].payload, b"evt-1");
    assert_eq!(remaining.items[1].payload, b"evt-2");

    // Parent's queue delivery is still untouched (in_flight == 1) because clone could not ack it.
    let qstats = parent_client.queue_stats(queue_obj).unwrap();
    assert_eq!(qstats.in_flight, 1);

    drop(clone_vfs);
    drop(parent_vfs);
    server.shutdown();
}

// ===========================================================================
// Test 2: Open /run/rvisor/data does not carry host connection or grants into
//         clone; wakes blocked pollers; zero leak over 1,000 open/close cycles
// ===========================================================================

#[test]
fn open_data_file_detaches_host_connections_and_wipes_scope_grants_on_clone() {
    let dir = TempDir::new("detach-scoped");
    let sock = dir.0.join("data.sock");
    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Unix(sock.clone()), svc)
        .expect("start server")
        .spawn();

    let env = VfsEnv::new_scoped(&sock, DataScope::new("tenant-a"));
    let pre_clone_fd = env.open();
    assert_eq!(env.file.open_count(), 1);
    assert_eq!(env.file.tracked_fd_count(), 1);

    // Open a session, create a Lock object in tenant-a, and acquire a lock over the open fd.
    let mut sess_req = BinWriter::new();
    sess_req.write_u64(30_000);
    sess_req.write_str("parent-sbx");
    let (hdr_sess, body_sess) =
        env.call_raw(pre_clone_fd, Opcode::OpenSession, 1, &sess_req.into_vec());
    assert_eq!(hdr_sess.status, StatusCode::Ok as u16);
    let parent_session_id = u64::from_le_bytes(body_sess[..8].try_into().unwrap());

    let (hdr_obj, body_obj) = env.call_raw(
        pre_clone_fd,
        Opcode::CreateOrOpenObject,
        2,
        &encode_create_req(
            ObjectKind::Lock,
            "tenant-a",
            "shared-lock",
            parent_session_id,
        ),
    );
    assert_eq!(hdr_obj.status, StatusCode::Ok as u16);
    let parent_lock_id = u64::from_le_bytes(body_obj[..8].try_into().unwrap());

    let (hdr_acq, body_acq) = env.call_raw(
        pre_clone_fd,
        Opcode::LockAcquire,
        3,
        &encode_lock_acquire(parent_lock_id, "parent", LockMode::Exclusive, 15_000),
    );
    assert_eq!(hdr_acq.status, StatusCode::Ok as u16);
    let parent_tok = u64::from_le_bytes(body_acq[..8].try_into().unwrap());
    assert!(parent_tok >= 1);

    assert_eq!(env.file.scope_grant_counts(), (1, 1));

    // Detach for clone!
    let detached = env.file.detach_for_clone();
    assert_eq!(detached, 1);
    // Calling again is idempotent (0 additional connections detached).
    assert_eq!(env.file.detach_for_clone(), 0);

    // Zero active host connections AND zero inherited scope grants!
    assert_eq!(env.file.open_count(), 0);
    assert_eq!(env.file.scope_grant_counts(), (0, 0));

    // Pre-clone fd is severed: POLLHUP | POLLERR | POLLIN set, write -> EPIPE, read -> ECONNRESET then EOF.
    let ev = env.ready(pre_clone_fd);
    assert!(ev.contains(PollEvents::HUP), "expected POLLHUP, got {ev:?}");
    assert!(ev.contains(PollEvents::ERR), "expected POLLERR, got {ev:?}");
    assert!(ev.contains(PollEvents::IN), "expected POLLIN, got {ev:?}");

    assert_eq!(
        env.write(pre_clone_fd, &encode_frame_u16(Opcode::Ping as u16, 4, &[])),
        Err(Errno::EPIPE)
    );
    let mut rx = [0u8; 64];
    assert_eq!(env.read(pre_clone_fd, &mut rx), Err(ECONNRESET));
    assert_eq!(env.read(pre_clone_fd, &mut rx), Ok(0));

    // Closing the stale pre-clone fd removes it from the tracking table.
    env.close(pre_clone_fd);
    assert_eq!(env.file.tracked_fd_count(), 0);

    // Opening a brand-new /run/rvisor/data fd after clone works cleanly, stays pinned to tenant-a,
    // and CANNOT use parent's session_id or object_id without opening its own!
    let post_clone_fd = env.open();
    assert_eq!(env.file.open_count(), 1);

    let (hdr_hb, _) = env.call_raw(
        post_clone_fd,
        Opcode::HeartbeatSession,
        10,
        &parent_session_id.to_le_bytes(),
    );
    assert_eq!(
        hdr_hb.status,
        StatusCode::Unauthorized as u16,
        "post-clone fd must not reuse parent session_id"
    );

    let (hdr_renew, _) = env.call_raw(
        post_clone_fd,
        Opcode::LockRenew,
        11,
        &encode_lock_renew(parent_lock_id, "parent", parent_tok, 15_000),
    );
    assert_eq!(
        hdr_renew.status,
        StatusCode::Unauthorized as u16,
        "post-clone fd must not reuse parent object_id"
    );

    // Namespace pinning is still enforced (foreign namespace rejected).
    let (hdr_foreign, _) = env.call_raw(
        post_clone_fd,
        Opcode::CreateOrOpenObject,
        12,
        &encode_create_req(ObjectKind::Dict, "tenant-b", "forbidden", 0),
    );
    assert_eq!(hdr_foreign.status, StatusCode::Unauthorized as u16);

    // Clone CAN open its own brand-new session & object in its pinned namespace.
    let mut sess_req2 = BinWriter::new();
    sess_req2.write_u64(30_000);
    sess_req2.write_str("clone-sbx");
    let (hdr_new_sess, _) = env.call_raw(
        post_clone_fd,
        Opcode::OpenSession,
        13,
        &sess_req2.into_vec(),
    );
    assert_eq!(hdr_new_sess.status, StatusCode::Ok as u16);

    env.close(post_clone_fd);
    assert_eq!(env.file.open_count(), 0);
    assert_eq!(env.file.tracked_fd_count(), 0);

    drop(env);
    server.shutdown();
}

#[test]
fn detach_for_clone_wakes_blocked_poller_and_severs_unscoped_host_socket() {
    let dir = TempDir::new("detach-wake");
    let sock = dir.0.join("spy.sock");
    let listener = UnixListener::bind(&sock).expect("bind spy socket");

    let bytes_received = Arc::new(AtomicUsize::new(0));
    let peer_saw_eof = Arc::new(AtomicUsize::new(0));
    let bytes_bg = Arc::clone(&bytes_received);
    let eof_bg = Arc::clone(&peer_saw_eof);

    let spy = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 256];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => {
                    eof_bg.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                Ok(n) => {
                    bytes_bg.fetch_add(n, Ordering::SeqCst);
                }
                Err(_) => break,
            }
        }
    });

    let env = VfsEnv::new_unscoped(&sock);
    let fd = env.open();
    assert_eq!(env.file.open_count(), 1);

    // Park a waiter thread in `poll_fds` waiting for POLLIN on `fd`.
    let waiter = spawn_waiter(&env, move |vfs, fds, owner, reg| {
        let mut pfds = [PollFd {
            fd: fd as i32,
            events: PollEvents::IN.0 as u16,
            revents: 0,
        }];
        let out = vfs.poll_fds(fds, &mut pfds, None, owner, reg);
        (out, PollEvents(pfds[0].revents.into()))
    });

    // Detach for clone: MUST wake the blocked poller with POLLHUP | POLLERR and close host socket!
    assert_eq!(env.file.detach_for_clone(), 1);
    assert_eq!(env.file.open_count(), 0);

    let (poll_res, revents) = join_timeout(waiter);
    assert_eq!(poll_res, Ok(PollOutcome::Ready(1)));
    assert!(
        revents.contains(PollEvents::HUP),
        "expected POLLHUP on wakeup, got {revents:?}"
    );
    assert!(
        revents.contains(PollEvents::ERR),
        "expected POLLERR on wakeup, got {revents:?}"
    );

    // Writing to the detached fd MUST fail with EPIPE and deliver zero bytes to the host peer.
    assert_eq!(env.write(fd, b"must-not-reach-host"), Err(Errno::EPIPE));

    // Spy server thread MUST observe EOF because the host Unix socket was closed immediately.
    join_timeout(spy);
    assert_eq!(peer_saw_eof.load(Ordering::SeqCst), 1);
    assert_eq!(bytes_received.load(Ordering::SeqCst), 0);

    env.close(fd);
    assert_eq!(env.file.tracked_fd_count(), 0);
}

#[test]
fn open_close_1000_fds_leaves_zero_leaked_connection_entries() {
    let dir = TempDir::new("no-leak");
    let sock = dir.0.join("data.sock");
    let listener = UnixListener::bind(&sock).expect("bind");
    let stop = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let sock_bg = sock.clone();
    let acceptor = thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            drop(stream);
            if stop_bg.load(Ordering::Acquire) != 0 {
                break;
            }
        }
    });

    let env = VfsEnv::new_scoped(&sock, DataScope::new("leak-test"));
    for i in 0..1_000 {
        let fd = env.open();
        if i % 250 == 0 {
            let _ = env.file.detach_for_clone();
        }
        env.close(fd);
    }

    assert_eq!(env.file.open_count(), 0);
    assert_eq!(env.file.tracked_fd_count(), 0);

    stop.store(1, Ordering::Release);
    let _ = std::os::unix::net::UnixStream::connect(&sock_bg);
    join_timeout(acceptor);
}

// ===========================================================================
// Test 3: Warden handover preserves active Lock when within TTL, rejects
//         without resurrection when expired
// ===========================================================================

#[test]
fn warden_handover_preserves_active_lock_within_ttl_and_continues_monotonic_guard() {
    let dir = TempDir::new("handover-ok");
    let sock = dir.0.join("data.sock");
    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Unix(sock.clone()), svc)
        .expect("start server")
        .spawn();

    let mut client = DataClient::connect_unix(&sock).expect("connect");
    let lock_obj = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "prod",
            "leader-lock",
        ))
        .unwrap()
        .object_id;

    // 1. Old warden acquires a real 10s Lock on DataServer and records it in parent_guardian.
    let acq = client
        .lock_acquire(lock_obj, "sbx-42", LockMode::Exclusive, 10_000, 0)
        .expect("lock_acquire");
    let orig_token = FencingToken(acq.fencing_token);
    let margin = Duration::from_millis(500);

    let parent_guardian = LeaseGuardian::new();
    let t0 = Instant::now();
    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            lock_obj,
            "leader-lock",
            LeaseKind::Lock,
            orig_token,
            t0 + Duration::from_secs(10),
            acq.expires_at_ms,
            margin,
        ))
        .unwrap();

    // 2. Old warden captures snapshot for handover.
    let snap =
        DataSessionSnapshot::capture(JobId::new(0, 42), Vec::new(), &parent_guardian, Vec::new());
    let wire = snap.encode().unwrap();
    let decoded = DataSessionSnapshot::decode(&wire).unwrap();

    // 3. New warden restores within wall-clock deadline - safety margin.
    let breaches = Arc::new(Mutex::new(Vec::<DeadlineBreachEvent>::new()));
    let breaches_cb = Arc::clone(&breaches);
    let new_guardian = LeaseGuardian::with_breach_callback(Arc::new(move |ev| {
        breaches_cb.lock().unwrap().push(ev.clone());
    }));

    let t_handover = Instant::now();
    let now_wall_ms = now_unix_ms();
    assert!(
        now_wall_ms + 500 < acq.expires_at_ms,
        "test lock should still have plenty of TTL"
    );

    let res = decoded
        .restore_handover(&new_guardian, t_handover, now_wall_ms)
        .expect("restore_handover");
    assert!(res.expired_leases.is_empty());
    assert!(res.breach_events.is_empty());
    assert_eq!(res.session.leases_requiring_verification.len(), 1);
    assert!(!new_guardian.is_frozen());
    assert!(new_guardian.has_unverified_leases());

    // Before server verification, local check MUST return NeedsVerification and fence fails closed!
    assert_eq!(
        new_guardian.check_local_at(lock_obj, "leader-lock", t_handover),
        LocalLeaseStatus::NeedsVerification {
            fencing_token: orig_token,
        }
    );
    assert_eq!(
        new_guardian.effective_fence_deadline_at(None, t_handover),
        Some(t_handover)
    );

    // 4. New warden verifies & renews the live Lock on DataServer using the original FencingToken.
    let renewed = client
        .lock_renew(lock_obj, "sbx-42", orig_token.0, 10_000)
        .expect("live lock_renew across handover must succeed");
    assert_eq!(renewed.fencing_token, orig_token.0);

    let fresh_monotonic_dl = t_handover + Duration::from_secs(10);
    new_guardian
        .mark_verified(
            lock_obj,
            "leader-lock",
            orig_token,
            fresh_monotonic_dl,
            renewed.expires_at_ms,
        )
        .expect("mark_verified");

    // 5. Lock now continues seamlessly with its original FencingToken and monotonic expiry guard!
    assert!(!new_guardian.has_unverified_leases());
    assert!(!new_guardian.is_frozen());
    assert_eq!(
        new_guardian.check_local_at(lock_obj, "leader-lock", t_handover + Duration::from_secs(1)),
        LocalLeaseStatus::Valid {
            fencing_token: orig_token,
            remaining_safe: Duration::from_millis(8_500),
            remaining_until_server_expiry: Duration::from_secs(9),
        }
    );
    assert!(breaches.lock().unwrap().is_empty());

    // Monotonic expiry guard fires strictly before server TTL expiry (at t_handover + 9.5s).
    let fired = new_guardian.poll_deadlines_at(t_handover + Duration::from_millis(9_500));
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].fencing_token, orig_token);
    assert!(new_guardian.is_frozen());
    assert_eq!(breaches.lock().unwrap().len(), 1);

    server.shutdown();
}

#[test]
fn warden_handover_rejects_expired_lock_without_resurrection() {
    let dir = TempDir::new("handover-exp");
    let sock = dir.0.join("data.sock");
    let svc = Arc::new(DataService::in_memory());
    let server = DataServer::bind(ListenEndpoint::Unix(sock.clone()), svc)
        .expect("start server")
        .spawn();

    let mut client = DataClient::connect_unix(&sock).expect("connect");
    let lock_obj = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "prod",
            "short-lock",
        ))
        .unwrap()
        .object_id;

    // Acquire a short-TTL (80ms) Lock on DataServer.
    let acq = client
        .lock_acquire(lock_obj, "sbx-old", LockMode::Exclusive, 80, 0)
        .expect("lock_acquire");
    let old_token = FencingToken(acq.fencing_token);

    let parent_guardian = LeaseGuardian::new();
    let t0 = Instant::now();
    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            lock_obj,
            "short-lock",
            LeaseKind::Lock,
            old_token,
            t0 + Duration::from_millis(80),
            acq.expires_at_ms,
            Duration::from_millis(20),
        ))
        .unwrap();

    let snap =
        DataSessionSnapshot::capture(JobId::new(0, 99), Vec::new(), &parent_guardian, Vec::new());
    let decoded = DataSessionSnapshot::decode(&snap.encode().unwrap()).unwrap();

    // --- Subcase B1: Wall-clock handover exceeded wall_deadline_ms - safety_margin_ms ---
    let fired_b1 = Arc::new(Mutex::new(Vec::<DeadlineBreachEvent>::new()));
    let fired_b1_cb = Arc::clone(&fired_b1);
    let guardian_b1 = LeaseGuardian::with_breach_callback(Arc::new(move |ev| {
        fired_b1_cb.lock().unwrap().push(ev.clone());
    }));

    let t_late = Instant::now();
    let late_wall_ms = acq.expires_at_ms.saturating_add(500);
    let res = decoded
        .restore_handover(&guardian_b1, t_late, late_wall_ms)
        .expect("restore_handover");

    assert_eq!(res.expired_leases.len(), 1);
    assert_eq!(res.expired_leases[0].fencing_token, old_token);
    assert!(res.session.leases_requiring_verification.is_empty());
    assert_eq!(res.breach_events.len(), 1);
    assert!(guardian_b1.is_frozen());
    assert_eq!(fired_b1.lock().unwrap().len(), 1);
    assert_eq!(guardian_b1.active_lease_count(), 0);
    assert_eq!(
        guardian_b1.check_local_at(lock_obj, "short-lock", t_late),
        LocalLeaseStatus::NotHeld
    );
    // Expired lease MUST NOT be resurrectable via mark_verified!
    assert!(matches!(
        guardian_b1.mark_verified(
            lock_obj,
            "short-lock",
            old_token,
            t_late + Duration::from_secs(10),
            late_wall_ms + 10_000,
        ),
        Err(WardenDataError::LeaseNotFound { .. })
    ));

    // --- Subcase B2: Server-side lock actually expires during handover and is taken by another ---
    // Simulate a handover where local wall clock looked fine (skew) so restore_resume installed
    // NeedsVerification, then live server renewal rejects the expired token -> reject_unverified_lease.
    thread::sleep(Duration::from_millis(120));

    // Another sandbox acquires the now-expired lock with a strictly higher FencingToken.
    let other_acq = client
        .lock_acquire(lock_obj, "sbx-other", LockMode::Exclusive, 10_000, 0)
        .expect("other sandbox acquires expired lock");
    assert!(other_acq.fencing_token > old_token.0);

    let fired_b2 = Arc::new(Mutex::new(Vec::<DeadlineBreachEvent>::new()));
    let fired_b2_cb = Arc::clone(&fired_b2);
    let guardian_b2 = LeaseGuardian::with_breach_callback(Arc::new(move |ev| {
        fired_b2_cb.lock().unwrap().push(ev.clone());
    }));
    let t_resume = Instant::now();
    decoded.restore_resume(&guardian_b2, t_resume).unwrap();
    assert_eq!(
        guardian_b2.check_local_at(lock_obj, "short-lock", t_resume),
        LocalLeaseStatus::NeedsVerification {
            fencing_token: old_token,
        }
    );

    // Server rejects renewal with old_token.
    assert!(
        client
            .lock_renew(lock_obj, "sbx-old", old_token.0, 10_000)
            .is_err(),
        "DataServer must reject expired/superseded fencing token"
    );

    // Warden drops the failed lease and freezes the guest.
    let breach = guardian_b2
        .reject_unverified_lease(lock_obj, "short-lock", Instant::now())
        .expect("breach event emitted");
    assert_eq!(breach.fencing_token, old_token);
    assert!(guardian_b2.is_frozen());
    assert_eq!(fired_b2.lock().unwrap().len(), 1);
    assert_eq!(
        guardian_b2.check_local(lock_obj, "short-lock"),
        LocalLeaseStatus::NotHeld
    );

    server.shutdown();
}
