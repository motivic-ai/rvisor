#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! End-to-end integration tests and same-run benchmark for [`WorkerRelayDataFile`]:
//! guest `/run/rvisor/data` (`RVDT` v2) bridged directly over `rvisor_ring::RingPair` shared
//! memory to `WorkerDataDaemon`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::proto::decode_error_payload;
use rvisor_infra_data::{
    BinReader, BinWriter, Consistency, CreateOrOpenReq, CreateOrOpenResp, DataError, DataServer,
    DataService, FLAG_DURABLE, FLAG_RESPONSE, FLAG_STREAM_END, FRAME_HEADER_LEN, FrameHeader,
    HelloResp, ListenEndpoint, ObjectKind, Opcode, QueueDelivery, QueuePutResp, RawFrameHeader,
    RingAppendResp, RingFetchItem, RingFetchResp, RingSeekResp, StatusCode,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::init_host;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags, PollEvents, Vfs};
use rvisor_kernel_platform::LinuxHost;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::JobId;
use rvisor_warden_data::{DATA_FILE_DIR, DATA_FILE_PATH, DataFile, MAX_CONNS, WorkerRelayDataFile};
use rvisor_worker_data::{WorkerDataConfig, WorkerDataDaemon};

const WAIT: Duration = Duration::from_secs(10);
const ECONNRESET: Errno = Errno(104);
const ECONNREFUSED: Errno = Errno(111);

/// Serializes tests that open `MAX_CONNS` (64) simultaneous `RingPair`s so parallel test threads
/// cannot exhaust a default `ulimit -n 1024` FD limit.
static MAX_CONNS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-wdata-relay-{tag}-{}-{n}",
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
    static HOST: std::sync::OnceLock<LinuxHost> = std::sync::OnceLock::new();
    let _ = init_host(HOST.get_or_init(LinuxHost::new));
}

struct RelaySandbox {
    _domain: Arc<QuiescenceDomain>,
    thread: RegisteredThread,
    vfs: Arc<Vfs>,
    _root: MemFs,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    file: Arc<WorkerRelayDataFile>,
}

impl RelaySandbox {
    fn new(relay_sock: &Path, job_id: JobId, namespace: Option<&str>) -> Self {
        ensure_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("tasks"));
        let vfs = Vfs::with_tasks(tasks).expect("vfs");
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
        let fds = FdTable::with_default_limit();
        let file = WorkerRelayDataFile::install(
            &vfs,
            &thread,
            ctx,
            DATA_FILE_DIR,
            relay_sock,
            job_id,
            namespace.map(str::to_owned),
        )
        .expect("install WorkerRelayDataFile");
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

    fn try_open(&self) -> Result<u32, Errno> {
        self.vfs.open(
            &self.thread,
            self.ctx,
            &self.fds,
            DATA_FILE_PATH,
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
    }

    fn open(&self) -> u32 {
        self.try_open().expect("open /run/rvisor/data")
    }

    fn close(&self, fd: u32) {
        self.vfs.close(&self.thread, &self.fds, fd).expect("close");
    }

    fn write_all(&self, fd: u32, mut bytes: &[u8]) {
        let deadline = Instant::now() + WAIT;
        let mut spins = 0u32;
        while !bytes.is_empty() {
            match self.vfs.write(&self.thread, &self.fds, fd, bytes) {
                Ok(n) => {
                    bytes = &bytes[n..];
                    spins = 0;
                }
                Err(Errno::EAGAIN) => {
                    assert!(Instant::now() < deadline, "write_all timed out");
                    spins += 1;
                    if spins < 64 {
                        std::hint::spin_loop();
                    } else {
                        thread::yield_now();
                    }
                }
                Err(e) => panic!("write_all failed: {e:?}"),
            }
        }
    }

    fn read_exact(&self, fd: u32, out: &mut [u8]) {
        let deadline = Instant::now() + WAIT;
        let mut off = 0;
        let mut spins = 0u32;
        while off < out.len() {
            match self.vfs.read(&self.thread, &self.fds, fd, &mut out[off..]) {
                Ok(0) => panic!("unexpected EOF after {off}/{} bytes", out.len()),
                Ok(n) => {
                    off += n;
                    spins = 0;
                }
                Err(Errno::EAGAIN) => {
                    assert!(Instant::now() < deadline, "read_exact timed out");
                    spins += 1;
                    if spins < 64 {
                        std::hint::spin_loop();
                    } else {
                        thread::yield_now();
                    }
                }
                Err(e) => panic!("read_exact failed: {e:?}"),
            }
        }
    }

    fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
        let mut raw = [0u8; FRAME_HEADER_LEN];
        self.read_exact(fd, &mut raw);
        let hdr = RawFrameHeader::decode(&raw);
        assert_eq!(hdr.magic, *b"RVDT", "bad response magic: {hdr:?}");
        assert_ne!(hdr.flags & FLAG_RESPONSE, 0, "missing FLAG_RESPONSE");
        assert_ne!(hdr.flags & FLAG_STREAM_END, 0, "missing FLAG_STREAM_END");
        let mut body = vec![0u8; hdr.payload_len as usize];
        if !body.is_empty() {
            self.read_exact(fd, &mut body);
        }
        (hdr, body)
    }

    fn call_raw(
        &self,
        fd: u32,
        opcode: u16,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
    ) -> (RawFrameHeader, Vec<u8>) {
        let wire = encode_raw_frame(opcode, flags, stream_id, payload);
        self.write_all(fd, &wire);
        self.read_frame(fd)
    }
}

impl Drop for RelaySandbox {
    fn drop(&mut self) {
        self.vfs.close_all_fds(&self.thread, &self.fds);
        self.vfs.unpin_fs_context(&self.thread, self.ctx);
    }
}

struct UnixSandbox {
    _domain: Arc<QuiescenceDomain>,
    thread: RegisteredThread,
    vfs: Arc<Vfs>,
    _root: MemFs,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    _file: Arc<DataFile>,
}

impl UnixSandbox {
    fn new(sock: &Path) -> Self {
        ensure_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).expect("tasks"));
        let vfs = Vfs::with_tasks(tasks).expect("vfs");
        let root = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
        let fds = FdTable::with_default_limit();
        let file =
            DataFile::install(&vfs, &thread, ctx, DATA_FILE_DIR, sock).expect("install DataFile");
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
        let mut spins = 0u32;
        while !bytes.is_empty() {
            match self.vfs.write(&self.thread, &self.fds, fd, bytes) {
                Ok(n) => {
                    bytes = &bytes[n..];
                    spins = 0;
                }
                Err(Errno::EAGAIN) => {
                    assert!(Instant::now() < deadline, "write_all timed out");
                    spins += 1;
                    if spins < 64 {
                        std::hint::spin_loop();
                    } else {
                        thread::yield_now();
                    }
                }
                Err(e) => panic!("write_all failed: {e:?}"),
            }
        }
    }

    fn read_exact(&self, fd: u32, out: &mut [u8]) {
        let deadline = Instant::now() + WAIT;
        let mut off = 0;
        let mut spins = 0u32;
        while off < out.len() {
            match self.vfs.read(&self.thread, &self.fds, fd, &mut out[off..]) {
                Ok(0) => panic!("unexpected EOF after {off}/{} bytes", out.len()),
                Ok(n) => {
                    off += n;
                    spins = 0;
                }
                Err(Errno::EAGAIN) => {
                    assert!(Instant::now() < deadline, "read_exact timed out");
                    spins += 1;
                    if spins < 64 {
                        std::hint::spin_loop();
                    } else {
                        thread::yield_now();
                    }
                }
                Err(e) => panic!("read_exact failed: {e:?}"),
            }
        }
    }

    fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
        let mut raw = [0u8; FRAME_HEADER_LEN];
        self.read_exact(fd, &mut raw);
        let hdr = RawFrameHeader::decode(&raw);
        let mut body = vec![0u8; hdr.payload_len as usize];
        if !body.is_empty() {
            self.read_exact(fd, &mut body);
        }
        (hdr, body)
    }
}

impl Drop for UnixSandbox {
    fn drop(&mut self) {
        self.vfs.close_all_fds(&self.thread, &self.fds);
        self.vfs.unpin_fs_context(&self.thread, self.ctx);
    }
}

// ---------------------------------------------------------------------------
// RVDT v2 wire helpers using `rvisor_infra_data` codecs directly
// ---------------------------------------------------------------------------

fn encode_raw_frame(opcode: u16, flags: u16, stream_id: u64, payload: &[u8]) -> Vec<u8> {
    let hdr = RawFrameHeader {
        magic: *b"RVDT",
        version: 2,
        flags,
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

fn encode_hello_payload(min_ver: u16, max_ver: u16, client_name: &str) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u16(min_ver);
    w.write_u16(max_ver);
    w.write_str(client_name);
    w.into_vec()
}

fn decode_hello_resp(body: &[u8]) -> HelloResp {
    let mut r = BinReader::new(body);
    let resp = HelloResp {
        negotiated_ver: r.read_u16().unwrap(),
        region_id: r.read_u32().unwrap(),
        region_name: r.read_string().unwrap(),
        server_id: r.read_u64().unwrap(),
        max_frame_bytes: r.read_u32().unwrap(),
    };
    r.finish().unwrap();
    resp
}

fn encode_ping_payload(nonce: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(nonce);
    w.into_vec()
}

fn decode_ping_resp(body: &[u8]) -> (u64, u64) {
    let mut r = BinReader::new(body);
    let nonce = r.read_u64().unwrap();
    let ts = r.read_u64().unwrap();
    r.finish().unwrap();
    (nonce, ts)
}

fn encode_create_payload(req: &CreateOrOpenReq) -> Vec<u8> {
    let mut w = BinWriter::new();
    req.encode(&mut w);
    w.into_vec()
}

fn decode_create_resp(body: &[u8]) -> CreateOrOpenResp {
    let mut r = BinReader::new(body);
    let resp = CreateOrOpenResp::decode(&mut r).unwrap();
    r.finish().unwrap();
    resp
}

fn encode_ring_append_payload(object_id: u64, items: &[&[u8]]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(items.len() as u32);
    for item in items {
        w.write_bytes(item);
    }
    w.into_vec()
}

fn decode_ring_append_resp(body: &[u8]) -> RingAppendResp {
    let mut r = BinReader::new(body);
    let resp = RingAppendResp {
        first_seq: r.read_u64().unwrap(),
        last_seq: r.read_u64().unwrap(),
        tail_seq: r.read_u64().unwrap(),
    };
    r.finish().unwrap();
    resp
}

fn encode_ring_fetch_payload(
    object_id: u64,
    reader_id: &str,
    from_seq: u64,
    max_items: u32,
    max_bytes: u32,
    wait_ms: u32,
) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(reader_id);
    w.write_u64(from_seq);
    w.write_u32(max_items);
    w.write_u32(max_bytes);
    w.write_u32(wait_ms);
    w.into_vec()
}

fn decode_ring_fetch_resp(body: &[u8]) -> RingFetchResp {
    let mut r = BinReader::new(body);
    let next_seq = r.read_u64().unwrap();
    let tail_seq = r.read_u64().unwrap();
    let count = r.read_checked_count(12).unwrap();
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let seq = r.read_u64().unwrap();
        let payload = r.read_bytes_vec().unwrap();
        items.push(RingFetchItem { seq, payload });
    }
    r.finish().unwrap();
    RingFetchResp {
        next_seq,
        tail_seq,
        items,
    }
}

fn encode_ring_seek_payload(object_id: u64, reader_id: &str, target_seq: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(reader_id);
    w.write_u64(target_seq);
    w.into_vec()
}

fn decode_ring_seek_resp(body: &[u8]) -> RingSeekResp {
    let mut r = BinReader::new(body);
    let resp = RingSeekResp {
        new_cursor: r.read_u64().unwrap(),
        earliest_seq: r.read_u64().unwrap(),
        tail_seq: r.read_u64().unwrap(),
    };
    r.finish().unwrap();
    resp
}

fn encode_queue_put_payload(object_id: u64, items: &[&[u8]]) -> Vec<u8> {
    encode_queue_put_payload_with_max_wait(object_id, 0, items)
}

fn encode_queue_put_payload_with_max_wait(
    object_id: u64,
    max_wait_ms: u64,
    items: &[&[u8]],
) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u64(max_wait_ms);
    w.write_u32(items.len() as u32);
    for item in items {
        w.write_bytes(item);
    }
    w.into_vec()
}

fn decode_queue_put_resp(body: &[u8]) -> QueuePutResp {
    let mut r = BinReader::new(body);
    let resp = QueuePutResp {
        first_seq: r.read_u64().unwrap(),
        last_seq: r.read_u64().unwrap(),
        backlog: r.read_u64().unwrap(),
    };
    r.finish().unwrap();
    resp
}

fn encode_queue_get_payload(
    object_id: u64,
    consumer_id: &str,
    max_items: u32,
    wait_ms: u32,
    visibility_timeout_ms: u64,
    auto_ack: bool,
) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_str(consumer_id);
    w.write_u32(max_items);
    w.write_u32(wait_ms);
    w.write_u64(visibility_timeout_ms);
    w.write_u8(u8::from(auto_ack));
    w.into_vec()
}

fn decode_queue_get_resp(body: &[u8]) -> Vec<QueueDelivery> {
    let mut r = BinReader::new(body);
    let count = r.read_checked_count(24).unwrap();
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let delivery_id = r.read_u64().unwrap();
        let seq = r.read_u64().unwrap();
        let attempts = r.read_u32().unwrap();
        let payload = r.read_bytes_vec().unwrap();
        out.push(QueueDelivery {
            delivery_id,
            seq,
            attempts,
            payload,
        });
    }
    r.finish().unwrap();
    out
}

fn encode_queue_ids_payload(object_id: u64, ids: &[u64]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(ids.len() as u32);
    for &id in ids {
        w.write_u64(id);
    }
    w.into_vec()
}

fn decode_u32_resp(body: &[u8]) -> u32 {
    let mut r = BinReader::new(body);
    let v = r.read_u32().unwrap();
    r.finish().unwrap();
    v
}

// ---------------------------------------------------------------------------
// Test 1: Two sandboxes sharing one WorkerDataDaemon exchange Ring & Queue traffic
// ---------------------------------------------------------------------------

#[test]
fn two_sandboxes_exchange_ring_and_queue_over_ringpair_shm() {
    let dir = TempDir::new("two-sbx");
    let sock = dir.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let _handle = daemon.start_unix(&sock).expect("start_unix");

    let sbx_a = RelaySandbox::new(&sock, JobId::new(0, 101), Some("team-alpha"));
    let sbx_b = RelaySandbox::new(&sock, JobId::new(0, 202), Some("team-alpha"));
    let fd_a = sbx_a.open();
    let fd_b = sbx_b.open();

    // Hello + Ping on both sandboxes.
    let (hdr, body) = sbx_a.call_raw(
        fd_a,
        Opcode::Hello as u16,
        0,
        1,
        &encode_hello_payload(2, 2, "sbx-a"),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let hello = decode_hello_resp(&body);
    assert_eq!(hello.negotiated_ver, 2);
    assert_eq!(hello.server_id, 0);
    assert!(hello.max_frame_bytes > 0);

    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::Ping as u16,
        0,
        2,
        &encode_ping_payload(0xDEAD_BEEF_CAFE_BABEu64),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let (echo, ts) = decode_ping_resp(&body);
    assert_eq!(echo, 0xDEAD_BEEF_CAFE_BABEu64);
    assert!(ts > 0);

    // Sandbox A creates a bounded Ring (capacity 4) and appends 3 messages.
    let mut ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "team-alpha", "events");
    ring_req.capacity = 4;
    let (hdr, body) = sbx_a.call_raw(
        fd_a,
        Opcode::CreateOrOpenObject as u16,
        0,
        10,
        &encode_create_payload(&ring_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let ring_a = decode_create_resp(&body);
    assert_eq!(ring_a.kind, ObjectKind::Ring);
    assert_eq!(ring_a.consistency, Consistency::Regional);
    assert!(ring_a.created);

    // Sandbox B opens the exact same Ring in the same namespace.
    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::CreateOrOpenObject as u16,
        0,
        11,
        &encode_create_payload(&ring_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let ring_b = decode_create_resp(&body);
    assert_eq!(ring_b.object_id, ring_a.object_id);

    // A appends 3 messages.
    let (hdr, body) = sbx_a.call_raw(
        fd_a,
        Opcode::RingAppend as u16,
        0,
        12,
        &encode_ring_append_payload(ring_a.object_id, &[b"m0", b"m1", b"m2"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let app = decode_ring_append_resp(&body);
    assert_eq!(app.first_seq, 0);
    assert_eq!(app.last_seq, 2);
    assert_eq!(app.tail_seq, 3);

    // B fetches first 2 messages via server-stored cursor (from_seq = u64::MAX).
    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::RingFetch as u16,
        0,
        13,
        &encode_ring_fetch_payload(ring_b.object_id, "reader-b", u64::MAX, 2, 0, 0),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let fetched = decode_ring_fetch_resp(&body);
    assert_eq!(fetched.next_seq, 2);
    assert_eq!(fetched.tail_seq, 3);
    assert_eq!(fetched.items.len(), 2);
    assert_eq!(fetched.items[0].seq, 0);
    assert_eq!(fetched.items[0].payload, b"m0");
    assert_eq!(fetched.items[1].seq, 1);
    assert_eq!(fetched.items[1].payload, b"m1");

    // B seeks back to earliest (u64::MAX - 1) and fetches all 3.
    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::RingSeek as u16,
        0,
        14,
        &encode_ring_seek_payload(ring_b.object_id, "reader-b", u64::MAX - 1),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let seek = decode_ring_seek_resp(&body);
    assert_eq!(seek.new_cursor, 0);
    assert_eq!(seek.earliest_seq, 0);
    assert_eq!(seek.tail_seq, 3);

    // Overflow the 4-slot ring so earliest_seq advances past 0 -> RingLagged on fetch!
    let (hdr, _) = sbx_a.call_raw(
        fd_a,
        Opcode::RingAppend as u16,
        0,
        15,
        &encode_ring_append_payload(ring_a.object_id, &[b"m3", b"m4", b"m5"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::RingFetch as u16,
        0,
        16,
        &encode_ring_fetch_payload(ring_b.object_id, "reader-b", u64::MAX, 10, 0, 0),
    );
    let vhdr = hdr.validate(true).unwrap();
    assert_eq!(vhdr.status, StatusCode::RingLagged);
    match decode_error_payload(vhdr.status, &body) {
        DataError::RingLagged {
            requested_seq,
            earliest_seq,
            tail_seq,
            ..
        } => {
            assert_eq!(requested_seq, 0);
            assert_eq!(earliest_seq, 2);
            assert_eq!(tail_seq, 6);
        }
        other => panic!("expected RingLagged, got {other:?}"),
    }

    // Seek to earliest and read the retained 4 messages [m2, m3, m4, m5].
    let (hdr, _) = sbx_b.call_raw(
        fd_b,
        Opcode::RingSeek as u16,
        0,
        17,
        &encode_ring_seek_payload(ring_b.object_id, "reader-b", u64::MAX - 1),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::RingFetch as u16,
        0,
        18,
        &encode_ring_fetch_payload(ring_b.object_id, "reader-b", u64::MAX, 10, 0, 0),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let fetched = decode_ring_fetch_resp(&body);
    let payloads: Vec<&[u8]> = fetched.items.iter().map(|i| i.payload.as_slice()).collect();
    assert_eq!(payloads, vec![&b"m2"[..], b"m3", b"m4", b"m5"]);

    // Queue end-to-end: A puts 2 jobs, B gets 1 -> Nack -> gets both -> Ack both.
    let q_req = CreateOrOpenReq::named(ObjectKind::Queue, "team-alpha", "jobs");
    let (hdr, body) = sbx_a.call_raw(
        fd_a,
        Opcode::CreateOrOpenObject as u16,
        0,
        20,
        &encode_create_payload(&q_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let q_a = decode_create_resp(&body);
    assert_eq!(q_a.kind, ObjectKind::Queue);

    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::CreateOrOpenObject as u16,
        0,
        21,
        &encode_create_payload(&q_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let q_b = decode_create_resp(&body);
    assert_eq!(q_b.object_id, q_a.object_id);

    let (hdr, body) = sbx_a.call_raw(
        fd_a,
        Opcode::QueuePut as u16,
        0,
        22,
        &encode_queue_put_payload(q_a.object_id, &[b"job-1", b"job-2"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let put = decode_queue_put_resp(&body);
    assert_eq!(put.first_seq, 0);
    assert_eq!(put.last_seq, 1);
    assert_eq!(put.backlog, 2);

    // B claims 1 delivery and NACKs it.
    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::QueueGet as u16,
        0,
        23,
        &encode_queue_get_payload(q_b.object_id, "worker-b", 1, 0, 5_000, false),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let del1 = decode_queue_get_resp(&body);
    assert_eq!(del1.len(), 1);
    assert_eq!(del1[0].payload, b"job-1");
    assert_eq!(del1[0].attempts, 1);
    assert_ne!(del1[0].delivery_id, 0);

    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::QueueNack as u16,
        0,
        24,
        &encode_queue_ids_payload(q_b.object_id, &[del1[0].delivery_id]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_u32_resp(&body), 1);

    // B claims both deliveries and ACKs them.
    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::QueueGet as u16,
        0,
        25,
        &encode_queue_get_payload(q_b.object_id, "worker-b", 4, 0, 5_000, false),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let del2 = decode_queue_get_resp(&body);
    assert_eq!(del2.len(), 2);
    assert_eq!(del2[0].payload, b"job-1");
    assert_eq!(del2[0].attempts, 2);
    assert_eq!(del2[1].payload, b"job-2");
    assert_eq!(del2[1].attempts, 1);

    let ids: Vec<u64> = del2.iter().map(|d| d.delivery_id).collect();
    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::QueueAck as u16,
        0,
        26,
        &encode_queue_ids_payload(q_b.object_id, &ids),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_u32_resp(&body), 2);

    // Auto-ack path: A puts 1 item, B gets with auto_ack=true -> delivery_id == 0, queue empty.
    let (hdr, _) = sbx_a.call_raw(
        fd_a,
        Opcode::QueuePut as u16,
        0,
        27,
        &encode_queue_put_payload(q_a.object_id, &[b"auto-job"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::QueueGet as u16,
        0,
        28,
        &encode_queue_get_payload(q_b.object_id, "worker-b", 4, 0, 5_000, true),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let auto_dels = decode_queue_get_resp(&body);
    assert_eq!(auto_dels.len(), 1);
    assert_eq!(auto_dels[0].delivery_id, 0);
    assert_eq!(auto_dels[0].payload, b"auto-job");
}

// ---------------------------------------------------------------------------
// Test 2: Namespace isolation, delimiter collision resistance, object auth
// ---------------------------------------------------------------------------

#[test]
fn namespace_isolation_and_delimiter_collision_resistance() {
    let dir = TempDir::new("ns-iso");
    let sock = dir.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let _handle = daemon.start_unix(&sock).expect("start_unix");

    let sbx_a = RelaySandbox::new(&sock, JobId::new(0, 1), Some("ns-a"));
    let sbx_b = RelaySandbox::new(&sock, JobId::new(0, 2), Some("ns-b"));
    let fd_a = sbx_a.open();
    let fd_b = sbx_b.open();

    // ns-a creates ring "shared-name".
    let req_a = CreateOrOpenReq::named(ObjectKind::Ring, "ns-a", "shared-name");
    let (hdr, body) = sbx_a.call_raw(
        fd_a,
        Opcode::CreateOrOpenObject as u16,
        0,
        1,
        &encode_create_payload(&req_a),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let obj_a = decode_create_resp(&body);

    // ns-b trying to open in ns-a -> Unauthorized.
    let (hdr, _) = sbx_b.call_raw(
        fd_b,
        Opcode::CreateOrOpenObject as u16,
        0,
        2,
        &encode_create_payload(&req_a),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Unauthorized);

    // ns-b trying to use obj_a.object_id directly -> Unauthorized.
    let (hdr, _) = sbx_b.call_raw(
        fd_b,
        Opcode::RingAppend as u16,
        0,
        3,
        &encode_ring_append_payload(obj_a.object_id, &[b"stolen"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Unauthorized);

    // ns-b creating its own ring with the same name gets a distinct object_id!
    let req_b = CreateOrOpenReq::named(ObjectKind::Ring, "ns-b", "shared-name");
    let (hdr, body) = sbx_b.call_raw(
        fd_b,
        Opcode::CreateOrOpenObject as u16,
        0,
        4,
        &encode_create_payload(&req_b),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let obj_b = decode_create_resp(&body);
    assert_ne!(obj_a.object_id, obj_b.object_id);

    // Cross-kind mismatch: using a Ring object_id on QueuePut -> KindMismatch.
    let (hdr, _) = sbx_a.call_raw(
        fd_a,
        Opcode::QueuePut as u16,
        0,
        5,
        &encode_queue_put_payload(obj_a.object_id, &[b"wrong-kind"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::KindMismatch);

    // Admin opcodes (DeleteObject, ListObjects, BlobRoots) -> Unauthorized.
    let mut del_w = BinWriter::new();
    del_w.write_u64(obj_a.object_id);
    let (hdr, _) = sbx_a.call_raw(fd_a, Opcode::DeleteObject as u16, 0, 6, del_w.as_slice());
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Unauthorized);

    let mut list_w = BinWriter::new();
    list_w.write_str("ns-a");
    list_w.write_u8(0);
    let (hdr, _) = sbx_a.call_raw(fd_a, Opcode::ListObjects as u16, 0, 7, list_w.as_slice());
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Unauthorized);

    // Delimiter collision check: ("a:b", "c") vs ("a", "b:c") must NOT collide!
    let sbx_ab = RelaySandbox::new(&sock, JobId::new(0, 3), Some("a:b"));
    let sbx_a_only = RelaySandbox::new(&sock, JobId::new(0, 4), Some("a"));
    let fd_ab = sbx_ab.open();
    let fd_a_only = sbx_a_only.open();

    let (hdr1, body1) = sbx_ab.call_raw(
        fd_ab,
        Opcode::CreateOrOpenObject as u16,
        0,
        10,
        &encode_create_payload(&CreateOrOpenReq::named(ObjectKind::Ring, "a:b", "c")),
    );
    assert_eq!(hdr1.validate(true).unwrap().status, StatusCode::Ok);
    let id_ab = decode_create_resp(&body1).object_id;

    let (hdr2, body2) = sbx_a_only.call_raw(
        fd_a_only,
        Opcode::CreateOrOpenObject as u16,
        0,
        11,
        &encode_create_payload(&CreateOrOpenReq::named(ObjectKind::Ring, "a", "b:c")),
    );
    assert_eq!(hdr2.validate(true).unwrap().status, StatusCode::Ok);
    let id_a_only = decode_create_resp(&body2).object_id;
    assert_ne!(
        id_ab, id_a_only,
        "canonical key must not collide between (\"a:b\", \"c\") and (\"a\", \"b:c\")"
    );
}

// ---------------------------------------------------------------------------
// Test 3: Partial/pipelined I/O, FLAG_DURABLE, malformed frames, MAX_CONNS, detach_for_clone
// ---------------------------------------------------------------------------

#[test]
fn framing_edge_cases_limits_and_detach_for_clone() {
    let dir = TempDir::new("edge");
    let missing_sock = dir.0.join("missing.sock");
    let sbx_down = RelaySandbox::new(&missing_sock, JobId::new(0, 1), None);
    assert_eq!(sbx_down.try_open(), Err(Errno::ENOENT));
    assert_eq!(sbx_down.file.open_count(), 0);

    let dead_sock = dir.0.join("dead.sock");
    drop(std::os::unix::net::UnixListener::bind(&dead_sock).unwrap());
    let sbx_dead = RelaySandbox::new(&dead_sock, JobId::new(0, 1), None);
    assert_eq!(sbx_dead.try_open(), Err(ECONNREFUSED));
    assert_eq!(sbx_dead.file.open_count(), 0);

    let sock = dir.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let _handle = daemon.start_unix(&sock).expect("start_unix");

    let sbx = RelaySandbox::new(&sock, JobId::new(0, 7), Some("ns"));
    let fd = sbx.open();

    // 1) Partial/split writes (1 byte at a time) + partial reads (3 bytes at a time).
    let ping_wire = encode_raw_frame(Opcode::Ping as u16, 0, 42, &encode_ping_payload(999));
    for byte in &ping_wire {
        sbx.write_all(fd, std::slice::from_ref(byte));
    }
    let mut reply_buf = Vec::new();
    let expected_len = FRAME_HEADER_LEN + 16;
    while reply_buf.len() < expected_len {
        let mut chunk = [0u8; 3];
        let n = sbx.vfs.read(&sbx.thread, &sbx.fds, fd, &mut chunk).unwrap();
        reply_buf.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(reply_buf.len(), expected_len);
    let hdr = RawFrameHeader::decode(&reply_buf[..FRAME_HEADER_LEN].try_into().unwrap());
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(hdr.stream_id, 42);
    assert_eq!(decode_ping_resp(&reply_buf[FRAME_HEADER_LEN..]).0, 999);

    // 2) Pipelined multi-frame write (3 frames in a single write(2) call).
    let mut batch = Vec::new();
    batch.extend_from_slice(&encode_raw_frame(
        Opcode::Ping as u16,
        0,
        100,
        &encode_ping_payload(1),
    ));
    batch.extend_from_slice(&encode_raw_frame(
        Opcode::Ping as u16,
        0,
        101,
        &encode_ping_payload(2),
    ));
    batch.extend_from_slice(&encode_raw_frame(
        Opcode::Ping as u16,
        0,
        102,
        &encode_ping_payload(3),
    ));
    sbx.write_all(fd, &batch);
    for (sid, nonce) in [(100u64, 1u64), (101, 2), (102, 3)] {
        let (h, b) = sbx.read_frame(fd);
        assert_eq!(h.validate(true).unwrap().status, StatusCode::Ok);
        assert_eq!(h.stream_id, sid);
        assert_eq!(decode_ping_resp(&b).0, nonce);
    }

    // 3) FLAG_DURABLE rejection on CreateOrOpenObject, RingAppend, QueuePut.
    let ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "ns", "r1");
    let (h, _) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        FLAG_DURABLE,
        200,
        &encode_create_payload(&ring_req),
    );
    assert_eq!(
        h.validate(true).unwrap().status,
        StatusCode::InvalidArgument
    );

    let (h, body) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        0,
        201,
        &encode_create_payload(&ring_req),
    );
    assert_eq!(h.validate(true).unwrap().status, StatusCode::Ok);
    let ring_id = decode_create_resp(&body).object_id;

    let (h, _) = sbx.call_raw(
        fd,
        Opcode::RingAppend as u16,
        FLAG_DURABLE,
        202,
        &encode_ring_append_payload(ring_id, &[b"x"]),
    );
    assert_eq!(
        h.validate(true).unwrap().status,
        StatusCode::InvalidArgument
    );

    let q_req = CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q1");
    let (h, body) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        0,
        203,
        &encode_create_payload(&q_req),
    );
    assert_eq!(h.validate(true).unwrap().status, StatusCode::Ok);
    let queue_id = decode_create_resp(&body).object_id;

    let (h, _) = sbx.call_raw(
        fd,
        Opcode::QueuePut as u16,
        FLAG_DURABLE,
        204,
        &encode_queue_put_payload(queue_id, &[b"x"]),
    );
    assert_eq!(
        h.validate(true).unwrap().status,
        StatusCode::InvalidArgument
    );

    // Unsupported object kind (Dict = 3) -> InvalidArgument.
    let dict_req = CreateOrOpenReq::named(ObjectKind::Dict, "ns", "d1");
    let (h, _) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        0,
        205,
        &encode_create_payload(&dict_req),
    );
    assert_eq!(
        h.validate(true).unwrap().status,
        StatusCode::InvalidArgument
    );

    // 4) Malformed frames: bad version (connection survives!), invalid UTF-8 (survives!),
    //    oversized payload_len > 16 MiB (rejected before allocating, poisons connection).
    let bad_ver = RawFrameHeader {
        magic: *b"RVDT",
        version: 99,
        flags: 0,
        opcode: Opcode::Ping as u16,
        status: 0,
        stream_id: 300,
        payload_len: 8,
    };
    let mut bad_ver_wire = bad_ver.encode().to_vec();
    bad_ver_wire.extend_from_slice(&0u64.to_le_bytes());
    sbx.write_all(fd, &bad_ver_wire);
    let (h, _) = sbx.read_frame(fd);
    assert_eq!(h.validate(true).unwrap().status, StatusCode::InvalidFrame);

    // Invalid UTF-8 in Hello client_name.
    let mut bad_utf8 = Vec::new();
    bad_utf8.extend_from_slice(&2u16.to_le_bytes());
    bad_utf8.extend_from_slice(&2u16.to_le_bytes());
    bad_utf8.extend_from_slice(&2u32.to_le_bytes());
    bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
    let (h, _) = sbx.call_raw(fd, Opcode::Hello as u16, 0, 301, &bad_utf8);
    assert_eq!(h.validate(true).unwrap().status, StatusCode::InvalidFrame);

    // Oversized payload_len (100 MiB) on a separate fd: rejected immediately without allocating!
    let fd_bad = sbx.open();
    let huge = RawFrameHeader {
        magic: *b"RVDT",
        version: 2,
        flags: 0,
        opcode: Opcode::Ping as u16,
        status: 0,
        stream_id: 302,
        payload_len: 100 * 1024 * 1024,
    };
    sbx.write_all(fd_bad, &huge.encode());
    let (h, _) = sbx.read_frame(fd_bad);
    assert_eq!(h.validate(true).unwrap().status, StatusCode::InvalidFrame);
    assert_eq!(
        sbx.vfs.write(&sbx.thread, &sbx.fds, fd_bad, b"more"),
        Err(Errno::EPIPE)
    );
    sbx.close(fd_bad);

    // 5) MAX_CONNS enforcement (64 open fds allowed, 65th fails with ENFILE).
    let _cap_guard = MAX_CONNS_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut open_fds = vec![fd];
    while open_fds.len() < MAX_CONNS {
        open_fds.push(sbx.open());
    }
    assert_eq!(sbx.file.open_count(), MAX_CONNS);
    assert_eq!(sbx.try_open(), Err(Errno::ENFILE));
    for extra in open_fds.drain(1..) {
        sbx.close(extra);
    }
    drop(_cap_guard);
    assert_eq!(sbx.file.open_count(), 1);

    // 6) detach_for_clone cleanly terminates open sessions, wipes grants, and allows fresh opens.
    let detached = sbx.file.detach_for_clone();
    assert_eq!(detached, 1);
    assert_eq!(sbx.file.open_count(), 0);
    assert_eq!(sbx.file.tracked_fd_count(), 1);
    assert_eq!(
        sbx.vfs.write(&sbx.thread, &sbx.fds, fd, b"x"),
        Err(Errno::EPIPE)
    );
    let mut b = [0u8; 8];
    assert_eq!(
        sbx.vfs.read(&sbx.thread, &sbx.fds, fd, &mut b),
        Err(ECONNRESET)
    );
    assert_eq!(sbx.vfs.read(&sbx.thread, &sbx.fds, fd, &mut b), Ok(0));
    let ev = sbx.vfs.poll_readiness(&sbx.thread, &sbx.fds, fd).unwrap();
    assert!(ev.contains(PollEvents::HUP | PollEvents::ERR));
    sbx.close(fd);
    assert_eq!(sbx.file.tracked_fd_count(), 0);

    // Fresh open after detach succeeds, and old ring_id is no longer authorized (grants wiped).
    let fd_new = sbx.open();
    let (h, _) = sbx.call_raw(
        fd_new,
        Opcode::RingAppend as u16,
        0,
        400,
        &encode_ring_append_payload(ring_id, &[b"after-detach"]),
    );
    assert_eq!(h.validate(true).unwrap().status, StatusCode::Unauthorized);
}

// ---------------------------------------------------------------------------
// Test 4: Byte-level wire compatibility with `rvisor_infra_data::FrameHeader`
// ---------------------------------------------------------------------------

#[test]
fn wire_compatibility_with_infra_data_codecs() {
    let dir = TempDir::new("wire-compat");
    let sock = dir.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let _handle = daemon.start_unix(&sock).expect("start_unix");

    let sbx = RelaySandbox::new(&sock, JobId::new(0, 99), Some("compat"));
    let fd = sbx.open();

    // Send frames built with `rvisor_infra_data::FrameHeader::request` and validate every reply
    // with `RawFrameHeader::validate(true)` + exact `BinReader::finish()`.
    let mut w = BinWriter::new();
    w.write_u16(2);
    w.write_u16(2);
    w.write_str("compat-client");
    let hdr = FrameHeader::request(Opcode::Hello, 0, 1, w.len() as u32);
    sbx.write_all(fd, &hdr.encode());
    sbx.write_all(fd, w.as_slice());
    let (rhdr, rbody) = sbx.read_frame(fd);
    let vhdr = rhdr.validate(true).unwrap();
    assert_eq!(vhdr.opcode, Opcode::Hello);
    assert_eq!(vhdr.status, StatusCode::Ok);
    assert_eq!(vhdr.stream_id, 1);
    let _ = decode_hello_resp(&rbody);

    // Create Ring + RingAppend + RingFetch + RingSeek.
    let req = CreateOrOpenReq::named(ObjectKind::Ring, "compat", "r");
    let mut w = BinWriter::new();
    req.encode(&mut w);
    let hdr = FrameHeader::request(Opcode::CreateOrOpenObject, 0, 2, w.len() as u32);
    sbx.write_all(fd, &hdr.encode());
    sbx.write_all(fd, w.as_slice());
    let (rhdr, rbody) = sbx.read_frame(fd);
    assert_eq!(rhdr.validate(true).unwrap().status, StatusCode::Ok);
    let ring = decode_create_resp(&rbody);

    let app_payload = encode_ring_append_payload(ring.object_id, &[b"hello", b"world"]);
    let hdr = FrameHeader::request(Opcode::RingAppend, 0, 3, app_payload.len() as u32);
    sbx.write_all(fd, &hdr.encode());
    sbx.write_all(fd, &app_payload);
    let (rhdr, rbody) = sbx.read_frame(fd);
    assert_eq!(rhdr.validate(true).unwrap().status, StatusCode::Ok);
    let app = decode_ring_append_resp(&rbody);
    assert_eq!((app.first_seq, app.last_seq, app.tail_seq), (0, 1, 2));

    let fetch_payload = encode_ring_fetch_payload(ring.object_id, "r1", 0, 10, 0, 0);
    let hdr = FrameHeader::request(Opcode::RingFetch, 0, 4, fetch_payload.len() as u32);
    sbx.write_all(fd, &hdr.encode());
    sbx.write_all(fd, &fetch_payload);
    let (rhdr, rbody) = sbx.read_frame(fd);
    assert_eq!(rhdr.validate(true).unwrap().status, StatusCode::Ok);
    let fetched = decode_ring_fetch_resp(&rbody);
    assert_eq!(fetched.items.len(), 2);
    assert_eq!(fetched.items[0].payload, b"hello");
    assert_eq!(fetched.items[1].payload, b"world");
}

// ---------------------------------------------------------------------------
// Test 5: Poisoned TX reports EOF after draining InvalidFrame and POLLERR|POLLHUP
// ---------------------------------------------------------------------------

#[test]
fn poisoned_tx_returns_eof_after_error_reply_and_reports_pollerr_pollhup() {
    let dir = TempDir::new("poisoned-tx");
    let sock = dir.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let _handle = daemon.start_unix(&sock).expect("start_unix");

    let sbx = RelaySandbox::new(&sock, JobId::new(0, 55), Some("poison"));

    // Case A: Bad magic poisons the connection.
    let fd_magic = sbx.open();
    let bad_magic = RawFrameHeader {
        magic: *b"NOPE",
        version: 2,
        flags: 0,
        opcode: Opcode::Ping as u16,
        status: 0,
        stream_id: 501,
        payload_len: 0,
    };
    sbx.write_all(fd_magic, &bad_magic.encode());

    let ev_before = sbx
        .vfs
        .poll_readiness(&sbx.thread, &sbx.fds, fd_magic)
        .unwrap();
    assert!(ev_before.contains(PollEvents::IN | PollEvents::ERR | PollEvents::HUP));
    assert!(!ev_before.contains(PollEvents::OUT));

    let (hdr, _) = sbx.read_frame(fd_magic);
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::InvalidFrame);

    // Subsequent read returns EOF (Ok(0)), not EAGAIN.
    let mut tail = [0u8; 16];
    assert_eq!(
        sbx.vfs.read(&sbx.thread, &sbx.fds, fd_magic, &mut tail),
        Ok(0)
    );
    let ev_after = sbx
        .vfs
        .poll_readiness(&sbx.thread, &sbx.fds, fd_magic)
        .unwrap();
    assert!(ev_after.contains(PollEvents::ERR | PollEvents::HUP));
    assert!(!ev_after.contains(PollEvents::OUT));
    assert_eq!(
        sbx.vfs.write(&sbx.thread, &sbx.fds, fd_magic, b"x"),
        Err(Errno::EPIPE)
    );
    sbx.close(fd_magic);

    // Case B: Oversized payload_len (> 16 MiB) also poisons the connection with EOF + POLLERR|POLLHUP.
    let fd_huge = sbx.open();
    let huge = RawFrameHeader {
        magic: *b"RVDT",
        version: 2,
        flags: 0,
        opcode: Opcode::Ping as u16,
        status: 0,
        stream_id: 502,
        payload_len: 100 * 1024 * 1024,
    };
    sbx.write_all(fd_huge, &huge.encode());

    let (hdr, _) = sbx.read_frame(fd_huge);
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::InvalidFrame);
    assert_eq!(
        sbx.vfs.read(&sbx.thread, &sbx.fds, fd_huge, &mut tail),
        Ok(0)
    );
    let ev_huge = sbx
        .vfs
        .poll_readiness(&sbx.thread, &sbx.fds, fd_huge)
        .unwrap();
    assert!(ev_huge.contains(PollEvents::ERR | PollEvents::HUP));
    assert!(!ev_huge.contains(PollEvents::OUT));
    assert_eq!(
        sbx.vfs.write(&sbx.thread, &sbx.fds, fd_huge, b"x"),
        Err(Errno::EPIPE)
    );
    sbx.close(fd_huge);
}

// ---------------------------------------------------------------------------
// Test 6: QueueNack rejects FLAG_DURABLE
// ---------------------------------------------------------------------------

#[test]
fn queue_nack_rejects_flag_durable() {
    let dir = TempDir::new("nack-durable");
    let sock = dir.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let _handle = daemon.start_unix(&sock).expect("start_unix");

    let sbx = RelaySandbox::new(&sock, JobId::new(0, 56), Some("nack-ns"));
    let fd = sbx.open();

    let q_req = CreateOrOpenReq::named(ObjectKind::Queue, "nack-ns", "jobs");
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        0,
        1,
        &encode_create_payload(&q_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let queue_id = decode_create_resp(&body).object_id;

    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::QueuePut as u16,
        0,
        2,
        &encode_queue_put_payload(queue_id, &[b"job-durable"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::QueueGet as u16,
        0,
        3,
        &encode_queue_get_payload(queue_id, "c1", 1, 0, 5_000, false),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let dels = decode_queue_get_resp(&body);
    assert_eq!(dels.len(), 1);
    let delivery_id = dels[0].delivery_id;

    // QueueNack with FLAG_DURABLE must be rejected with InvalidArgument.
    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::QueueNack as u16,
        FLAG_DURABLE,
        4,
        &encode_queue_ids_payload(queue_id, &[delivery_id]),
    );
    assert_eq!(
        hdr.validate(true).unwrap().status,
        StatusCode::InvalidArgument
    );

    // Without FLAG_DURABLE, the same delivery is still in-flight and can be nacked cleanly.
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::QueueNack as u16,
        0,
        5,
        &encode_queue_ids_payload(queue_id, &[delivery_id]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_u32_resp(&body), 1);
}

#[test]
fn queue_put_rejects_nonzero_max_wait_ms_on_local_shm_path() {
    let dir = TempDir::new("put-max-wait-shm");
    let sock = dir.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let _handle = daemon.start_unix(&sock).expect("start_unix");

    let sbx = RelaySandbox::new(&sock, JobId::new(0, 57), Some("max-wait-ns"));
    let fd = sbx.open();

    let q_req = CreateOrOpenReq::named(ObjectKind::Queue, "max-wait-ns", "jobs");
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        0,
        1,
        &encode_create_payload(&q_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let queue_id = decode_create_resp(&body).object_id;

    // Non-zero max_wait_ms on the worker-local shared-memory fast path must be refused.
    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::QueuePut as u16,
        0,
        2,
        &encode_queue_put_payload_with_max_wait(queue_id, 500, &[b"rejected"]),
    );
    assert_eq!(
        hdr.validate(true).unwrap().status,
        StatusCode::InvalidArgument
    );

    // Nothing was enqueued by the refused put.
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::QueueGet as u16,
        0,
        3,
        &encode_queue_get_payload(queue_id, "c1", 10, 0, 5_000, false),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert!(decode_queue_get_resp(&body).is_empty());

    // max_wait_ms == 0 still succeeds on the same queue.
    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::QueuePut as u16,
        0,
        4,
        &encode_queue_put_payload_with_max_wait(queue_id, 0, &[b"accepted"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::QueueGet as u16,
        0,
        5,
        &encode_queue_get_payload(queue_id, "c1", 10, 0, 5_000, false),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let dels = decode_queue_get_resp(&body);
    assert_eq!(dels.len(), 1);
    assert_eq!(dels[0].payload, b"accepted");
}

// ---------------------------------------------------------------------------
// Same-run benchmark: WorkerRelayDataFile (RingPair shm) vs DataFile (Unix socket)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct BenchSample {
    ping_p50_us: f64,
    ping_p99_us: f64,
    ping_mean_us: f64,
    ring_b64_mmsgs_s: f64,
    ring_b64_mib_s: f64,
    ring_b256_mmsgs_s: f64,
    ring_b256_mib_s: f64,
    queue_b64_mmsgs_s: f64,
    queue_b64_mib_s: f64,
}

trait BenchDriver {
    fn write_all(&self, fd: u32, bytes: &[u8]);
    fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>);
}

impl BenchDriver for RelaySandbox {
    fn write_all(&self, fd: u32, bytes: &[u8]) {
        RelaySandbox::write_all(self, fd, bytes);
    }
    fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
        RelaySandbox::read_frame(self, fd)
    }
}

impl BenchDriver for UnixSandbox {
    fn write_all(&self, fd: u32, bytes: &[u8]) {
        UnixSandbox::write_all(self, fd, bytes);
    }
    fn read_frame(&self, fd: u32) -> (RawFrameHeader, Vec<u8>) {
        UnixSandbox::read_frame(self, fd)
    }
}

fn run_bench_workload<D: BenchDriver>(drv: &D, fd: u32, trial: usize) -> BenchSample {
    let mut sid = 1u64;
    let mut next_sid = || {
        let s = sid;
        sid += 1;
        s
    };

    // 1. Ping 1c (200 warmup + 2000 measured)
    let ping_body = encode_ping_payload(0x1234_5678);
    for _ in 0..200 {
        let wire = encode_raw_frame(Opcode::Ping as u16, 0, next_sid(), &ping_body);
        drv.write_all(fd, &wire);
        let (h, _) = drv.read_frame(fd);
        assert_eq!(h.status, 0);
    }
    let ping_iters = 2000usize;
    let mut lats_ns = Vec::with_capacity(ping_iters);
    let t_ping_all = Instant::now();
    for _ in 0..ping_iters {
        let wire = encode_raw_frame(Opcode::Ping as u16, 0, next_sid(), &ping_body);
        let t0 = Instant::now();
        drv.write_all(fd, &wire);
        let (h, _) = drv.read_frame(fd);
        let dt = t0.elapsed().as_nanos() as u64;
        assert_eq!(h.status, 0);
        lats_ns.push(dt);
    }
    let ping_total_us = t_ping_all.elapsed().as_secs_f64() * 1e6;
    lats_ns.sort_unstable();
    let ping_p50_us = lats_ns[ping_iters / 2] as f64 / 1000.0;
    let ping_p99_us = lats_ns[(ping_iters * 99) / 100] as f64 / 1000.0;
    let ping_mean_us = ping_total_us / ping_iters as f64;

    // 2. RingAppend + RingFetch 64 B, B=64 and B=256
    let msg64 = [0xABu8; 64];
    let run_ring =
        |batch_size: usize, rounds: usize, tag: &str, sid_fn: &mut dyn FnMut() -> u64| {
            let mut req =
                CreateOrOpenReq::named(ObjectKind::Ring, "bench", format!("ring-{tag}-{trial}"));
            req.capacity = 65_536;
            let wire = encode_raw_frame(
                Opcode::CreateOrOpenObject as u16,
                0,
                sid_fn(),
                &encode_create_payload(&req),
            );
            drv.write_all(fd, &wire);
            let (h, b) = drv.read_frame(fd);
            assert_eq!(h.status, 0);
            let ring_id = decode_create_resp(&b).object_id;

            let items: Vec<&[u8]> = vec![&msg64[..]; batch_size];
            let app_payload = encode_ring_append_payload(ring_id, &items);
            let fetch_payload =
                encode_ring_fetch_payload(ring_id, "r0", u64::MAX, batch_size as u32, 0, 0);

            // Warmup
            for _ in 0..10 {
                let w1 = encode_raw_frame(Opcode::RingAppend as u16, 0, sid_fn(), &app_payload);
                drv.write_all(fd, &w1);
                let (h1, _) = drv.read_frame(fd);
                assert_eq!(h1.status, 0);
                let w2 = encode_raw_frame(Opcode::RingFetch as u16, 0, sid_fn(), &fetch_payload);
                drv.write_all(fd, &w2);
                let (h2, _) = drv.read_frame(fd);
                assert_eq!(h2.status, 0);
            }

            let t0 = Instant::now();
            for _ in 0..rounds {
                let w1 = encode_raw_frame(Opcode::RingAppend as u16, 0, sid_fn(), &app_payload);
                drv.write_all(fd, &w1);
                let (h1, _) = drv.read_frame(fd);
                assert_eq!(h1.status, 0);
                let w2 = encode_raw_frame(Opcode::RingFetch as u16, 0, sid_fn(), &fetch_payload);
                drv.write_all(fd, &w2);
                let (h2, b2) = drv.read_frame(fd);
                assert_eq!(h2.status, 0);
                let resp = decode_ring_fetch_resp(&b2);
                assert_eq!(resp.items.len(), batch_size);
            }
            let secs = t0.elapsed().as_secs_f64();
            let total_msgs = (rounds * batch_size) as f64;
            let mmsgs_s = (total_msgs / secs) / 1e6;
            let mib_s = (total_msgs * 64.0 / secs) / (1024.0 * 1024.0);
            (mmsgs_s, mib_s)
        };

    let (ring_b64_mmsgs_s, ring_b64_mib_s) = run_ring(64, 500, "b64", &mut next_sid);
    let (ring_b256_mmsgs_s, ring_b256_mib_s) = run_ring(256, 250, "b256", &mut next_sid);

    // 3. QueuePut + QueueGet + QueueAck 64 B, B=64
    let mut q_req =
        CreateOrOpenReq::named(ObjectKind::Queue, "bench", format!("queue-b64-{trial}"));
    q_req.capacity = 65_536;
    let wire = encode_raw_frame(
        Opcode::CreateOrOpenObject as u16,
        0,
        next_sid(),
        &encode_create_payload(&q_req),
    );
    drv.write_all(fd, &wire);
    let (h, b) = drv.read_frame(fd);
    assert_eq!(h.status, 0);
    let queue_id = decode_create_resp(&b).object_id;

    let q_batch = 64usize;
    let q_rounds = 400usize;
    let q_items: Vec<&[u8]> = vec![&msg64[..]; q_batch];
    let put_payload = encode_queue_put_payload(queue_id, &q_items);
    let get_payload = encode_queue_get_payload(queue_id, "c0", q_batch as u32, 0, 30_000, false);

    // Warmup
    for _ in 0..10 {
        let w1 = encode_raw_frame(Opcode::QueuePut as u16, 0, next_sid(), &put_payload);
        drv.write_all(fd, &w1);
        assert_eq!(drv.read_frame(fd).0.status, 0);
        let w2 = encode_raw_frame(Opcode::QueueGet as u16, 0, next_sid(), &get_payload);
        drv.write_all(fd, &w2);
        let (h2, b2) = drv.read_frame(fd);
        assert_eq!(h2.status, 0);
        let ids: Vec<u64> = decode_queue_get_resp(&b2)
            .into_iter()
            .map(|d| d.delivery_id)
            .collect();
        let ack_payload = encode_queue_ids_payload(queue_id, &ids);
        let w3 = encode_raw_frame(Opcode::QueueAck as u16, 0, next_sid(), &ack_payload);
        drv.write_all(fd, &w3);
        assert_eq!(drv.read_frame(fd).0.status, 0);
    }

    let t0 = Instant::now();
    for _ in 0..q_rounds {
        let w1 = encode_raw_frame(Opcode::QueuePut as u16, 0, next_sid(), &put_payload);
        drv.write_all(fd, &w1);
        assert_eq!(drv.read_frame(fd).0.status, 0);
        let w2 = encode_raw_frame(Opcode::QueueGet as u16, 0, next_sid(), &get_payload);
        drv.write_all(fd, &w2);
        let (h2, b2) = drv.read_frame(fd);
        assert_eq!(h2.status, 0);
        let dels = decode_queue_get_resp(&b2);
        assert_eq!(dels.len(), q_batch);
        let ids: Vec<u64> = dels.into_iter().map(|d| d.delivery_id).collect();
        let ack_payload = encode_queue_ids_payload(queue_id, &ids);
        let w3 = encode_raw_frame(Opcode::QueueAck as u16, 0, next_sid(), &ack_payload);
        drv.write_all(fd, &w3);
        assert_eq!(drv.read_frame(fd).0.status, 0);
    }
    let q_secs = t0.elapsed().as_secs_f64();
    let q_msgs = (q_rounds * q_batch) as f64;
    let queue_b64_mmsgs_s = (q_msgs / q_secs) / 1e6;
    let queue_b64_mib_s = (q_msgs * 64.0 / q_secs) / (1024.0 * 1024.0);

    BenchSample {
        ping_p50_us,
        ping_p99_us,
        ping_mean_us,
        ring_b64_mmsgs_s,
        ring_b64_mib_s,
        ring_b256_mmsgs_s,
        ring_b256_mib_s,
        queue_b64_mmsgs_s,
        queue_b64_mib_s,
    }
}

fn summarize(vals: &[f64]) -> (f64, f64, f64) {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    (s[s.len() / 2], s[0], s[s.len() - 1])
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-warden-data --test guest_worker_relay bench_shm_vs_unix_same_run -- --ignored --nocapture --test-threads=1"]
fn bench_shm_vs_unix_same_run() {
    let dir = TempDir::new("bench");
    let shm_sock = dir.0.join("worker-data.sock");
    let unix_sock = dir.0.join("infra-data.sock");

    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let _daemon_handle = daemon.start_unix(&shm_sock).expect("start worker daemon");

    let svc = Arc::new(DataService::in_memory());
    let _infra_server = DataServer::bind(ListenEndpoint::Unix(unix_sock.clone()), svc)
        .expect("start infra-data server")
        .spawn();

    let shm_sbx = RelaySandbox::new(&shm_sock, JobId::new(0, 1), Some("bench"));
    let unix_sbx = UnixSandbox::new(&unix_sock);
    let shm_fd = shm_sbx.open();
    let unix_fd = unix_sbx.open();

    let trials = 3usize;
    let mut shm_samples = Vec::with_capacity(trials);
    let mut unix_samples = Vec::with_capacity(trials);

    for t in 0..trials {
        if t % 2 == 0 {
            let s_shm = run_bench_workload(&shm_sbx, shm_fd, t);
            let s_unix = run_bench_workload(&unix_sbx, unix_fd, t);
            println!("trial {t} (shm first)  shm={s_shm:?}");
            println!("trial {t} (shm first)  unix={s_unix:?}");
            shm_samples.push(s_shm);
            unix_samples.push(s_unix);
        } else {
            let s_unix = run_bench_workload(&unix_sbx, unix_fd, t);
            let s_shm = run_bench_workload(&shm_sbx, shm_fd, t);
            println!("trial {t} (unix first) unix={s_unix:?}");
            println!("trial {t} (unix first) shm={s_shm:?}");
            shm_samples.push(s_shm);
            unix_samples.push(s_unix);
        }
    }

    let print_row = |name: &str, f: fn(&BenchSample) -> f64, unit: &str| {
        let (sm, slo, shi) = summarize(&shm_samples.iter().map(f).collect::<Vec<_>>());
        let (um, ulo, uhi) = summarize(&unix_samples.iter().map(f).collect::<Vec<_>>());
        println!(
            "| {name:<34} | {sm:7.2} [{slo:.2}-{shi:.2}] {unit:<8} | {um:7.2} [{ulo:.2}-{uhi:.2}] {unit:<8} |"
        );
    };

    println!("\n=== Same-Run Summary (3 trials, median [min-max]) ===");
    println!(
        "| {:<34} | {:<29} | {:<29} |",
        "Workload", "WorkerRelayDataFile (RingPair)", "DataFile (Unix -> infra-data)"
    );
    println!("|{}|{}|{}|", "-".repeat(36), "-".repeat(31), "-".repeat(31));
    print_row("Ping 1c p50", |s| s.ping_p50_us, "us");
    print_row("Ping 1c p99", |s| s.ping_p99_us, "us");
    print_row("Ping 1c mean", |s| s.ping_mean_us, "us");
    print_row(
        "RingAppend+Fetch 64B B=64",
        |s| s.ring_b64_mmsgs_s,
        "M msgs/s",
    );
    print_row(
        "RingAppend+Fetch 64B B=64 (BW)",
        |s| s.ring_b64_mib_s,
        "MiB/s",
    );
    print_row(
        "RingAppend+Fetch 64B B=256",
        |s| s.ring_b256_mmsgs_s,
        "M msgs/s",
    );
    print_row(
        "RingAppend+Fetch 64B B=256 (BW)",
        |s| s.ring_b256_mib_s,
        "MiB/s",
    );
    print_row(
        "QueuePut+Get+Ack 64B B=64",
        |s| s.queue_b64_mmsgs_s,
        "M msgs/s",
    );
    print_row(
        "QueuePut+Get+Ack 64B B=64 (BW)",
        |s| s.queue_b64_mib_s,
        "MiB/s",
    );
}

// ===========================================================================
// P2.7: WorkerRelayDataFile Recovery Across Daemon Restart & Side-by-Side Upgrade
// ===========================================================================

#[test]
fn worker_relay_data_file_recovers_open_guest_fd_across_daemon_restart() {
    let dir = TempDir::new("p27-relay-restart");
    let sock_path = dir.0.join("worker-data.sock");

    let v1 = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let h1 = v1.start_unix(&sock_path).unwrap();

    let sbx = RelaySandbox::new(&sock_path, JobId::new(0, 701), Some("ns-restart"));
    let fd = sbx.open();
    assert_eq!(sbx.file.open_count(), 1);

    // 1. Hello + create Ring and Queue on v1.
    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::Hello as u16,
        0,
        1,
        &encode_hello_payload(2, 2, "guest-p27"),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

    let ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "ns-restart", "r-main");
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        0,
        2,
        &encode_create_payload(&ring_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let ring_id = decode_create_resp(&body).object_id;

    let queue_req = CreateOrOpenReq::named(ObjectKind::Queue, "ns-restart", "q-main");
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        0,
        3,
        &encode_create_payload(&queue_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let queue_id = decode_create_resp(&body).object_id;

    // Exercise Ring + Queue on v1.
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::RingAppend as u16,
        0,
        4,
        &encode_ring_append_payload(ring_id, &[b"v1-msg-0", b"v1-msg-1"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_ring_append_resp(&body).tail_seq, 2);

    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::RingFetch as u16,
        0,
        5,
        &encode_ring_fetch_payload(ring_id, "reader-1", u64::MAX, 10, 0, 0),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_ring_fetch_resp(&body).items.len(), 2);

    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::QueuePut as u16,
        0,
        6,
        &encode_queue_put_payload(queue_id, &[b"v1-q0"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

    // 2. Shut down v1 completely (socket removed, all RingPairs closed).
    assert!(h1.shutdown_with_timeout(Duration::from_secs(2)));
    assert_eq!(h1.stats().active_sessions, 0);

    // 3. Guest sends a RingAppend while daemon is DOWN on the exact same open FD:
    //    must NOT wedge, must tear down the dead RingPair (open_count == 0), and must return a
    //    clean RVDT error frame while keeping the FD writable for future reconnect.
    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::RingAppend as u16,
        0,
        7,
        &encode_ring_append_payload(ring_id, &[b"during-outage"]),
    );
    let status = hdr.validate(true).unwrap().status;
    assert!(
        status == StatusCode::InternalError || status == StatusCode::Timeout,
        "expected clean error frame during outage, got {status:?}"
    );
    assert_eq!(
        sbx.file.open_count(),
        0,
        "dead RingPair must be dropped immediately without leaking"
    );
    let ev = sbx.vfs.poll_readiness(&sbx.thread, &sbx.fds, fd).unwrap();
    assert!(
        ev.contains(PollEvents::OUT) && !ev.contains(PollEvents::ERR),
        "disconnected FD awaiting reconnect must remain writable and unwedged, got {ev:?}"
    );

    // 4. Start a fresh v2 daemon on the same socket path. Pre-create an unrelated object on v2 so
    //    v2 assigns DIFFERENT internal daemon object IDs when r-main and q-main are re-registered!
    let v2 = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let h2 = v2.start_unix(&sock_path).unwrap();
    {
        let mut pre =
            rvisor_warden_data::WardenDataClient::connect_unix(&sock_path, JobId::new(0, 9999))
                .unwrap();
        let _ = pre
            .ring_create_or_open("0::pre-existing-offset-1", 8)
            .unwrap();
        let _ = pre
            .ring_create_or_open("0::pre-existing-offset-2", 8)
            .unwrap();
        pre.close();
    }

    // 5. Guest does NOT reopen /run/rvisor/data and does NOT re-call CreateOrOpenObject!
    //    The very next Ring and Queue operations on the exact same open FD transparently reconnect,
    //    re-register tracked objects under their preserved guest-visible IDs, and succeed.
    let (hdr, body) = sbx.call_raw(fd, Opcode::Ping as u16, 0, 8, &encode_ping_payload(0xABCD));
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_ping_resp(&body).0, 0xABCD);
    assert_eq!(sbx.file.open_count(), 1);

    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::RingAppend as u16,
        0,
        9,
        &encode_ring_append_payload(ring_id, &[b"v2-after-restart"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_ring_append_resp(&body).tail_seq, 1);

    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::RingFetch as u16,
        0,
        10,
        &encode_ring_fetch_payload(ring_id, "reader-1", u64::MAX, 10, 0, 0),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let fetched = decode_ring_fetch_resp(&body);
    assert_eq!(fetched.items.len(), 1);
    assert_eq!(fetched.items[0].payload, b"v2-after-restart");

    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::QueuePut as u16,
        0,
        11,
        &encode_queue_put_payload(queue_id, &[b"v2-q0", b"v2-q1"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::QueueGet as u16,
        0,
        12,
        &encode_queue_get_payload(queue_id, "cons-1", 10, 0, 30_000, false),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let deliveries = decode_queue_get_resp(&body);
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0].payload, b"v2-q0");
    assert_eq!(deliveries[1].payload, b"v2-q1");

    let ids: Vec<u64> = deliveries.iter().map(|d| d.delivery_id).collect();
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::QueueAck as u16,
        0,
        13,
        &encode_queue_ids_payload(queue_id, &ids),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_u32_resp(&body), 2);

    sbx.close(fd);
    assert_eq!(sbx.file.open_count(), 0);
    assert!(h2.shutdown_with_timeout(Duration::from_secs(2)));
}

#[test]
fn worker_relay_data_file_side_by_side_upgrade_continuity() {
    let dir = TempDir::new("p27-relay-upgrade");
    let sock_path = dir.0.join("worker-data.sock");

    let v1 = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let h1 = v1.start_unix(&sock_path).unwrap();

    let sbx = RelaySandbox::new(&sock_path, JobId::new(0, 808), Some("ns-upgrade"));
    let fd = sbx.open();

    // Open Ring + Queue on v1.
    let ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "ns-upgrade", "stream");
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        0,
        1,
        &encode_create_payload(&ring_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let ring_id = decode_create_resp(&body).object_id;

    let queue_req = CreateOrOpenReq::named(ObjectKind::Queue, "ns-upgrade", "tasks");
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::CreateOrOpenObject as u16,
        0,
        2,
        &encode_create_payload(&queue_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let queue_id = decode_create_resp(&body).object_id;

    // Write 3 Ring items, read 1 as "reader-a" (advancing cursor to seq=1), and enqueue 2 Queue items.
    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::RingAppend as u16,
        0,
        3,
        &encode_ring_append_payload(ring_id, &[b"r0", b"r1", b"r2"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::RingFetch as u16,
        0,
        4,
        &encode_ring_fetch_payload(ring_id, "reader-a", u64::MAX, 1, 0, 0),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let pre_fetch = decode_ring_fetch_resp(&body);
    assert_eq!(pre_fetch.items.len(), 1);
    assert_eq!(pre_fetch.items[0].payload, b"r0");
    assert_eq!(pre_fetch.next_seq, 1);

    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::QueuePut as u16,
        0,
        5,
        &encode_queue_put_payload(queue_id, &[b"q0", b"q1"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

    // Side-by-side upgrade: export snapshot -> hand over listener -> start v2 -> import state ->
    // shut down v1 cleanly.
    let snap = h1.export_state();
    let (listener, path) = h1.handover().unwrap();
    let h2 =
        WorkerDataDaemon::bind_with_listener(listener, path, WorkerDataConfig::default()).unwrap();
    h2.import_state(snap).unwrap();
    assert!(h1.shutdown_with_timeout(Duration::from_secs(2)));
    assert_eq!(h1.stats().active_sessions, 0);

    // Guest continues on the EXACT SAME open FD without reopening or re-creating objects!
    // Because v1 closed its RingPair cleanly, WorkerRelayDataFile detects `is_closed()` before
    // sending, drops the stale RingPair, connects to v2, re-registers objects, and serves the
    // preserved items on the very first call with zero data loss.
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::RingFetch as u16,
        0,
        6,
        &encode_ring_fetch_payload(ring_id, "reader-a", u64::MAX, 10, 0, 0),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let post_fetch = decode_ring_fetch_resp(&body);
    assert_eq!(post_fetch.items.len(), 2);
    assert_eq!(post_fetch.items[0].seq, 1);
    assert_eq!(post_fetch.items[0].payload, b"r1");
    assert_eq!(post_fetch.items[1].seq, 2);
    assert_eq!(post_fetch.items[1].payload, b"r2");
    assert_eq!(post_fetch.next_seq, 3);

    // Append new item on v2 and read it back.
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::RingAppend as u16,
        0,
        7,
        &encode_ring_append_payload(ring_id, &[b"r3"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_ring_append_resp(&body).first_seq, 3);

    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::RingFetch as u16,
        0,
        8,
        &encode_ring_fetch_payload(ring_id, "reader-a", u64::MAX, 10, 0, 0),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let post_fetch2 = decode_ring_fetch_resp(&body);
    assert_eq!(post_fetch2.items.len(), 1);
    assert_eq!(post_fetch2.items[0].payload, b"r3");

    // Queue items written on v1 are delivered on v2 with zero loss.
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::QueueGet as u16,
        0,
        9,
        &encode_queue_get_payload(queue_id, "worker-1", 10, 0, 30_000, false),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let deliveries = decode_queue_get_resp(&body);
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0].payload, b"q0");
    assert_eq!(deliveries[1].payload, b"q1");

    let ids: Vec<u64> = deliveries.iter().map(|d| d.delivery_id).collect();
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::QueueAck as u16,
        0,
        10,
        &encode_queue_ids_payload(queue_id, &ids),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_u32_resp(&body), 2);

    // New queue item on v2 works cleanly.
    let (hdr, _) = sbx.call_raw(
        fd,
        Opcode::QueuePut as u16,
        0,
        11,
        &encode_queue_put_payload(queue_id, &[b"q2"]),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let (hdr, body) = sbx.call_raw(
        fd,
        Opcode::QueueGet as u16,
        0,
        12,
        &encode_queue_get_payload(queue_id, "worker-1", 10, 0, 30_000, true),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let d2 = decode_queue_get_resp(&body);
    assert_eq!(d2.len(), 1);
    assert_eq!(d2[0].payload, b"q2");

    sbx.close(fd);
    assert!(h2.shutdown_with_timeout(Duration::from_secs(2)));
}

#[test]
fn worker_relay_data_file_rapid_restarts_and_detach_for_clone() {
    let dir = TempDir::new("p27-rapid-restart");
    let sock_path = dir.0.join("worker-data.sock");

    let mut current_handle = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .start_unix(&sock_path)
        .unwrap();

    let sbx = RelaySandbox::new(&sock_path, JobId::new(0, 909), Some("ns-rapid"));
    let fd1 = sbx.open();
    let fd2 = sbx.open();
    assert_eq!(sbx.file.open_count(), 2);

    // Open Ring + Queue on fd1 (shared sandbox-wide so fd2 can use them too).
    let ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "ns-rapid", "r-rapid");
    let (hdr, body) = sbx.call_raw(
        fd1,
        Opcode::CreateOrOpenObject as u16,
        0,
        1,
        &encode_create_payload(&ring_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let ring_id = decode_create_resp(&body).object_id;

    let queue_req = CreateOrOpenReq::named(ObjectKind::Queue, "ns-rapid", "q-rapid");
    let (hdr, body) = sbx.call_raw(
        fd1,
        Opcode::CreateOrOpenObject as u16,
        0,
        2,
        &encode_create_payload(&queue_req),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let queue_id = decode_create_resp(&body).object_id;

    // Perform 5 rapid daemon restarts, exercising both open FDs across every restart.
    let mut stream_id = 10u64;
    for round in 0..5u64 {
        assert!(current_handle.shutdown_with_timeout(Duration::from_secs(2)));
        assert_eq!(current_handle.stats().active_sessions, 0);

        current_handle = WorkerDataDaemon::new(WorkerDataConfig::default())
            .unwrap()
            .start_unix(&sock_path)
            .unwrap();

        let msg = format!("round-{round}");
        stream_id += 1;
        let (hdr, _) = sbx.call_raw(
            fd1,
            Opcode::RingAppend as u16,
            0,
            stream_id,
            &encode_ring_append_payload(ring_id, &[msg.as_bytes()]),
        );
        assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

        // fd2 transparently reconnects + lazily resolves ring_id & reads what fd1 appended!
        stream_id += 1;
        let (hdr, body) = sbx.call_raw(
            fd2,
            Opcode::RingFetch as u16,
            0,
            stream_id,
            &encode_ring_fetch_payload(ring_id, "r-fd2", u64::MAX, 10, 0, 0),
        );
        assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
        let fetched = decode_ring_fetch_resp(&body);
        assert_eq!(fetched.items.len(), 1);
        assert_eq!(fetched.items[0].payload, msg.as_bytes());

        stream_id += 1;
        let (hdr, _) = sbx.call_raw(
            fd2,
            Opcode::QueuePut as u16,
            0,
            stream_id,
            &encode_queue_put_payload(queue_id, &[msg.as_bytes()]),
        );
        assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);

        stream_id += 1;
        let (hdr, body) = sbx.call_raw(
            fd1,
            Opcode::QueueGet as u16,
            0,
            stream_id,
            &encode_queue_get_payload(queue_id, "c-fd1", 10, 0, 30_000, true),
        );
        assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
        let deliveries = decode_queue_get_resp(&body);
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].payload, msg.as_bytes());

        assert_eq!(sbx.file.open_count(), 2);
    }

    // Clone hygiene: `detach_all_connections()` drops all inherited RingPairs permanently.
    let detached = sbx.file.detach_all_connections();
    assert_eq!(detached, 2);
    assert_eq!(sbx.file.open_count(), 0);

    for fd in [fd1, fd2] {
        let ev = sbx.vfs.poll_readiness(&sbx.thread, &sbx.fds, fd).unwrap();
        assert!(ev.contains(PollEvents::ERR | PollEvents::HUP | PollEvents::RDHUP));
        let mut buf = [0u8; 32];
        assert_eq!(
            sbx.vfs.read(&sbx.thread, &sbx.fds, fd, &mut buf),
            Err(ECONNRESET)
        );
        assert_eq!(sbx.vfs.read(&sbx.thread, &sbx.fds, fd, &mut buf), Ok(0));
        let ping_frame = encode_raw_frame(Opcode::Ping as u16, 0, 999, &encode_ping_payload(1));
        assert_eq!(
            sbx.vfs.write(&sbx.thread, &sbx.fds, fd, &ping_frame),
            Err(Errno::EPIPE)
        );
        sbx.close(fd);
    }

    // Opening a brand-new FD after detach works cleanly against the still-running daemon.
    let fd3 = sbx.open();
    assert_eq!(sbx.file.open_count(), 1);
    let (hdr, body) = sbx.call_raw(fd3, Opcode::Ping as u16, 0, 1000, &encode_ping_payload(77));
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_ping_resp(&body).0, 77);
    sbx.close(fd3);

    assert!(current_handle.shutdown_with_timeout(Duration::from_secs(2)));
}

#[test]
fn worker_relay_data_file_max_conns_enforced_across_daemon_outage_and_restart() {
    let _cap_guard = MAX_CONNS_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("p27-max-conns-outage");
    let sock_path = dir.0.join("worker-data.sock");

    let h1 = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .start_unix(&sock_path)
        .unwrap();

    let sbx = RelaySandbox::new(&sock_path, JobId::new(0, 950), Some("ns-cap"));

    // 1. Fill all MAX_CONNS slots; the (MAX_CONNS + 1)th open must fail with ENFILE.
    let mut fds: Vec<u32> = (0..MAX_CONNS).map(|_| sbx.open()).collect();
    assert_eq!(sbx.file.open_count(), MAX_CONNS);
    assert_eq!(sbx.try_open(), Err(Errno::ENFILE));

    // 2. Shut down v1 and force teardown of dead clients on two FDs during the outage.
    assert!(h1.shutdown_with_timeout(Duration::from_secs(2)));
    for (idx, &fd) in fds[..2].iter().enumerate() {
        let (hdr, _) = sbx.call_raw(
            fd,
            Opcode::Ping as u16,
            0,
            (idx as u64) + 1,
            &encode_ping_payload(idx as u64),
        );
        let status = hdr.validate(true).unwrap().status;
        assert!(
            status == StatusCode::InternalError || status == StatusCode::Timeout,
            "expected clean error frame during outage, got {status:?}"
        );
    }
    // Both dead RingPairs were dropped immediately, but their open FDs still hold their MAX_CONNS slots.
    assert_eq!(sbx.file.open_count(), MAX_CONNS - 2);

    // 3. Bring v2 up while fds[0..2] are in `needs_reconnect` state.
    //    Opening a new FD MUST still fail with ENFILE (no MAX_CONNS bypass!).
    let h2 = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .start_unix(&sock_path)
        .unwrap();
    assert_eq!(sbx.try_open(), Err(Errno::ENFILE));

    // 4. Reconnect fds[0] via Hello (verifying handle_hello reconnects and negotiates frame size)
    //    and fds[1] via Ping; live open_count returns to MAX_CONNS and never exceeds MAX_CONNS.
    let (hdr, body) = sbx.call_raw(
        fds[0],
        Opcode::Hello as u16,
        0,
        10,
        &encode_hello_payload(2, 2, "cap-test"),
    );
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    let hello = decode_hello_resp(&body);
    assert!(
        hello.max_frame_bytes > 0 && hello.max_frame_bytes < 16 * 1024 * 1024,
        "expected negotiated worker max_msg_len after reconnect, got {}",
        hello.max_frame_bytes
    );

    let (hdr, body) = sbx.call_raw(fds[1], Opcode::Ping as u16, 0, 11, &encode_ping_payload(42));
    assert_eq!(hdr.validate(true).unwrap().status, StatusCode::Ok);
    assert_eq!(decode_ping_resp(&body).0, 42);
    assert_eq!(sbx.file.open_count(), MAX_CONNS);
    assert_eq!(sbx.try_open(), Err(Errno::ENFILE));

    // 5. Closing an FD while it is in `needs_reconnect` state frees its reserved slot cleanly.
    assert!(h2.shutdown_with_timeout(Duration::from_secs(2)));
    let (hdr, _) = sbx.call_raw(fds[0], Opcode::Ping as u16, 0, 12, &encode_ping_payload(99));
    let status = hdr.validate(true).unwrap().status;
    assert!(status == StatusCode::InternalError || status == StatusCode::Timeout);
    assert_eq!(sbx.file.open_count(), MAX_CONNS - 1);

    let h3 = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .start_unix(&sock_path)
        .unwrap();
    assert_eq!(sbx.try_open(), Err(Errno::ENFILE));

    let closed_fd = fds.remove(0);
    sbx.close(closed_fd);
    let replacement = sbx.open();
    fds.push(replacement);
    assert_eq!(sbx.try_open(), Err(Errno::ENFILE));

    // 6. Detaching all connections releases every reserved slot cleanly (even before close).
    let _ = sbx.file.detach_all_connections();
    assert_eq!(sbx.file.open_count(), 0);
    let fresh_after_detach = sbx.open();
    assert_eq!(sbx.file.open_count(), 1);
    sbx.close(fresh_after_detach);

    for fd in fds {
        sbx.close(fd);
    }
    assert_eq!(sbx.file.open_count(), 0);
    assert!(h3.shutdown_with_timeout(Duration::from_secs(2)));
}
