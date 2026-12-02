#![forbid(unsafe_code)]

//! Phase 2.2 live integration tests for `rvisor-warden` data-plane wiring:
//!
//! 1. Namespace isolation (`--data-namespace` / `DataScope`) across concurrent sandboxes sharing
//!    one `rvisor-infra-data` server.
//! 2. Worker relay (`--data-worker-socket` / `WorkerRelayDataFile`) talking to a live
//!    `WorkerDataDaemon` over `rvisor-ring` shared memory (both VFS-level and real binary).
//! 3. `LeaseGuardian` expiry stop on a live `RunningSandbox` strictly before server TTL expiry.
//! 4. M3 Clone safety (`detach_for_clone` + `clone_for_new_sandbox` + `restore_data_session_for_clone`).
//! 5. M8 Blue-green handover (`DATA_SESSION_SNAPSHOT_EXTENT_LABEL` + `restore_data_session_handover`),
//!    preserving viable locks & Ring cursors while failing closed on expired leases.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::{DataServer, DataService, ListenEndpoint};
use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64, FpState as Arm64FpState};
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_fs::{FileContentHost, OpenFlags};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_sys::TaskExit;
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden::fs_mount::{SandboxFs, SandboxFsConfig, WardenDataFile, WeakMmHost};
use rvisor_warden::handover_transport::{
    DATA_SESSION_SNAPSHOT_EXTENT_LABEL, UnixSocketHandoverTransport, create_payload_fd,
    read_payload_fd, restore_data_session_handover,
};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{RunningSandbox, ensure_host_initialized, now_unix_ms};
use rvisor_warden::snapshot::restore_data_session_for_clone;
use rvisor_warden_control::LeaseFence as ControlLeaseFence;
use rvisor_warden_data::{
    DATA_FILE_PATH, DataSessionSnapshot, FencingToken, HeldLeaseRecord, LeaseGuardian, LeaseKind,
    LocalLeaseStatus, RestoreMode, SnapshotQueueClaim, SnapshotRingCursor,
};
use rvisor_warden_snapshot::{
    BlueHandoverCallbacks, CrashInjector, ExtentPayloadDescriptor, GreenHandoverCallbacks,
    HandoverEnvelope, HandoverError, HandoverMetadata, LeaseFence as SnapshotLeaseFence,
    run_blue_handover, run_green_handover,
};
use rvisor_worker_data::{WorkerDataConfig, WorkerDataDaemon};

const FRAME_HDR_LEN: usize = 24;
const FLAG_RESPONSE: u16 = 0x0001;
const STATUS_OK: u16 = 0;
const STATUS_UNAUTHORIZED: u16 = 12;

const OP_HELLO: u16 = 0x0001;
const OP_PING: u16 = 0x0002;
const OP_CREATE_OR_OPEN: u16 = 0x0006;
const OP_RING_APPEND: u16 = 0x0101;
const OP_RING_FETCH: u16 = 0x0102;
const OP_QUEUE_PUT: u16 = 0x0201;
const OP_QUEUE_GET: u16 = 0x0202;
const OP_QUEUE_ACK: u16 = 0x0203;
const OP_DICT_GET: u16 = 0x0301;
const OP_DICT_PUT: u16 = 0x0302;

const OBJECT_KIND_RING: u8 = 1;
const OBJECT_KIND_QUEUE: u8 = 2;
const OBJECT_KIND_DICT: u8 = 3;

const ECONNRESET: Errno = Errno(104);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ============================================================================
// Minimal portable MockPlatform (same pattern as warden_cli_and_control.rs)
// ============================================================================

struct DummySlot {
    kicked: Mutex<bool>,
    cv: Condvar,
}

impl DummySlot {
    fn new() -> Self {
        Self {
            kicked: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn wait_kicked(&self) {
        let mut guard = self.kicked.lock().unwrap();
        while !*guard {
            guard = self.cv.wait(guard).unwrap();
        }
        *guard = false;
    }

    fn kick(&self) {
        *self.kicked.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

struct BlockingMockPlatform {
    next_space: AtomicU64,
    vcpus: Mutex<HashMap<VcpuId, Arc<DummySlot>>>,
    entered: Arc<AtomicBool>,
}

impl BlockingMockPlatform {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_space: AtomicU64::new(1),
            vcpus: Mutex::new(HashMap::new()),
            entered: Arc::new(AtomicBool::new(false)),
        })
    }

    fn wait_entered(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !self.entered.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "mock vCPU never entered run()");
            thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Platform for BlockingMockPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: true,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: Arm64::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        Ok(SpaceId(self.next_space.fetch_add(1, Ordering::Relaxed)))
    }

    fn destroy_address_space(&self, _: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        self.vcpus
            .lock()
            .unwrap()
            .insert(cfg.id, Arc::new(DummySlot::new()));
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.vcpus.lock().unwrap().remove(&vcpu);
        Ok(())
    }

    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn unmap(&self, _: SpaceId, _: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }

    fn run(&self, vcpu: VcpuId, _: SpaceId, _: &mut PlatformRegs) -> Result<Exit, PlatformError> {
        self.entered.store(true, Ordering::Release);
        let slot = self.vcpus.lock().unwrap().get(&vcpu).cloned().unwrap();
        slot.wait_kicked();
        Ok(Exit::Kicked)
    }

    fn get_fp_state(&self, _: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let len = out.len().min(std::mem::size_of::<Arm64FpState>());
        out[..len].fill(0);
        Ok(())
    }

    fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        if let Some(slot) = self.vcpus.lock().unwrap().get(&vcpu) {
            slot.kick();
        }
        Ok(())
    }

    fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

fn build_minimal_arm64_elf(entry_vaddr: u64) -> Vec<u8> {
    let page_u64 = PAGE_SIZE as u64;
    let page_base = entry_vaddr & !(page_u64 - 1);
    let code_off = (entry_vaddr - page_base) as usize;
    let total_len = code_off + 16;
    let mut img = vec![0u8; total_len];

    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[4] = ELFCLASS64;
    e_ident[5] = ELFDATA2LSB;
    e_ident[6] = EV_CURRENT;

    let ehdr = Elf64Ehdr {
        e_ident,
        e_type: ET_EXEC,
        e_machine: EM_AARCH64,
        e_version: u32::from(EV_CURRENT),
        e_entry: entry_vaddr,
        e_phoff: ELF64_EHDR_SIZE as u64,
        e_shoff: 0,
        e_flags: 0,
        e_ehsize: ELF64_EHDR_SIZE as u16,
        e_phentsize: ELF64_PHDR_SIZE as u16,
        e_phnum: 1,
        e_shentsize: 0,
        e_shnum: 0,
        e_shstrndx: 0,
    };
    img[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());

    let phdr = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_X,
        p_offset: 0,
        p_vaddr: page_base,
        p_paddr: page_base,
        p_filesz: total_len as u64,
        p_memsz: total_len as u64,
        p_align: page_u64,
    };
    img[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());
    img
}

// ============================================================================
// RVDT v2 frame helpers for driving `/run/rvisor/data` directly through SandboxFs
// ============================================================================

struct TestSandboxHarness {
    _quiescence: Arc<QuiescenceDomain>,
    _pool: Arc<ExtentPool>,
    _tasks: Arc<TaskTables>,
    _mm: Arc<MmManager<BlockingMockPlatform>>,
    thread: RegisteredThread,
    fs: SandboxFs,
}

impl TestSandboxHarness {
    fn build(config: SandboxFsConfig) -> Self {
        let _ = ensure_host_initialized();
        let quiescence = QuiescenceDomain::new();
        let pool = Arc::new(ExtentPool::new());
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables"));
        let platform = BlockingMockPlatform::new();
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::clone(&pool),
                platform,
                MmConfig::default(),
            )
            .expect("MmManager"),
        );
        let thread = quiescence.register();
        let content_host: Arc<dyn FileContentHost> = Arc::new(WeakMmHost(Arc::downgrade(&mm)));
        let fs = SandboxFs::build(&thread, &tasks, content_host, config).expect("SandboxFs::build");
        Self {
            _quiescence: quiescence,
            _pool: pool,
            _tasks: tasks,
            _mm: mm,
            thread,
            fs,
        }
    }

    fn open_data_fd(&self) -> u32 {
        self.fs
            .vfs()
            .open(
                &self.thread,
                self.fs.fs_ctx(),
                self.fs.fd_table(),
                DATA_FILE_PATH,
                OpenFlags::RDWR,
                0,
            )
            .expect("open /run/rvisor/data")
    }

    fn write_all(&self, fd: u32, mut data: &[u8]) -> Result<(), Errno> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !data.is_empty() {
            match self
                .fs
                .vfs()
                .write(&self.thread, self.fs.fd_table(), fd, data)
            {
                Ok(n) => data = &data[n..],
                Err(Errno::EAGAIN) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out writing /run/rvisor/data"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn read_exact(&self, fd: u32, dst: &mut [u8]) -> Result<(), Errno> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut off = 0;
        while off < dst.len() {
            match self
                .fs
                .vfs()
                .read(&self.thread, self.fs.fd_table(), fd, &mut dst[off..])
            {
                Ok(0) => return Err(Errno::EIO),
                Ok(n) => off += n,
                Err(Errno::EAGAIN) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out reading /run/rvisor/data"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn rpc(&self, fd: u32, opcode: u16, stream_id: u64, payload: &[u8]) -> (u16, Vec<u8>) {
        let frame = encode_rvdt_request(opcode, stream_id, payload);
        self.write_all(fd, &frame).expect("write RVDT request");
        let mut hdr = [0u8; FRAME_HDR_LEN];
        self.read_exact(fd, &mut hdr).expect("read RVDT header");
        assert_eq!(&hdr[0..4], b"RVDT");
        let flags = u16::from_le_bytes([hdr[6], hdr[7]]);
        assert_ne!(flags & FLAG_RESPONSE, 0, "expected FLAG_RESPONSE");
        let resp_op = u16::from_le_bytes([hdr[8], hdr[9]]);
        assert_eq!(resp_op, opcode);
        let status = u16::from_le_bytes([hdr[10], hdr[11]]);
        let resp_sid = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
        assert_eq!(resp_sid, stream_id);
        let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len];
        if len > 0 {
            self.read_exact(fd, &mut body).expect("read RVDT body");
        }
        (status, body)
    }
}

fn encode_rvdt_request(opcode: u16, stream_id: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HDR_LEN + payload.len());
    out.extend_from_slice(b"RVDT");
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&stream_id.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn put_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn encode_create_or_open(kind: u8, ns: &str, name: &str, capacity: u64) -> Vec<u8> {
    let mut p = Vec::new();
    p.push(kind);
    put_bytes(&mut p, ns.as_bytes());
    put_bytes(&mut p, name.as_bytes());
    p.extend_from_slice(&0u64.to_le_bytes()); // session_id
    p.push(0); // Regional consistency
    p.push(0); // durable_default = false
    p.extend_from_slice(&capacity.to_le_bytes());
    p.extend_from_slice(&0u64.to_le_bytes()); // max_bytes
    p.extend_from_slice(&0u64.to_le_bytes()); // ttl_ms
    p.extend_from_slice(&0u32.to_le_bytes()); // obj_flags
    p.push(0); // min_val = None
    p.push(0); // max_val = None
    put_bytes(&mut p, b""); // home_region
    p
}

fn encode_dict_put(object_id: u64, key: &[u8], val: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&object_id.to_le_bytes());
    p.extend_from_slice(&1u32.to_le_bytes()); // 1 item
    put_bytes(&mut p, key);
    put_bytes(&mut p, val);
    p
}

fn encode_dict_get(object_id: u64, key: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&object_id.to_le_bytes());
    p.extend_from_slice(&1u32.to_le_bytes());
    put_bytes(&mut p, key);
    p
}

// ============================================================================
// Test 1: Namespace isolation (`--data-namespace` / `DataScope`)
// ============================================================================

#[test]
fn namespace_isolation_between_concurrent_sandboxes() {
    let tmp = TempDir::new("rvisor-p22-ns-iso");
    let sock = tmp.0.join("data.sock");
    let server = DataServer::bind(
        ListenEndpoint::Unix(sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind DataServer")
    .spawn();

    let sb_a = TestSandboxHarness::build(SandboxFsConfig {
        data_socket: Some(sock.clone()),
        data_namespace: Some("ns-a".into()),
        ..SandboxFsConfig::for_job(JobId::new(1, 10))
    });
    let sb_b = TestSandboxHarness::build(SandboxFsConfig {
        data_socket: Some(sock),
        data_namespace: Some("ns-b".into()),
        ..SandboxFsConfig::for_job(JobId::new(1, 11))
    });

    assert!(matches!(
        sb_a.fs.data_file(),
        Some(WardenDataFile::Direct(_))
    ));
    assert!(matches!(
        sb_b.fs.data_file(),
        Some(WardenDataFile::Direct(_))
    ));

    let fd_a = sb_a.open_data_fd();
    let fd_b = sb_b.open_data_fd();

    // Sandbox A creates a dict in "ns-a" and writes a secret value.
    let (st, body) = sb_a.rpc(
        fd_a,
        OP_CREATE_OR_OPEN,
        1,
        &encode_create_or_open(OBJECT_KIND_DICT, "ns-a", "shared-name", 0),
    );
    assert_eq!(st, STATUS_OK);
    let obj_a = u64::from_le_bytes(body[0..8].try_into().unwrap());

    let (st, _) = sb_a.rpc(
        fd_a,
        OP_DICT_PUT,
        2,
        &encode_dict_put(obj_a, b"k", b"secret-a"),
    );
    assert_eq!(st, STATUS_OK);

    // Sandbox B attempts to open in "ns-a" -> locally rejected with Unauthorized.
    let (st, _) = sb_b.rpc(
        fd_b,
        OP_CREATE_OR_OPEN,
        1,
        &encode_create_or_open(OBJECT_KIND_DICT, "ns-a", "shared-name", 0),
    );
    assert_eq!(
        st, STATUS_UNAUTHORIZED,
        "sandbox B must not open objects in ns-a"
    );

    // Sandbox B attempts to read or mutate Sandbox A's object_id directly -> Unauthorized.
    let (st, _) = sb_b.rpc(fd_b, OP_DICT_GET, 2, &encode_dict_get(obj_a, b"k"));
    assert_eq!(
        st, STATUS_UNAUTHORIZED,
        "sandbox B must not read sandbox A's object_id"
    );
    let (st, _) = sb_b.rpc(
        fd_b,
        OP_DICT_PUT,
        3,
        &encode_dict_put(obj_a, b"k", b"tampered"),
    );
    assert_eq!(
        st, STATUS_UNAUTHORIZED,
        "sandbox B must not mutate sandbox A's object_id"
    );

    // Sandbox B creates its own dict with the same name in "ns-b" and writes "value-b".
    let (st, body) = sb_b.rpc(
        fd_b,
        OP_CREATE_OR_OPEN,
        4,
        &encode_create_or_open(OBJECT_KIND_DICT, "ns-b", "shared-name", 0),
    );
    assert_eq!(st, STATUS_OK);
    let obj_b = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert_ne!(obj_a, obj_b);

    let (st, _) = sb_b.rpc(
        fd_b,
        OP_DICT_PUT,
        5,
        &encode_dict_put(obj_b, b"k", b"value-b"),
    );
    assert_eq!(st, STATUS_OK);

    // Sandbox A's value is completely untouched.
    let (st, body) = sb_a.rpc(fd_a, OP_DICT_GET, 3, &encode_dict_get(obj_a, b"k"));
    assert_eq!(st, STATUS_OK);
    assert!(
        body.windows(b"secret-a".len()).any(|w| w == b"secret-a"),
        "sandbox A must still read its own value"
    );
    assert!(
        !body.windows(b"value-b".len()).any(|w| w == b"value-b"),
        "sandbox A must never see sandbox B's value"
    );

    drop(sb_a);
    drop(sb_b);
    server.shutdown();
}

// ============================================================================
// Test 2: Worker relay (`--data-worker-socket` / `WorkerRelayDataFile`)
// ============================================================================

#[test]
fn worker_relay_serves_ring_and_queue_with_namespace_pinning() {
    let tmp = TempDir::new("rvisor-p22-worker-relay");
    let sock = tmp.0.join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("create WorkerDataDaemon")
        .start_unix(&sock)
        .expect("start WorkerDataDaemon");

    let sb = TestSandboxHarness::build(SandboxFsConfig {
        data_worker_socket: Some(sock),
        data_namespace: Some("relay-ns".into()),
        ..SandboxFsConfig::for_job(JobId::new(2, 42))
    });
    assert!(matches!(
        sb.fs.data_file(),
        Some(WardenDataFile::WorkerRelay(_))
    ));

    let fd = sb.open_data_fd();

    // Hello + Ping
    let mut hello = Vec::new();
    hello.extend_from_slice(&2u16.to_le_bytes());
    hello.extend_from_slice(&2u16.to_le_bytes());
    put_bytes(&mut hello, b"p22-test");
    let (st, _) = sb.rpc(fd, OP_HELLO, 1, &hello);
    assert_eq!(st, STATUS_OK);

    let (st, ping_body) = sb.rpc(fd, OP_PING, 2, &0xCAFE_BABEu64.to_le_bytes());
    assert_eq!(st, STATUS_OK);
    assert_eq!(
        u64::from_le_bytes(ping_body[0..8].try_into().unwrap()),
        0xCAFE_BABE
    );

    // Wrong namespace rejected.
    let (st, _) = sb.rpc(
        fd,
        OP_CREATE_OR_OPEN,
        3,
        &encode_create_or_open(OBJECT_KIND_RING, "wrong-ns", "r1", 64),
    );
    assert_eq!(st, STATUS_UNAUTHORIZED);

    // Ring create, append, fetch.
    let (st, body) = sb.rpc(
        fd,
        OP_CREATE_OR_OPEN,
        4,
        &encode_create_or_open(OBJECT_KIND_RING, "relay-ns", "r1", 64),
    );
    assert_eq!(st, STATUS_OK);
    let ring_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    let mut append = Vec::new();
    append.extend_from_slice(&ring_id.to_le_bytes());
    append.extend_from_slice(&1u32.to_le_bytes());
    put_bytes(&mut append, b"hello-ring-shm");
    let (st, _) = sb.rpc(fd, OP_RING_APPEND, 5, &append);
    assert_eq!(st, STATUS_OK);

    let mut fetch = Vec::new();
    fetch.extend_from_slice(&ring_id.to_le_bytes());
    put_bytes(&mut fetch, b"reader-1");
    fetch.extend_from_slice(&0u64.to_le_bytes()); // from_seq = 0
    fetch.extend_from_slice(&8u32.to_le_bytes()); // max_items
    fetch.extend_from_slice(&4096u32.to_le_bytes()); // max_bytes
    fetch.extend_from_slice(&0u32.to_le_bytes()); // wait_ms
    let (st, fetch_body) = sb.rpc(fd, OP_RING_FETCH, 6, &fetch);
    assert_eq!(st, STATUS_OK);
    assert!(
        fetch_body
            .windows(b"hello-ring-shm".len())
            .any(|w| w == b"hello-ring-shm"),
        "expected RingFetch to return appended payload"
    );

    // Queue create, put, get, ack.
    let (st, body) = sb.rpc(
        fd,
        OP_CREATE_OR_OPEN,
        7,
        &encode_create_or_open(OBJECT_KIND_QUEUE, "relay-ns", "q1", 64),
    );
    assert_eq!(st, STATUS_OK);
    let queue_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    let mut put = Vec::new();
    put.extend_from_slice(&queue_id.to_le_bytes());
    put.extend_from_slice(&0u64.to_le_bytes()); // max_wait_ms
    put.extend_from_slice(&1u32.to_le_bytes());
    put_bytes(&mut put, b"job-payload-1");
    let (st, _) = sb.rpc(fd, OP_QUEUE_PUT, 8, &put);
    assert_eq!(st, STATUS_OK);

    let mut get = Vec::new();
    get.extend_from_slice(&queue_id.to_le_bytes());
    put_bytes(&mut get, b"worker-1");
    get.extend_from_slice(&4u32.to_le_bytes()); // max_items
    get.extend_from_slice(&0u32.to_le_bytes()); // wait_ms
    get.extend_from_slice(&5_000u64.to_le_bytes()); // visibility_timeout_ms
    get.push(0); // auto_ack = false
    let (st, get_body) = sb.rpc(fd, OP_QUEUE_GET, 9, &get);
    assert_eq!(st, STATUS_OK);
    assert!(
        get_body
            .windows(b"job-payload-1".len())
            .any(|w| w == b"job-payload-1"),
        "expected QueueGet to return enqueued payload"
    );
    let delivery_id = u64::from_le_bytes(get_body[4..12].try_into().unwrap());

    let mut ack = Vec::new();
    ack.extend_from_slice(&queue_id.to_le_bytes());
    ack.extend_from_slice(&1u32.to_le_bytes());
    ack.extend_from_slice(&delivery_id.to_le_bytes());
    let (st, _) = sb.rpc(fd, OP_QUEUE_ACK, 10, &ack);
    assert_eq!(st, STATUS_OK);

    drop(sb);
    daemon.shutdown();
}

// ============================================================================
// Test 3: `LeaseGuardian` expiry stop on a live `RunningSandbox`
// ============================================================================

#[test]
fn lease_guardian_stops_running_sandbox_strictly_before_server_ttl() {
    let platform = BlockingMockPlatform::new();
    let boot = ResolvedColdBoot {
        elf_bytes: build_minimal_arm64_elf(0x40_0100),
        execfn: b"/bin/lease_holder".to_vec(),
        argv: vec![b"/bin/lease_holder".to_vec()],
        envp: vec![],
        rootfs: None,
        tty: false,
    };

    let mut sandbox = RunningSandbox::launch_with_platform(Arc::clone(&platform), boot)
        .expect("launch RunningSandbox");
    platform.wait_entered(Duration::from_secs(5));

    let guardian = Arc::new(LeaseGuardian::new());
    sandbox
        .attach_lease_guardian_with_poll(Arc::clone(&guardian), Duration::from_millis(5))
        .expect("attach LeaseGuardian");

    // Verify effective_lease_fence_deadline composes placement LeaseFence + LeaseGuardian.
    let now = Instant::now();
    let long_placement_fence = ControlLeaseFence::from_instant_and_ms(now, 60_000);
    let server_ttl_deadline = now + Duration::from_millis(220);
    let safety_margin = Duration::from_millis(90);

    guardian
        .register_lease(HeldLeaseRecord::new(
            77,
            "critical-resource",
            LeaseKind::Lock,
            FencingToken(5),
            server_ttl_deadline,
            now_unix_ms() + 220,
            safety_margin,
        ))
        .expect("register short-TTL lease");

    let effective = sandbox
        .effective_lease_fence_deadline(Some(long_placement_fence))
        .expect("effective deadline");
    assert!(
        effective < long_placement_fence.deadline().expect("placement deadline"),
        "effective fence deadline must clamp to earlier LeaseGuardian safe stop deadline"
    );

    // Do NOT renew the lease: watchdog must stop the sandbox strictly before server_ttl_deadline.
    let comp = sandbox
        .recv_completion_timeout(Duration::from_secs(5))
        .expect("sandbox must stop on LeaseGuardian deadline breach");
    let stopped_at = Instant::now();

    assert!(
        matches!(comp.result, Ok(TaskExit::Signaled { signo: SIGKILL, .. })),
        "expected SIGKILL from LeaseGuardian expiry stop, got {:?}",
        comp.result
    );
    assert_eq!(comp.live_frames_after_teardown, 0);
    assert!(guardian.is_frozen(), "guardian freeze latch must trip");

    let breaches = sandbox.lease_breaches();
    assert_eq!(
        breaches.len(),
        1,
        "expected exactly 1 recorded breach event"
    );
    assert_eq!(breaches[0].object_id, 77);
    assert_eq!(breaches[0].resource, "critical-resource");
    assert_eq!(breaches[0].fencing_token, FencingToken(5));
    assert!(
        breaches[0].detected_at < server_ttl_deadline,
        "breach must be detected strictly before server TTL expiry: detected_at={:?} server_ttl={:?}",
        breaches[0].detected_at,
        server_ttl_deadline
    );
    assert!(
        stopped_at < server_ttl_deadline + Duration::from_millis(200),
        "sandbox teardown should finish promptly after breach"
    );
}

// ============================================================================
// Test 4: M3 Clone safety (`detach_for_clone` + `restore_data_session_for_clone`)
// ============================================================================

#[test]
fn m3_clone_detaches_parent_connections_and_strips_leases_and_claims() {
    let tmp = TempDir::new("rvisor-p22-m3-clone");
    let sock = tmp.0.join("data.sock");
    let server = DataServer::bind(
        ListenEndpoint::Unix(sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind DataServer")
    .spawn();

    let parent_guardian = Arc::new(LeaseGuardian::new());
    let now = Instant::now();
    parent_guardian
        .register_lease(HeldLeaseRecord::new(
            500,
            "parent-exclusive-lock",
            LeaseKind::Lock,
            FencingToken(11),
            now + Duration::from_secs(30),
            now_unix_ms() + 30_000,
            Duration::from_secs(1),
        ))
        .expect("register parent lease");

    let parent = TestSandboxHarness::build(SandboxFsConfig {
        data_socket: Some(sock),
        data_namespace: Some("clone-ns".into()),
        data_lease_guardian: Some(Arc::clone(&parent_guardian)),
        ..SandboxFsConfig::for_job(JobId::new(3, 1))
    });

    let parent_fd = parent.open_data_fd();
    let (st, body) = parent.rpc(
        parent_fd,
        OP_CREATE_OR_OPEN,
        1,
        &encode_create_or_open(OBJECT_KIND_DICT, "clone-ns", "d1", 0),
    );
    assert_eq!(st, STATUS_OK);
    let parent_dict_id = u64::from_le_bytes(body[0..8].try_into().unwrap());

    let parent_data = parent.fs.data_file().expect("parent data file");
    assert_eq!(parent_data.open_count(), 1);
    assert_eq!(parent_data.as_direct().unwrap().scope_grant_counts().0, 1);

    // Capture parent's DataSessionSnapshot (Ring cursor + held Lock + in-flight Queue claim).
    let snap = DataSessionSnapshot::capture(
        JobId::new(3, 1),
        vec![SnapshotRingCursor {
            ring_name: "events".into(),
            reader_id: 7,
            cursor: 42,
        }],
        &parent_guardian,
        vec![SnapshotQueueClaim {
            queue_name: "jobs".into(),
            delivery_id: 999,
            seq: 12,
        }],
    );
    let encoded = snap.encode().expect("encode DataSessionSnapshot");
    let decoded = DataSessionSnapshot::decode(&encoded).expect("decode DataSessionSnapshot");

    // Apply M3 clone hygiene.
    let clone_guardian = LeaseGuardian::new();
    let hygiene = restore_data_session_for_clone(
        parent.fs.data_file(),
        &decoded,
        JobId::new(3, 2),
        &clone_guardian,
    );

    assert_eq!(hygiene.detached_parent_connections, 1);
    assert_eq!(parent_data.open_count(), 0);
    assert_eq!(
        parent_data.as_direct().unwrap().scope_grant_counts(),
        (0, 0)
    );

    // Pre-clone parent FD must fail closed on write (EPIPE) and read (ECONNRESET).
    assert_eq!(
        parent
            .fs
            .vfs()
            .write(&parent.thread, parent.fs.fd_table(), parent_fd, b"RVDT"),
        Err(Errno::EPIPE)
    );
    let mut rx = [0u8; 16];
    assert_eq!(
        parent
            .fs
            .vfs()
            .read(&parent.thread, parent.fs.fd_table(), parent_fd, &mut rx),
        Err(ECONNRESET)
    );

    // Clone's LeaseGuardian & RestoredDataSession must strip 100% of leases and queue claims,
    // while preserving read-only Ring cursor positions.
    assert_eq!(clone_guardian.active_lease_count(), 0);
    assert_eq!(
        clone_guardian.check_local(500, "parent-exclusive-lock"),
        LocalLeaseStatus::NotHeld
    );
    assert_eq!(hygiene.restored_session.mode, RestoreMode::Clone);
    assert_eq!(hygiene.restored_session.job_id, JobId::new(3, 2));
    assert!(
        hygiene
            .restored_session
            .leases_requiring_verification
            .is_empty()
    );
    assert!(hygiene.restored_session.in_flight_claims.is_empty());
    assert_eq!(
        hygiene.restored_session.ring_cursors,
        vec![SnapshotRingCursor {
            ring_name: "events".into(),
            reader_id: 7,
            cursor: 42,
        }]
    );

    // Clone gets a fresh WardenDataFile with zero inherited object grants, still pinned to "clone-ns".
    let clone_harness = TestSandboxHarness::build(SandboxFsConfig::for_job(JobId::new(3, 2)));
    let clone_data = parent_data
        .clone_for_new_sandbox(clone_harness.fs.vfs(), JobId::new(3, 2), None, None)
        .expect("clone_for_new_sandbox");
    assert_eq!(clone_data.open_count(), 0);
    assert_eq!(clone_data.as_direct().unwrap().scope_grant_counts(), (0, 0));
    assert!(clone_data.guardian().is_none());

    // Re-opening on parent after detach works cleanly, but old object_id is no longer granted.
    let fresh_fd = parent.open_data_fd();
    let (st, _) = parent.rpc(
        fresh_fd,
        OP_DICT_GET,
        2,
        &encode_dict_get(parent_dict_id, b"k"),
    );
    assert_eq!(
        st, STATUS_UNAUTHORIZED,
        "pre-clone object_id grant must not survive detach_for_clone"
    );

    drop(clone_data);
    drop(clone_harness);
    drop(parent);
    server.shutdown();
}

// ============================================================================
// Test 5: M8 Blue-green handover (`restore_data_session_handover`)
// ============================================================================

struct DataHandoverBlue {
    snapshot: DataSessionSnapshot,
    rolled_back: bool,
    exited: bool,
}

impl BlueHandoverCallbacks<std::os::fd::OwnedFd> for DataHandoverBlue {
    fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<std::os::fd::OwnedFd>), HandoverError> {
        let bytes = self
            .snapshot
            .encode()
            .map_err(|e| HandoverError::Callback(e.to_string()))?;
        let fd = create_payload_fd(&bytes)?;
        let extents = vec![ExtentPayloadDescriptor {
            object_id: 0,
            label: DATA_SESSION_SNAPSHOT_EXTENT_LABEL.into(),
            byte_len: bytes.len() as u64,
            fd_index: 0,
            sha256: None,
        }];
        let envelope = HandoverEnvelope {
            metadata: HandoverMetadata {
                build_id: 1,
                min_compatible_build: 1,
                schema_epoch: 1,
                job_id: JobId::new(8, 1),
                placement_epoch: PlacementEpoch(1),
                handover_id: 42,
            },
            tables: Vec::new(),
            extents,
            external_fds: Vec::new(),
            manifest_id: None,
            inline_payload: Vec::new(),
            expected_fd_count: 1,
        };
        Ok((envelope, vec![fd]))
    }

    fn thaw_on_rollback(&mut self) {
        self.rolled_back = true;
    }

    fn exit_after_commit(&mut self) {
        self.exited = true;
    }
}

struct DataHandoverGreen {
    guardian: Arc<LeaseGuardian>,
    now_wall_ms: u64,
    restored: Option<rvisor_warden_data::HandoverRestoreResult>,
    resumed: bool,
}

impl GreenHandoverCallbacks<std::os::fd::OwnedFd> for DataHandoverGreen {
    fn load_and_upgrade(
        &mut self,
        envelope: &HandoverEnvelope,
        fds: Vec<std::os::fd::OwnedFd>,
    ) -> Result<(), HandoverError> {
        let mut payloads = Vec::with_capacity(envelope.extents.len());
        for desc in &envelope.extents {
            let fd = fds
                .get(desc.fd_index as usize)
                .ok_or_else(|| HandoverError::InvalidEnvelope("missing extent fd".into()))?;
            let bytes = read_payload_fd(fd, &desc.label, desc.byte_len as usize)?;
            payloads.push((desc.clone(), bytes));
        }
        let res = restore_data_session_handover(
            &payloads,
            &self.guardian,
            Instant::now(),
            self.now_wall_ms,
        )?;
        if let Some(ref r) = res
            && !r.expired_leases.is_empty()
        {
            self.restored = res;
            return Err(HandoverError::Callback(
                "held lease expired during handover".into(),
            ));
        }
        self.restored = res;
        Ok(())
    }

    fn resume_guest(&mut self) -> Result<(), HandoverError> {
        self.resumed = true;
        Ok(())
    }

    fn abort_staged(&mut self) {
        self.resumed = false;
    }
}

#[test]
fn m8_blue_green_handover_preserves_viable_leases_and_fails_closed_on_expired() {
    let base_wall_ms = now_unix_ms();

    // Part A: Viable lock + Ring cursor + Queue claim survive handover intact.
    {
        let blue_guardian = LeaseGuardian::new();
        let now = Instant::now();
        blue_guardian
            .register_lease(HeldLeaseRecord::new(
                901,
                "live-lock",
                LeaseKind::Lock,
                FencingToken(33),
                now + Duration::from_secs(30),
                base_wall_ms + 30_000,
                Duration::from_secs(1),
            ))
            .expect("register blue lease");

        let snap = DataSessionSnapshot::capture(
            JobId::new(8, 1),
            vec![SnapshotRingCursor {
                ring_name: "stream-a".into(),
                reader_id: 2,
                cursor: 77,
            }],
            &blue_guardian,
            vec![SnapshotQueueClaim {
                queue_name: "work".into(),
                delivery_id: 55,
                seq: 3,
            }],
        );

        let (mut blue_tx, mut green_tx) = UnixSocketHandoverTransport::pair().expect("pair");
        let green_guardian = Arc::new(LeaseGuardian::new());
        let green_guardian_bg = Arc::clone(&green_guardian);

        let green_handle = thread::spawn(move || {
            let mut fence = SnapshotLeaseFence::new(PlacementEpoch(1));
            let injector = CrashInjector::none();
            let mut cb = DataHandoverGreen {
                guardian: green_guardian_bg,
                now_wall_ms: base_wall_ms + 50,
                restored: None,
                resumed: false,
            };
            let outcome = run_green_handover(&mut green_tx, 1, &mut fence, &injector, &mut cb);
            (outcome, cb)
        });

        let mut blue_fence = SnapshotLeaseFence::new(PlacementEpoch(1));
        let injector = CrashInjector::none();
        let mut blue_cb = DataHandoverBlue {
            snapshot: snap,
            rolled_back: false,
            exited: false,
        };
        let blue_out = run_blue_handover(&mut blue_tx, &mut blue_fence, &injector, &mut blue_cb);
        let (green_out, green_cb) = green_handle.join().expect("join green");

        assert!(blue_out.commit_sent && blue_cb.exited && !blue_cb.rolled_back);
        assert!(green_out.resumed && green_cb.resumed);

        let restored = green_cb
            .restored
            .expect("Green must decode DataSessionSnapshot");
        assert!(restored.expired_leases.is_empty());
        assert!(!green_guardian.is_frozen());
        assert_eq!(restored.session.ring_cursors.len(), 1);
        assert_eq!(restored.session.ring_cursors[0].cursor, 77);
        assert_eq!(restored.session.in_flight_claims.len(), 1);
        assert_eq!(
            green_guardian.check_local(901, "live-lock"),
            LocalLeaseStatus::NeedsVerification {
                fencing_token: FencingToken(33),
            }
        );

        // Once Green re-verifies with the data server, lock becomes locally Valid.
        green_guardian
            .mark_verified(
                901,
                "live-lock",
                FencingToken(33),
                Instant::now() + Duration::from_secs(29),
                base_wall_ms + 29_050,
            )
            .expect("mark_verified");
        assert!(green_guardian.check_local(901, "live-lock").is_valid());
    }

    // Part B: Lease expired during handover -> Green fails closed before Ready, Blue rolls back.
    {
        let blue_guardian = LeaseGuardian::new();
        let now = Instant::now();
        blue_guardian
            .register_lease(HeldLeaseRecord::new(
                902,
                "expiring-lock",
                LeaseKind::Lock,
                FencingToken(44),
                now + Duration::from_secs(5),
                base_wall_ms + 5_000,
                Duration::from_secs(1),
            ))
            .expect("register expiring lease");

        let snap = DataSessionSnapshot::capture(JobId::new(8, 2), vec![], &blue_guardian, vec![]);

        let (mut blue_tx, mut green_tx) = UnixSocketHandoverTransport::pair().expect("pair");
        let green_guardian = Arc::new(LeaseGuardian::new());
        let green_guardian_bg = Arc::clone(&green_guardian);

        // Green's wall clock is inside the safety margin (base + 4_500 + 1_000 >= base + 5_000).
        let green_handle = thread::spawn(move || {
            let mut fence = SnapshotLeaseFence::new(PlacementEpoch(1));
            let injector = CrashInjector::none();
            let mut cb = DataHandoverGreen {
                guardian: green_guardian_bg,
                now_wall_ms: base_wall_ms + 4_500,
                restored: None,
                resumed: false,
            };
            let outcome = run_green_handover(&mut green_tx, 1, &mut fence, &injector, &mut cb);
            (outcome, cb)
        });

        let mut blue_fence = SnapshotLeaseFence::new(PlacementEpoch(1));
        let injector = CrashInjector::none();
        let mut blue_cb = DataHandoverBlue {
            snapshot: snap,
            rolled_back: false,
            exited: false,
        };
        let blue_out = run_blue_handover(&mut blue_tx, &mut blue_fence, &injector, &mut blue_cb);
        let (green_out, green_cb) = green_handle.join().expect("join green");

        assert!(
            !blue_out.commit_sent && blue_out.guest_owned_by_blue,
            "Blue must not commit when Green rejects expired lease"
        );
        assert!(
            !green_out.resumed && !green_cb.resumed,
            "Green must fail closed and never resume with an expired lease"
        );
        assert!(green_guardian.is_frozen());
        assert_eq!(
            green_guardian.active_lease_count(),
            0,
            "expired lease must never be resurrected"
        );
        let restored = green_cb.restored.expect("expired restore details");
        assert_eq!(restored.expired_leases.len(), 1);
        assert_eq!(restored.breach_events.len(), 1);
    }
}
