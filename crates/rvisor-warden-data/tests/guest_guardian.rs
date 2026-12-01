#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! End-to-end integration tests for automatic guest-driven [`LeaseGuardian`] expiry enforcement
//! over a scoped `/run/rvisor/data` [`DataFile`]:
//! 1. Acquire -> auto-tracked -> Renew advances deadline across >1x TTL -> Release clears.
//! 2. Expiry stop fires strictly BEFORE server TTL expires (verified via server `lock_check` at
//!    breach time), freezes the guardian, and fails closed on subsequent guest writes.
//! 3. Failed lock responses (`LockContended`, `LockNotHeld`) and mismatched/pipelined `stream_id`
//!    responses never corrupt `LeaseGuardian`.
//! 4. `DataFile::clone_for_new_sandbox` never inherits or aliases the parent's `LeaseGuardian`.
//! 5. `RLock` reentrant depth tracking and `RWLock` multi-reader tracking.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::{
    BinReader, BinWriter, CreateOrOpenReq, DataClient, DataServer, DataServerHandle, DataService,
    FLAG_RESPONSE, FRAME_HEADER_LEN, ListenEndpoint, LockMode, ObjectKind, Opcode, RawFrameHeader,
    StatusCode,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::init_host;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags, Vfs};
use rvisor_kernel_platform::LinuxHost;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_warden_data::{
    DATA_FILE_DIR, DATA_FILE_PATH, DataFile, DataScope, DeadlineBreachEvent, FencingToken,
    LeaseGuardian, LeaseKind, LocalLeaseStatus,
};

const WAIT: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-wdata-guardian-{tag}-{}-{n}",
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

struct ServerGuard {
    server: Option<DataServerHandle>,
}

impl ServerGuard {
    fn start(sock: &Path) -> Self {
        let service = Arc::new(DataService::in_memory());
        let server = DataServer::bind(ListenEndpoint::Unix(sock.to_path_buf()), service)
            .expect("bind")
            .spawn();
        Self {
            server: Some(server),
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.shutdown();
        }
    }
}

struct ScopedEnv {
    _domain: Arc<QuiescenceDomain>,
    thread: RegisteredThread,
    vfs: Arc<Vfs>,
    _root: MemFs,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    file: Arc<DataFile>,
}

impl ScopedEnv {
    fn new(socket: &Path, scope: DataScope) -> Self {
        static HOST: std::sync::OnceLock<LinuxHost> = std::sync::OnceLock::new();
        let _ = init_host(HOST.get_or_init(LinuxHost::new));
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("tasks"));
        let vfs = Vfs::with_tasks(tasks).expect("vfs");
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
        let fds = FdTable::with_default_limit();
        let file = DataFile::install_scoped(&vfs, &thread, ctx, DATA_FILE_DIR, socket, scope)
            .expect("install scoped DataFile");
        Self {
            _domain: domain,
            thread,
            vfs,
            _root: root,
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
        let wire = encode_frame(opcode, stream_id, payload);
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

fn encode_frame(opcode: Opcode, stream_id: u64, payload: &[u8]) -> Vec<u8> {
    let hdr = RawFrameHeader {
        magic: *b"RVDT",
        version: 2,
        flags: 0,
        opcode: opcode as u16,
        status: 0,
        stream_id,
        payload_len: payload.len() as u32,
    };
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&hdr.encode());
    out.extend_from_slice(payload);
    out
}

fn encode_create_named(kind: ObjectKind, ns: &str, name: &str) -> Vec<u8> {
    let req = CreateOrOpenReq::named(kind, ns, name);
    let mut w = BinWriter::new();
    req.encode(&mut w);
    w.into_vec()
}

fn encode_lock_acquire(
    object_id: u64,
    holder_id: &str,
    mode: LockMode,
    ttl_ms: u64,
    wait_ms: u32,
) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(holder_id);
    w.write_u8(mode as u8);
    w.write_u64(ttl_ms);
    w.write_u32(wait_ms);
    w.into_vec()
}

fn encode_lock_renew(object_id: u64, holder_id: &str, token: u64, ttl_ms: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(holder_id);
    w.write_u64(token);
    w.write_u64(ttl_ms);
    w.into_vec()
}

fn encode_lock_release(object_id: u64, holder_id: &str, token: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(holder_id);
    w.write_u64(token);
    w.into_vec()
}

fn encode_counter_add(object_id: u64, delta: i64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_i64(delta);
    w.into_vec()
}

#[test]
fn guest_lock_acquire_renew_and_release_auto_tracked() {
    let dir = TempDir::new("lifecycle");
    let sock = dir.0.join("data.sock");
    let _srv = ServerGuard::start(&sock);

    let breach_count = Arc::new(AtomicUsize::new(0));
    let breach_count_cb = Arc::clone(&breach_count);
    let guardian = Arc::new(LeaseGuardian::with_breach_callback(Arc::new(move |_ev| {
        breach_count_cb.fetch_add(1, Ordering::SeqCst);
    })));
    let _watchdog = guardian
        .spawn_watchdog(Duration::from_millis(10))
        .expect("spawn watchdog");

    let safety_margin = Duration::from_millis(120);
    let scope = DataScope::new("ns-guard")
        .with_guardian(Arc::clone(&guardian))
        .with_guardian_safety_margin(safety_margin);
    let env = ScopedEnv::new(&sock, scope);
    let fd = env.open();

    // Create a Lock in guest's namespace.
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::CreateOrOpenObject,
        1,
        &encode_create_named(ObjectKind::Lock, "ns-guard", "job-lock"),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let lock_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    // Acquire with ttl_ms = 350.
    let ttl_ms = 350u64;
    let before_send = Instant::now();
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        2,
        &encode_lock_acquire(lock_id, "guest-1", LockMode::Exclusive, ttl_ms, 0),
    );
    let after_recv = Instant::now();
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let mut r = BinReader::new(&body);
    let token = r.read_u64().unwrap();
    let _expires_at_ms = r.read_u64().unwrap();
    let depth = r.read_u32().unwrap();
    assert_eq!(depth, 1);

    // LeaseGuardian MUST automatically track the exact FencingToken and conservative deadline.
    assert_eq!(guardian.active_lease_count(), 1);
    let held = guardian.held_leases();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].object_id, lock_id);
    assert_eq!(held[0].resource, "guest-1");
    assert_eq!(held[0].kind, LeaseKind::Lock);
    assert_eq!(held[0].fencing_token, FencingToken(token));
    assert_eq!(held[0].safety_margin, safety_margin);
    assert!(
        held[0].monotonic_deadline >= before_send + Duration::from_millis(ttl_ms),
        "monotonic_deadline anchored before send_instant"
    );
    assert!(
        held[0].monotonic_deadline <= after_recv + Duration::from_millis(ttl_ms),
        "monotonic_deadline must be conservatively anchored at send_instant"
    );
    assert!(matches!(
        guardian.check_local(lock_id, "guest-1"),
        LocalLeaseStatus::Valid { fencing_token, .. } if fencing_token == FencingToken(token)
    ));

    // Renew twice across > 1x TTL (total elapsed ~420ms > 350ms TTL) without breaching!
    let mut prev_deadline = held[0].monotonic_deadline;
    for step in 0..2u64 {
        thread::sleep(Duration::from_millis(140));
        let (hdr, body) = env.call_raw(
            fd,
            Opcode::LockRenew,
            10 + step,
            &encode_lock_renew(lock_id, "guest-1", token, ttl_ms),
        );
        assert_eq!(hdr.status, StatusCode::Ok as u16);
        let mut r = BinReader::new(&body);
        let renewed_tok = r.read_u64().unwrap();
        assert_eq!(renewed_tok, token);
        let new_deadline = guardian.held_leases()[0].monotonic_deadline;
        assert!(
            new_deadline > prev_deadline,
            "renew #{step} must advance monotonic_deadline"
        );
        prev_deadline = new_deadline;
    }
    thread::sleep(Duration::from_millis(140));
    assert_eq!(
        breach_count.load(Ordering::SeqCst),
        0,
        "renewed lock must not breach"
    );
    assert!(!guardian.is_frozen());

    // Release cleanly -> guardian clears lease.
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockRelease,
        20,
        &encode_lock_release(lock_id, "guest-1", token),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let remaining_depth = u32::from_le_bytes(body[0..4].try_into().unwrap());
    assert_eq!(remaining_depth, 0);
    assert_eq!(guardian.active_lease_count(), 0);
    assert_eq!(
        guardian.check_local(lock_id, "guest-1"),
        LocalLeaseStatus::NotHeld
    );
    assert_eq!(breach_count.load(Ordering::SeqCst), 0);
}

#[test]
fn expiry_stop_fires_strictly_before_server_ttl_and_fails_closed() {
    let dir = TempDir::new("expiry-stop");
    let sock = dir.0.join("data.sock");
    let _srv = ServerGuard::start(&sock);

    let breach_state = Arc::new((
        Mutex::new(None::<(DeadlineBreachEvent, Instant)>),
        Condvar::new(),
    ));
    let breach_state_cb = Arc::clone(&breach_state);
    let guardian = Arc::new(LeaseGuardian::with_breach_callback(Arc::new(move |ev| {
        let (lock, cv) = &*breach_state_cb;
        let mut slot = lock.lock().unwrap();
        if slot.is_none() {
            *slot = Some((ev.clone(), Instant::now()));
            cv.notify_all();
        }
    })));
    let _watchdog = guardian
        .spawn_watchdog(Duration::from_millis(5))
        .expect("spawn watchdog");

    // 400ms server TTL with 150ms safety margin -> breach fires around 250ms, well before 400ms.
    let ttl_ms = 400u64;
    let safety_margin = Duration::from_millis(150);
    let scope = DataScope::new("ns-expire")
        .with_guardian(Arc::clone(&guardian))
        .with_guardian_safety_margin(safety_margin);
    let env = ScopedEnv::new(&sock, scope);
    let fd = env.open();

    // Create a Counter (to prove post-breach writes never reach the server) and a Lock.
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::CreateOrOpenObject,
        1,
        &encode_create_named(ObjectKind::Counter, "ns-expire", "writes"),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let counter_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    let (hdr, body) = env.call_raw(
        fd,
        Opcode::CreateOrOpenObject,
        2,
        &encode_create_named(ObjectKind::Lock, "ns-expire", "short-lock"),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let lock_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    // Acquire lock and intentionally do NOT renew.
    let acquire_start = Instant::now();
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        3,
        &encode_lock_acquire(lock_id, "holder-x", LockMode::Exclusive, ttl_ms, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let token = u64::from_le_bytes(body[0..8].try_into().unwrap());

    // Wait for watchdog breach callback.
    let (lock, cv) = &*breach_state;
    let guard = lock.lock().unwrap();
    let (guard, timeout_res) = cv
        .wait_timeout_while(guard, Duration::from_secs(3), |slot| slot.is_none())
        .unwrap();
    assert!(!timeout_res.timed_out(), "breach callback did not fire");
    let (ev, breach_at) = guard.clone().unwrap();
    drop(guard);

    let elapsed = breach_at.duration_since(acquire_start);
    assert_eq!(ev.object_id, lock_id);
    assert_eq!(ev.resource, "holder-x");
    assert_eq!(ev.fencing_token, FencingToken(token));
    assert!(
        elapsed < Duration::from_millis(ttl_ms),
        "breach fired at {elapsed:?}, which is NOT strictly before server TTL ({ttl_ms}ms)!"
    );

    // Immediately verify directly on the server that the lock is STILL valid at breach time!
    let mut host_client = DataClient::connect_unix(&sock).expect("host client");
    let server_check = host_client.lock_check(lock_id, "holder-x", token);
    assert!(
        server_check.is_ok(),
        "lock must STILL be held on server when warden breach fires (got {server_check:?}, elapsed={elapsed:?})"
    );

    // Guardian must be frozen, and subsequent guest writes on BOTH existing and newly opened
    // /run/rvisor/data fds must fail closed with EPIPE and never reach the server!
    assert!(guardian.is_frozen());
    let add_wire = encode_frame(Opcode::CounterAdd, 4, &encode_counter_add(counter_id, 1));
    let err = env
        .vfs
        .write(&env.thread, &env.fds, fd, &add_wire)
        .expect_err("post-breach write on existing fd must fail closed");
    assert_eq!(err, Errno::EPIPE);

    let fd2 = env.open();
    let err2 = env
        .vfs
        .write(&env.thread, &env.fds, fd2, &add_wire)
        .expect_err("post-breach write on newly opened fd must fail closed");
    assert_eq!(err2, Errno::EPIPE);

    // Verify the counter on the server is still 0 (zero post-breach writes escaped).
    assert_eq!(
        host_client.counter_get(counter_id, false).unwrap(),
        0,
        "post-breach CounterAdd must never reach the server"
    );
}

#[test]
fn failed_lock_ops_and_mismatched_stream_ids_never_corrupt_guardian() {
    let dir = TempDir::new("forged-stream");
    let sock = dir.0.join("data.sock");
    let _srv = ServerGuard::start(&sock);

    let guardian = Arc::new(LeaseGuardian::new());
    let scope = DataScope::new("ns-forge")
        .with_guardian(Arc::clone(&guardian))
        .with_guardian_safety_margin(Duration::from_millis(100));
    let env = ScopedEnv::new(&sock, scope);
    let fd = env.open();

    let (hdr, body) = env.call_raw(
        fd,
        Opcode::CreateOrOpenObject,
        1,
        &encode_create_named(ObjectKind::Lock, "ns-forge", "contested"),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let lock_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    // Holder A acquires lock cleanly.
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        10,
        &encode_lock_acquire(lock_id, "holder-a", LockMode::Exclusive, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let token_a = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert_eq!(guardian.active_lease_count(), 1);

    // 1) Holder B fails with LockContended -> guardian must NOT record holder-b or drop holder-a.
    let (hdr, _body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        11,
        &encode_lock_acquire(lock_id, "holder-b", LockMode::Exclusive, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::LockContended as u16);
    assert_eq!(guardian.active_lease_count(), 1);
    assert_eq!(
        guardian.check_local(lock_id, "holder-b"),
        LocalLeaseStatus::NotHeld
    );
    assert!(guardian.check_local(lock_id, "holder-a").is_valid());

    // 2) Failed LockRelease with wrong fencing token -> must NOT clear holder-a.
    let (hdr, _body) = env.call_raw(
        fd,
        Opcode::LockRelease,
        12,
        &encode_lock_release(lock_id, "holder-a", token_a + 999),
    );
    assert_eq!(hdr.status, StatusCode::LockNotHeld as u16);
    assert_eq!(guardian.active_lease_count(), 1);
    assert!(guardian.check_local(lock_id, "holder-a").is_valid());

    // 3) Pipeline a Ping on the SAME stream_id as a failing LockAcquire (holder-b) followed by
    //    duplicate stream_id LockRelease -> Ping must not consume pending_locks, duplicate
    //    stream_id must be rejected locally, and holder-a's lease must stay intact!
    let mut pipelined = Vec::new();
    pipelined.extend_from_slice(&encode_frame(
        Opcode::Ping,
        77,
        &0xCAFE_BABE_DEAD_BEEFu64.to_le_bytes(),
    ));
    pipelined.extend_from_slice(&encode_frame(
        Opcode::LockAcquire,
        77,
        &encode_lock_acquire(lock_id, "holder-b", LockMode::Exclusive, 5_000, 0),
    ));
    // Duplicate in-flight stream_id 77 for another lock op -> rejected locally with InvalidFrame.
    pipelined.extend_from_slice(&encode_frame(
        Opcode::LockRelease,
        77,
        &encode_lock_release(lock_id, "holder-a", token_a),
    ));
    env.write_all(fd, &pipelined);

    let mut statuses = Vec::new();
    for _ in 0..3 {
        let (h, _) = env.read_frame(fd);
        statuses.push((h.opcode, h.status));
    }
    assert!(
        statuses.contains(&(Opcode::Ping as u16, StatusCode::Ok as u16)),
        "expected Ping Ok, got {statuses:?}"
    );
    assert!(
        statuses.contains(&(Opcode::LockAcquire as u16, StatusCode::LockContended as u16)),
        "expected LockAcquire LockContended, got {statuses:?}"
    );
    assert!(
        statuses.contains(&(Opcode::LockRelease as u16, StatusCode::InvalidFrame as u16)),
        "expected duplicate stream_id LockRelease InvalidFrame, got {statuses:?}"
    );
    assert_eq!(guardian.active_lease_count(), 1);
    assert!(guardian.check_local(lock_id, "holder-a").is_valid());
    assert_eq!(
        guardian.check_local(lock_id, "holder-b"),
        LocalLeaseStatus::NotHeld
    );
}

#[test]
fn clone_for_new_sandbox_never_aliases_parent_guardian() {
    let dir = TempDir::new("clone-isolation");
    let sock = dir.0.join("data.sock");
    let _srv = ServerGuard::start(&sock);

    let parent_guardian = Arc::new(LeaseGuardian::new());
    let parent_scope = DataScope::new("ns-parent")
        .with_guardian(Arc::clone(&parent_guardian))
        .with_guardian_safety_margin(Duration::from_millis(100));
    let parent = ScopedEnv::new(&sock, parent_scope);
    let pfd = parent.open();

    // Parent creates and acquires a lock.
    let (hdr, body) = parent.call_raw(
        pfd,
        Opcode::CreateOrOpenObject,
        1,
        &encode_create_named(ObjectKind::Lock, "ns-parent", "parent-lock"),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let lock_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    let (hdr, _body) = parent.call_raw(
        pfd,
        Opcode::LockAcquire,
        2,
        &encode_lock_acquire(lock_id, "parent-holder", LockMode::Exclusive, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(parent_guardian.active_lease_count(), 1);
    assert!(parent.file.guardian().is_some());

    // Clone with `new_scope = None`: must preserve namespace pinning, drop grants, and NOT
    // inherit or alias `parent_guardian`.
    let clone_domain = QuiescenceDomain::new();
    let clone_thread = clone_domain.register();
    let clone_tasks = Arc::new(TaskTables::new(Arc::clone(&clone_domain)).expect("tasks"));
    let clone_vfs = Vfs::with_tasks(clone_tasks).expect("clone vfs");
    let clone_file = parent
        .file
        .clone_for_new_sandbox(&clone_vfs, None)
        .expect("clone_for_new_sandbox");
    assert!(
        clone_file.guardian().is_none(),
        "cloned DataFile must NEVER inherit parent's LeaseGuardian"
    );
    assert_eq!(clone_file.scope_grant_counts(), (0, 0));

    // Even if parent's guardian trips its freeze latch, clone's guardian is absent/unaffected
    // and parent's guardian still tracks only parent's lease.
    let future = Instant::now() + Duration::from_secs(10);
    let breaches = parent_guardian.poll_deadlines_at(future);
    assert_eq!(breaches.len(), 1);
    assert!(parent_guardian.is_frozen());
    assert!(clone_file.guardian().is_none());
    drop(clone_thread);
}

#[test]
fn rlock_reentrant_depth_and_rwlock_multi_reader_tracking() {
    let dir = TempDir::new("rlock-rwlock");
    let sock = dir.0.join("data.sock");
    let _srv = ServerGuard::start(&sock);

    let guardian = Arc::new(LeaseGuardian::new());
    let scope = DataScope::new("ns-kinds")
        .with_guardian(Arc::clone(&guardian))
        .with_guardian_safety_margin(Duration::from_millis(100));
    let env = ScopedEnv::new(&sock, scope);
    let fd = env.open();

    // --- RLock reentrant acquire x2 -> release x1 (still held) -> release x2 (cleared) ---
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::CreateOrOpenObject,
        1,
        &encode_create_named(ObjectKind::RLock, "ns-kinds", "reentrant"),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let rlock_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        2,
        &encode_lock_acquire(rlock_id, "r-holder", LockMode::Reentrant, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let rtok = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert_eq!(guardian.held_leases()[0].kind, LeaseKind::RLock);
    assert_eq!(guardian.held_leases()[0].reentrant_depth, 1);

    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        3,
        &encode_lock_acquire(rlock_id, "r-holder", LockMode::Reentrant, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let rtok2 = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert_eq!(rtok2, rtok);
    assert_eq!(guardian.held_leases()[0].reentrant_depth, 2);

    // First release: remaining_depth == 1 -> lease stays tracked.
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockRelease,
        4,
        &encode_lock_release(rlock_id, "r-holder", rtok),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), 1);
    assert_eq!(guardian.active_lease_count(), 1);
    assert_eq!(guardian.held_leases()[0].reentrant_depth, 1);

    // Second release: remaining_depth == 0 -> cleared completely.
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockRelease,
        5,
        &encode_lock_release(rlock_id, "r-holder", rtok),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), 0);
    assert_eq!(guardian.active_lease_count(), 0);

    // --- RWLock multi-reader tracking ---
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::CreateOrOpenObject,
        6,
        &encode_create_named(ObjectKind::RWLock, "ns-kinds", "rw"),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let rw_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    let (hdr, body1) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        7,
        &encode_lock_acquire(rw_id, "reader-1", LockMode::Shared, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let tok1 = u64::from_le_bytes(body1[0..8].try_into().unwrap());

    let (hdr, body2) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        8,
        &encode_lock_acquire(rw_id, "reader-2", LockMode::Shared, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let tok2 = u64::from_le_bytes(body2[0..8].try_into().unwrap());

    assert_eq!(guardian.active_lease_count(), 2);
    assert!(
        guardian
            .held_leases()
            .iter()
            .all(|l| l.kind == LeaseKind::RWLockRead)
    );

    let (hdr, _) = env.call_raw(
        fd,
        Opcode::LockRelease,
        9,
        &encode_lock_release(rw_id, "reader-1", tok1),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(guardian.active_lease_count(), 1);
    assert!(guardian.check_local(rw_id, "reader-2").is_valid());

    let (hdr, _) = env.call_raw(
        fd,
        Opcode::LockRelease,
        10,
        &encode_lock_release(rw_id, "reader-2", tok2),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(guardian.active_lease_count(), 0);
}

#[test]
fn reentrant_rwlock_shared_and_preauthorized_rlock_preserve_tracking_until_depth_zero() {
    let dir = TempDir::new("reentrant-rw-preauth");
    let sock = dir.0.join("data.sock");
    let _srv = ServerGuard::start(&sock);

    // Pre-create an RLock from a host client so the sandbox receives it via pre-authorization
    // (`allow_object`), meaning `scope.lock_kind(preauth_rlock_id)` is `None`.
    let mut host_client = DataClient::connect_unix(&sock).expect("host connect");
    let preauth_rlock_id = host_client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::RLock,
            "ns-reent",
            "preauth-rlock",
        ))
        .expect("create preauth rlock")
        .object_id;

    let guardian = Arc::new(LeaseGuardian::new());
    let scope = DataScope::new("ns-reent")
        .with_allowed_object(preauth_rlock_id)
        .with_guardian(Arc::clone(&guardian))
        .with_guardian_safety_margin(Duration::from_millis(100));
    let env = ScopedEnv::new(&sock, scope);
    let fd = env.open();

    // --- Case 1: RWLock Shared same-holder re-entry (depth 1 -> 2 -> release 1 -> release 0) ---
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::CreateOrOpenObject,
        1,
        &encode_create_named(ObjectKind::RWLock, "ns-reent", "rw-reent"),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let rw_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        2,
        &encode_lock_acquire(rw_id, "reader-a", LockMode::Shared, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let rw_tok = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert_eq!(u32::from_le_bytes(body[16..20].try_into().unwrap()), 1);

    // Second acquire by same holder: server re-enters with same token and depth=2.
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        3,
        &encode_lock_acquire(rw_id, "reader-a", LockMode::Shared, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(u64::from_le_bytes(body[0..8].try_into().unwrap()), rw_tok);
    assert_eq!(u32::from_le_bytes(body[16..20].try_into().unwrap()), 2);
    assert_eq!(guardian.active_lease_count(), 1);
    assert_eq!(guardian.held_leases()[0].reentrant_depth, 2);

    // First release: remaining_depth == 1 -> MUST remain tracked!
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockRelease,
        4,
        &encode_lock_release(rw_id, "reader-a", rw_tok),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), 1);
    assert_eq!(guardian.active_lease_count(), 1);
    assert_eq!(guardian.held_leases()[0].reentrant_depth, 1);
    assert!(guardian.check_local(rw_id, "reader-a").is_valid());

    // Second release: remaining_depth == 0 -> cleared cleanly.
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockRelease,
        5,
        &encode_lock_release(rw_id, "reader-a", rw_tok),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), 0);
    assert_eq!(guardian.active_lease_count(), 0);

    // --- Case 2: Pre-authorized RLock acquired with LockMode::Exclusive (server coerces to Reentrant) ---
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        6,
        &encode_lock_acquire(preauth_rlock_id, "p-holder", LockMode::Exclusive, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let rtok = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert_eq!(u32::from_le_bytes(body[16..20].try_into().unwrap()), 1);

    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockAcquire,
        7,
        &encode_lock_acquire(preauth_rlock_id, "p-holder", LockMode::Exclusive, 5_000, 0),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(u64::from_le_bytes(body[0..8].try_into().unwrap()), rtok);
    assert_eq!(u32::from_le_bytes(body[16..20].try_into().unwrap()), 2);
    assert_eq!(guardian.active_lease_count(), 1);
    assert_eq!(guardian.held_leases()[0].reentrant_depth, 2);

    // First release: remaining_depth == 1 -> MUST remain tracked!
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockRelease,
        8,
        &encode_lock_release(preauth_rlock_id, "p-holder", rtok),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), 1);
    assert_eq!(guardian.active_lease_count(), 1);
    assert_eq!(guardian.held_leases()[0].reentrant_depth, 1);

    // Second release: remaining_depth == 0 -> cleared cleanly.
    let (hdr, body) = env.call_raw(
        fd,
        Opcode::LockRelease,
        9,
        &encode_lock_release(preauth_rlock_id, "p-holder", rtok),
    );
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), 0);
    assert_eq!(guardian.active_lease_count(), 0);
}
