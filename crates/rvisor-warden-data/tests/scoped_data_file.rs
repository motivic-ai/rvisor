#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Tests for per-sandbox scoped [`DataFile`] (`DataScope`):
//! - namespace pinning on `CreateOrOpenObject`;
//! - guest opcode allowlist (forbidden opcodes never reach the server);
//! - cross-tenant `object_id` and `session_id` isolation;
//! - pre-authorized `allowed_objects`;
//! - fragmented / pipelined frames mixing allowed and forbidden opcodes without interleaving;
//! - corrupt framing poisoning the connection so no smuggled bytes reach the server.

use std::fs;
use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::{
    BinWriter, CreateOrOpenReq, DataClient, DataServer, DataService, FLAG_RESPONSE,
    FRAME_HEADER_LEN, ListenEndpoint, ObjectKind, Opcode, RawFrameHeader, StatusCode,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::init_host;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags, Vfs};
use rvisor_kernel_platform::LinuxHost;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_warden_data::{DATA_FILE_DIR, DATA_FILE_PATH, DataFile, DataScope};

const WAIT: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-wdata-scope-{tag}-{}-{n}",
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

struct ScopedEnv {
    _domain: Arc<QuiescenceDomain>,
    thread: RegisteredThread,
    vfs: Arc<Vfs>,
    _root: MemFs,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    _file: Arc<DataFile>,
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
            _file: file,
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

#[test]
fn scoped_file_blocks_forbidden_opcodes_and_foreign_namespaces_without_reaching_server() {
    let dir = TempDir::new("spy");
    let sock = dir.0.join("spy.sock");
    let listener = UnixListener::bind(&sock).expect("bind spy socket");
    let bytes_seen = Arc::new(AtomicUsize::new(0));
    let seen_bg = Arc::clone(&bytes_seen);
    let spy = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    seen_bg.fetch_add(n, Ordering::SeqCst);
                }
                Err(_) => break,
            }
        }
    });

    let env = ScopedEnv::new(&sock, DataScope::new("tenant-a"));
    let fd = env.open();

    // 1. Forbidden admin & replication opcodes: ListObjects, DeleteObject, BlobRoots, Sync*, unknown.
    let list_payload = {
        let mut w = BinWriter::new();
        w.write_str("tenant-a");
        w.write_u8(0);
        w.into_vec()
    };
    let del_payload = 1u64.to_le_bytes().to_vec();
    let blob_roots_payload = [0u8; 33].to_vec();

    for (i, (op, payload)) in [
        (Opcode::ListObjects as u16, list_payload.as_slice()),
        (Opcode::DeleteObject as u16, del_payload.as_slice()),
        (Opcode::BlobRoots as u16, blob_roots_payload.as_slice()),
        (Opcode::SyncDictDelta as u16, &[1, 2, 3, 4][..]),
        (Opcode::SyncCounterDelta as u16, &[5, 6, 7, 8][..]),
        (0x9999u16, &[0xAA; 16][..]),
    ]
    .into_iter()
    .enumerate()
    {
        let sid = 100 + i as u64;
        env.write_all(fd, &encode_frame_u16(op, sid, payload));
        let (hdr, _body) = env.read_frame(fd);
        assert_eq!(hdr.stream_id, sid);
        assert_eq!(hdr.opcode, op);
        assert_eq!(hdr.status, StatusCode::Unauthorized as u16);
    }

    // 2. CreateOrOpenObject for another namespace.
    let wrong_ns = encode_create_req(ObjectKind::Dict, "tenant-b", "secret", 0);
    env.write_all(
        fd,
        &encode_frame_u16(Opcode::CreateOrOpenObject as u16, 200, &wrong_ns),
    );
    let (hdr, _body) = env.read_frame(fd);
    assert_eq!(hdr.stream_id, 200);
    assert_eq!(hdr.status, StatusCode::Unauthorized as u16);

    // 3. Guessing an unowned object_id (e.g. DictGet / CounterAdd) or session_id.
    let mut dict_get = BinWriter::new();
    dict_get.write_u64(1);
    dict_get.write_u32(1);
    dict_get.write_bytes(b"k");
    env.write_all(
        fd,
        &encode_frame_u16(Opcode::DictGet as u16, 201, dict_get.as_slice()),
    );
    let (hdr, _) = env.read_frame(fd);
    assert_eq!(hdr.stream_id, 201);
    assert_eq!(hdr.status, StatusCode::Unauthorized as u16);

    let mut hb = BinWriter::new();
    hb.write_u64(42);
    hb.write_u64(5_000);
    env.write_all(
        fd,
        &encode_frame_u16(Opcode::HeartbeatSession as u16, 202, hb.as_slice()),
    );
    let (hdr, _) = env.read_frame(fd);
    assert_eq!(hdr.stream_id, 202);
    assert_eq!(hdr.status, StatusCode::Unauthorized as u16);

    // Close and verify the upstream server NEVER saw a single byte!
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    spy.join().expect("spy thread");
    assert_eq!(
        bytes_seen.load(Ordering::SeqCst),
        0,
        "upstream server must receive 0 bytes for forbidden/out-of-scope requests"
    );
}

#[test]
fn scoped_file_isolates_tenants_and_allows_own_namespace_sessions_and_preauthorized_objects() {
    let dir = TempDir::new("live");
    let sock = dir.0.join("data.sock");
    let server = DataServer::bind(
        ListenEndpoint::Unix(sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind data server")
    .spawn();

    // Host / tenant-b creates a secret Dict, a session, and a pre-shared Queue for tenant-a.
    let mut host = DataClient::connect_unix(&sock).expect("host client");
    let other_dict = host
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-b",
            "secrets",
        ))
        .unwrap()
        .object_id;
    host.dict_put(other_dict, &[(b"api_key", b"top-secret")], false)
        .unwrap();
    let other_sess = host.open_session(30_000, "tenant-b-sess").unwrap();
    let pool_queue = host
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "control-pools",
            "fn-pool-1",
        ))
        .unwrap()
        .object_id;
    host.queue_put_batch(pool_queue, &[b"job-payload".as_slice()], false)
        .unwrap();

    let scope = DataScope::new("tenant-a").with_allowed_object(pool_queue);
    let env = ScopedEnv::new(&sock, scope);
    let fd = env.open();

    // Allowed: open a session in this sandbox and create an object in tenant-a.
    let mut open_sess = BinWriter::new();
    open_sess.write_u64(30_000);
    open_sess.write_str("sandbox-1");
    let (hdr, body) = env.call_raw(fd, Opcode::OpenSession, 1, open_sess.as_slice());
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let own_sess = u64::from_le_bytes(body[..8].try_into().unwrap());

    // Allowed: heartbeat own session.
    let mut hb = BinWriter::new();
    hb.write_u64(own_sess);
    hb.write_u64(30_000);
    let (hdr, _) = env.call_raw(fd, Opcode::HeartbeatSession, 2, hb.as_slice());
    assert_eq!(hdr.status, StatusCode::Ok as u16);

    // Denied: heartbeat tenant-b's session or attach tenant-a object to tenant-b's session.
    let mut bad_hb = BinWriter::new();
    bad_hb.write_u64(other_sess.0);
    bad_hb.write_u64(30_000);
    let (hdr, _) = env.call_raw(fd, Opcode::HeartbeatSession, 3, bad_hb.as_slice());
    assert_eq!(hdr.status, StatusCode::Unauthorized as u16);

    let bad_create = encode_create_req(ObjectKind::Dict, "tenant-a", "", other_sess.0);
    let (hdr, _) = env.call_raw(fd, Opcode::CreateOrOpenObject, 4, &bad_create);
    assert_eq!(hdr.status, StatusCode::Unauthorized as u16);

    // Allowed: create a Dict in tenant-a and put/get a key.
    let good_create = encode_create_req(ObjectKind::Dict, "tenant-a", "state", own_sess);
    let (hdr, body) = env.call_raw(fd, Opcode::CreateOrOpenObject, 5, &good_create);
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    let own_dict = u64::from_le_bytes(body[..8].try_into().unwrap());

    let mut put = BinWriter::new();
    put.write_u64(own_dict);
    put.write_u32(1);
    put.write_bytes(b"hello");
    put.write_bytes(b"world");
    let (hdr, _) = env.call_raw(fd, Opcode::DictPut, 6, put.as_slice());
    assert_eq!(hdr.status, StatusCode::Ok as u16);

    // Denied: reading tenant-b's dict by its real object_id!
    let mut steal = BinWriter::new();
    steal.write_u64(other_dict);
    steal.write_u32(1);
    steal.write_bytes(b"api_key");
    let (hdr, _) = env.call_raw(fd, Opcode::DictGet, 7, steal.as_slice());
    assert_eq!(hdr.status, StatusCode::Unauthorized as u16);

    // Allowed: reading the pre-authorized pool queue without CreateOrOpenObject!
    let mut qstats = BinWriter::new();
    qstats.write_u64(pool_queue);
    let (hdr, _) = env.call_raw(fd, Opcode::QueueStatsV2, 8, qstats.as_slice());
    assert_eq!(hdr.status, StatusCode::Ok as u16);

    // Allowed: a second open fd on the same DataFile shares the sandbox's allowed_objects!
    let fd2 = env.open();
    let mut get = BinWriter::new();
    get.write_u64(own_dict);
    get.write_u32(1);
    get.write_bytes(b"hello");
    let (hdr, body) = env.call_raw(fd2, Opcode::DictGet, 9, get.as_slice());
    assert_eq!(hdr.status, StatusCode::Ok as u16);
    assert!(body.windows(5).any(|w| w == b"world"));

    // Verify host sees tenant-a's key and tenant-b's secret is untouched.
    let got = host.dict_get(own_dict, &[b"hello"], false).unwrap();
    assert_eq!(got[0].as_ref().unwrap().value, b"world");
    let untouched = host.dict_get(other_dict, &[b"api_key"], false).unwrap();
    assert_eq!(untouched[0].as_ref().unwrap().value, b"top-secret");

    env.vfs.close(&env.thread, &env.fds, fd2).unwrap();
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    server.shutdown();
}

#[test]
fn scoped_file_handles_pipelined_and_byte_fragmented_mixed_frames_without_interleaving() {
    let dir = TempDir::new("pipe");
    let sock = dir.0.join("data.sock");
    let server = DataServer::bind(
        ListenEndpoint::Unix(sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind data server")
    .spawn();

    let env = ScopedEnv::new(&sock, DataScope::new("tenant-a"));
    let fd = env.open();

    // Pipeline: Ping(10) + ListObjects(11, forbidden) + CreateOrOpen(12, wrong ns) + Ping(13).
    let mut batch = Vec::new();
    batch.extend_from_slice(&encode_frame_u16(
        Opcode::Ping as u16,
        10,
        &123u64.to_le_bytes(),
    ));
    let mut list = BinWriter::new();
    list.write_str("tenant-a");
    list.write_u8(0);
    batch.extend_from_slice(&encode_frame_u16(
        Opcode::ListObjects as u16,
        11,
        list.as_slice(),
    ));
    let wrong = encode_create_req(ObjectKind::Dict, "other", "x", 0);
    batch.extend_from_slice(&encode_frame_u16(
        Opcode::CreateOrOpenObject as u16,
        12,
        &wrong,
    ));
    batch.extend_from_slice(&encode_frame_u16(
        Opcode::Ping as u16,
        13,
        &456u64.to_le_bytes(),
    ));

    // Feed 1 byte at a time to exercise every partial header/prefix/body boundary!
    for b in &batch {
        env.write_all(fd, std::slice::from_ref(b));
    }

    let mut outcomes = std::collections::HashMap::new();
    for _ in 0..4 {
        let (hdr, _) = env.read_frame(fd);
        outcomes.insert(hdr.stream_id, hdr.status);
    }
    assert_eq!(outcomes.get(&10), Some(&(StatusCode::Ok as u16)));
    assert_eq!(outcomes.get(&11), Some(&(StatusCode::Unauthorized as u16)));
    assert_eq!(outcomes.get(&12), Some(&(StatusCode::Unauthorized as u16)));
    assert_eq!(outcomes.get(&13), Some(&(StatusCode::Ok as u16)));

    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    server.shutdown();
}

#[test]
fn scoped_file_poisons_connection_on_corrupt_header_and_forwards_nothing() {
    let dir = TempDir::new("corrupt");
    let sock = dir.0.join("spy.sock");
    let listener = UnixListener::bind(&sock).expect("bind spy");
    let bytes_seen = Arc::new(AtomicUsize::new(0));
    let seen_bg = Arc::clone(&bytes_seen);
    let spy = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 4096];
        while let Ok(n) = stream.read(&mut buf) {
            if n == 0 {
                break;
            }
            seen_bg.fetch_add(n, Ordering::SeqCst);
        }
    });

    let env = ScopedEnv::new(&sock, DataScope::new("tenant-a"));
    let fd = env.open();

    // Send garbage magic followed by a valid Ping (must be blocked by poisoning!).
    let mut bad = vec![b'B', b'A', b'D', b'!'];
    bad.extend_from_slice(&[0u8; 20]);
    bad.extend_from_slice(&encode_frame_u16(
        Opcode::Ping as u16,
        99,
        &7u64.to_le_bytes(),
    ));
    let n = env
        .vfs
        .write(&env.thread, &env.fds, fd, &bad)
        .expect("initial write consumes bad header");
    assert_eq!(n, FRAME_HEADER_LEN);
    let (hdr, _) = env.read_frame(fd);
    assert_eq!(hdr.status, StatusCode::InvalidFrame as u16);

    // Any further write on the poisoned connection returns EPIPE.
    let err = env
        .vfs
        .write(&env.thread, &env.fds, fd, &bad[FRAME_HEADER_LEN..])
        .unwrap_err();
    assert_eq!(err, Errno::EPIPE);

    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    spy.join().expect("spy thread");
    assert_eq!(bytes_seen.load(Ordering::SeqCst), 0);
}

/// Regression test for B1: pipelining `Ping(stream_id=S, nonce=VICTIM_ID)` followed by
/// `CreateOrOpenObject(stream_id=S)` (or `OpenSession(stream_id=S)`) must NEVER register
/// `VICTIM_ID` as an allowed object or session.
#[test]
fn scoped_file_blocks_stream_id_reuse_ping_nonce_forgery() {
    let dir = TempDir::new("stream-reuse");
    let sock = dir.0.join("data.sock");
    let server = DataServer::bind(
        ListenEndpoint::Unix(sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind data server")
    .spawn();

    let mut host = DataClient::connect_unix(&sock).expect("host client");
    let victim_dict = host
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-b",
            "victim",
        ))
        .unwrap()
        .object_id;
    host.dict_put(victim_dict, &[(b"secret", b"classified")], false)
        .unwrap();

    let env = ScopedEnv::new(&sock, DataScope::new("tenant-a"));
    let fd = env.open();

    // Pipeline Ping(stream_id=77, nonce=victim_dict) + CreateOrOpenObject(stream_id=77, tenant-a)
    let mut batch = Vec::new();
    batch.extend_from_slice(&encode_frame_u16(
        Opcode::Ping as u16,
        77,
        &victim_dict.to_le_bytes(),
    ));
    let own_create = encode_create_req(ObjectKind::Dict, "tenant-a", "mine", 0);
    batch.extend_from_slice(&encode_frame_u16(
        Opcode::CreateOrOpenObject as u16,
        77,
        &own_create,
    ));
    env.write_all(fd, &batch);

    let (h1, _) = env.read_frame(fd);
    let (h2, _) = env.read_frame(fd);
    assert_eq!(h1.opcode, Opcode::Ping as u16);
    assert_eq!(h1.status, StatusCode::Ok as u16);
    assert_eq!(h2.opcode, Opcode::CreateOrOpenObject as u16);
    assert_eq!(h2.status, StatusCode::Ok as u16);

    // Attempt to read tenant-b's victim_dict: MUST still be Unauthorized!
    let mut steal = BinWriter::new();
    steal.write_u64(victim_dict);
    steal.write_u32(1);
    steal.write_bytes(b"secret");
    let (hdr, _) = env.call_raw(fd, Opcode::DictGet, 78, steal.as_slice());
    assert_eq!(hdr.status, StatusCode::Unauthorized as u16);

    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    server.shutdown();
}

/// Regression test for B3: 0-byte `CreateOrOpenObject` returns `InvalidFrame` immediately
/// without waiting for a second write.
#[test]
fn scoped_file_rejects_empty_create_or_open_without_stalling() {
    let dir = TempDir::new("empty-create");
    let sock = dir.0.join("data.sock");
    let _listener = UnixListener::bind(&sock).expect("bind socket");

    let env = ScopedEnv::new(&sock, DataScope::new("tenant-a"));
    let fd = env.open();

    let empty = encode_frame_u16(Opcode::CreateOrOpenObject as u16, 55, &[]);
    env.write_all(fd, &empty);
    let (hdr, _) = env.read_frame(fd);
    assert_eq!(hdr.stream_id, 55);
    assert_eq!(hdr.opcode, Opcode::CreateOrOpenObject as u16);
    assert_eq!(hdr.status, StatusCode::InvalidFrame as u16);

    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
}

/// Regression test for B2: flooding forbidden frames hits `local_replies` backpressure (`EAGAIN`
/// and `POLLOUT` cleared), and reading the replies restores `POLLOUT` cleanly without deadlocking.
#[test]
fn scoped_file_restores_pollout_after_local_reply_backpressure_drains() {
    use rvisor_kernel_fs::PollEvents;

    let dir = TempDir::new("backpressure");
    let sock = dir.0.join("data.sock");
    let _listener = UnixListener::bind(&sock).expect("bind socket");

    let env = ScopedEnv::new(&sock, DataScope::new("tenant-a"));
    let fd = env.open();

    let forbidden = encode_frame_u16(Opcode::DeleteObject as u16, 1, &1u64.to_le_bytes());
    let mut sent = 0usize;
    let mut hit_eagain = false;
    for _ in 0..4000 {
        match env.vfs.write(&env.thread, &env.fds, fd, &forbidden) {
            Ok(n) => {
                assert_eq!(n, forbidden.len());
                sent += 1;
            }
            Err(Errno::EAGAIN) => {
                hit_eagain = true;
                break;
            }
            Err(e) => panic!("unexpected write err: {e:?}"),
        }
    }
    assert!(hit_eagain, "expected local_replies backpressure EAGAIN");
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, fd)
            .unwrap()
            .contains(PollEvents::OUT),
        "POLLOUT should be clear while local_replies is full"
    );

    // Drain all sent error frames.
    for _ in 0..sent {
        let (hdr, _) = env.read_frame(fd);
        assert_eq!(hdr.status, StatusCode::Unauthorized as u16);
    }

    // POLLOUT must be restored and subsequent writes must succeed!
    assert!(
        env.vfs
            .poll_readiness(&env.thread, &env.fds, fd)
            .unwrap()
            .contains(PollEvents::OUT),
        "POLLOUT must be restored once local_replies drains"
    );
    env.write_all(fd, &forbidden);
    let (hdr, _) = env.read_frame(fd);
    assert_eq!(hdr.status, StatusCode::Unauthorized as u16);

    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
}
