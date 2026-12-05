#![forbid(unsafe_code)]

//! Black-box CLI/control-socket tests and portable end-to-end lifecycle tests for
//! `rvisor-warden` (Package R8).
//!
//! Runs on ALL Linux/Unix architectures (`x86_64` AND `aarch64`) without `#[ignore]`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobId, BlobStore, BlobTag, ColdBootSpec, HashAlgorithm, LocalDirStore,
};
use rvisor_image::{ImageConfig, IngestOptions, ingest_single_binary};
use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
};
use rvisor_kernel_abi::signal::{SIGKILL, SIGSEGV, SIGTERM};
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, Arm64, FpState as Arm64FpState, Regs as Arm64Regs, syscall as arm64_sys,
};
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    RegionId, SignalInfo, SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_protocol::{
    Attempt, ExitReason, FrameHeader, JobId, PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION,
    RuntimeControlMessage, RuntimeStartColdBoot, RuntimeStatus, RuntimeTerminate,
};
use rvisor_warden::cli::{ControlSocketArgs, DirectRunArgs};
use rvisor_warden::control::run_control_socket_with_launcher;
use rvisor_warden::direct::run_direct_with_launcher;
use rvisor_warden::image::resolve_cold_boot_from_store;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};
use rvisor_warden_control::{ExitJournal, error_codes};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-warden");
        Self(Some(child))
    }

    fn wait_timeout(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(child) = self.0.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                let _ = self.0.take();
                return Some(status);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn connect_with_retry(sock: &Path, timeout: Duration) -> UnixStream {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(sock) {
            Ok(s) => {
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                return s;
            }
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
            Err(e) => panic!(
                "rvisor-warden did not bind control socket {} within {:?}: {e}",
                sock.display(),
                timeout
            ),
        }
    }
}

fn read_warden_frame(stream: &mut UnixStream) -> (FrameHeader, RuntimeControlMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
    }
    RuntimeControlMessage::decode_frame(&full).expect("decode warden frame")
}

/// Build a valid minimal static arm64 ELF64 binary with one RX `PT_LOAD` page.
fn build_minimal_arm64_elf(entry_vaddr: u64) -> Vec<u8> {
    let page_u64 = PAGE_SIZE as u64;
    let page_base = entry_vaddr & !(page_u64 - 1);
    let code_off = (entry_vaddr - page_base) as usize;
    assert!(code_off >= ELF64_EHDR_SIZE + ELF64_PHDR_SIZE);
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
// Portable scripted arm64 Platform for in-process lifecycle tests on all archs
// ============================================================================

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn platform_to_arm64(regs: &PlatformRegs) -> Arm64Regs {
    *regs
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn arm64_to_platform(dst: &mut PlatformRegs, src: &Arm64Regs) {
    *dst = *src;
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn platform_to_arm64(regs: &PlatformRegs) -> Arm64Regs {
    let mut out = Arm64Regs::default();
    out.pt.x[0] = regs.rdi;
    out.pt.x[1] = regs.rsi;
    out.pt.x[2] = regs.rdx;
    out.pt.x[3] = regs.r10;
    out.pt.x[4] = regs.r8;
    out.pt.x[5] = regs.r9;
    out.pt.x[8] = regs.orig_rax;
    out.pt.x[29] = regs.rbp;
    out.pt.x[30] = regs.r15;
    out.pt.pc = regs.rip;
    out.pt.sp = regs.rsp;
    out.pt.pstate = regs.eflags;
    out.tpidr_el0 = regs.fs_base;
    out.orig_x0 = regs.gs_base;
    out
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn arm64_to_platform(dst: &mut PlatformRegs, src: &Arm64Regs) {
    dst.rdi = src.pt.x[0];
    dst.rsi = src.pt.x[1];
    dst.rdx = src.pt.x[2];
    dst.r10 = src.pt.x[3];
    dst.r8 = src.pt.x[4];
    dst.r9 = src.pt.x[5];
    dst.rax = src.pt.x[0];
    dst.orig_rax = src.pt.x[8];
    dst.rbp = src.pt.x[29];
    dst.r15 = src.pt.x[30];
    dst.rip = src.pt.pc;
    dst.rsp = src.pt.sp;
    dst.eflags = src.pt.pstate;
    dst.fs_base = src.tpidr_el0;
    dst.gs_base = src.orig_x0;
}

type ScriptStep = Box<dyn FnMut(&mut Arm64Regs, &KickSlot) -> Exit + Send>;

struct KickSlot {
    kicked: Mutex<bool>,
    cv: Condvar,
}

impl KickSlot {
    fn new() -> Self {
        Self {
            kicked: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn latch(&self) {
        let mut g = self.kicked.lock().unwrap_or_else(|e| e.into_inner());
        *g = true;
        self.cv.notify_all();
    }

    fn take(&self) -> bool {
        let mut g = self.kicked.lock().unwrap_or_else(|e| e.into_inner());
        let was = *g;
        *g = false;
        was
    }

    fn wait_kicked(&self) {
        let mut g = self.kicked.lock().unwrap_or_else(|e| e.into_inner());
        while !*g {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        *g = false;
    }
}

#[derive(Copy, Clone)]
struct MappedPage {
    _region: RegionId,
    _offset: u64,
    prot: Prot,
}

type PageTable = BTreeMap<u64, MappedPage>;

struct MockPlatform {
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, PageTable>>,
    vcpus: RwLock<HashMap<VcpuId, Arc<Mutex<[u8; Arm64FpState::SIZE]>>>>,
    kicks: RwLock<HashMap<VcpuId, Arc<KickSlot>>>,
    steps: Mutex<VecDeque<ScriptStep>>,
    fallback: Mutex<Option<ScriptStep>>,
    destroyed_spaces: AtomicU64,
    destroyed_vcpus: AtomicU64,
}

impl MockPlatform {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
            kicks: RwLock::new(HashMap::new()),
            steps: Mutex::new(VecDeque::new()),
            fallback: Mutex::new(None),
            destroyed_spaces: AtomicU64::new(0),
            destroyed_vcpus: AtomicU64::new(0),
        })
    }

    fn push_step<F>(&self, f: F)
    where
        F: FnMut(&mut Arm64Regs, &KickSlot) -> Exit + Send + 'static,
    {
        self.steps.lock().unwrap().push_back(Box::new(f));
    }

    fn set_fallback<F>(&self, f: F)
    where
        F: FnMut(&mut Arm64Regs, &KickSlot) -> Exit + Send + 'static,
    {
        *self.fallback.lock().unwrap() = Some(Box::new(f));
    }

    fn kick_slot(&self, id: VcpuId) -> Arc<KickSlot> {
        let mut g = self.kicks.write().unwrap();
        Arc::clone(g.entry(id).or_insert_with(|| Arc::new(KickSlot::new())))
    }
}

impl Platform for MockPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: Arm64::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces.write().unwrap().insert(id, BTreeMap::new());
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.spaces
            .write()
            .unwrap()
            .remove(&space)
            .ok_or(PlatformError::InvalidArgument)?;
        self.destroyed_spaces.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let mut v = self.vcpus.write().unwrap();
        if v.contains_key(&cfg.id) {
            return Err(PlatformError::InvalidArgument);
        }
        let _ = self.kick_slot(cfg.id);
        v.insert(cfg.id, Arc::new(Mutex::new([0u8; Arm64FpState::SIZE])));
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.vcpus
            .write()
            .unwrap()
            .remove(&vcpu)
            .ok_or(PlatformError::InvalidArgument)?;
        self.destroyed_vcpus.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let MapSource::Extents(run) = src else {
            return Err(PlatformError::Unsupported);
        };
        let mut spaces = self.spaces.write().unwrap();
        let pages = spaces
            .get_mut(&space)
            .ok_or(PlatformError::InvalidArgument)?;
        let count = at.len / ARM64_LAYOUT.page_size;
        for p in 0..count {
            let va = at.start + p * ARM64_LAYOUT.page_size;
            pages.insert(
                va,
                MappedPage {
                    _region: run.region,
                    _offset: run.offset + p * ARM64_LAYOUT.page_size,
                    prot,
                },
            );
        }
        Ok(())
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let mut spaces = self.spaces.write().unwrap();
        let pages = spaces
            .get_mut(&space)
            .ok_or(PlatformError::InvalidArgument)?;
        let count = at.len / ARM64_LAYOUT.page_size;
        for p in 0..count {
            let va = at.start + p * ARM64_LAYOUT.page_size;
            if let Some(entry) = pages.get_mut(&va) {
                entry.prot = prot;
            }
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let mut spaces = self.spaces.write().unwrap();
        let pages = spaces
            .get_mut(&space)
            .ok_or(PlatformError::InvalidArgument)?;
        let count = at.len / ARM64_LAYOUT.page_size;
        for p in 0..count {
            let va = at.start + p * ARM64_LAYOUT.page_size;
            pages.remove(&va);
        }
        Ok(())
    }

    fn run(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut PlatformRegs,
    ) -> Result<Exit, PlatformError> {
        if !self.spaces.read().unwrap().contains_key(&space)
            || !self.vcpus.read().unwrap().contains_key(&vcpu)
        {
            return Err(PlatformError::InvalidArgument);
        }
        let slot = self.kick_slot(vcpu);
        if slot.take() {
            return Ok(Exit::Kicked);
        }
        let mut arm = platform_to_arm64(regs);
        let popped = self.steps.lock().unwrap().pop_front();
        if let Some(mut step) = popped {
            let exit = step(&mut arm, &slot);
            arm64_to_platform(regs, &arm);
            return Ok(exit);
        }
        let mut fb = self.fallback.lock().unwrap();
        if let Some(step) = fb.as_mut() {
            let exit = step(&mut arm, &slot);
            arm64_to_platform(regs, &arm);
            return Ok(exit);
        }
        drop(fb);
        slot.wait_kicked();
        Ok(Exit::Kicked)
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let fp = self
            .vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)?;
        out[..Arm64FpState::SIZE].copy_from_slice(&*fp.lock().unwrap());
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let fp = self
            .vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)?;
        fp.lock()
            .unwrap()
            .copy_from_slice(&data[..Arm64FpState::SIZE]);
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.kick_slot(vcpu).latch();
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

// ============================================================================
// 1. Black-box CLI & Control-Socket tests (run on ALL Linux/Unix archs)
// ============================================================================

#[test]
fn cli_info_flags_and_error_handling() {
    let bin = env!("CARGO_BIN_EXE_rvisor-warden");

    let help = Command::new(bin)
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("--control-socket"));
    assert!(help_out.contains("--run"));

    let ver = Command::new(bin)
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains("rvisor-warden"));

    let wire = Command::new(bin)
        .arg("--wire-version")
        .output()
        .expect("run --wire-version");
    assert!(wire.status.success());
    let wire_out = String::from_utf8_lossy(&wire.stdout);
    assert!(wire_out.contains(&format!("protocol={PROTOCOL_VERSION}")));
    assert!(wire_out.contains(&format!("min_protocol={PROTOCOL_VERSION}")));
    assert!(wire_out.contains(&format!("record={RECORD_VERSION}")));

    // Missing required flags exits with code 2.
    let no_args = Command::new(bin).output().expect("run no args");
    assert_eq!(no_args.status.code(), Some(2));

    // Mixing --run and --control-socket exits with code 2.
    let mixed = Command::new(bin)
        .args(["--run", "/bin/foo", "--control-socket", "/tmp/a.sock"])
        .output()
        .expect("run mixed flags");
    assert_eq!(mixed.status.code(), Some(2));

    // The worker relay without a job id is refused before anything starts.
    let relay_without_job = Command::new(bin)
        .args(["--run", "/bin/foo", "--data-worker-socket", "relay.sock"])
        .output()
        .expect("run relay without job id");
    assert_eq!(relay_without_job.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&relay_without_job.stderr)
            .contains("`--data-worker-socket` requires `--job-id"),
        "stderr: {}",
        String::from_utf8_lossy(&relay_without_job.stderr)
    );

    // --run with missing file exits non-zero with diagnostic on stderr.
    let tmp = TempDir::new("rvisor-warden-missing");
    let missing = tmp.0.join("does-not-exist.elf");
    let run_missing = Command::new(bin)
        .arg("--run")
        .arg(&missing)
        .output()
        .expect("run missing elf");
    assert_eq!(run_missing.status.code(), Some(125));
    assert!(
        !String::from_utf8_lossy(&run_missing.stderr)
            .trim()
            .is_empty(),
        "expected stderr diagnostic for missing --run ELF"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn warden_started_with_a_low_soft_nofile_limit_runs_at_the_hard_limit() {
    let tmp = TempDir::new("rvisor-warden-nofile");
    let sock_path = tmp.0.join("warden.sock");
    let blob_dir = tmp.0.join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();

    let warden = ChildGuard::spawn(
        Command::new("sh")
            .args(["-c", "ulimit -S -n 256 && exec \"$@\"", "sh"])
            .arg(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(&sock_path)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--exit-journal")
            .arg(tmp.0.join("exit.journal")),
    );
    let _conn = connect_with_retry(&sock_path, Duration::from_secs(3));

    let pid = warden.0.as_ref().unwrap().id();
    let limits = fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let line = limits
        .lines()
        .find_map(|l| l.strip_prefix("Max open files"))
        .expect("Max open files line");
    let mut fields = line.split_whitespace();
    assert_eq!(fields.next(), fields.next(), "soft and hard differ:{line}");
}

#[test]
fn black_box_control_socket_bind_before_boot_errors_and_idle_terminate() {
    let tmp = TempDir::new("rvisor-warden-ctrl-bb");
    let sock_path = tmp.0.join("warden.sock");
    let blob_dir = tmp.0.join("blobs");
    let journal_path = tmp.0.join("exit.journal");
    fs::create_dir_all(&blob_dir).unwrap();

    let store = LocalDirStore::open(&blob_dir).unwrap();

    // Seed a corrupt blob at a valid Index BlobId path (wrong content hash).
    let corrupt_spec_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0xAA; 32],
    );
    store
        .put(&corrupt_spec_id, b"not-a-valid-rvix-envelope")
        .unwrap();

    // Seed an RVIM image whose ColdBootSpec points to a nonexistent executable path.
    let cfg = ImageConfig {
        entrypoint: vec!["/bin/present".into()],
        cmd: vec![],
        env: vec![],
        working_dir: "/".into(),
        user: "0:0".into(),
    };
    let ingested = ingest_single_binary(
        &store,
        "/bin/present",
        &build_minimal_arm64_elf(0x40_0100),
        cfg,
        &IngestOptions::default(),
    )
    .unwrap();
    let bad_path_spec = ColdBootSpec {
        image: ingested.image_id,
        argv: vec!["/bin/missing-exec".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    let (bad_path_spec_id, _) = store.put_cold_boot_spec(&bad_path_spec).unwrap();

    let mut warden = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(&sock_path)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--exit-journal")
            .arg(&journal_path),
    );

    // 1. Socket MUST be bound before any StartColdBoot is sent.
    let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));

    // 2. Hello handshake negotiates protocol version cleanly.
    let hello = RuntimeControlMessage::Hello {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
    };
    conn.write_all(&hello.encode_frame(10).unwrap()).unwrap();
    let (hdr, reply) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 10);
    assert_eq!(
        reply,
        RuntimeControlMessage::HelloAck {
            negotiated_protocol_version: PROTOCOL_VERSION,
        }
    );

    // 3. QueryStatus reports Idle before boot.
    conn.write_all(&RuntimeControlMessage::QueryStatus.encode_frame(11).unwrap())
        .unwrap();
    let (hdr, reply) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 11);
    assert_eq!(reply, RuntimeControlMessage::Status(RuntimeStatus::Idle));

    // 4. Missing spec_blob returns structured Error(BLOB_LOAD_FAILED) and returns to Idle.
    let missing_spec_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x55; 32],
    );
    let start_missing = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
        job_id: JobId::new(1, 1),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob: missing_spec_id,
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start_missing.encode_frame(12).unwrap())
        .unwrap();
    let (hdr, reply) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 12);
    match reply {
        RuntimeControlMessage::Error { code, message } => {
            assert_eq!(code, error_codes::BLOB_LOAD_FAILED);
            assert!(!message.is_empty());
        }
        other => panic!("expected Error for missing spec_blob, got {other:?}"),
    }

    // 5. Corrupt spec_blob returns structured Error(BLOB_LOAD_FAILED) without crashing.
    let start_corrupt = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
        job_id: JobId::new(1, 2),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob: corrupt_spec_id,
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start_corrupt.encode_frame(13).unwrap())
        .unwrap();
    let (hdr, reply) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 13);
    assert!(matches!(
        reply,
        RuntimeControlMessage::Error {
            code: error_codes::BLOB_LOAD_FAILED,
            ..
        }
    ));

    // 6. Valid RVIM image with missing entrypoint path returns Error(IMAGE_RESOLVE_FAILED).
    let start_bad_path = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
        job_id: JobId::new(1, 3),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob: bad_path_spec_id,
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start_bad_path.encode_frame(14).unwrap())
        .unwrap();
    let (hdr, reply) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 14);
    assert!(matches!(
        reply,
        RuntimeControlMessage::Error {
            code: error_codes::IMAGE_RESOLVE_FAILED,
            ..
        }
    ));

    // 7. On hosts without a native guest platform backend (i.e. anything other than
    //    linux/aarch64 or linux/x86_64), a valid ColdBootSpec returns structured
    //    Error(UNSUPPORTED_PLATFORM) explaining no native platform backend exists
    //    for this host arch, without crashing.
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    {
        let valid_spec = ColdBootSpec {
            image: ingested.image_id,
            argv: vec![],
            env: vec![],
            tty: false,
            options: Default::default(),
        };
        let (valid_spec_id, _) = store.put_cold_boot_spec(&valid_spec).unwrap();
        let start_valid = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: JobId::new(1, 4),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: valid_spec_id,
            lease_deadline_ms: 30_000,
        });
        conn.write_all(&start_valid.encode_frame(15).unwrap())
            .unwrap();
        let (hdr, reply) = read_warden_frame(&mut conn);
        assert_eq!(hdr.correlation_id, 15);
        match reply {
            RuntimeControlMessage::Error { code, message } => {
                assert_eq!(code, error_codes::UNSUPPORTED_PLATFORM);
                assert!(
                    message.contains(std::env::consts::ARCH),
                    "expected host arch in unsupported-platform error: {message}"
                );
            }
            other => panic!("expected Error(UNSUPPORTED_PLATFORM), got {other:?}"),
        }
    }

    // 8. Warden is still alive and Idle after recoverable cold-boot errors.
    conn.write_all(&RuntimeControlMessage::QueryStatus.encode_frame(16).unwrap())
        .unwrap();
    let (hdr, reply) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 16);
    assert_eq!(reply, RuntimeControlMessage::Status(RuntimeStatus::Idle));

    // 9. Terminate while Idle shuts down warden cleanly and removes the socket.
    conn.write_all(
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 })
            .encode_frame(17)
            .unwrap(),
    )
    .unwrap();
    let status = warden
        .wait_timeout(Duration::from_secs(3))
        .expect("warden should exit cleanly on Idle Terminate");
    assert!(status.success(), "warden exited with {status}");
    assert!(!sock_path.exists(), "control socket should be unlinked");
    assert!(
        !journal_path.exists(),
        "no fabricated exit journal should be written when terminated while Idle"
    );
}

#[test]
fn blob_and_rvim_resolution_supports_data_and_image_index_specs() {
    let tmp = TempDir::new("rvisor-warden-resolve");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());
    let elf = build_minimal_arm64_elf(0x40_0100);

    // Raw BlobClass::Data spec
    let (data_id, _) = store.put_data(&elf).unwrap();
    let raw_spec = ColdBootSpec {
        image: data_id,
        argv: vec!["/init".into(), "--fast".into()],
        env: vec!["K=V".into()],
        tty: false,
        options: Default::default(),
    };
    let (raw_spec_id, _) = store.put_cold_boot_spec(&raw_spec).unwrap();
    let (resolved_raw, _) = resolve_cold_boot_from_store(&store, &raw_spec_id, false).unwrap();
    assert_eq!(resolved_raw.elf_bytes, elf);
    assert_eq!(
        resolved_raw.argv,
        vec![b"/init".to_vec(), b"--fast".to_vec()]
    );
    assert_eq!(resolved_raw.envp, vec![b"K=V".to_vec()]);

    // IndexKind::ImageIndex (RVIM) spec
    let cfg = ImageConfig {
        entrypoint: vec!["/bin/spinloop".into()],
        cmd: vec!["--arg".into()],
        env: vec!["PATH=/bin".into(), "A=1".into()],
        working_dir: "/".into(),
        user: "0:0".into(),
    };
    let ingested = ingest_single_binary(
        store.as_ref(),
        "/bin/spinloop",
        &elf,
        cfg,
        &IngestOptions::default(),
    )
    .unwrap();
    let img_spec = ColdBootSpec {
        image: ingested.image_id,
        argv: vec![],
        env: vec!["A=2".into(), "B=3".into()],
        tty: false,
        options: Default::default(),
    };
    let (img_spec_id, _) = store.put_cold_boot_spec(&img_spec).unwrap();
    let (resolved_img, _) = resolve_cold_boot_from_store(&store, &img_spec_id, false).unwrap();
    assert!(resolved_img.elf_bytes.is_empty());
    assert!(resolved_img.rootfs.is_some());
    assert_eq!(
        resolved_img.argv,
        vec![b"/bin/spinloop".to_vec(), b"--arg".to_vec()]
    );
    assert_eq!(
        resolved_img.envp,
        vec![b"PATH=/bin".to_vec(), b"A=2".to_vec(), b"B=3".to_vec()]
    );
}

// ============================================================================
// 2. Portable end-to-end SandboxRuntime + Control + Journal + Lease + --run tests
// ============================================================================

#[test]
fn control_lifecycle_raw_elf_sigterm_caught_exits_zero_and_journals_atomically() {
    let tmp = TempDir::new("rvisor-warden-e2e-sigterm");
    let sock_path = tmp.0.join("warden.sock");
    let blob_dir = tmp.0.join("blobs");
    let journal_path = tmp.0.join("exit.journal");
    let store = LocalDirStore::open(&blob_dir).unwrap();

    let entry_pc = 0x40_0100u64;
    let handler_pc = 0x40_0180u64;

    let platform = MockPlatform::new();
    let handler_installed = Arc::new(AtomicBool::new(false));
    let handler_installed_bg = Arc::clone(&handler_installed);
    let sigterm_handled = Arc::new(AtomicBool::new(false));
    let sigterm_handled_bg = Arc::clone(&sigterm_handled);

    // Embed a 32-byte `KernelSigAction { handler: handler_pc, flags: 0, restorer: 0, mask: 0 }`
    // inside the ELF's PT_LOAD page at `kact_va` so raw `rt_sigaction` reads it from guest memory
    // and installs a handler with NO SA_RESTORER (exercising the Rule H2 trampoline!).
    let mut elf_with_kact = build_minimal_arm64_elf(entry_pc);
    let kact_va = entry_pc + 32;
    elf_with_kact.resize((entry_pc - 0x40_0000) as usize + 64, 0);
    let new_len = elf_with_kact.len() as u64;
    elf_with_kact[ELF64_EHDR_SIZE + 32..ELF64_EHDR_SIZE + 40]
        .copy_from_slice(&new_len.to_le_bytes());
    elf_with_kact[ELF64_EHDR_SIZE + 40..ELF64_EHDR_SIZE + 48]
        .copy_from_slice(&new_len.to_le_bytes());
    let kact_off = (kact_va - 0x40_0000) as usize;
    elf_with_kact[kact_off..kact_off + 8].copy_from_slice(&handler_pc.to_le_bytes());

    let (elf_id, _) = store.put_data(&elf_with_kact).unwrap();
    let (spec_id, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: elf_id,
            argv: vec!["spinloop".into()],
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .unwrap();

    // Step 1: invoke raw `rt_sigaction(SIGTERM, kact_va, 0, 8)` (no SA_RESTORER -> Rule H2 trampoline!).
    platform.push_step(move |regs, _| {
        regs.pt.x[0] = SIGTERM as u64;
        regs.pt.x[1] = kact_va;
        regs.pt.x[2] = 0;
        regs.pt.x[3] = 8;
        regs.pt.x[8] = arm64_sys::SYS_RT_SIGACTION;
        regs.pt.pc += 4;
        Exit::Syscall
    });
    // Fallback loop:
    // - After rt_sigaction returns 0, signal `handler_installed`, park until kicked.
    // - When `pc == handler_pc`, record `sigterm_handled`, simulate handler `ret` -> `x30` (trampoline!)
    //   -> `rt_sigreturn`!
    // - After `rt_sigreturn` restores pre-signal PC, invoke `exit_group(0)`!
    platform.set_fallback(move |regs, slot| {
        if regs.pt.pc == handler_pc {
            assert_eq!(regs.pt.x[0], SIGTERM as u64);
            assert_eq!(
                regs.pt.x[30], ARM64_LAYOUT.sigreturn_trampoline_addr,
                "handler without SA_RESTORER must return to Rule H2 trampoline"
            );
            sigterm_handled_bg.store(true, Ordering::Release);
            // Simulate handler returning into Rule H2 trampoline (`mov x8, #139; svc #0`).
            regs.pt.pc = ARM64_LAYOUT.sigreturn_trampoline_addr + 8;
            regs.pt.x[8] = arm64_sys::SYS_RT_SIGRETURN;
            return Exit::Syscall;
        }
        if sigterm_handled_bg.load(Ordering::Acquire) {
            regs.pt.x[0] = 0;
            regs.pt.x[8] = arm64_sys::SYS_EXIT_GROUP;
            regs.pt.pc += 4;
            return Exit::Syscall;
        }
        assert_eq!(regs.pt.x[0], 0, "rt_sigaction(SIGTERM) must succeed");
        handler_installed_bg.store(true, Ordering::Release);
        slot.wait_kicked();
        Exit::Kicked
    });

    let args = ControlSocketArgs {
        control_socket: sock_path.clone(),
        blob_dir: blob_dir.clone(),
        exit_journal: journal_path.clone(),
        pager_socket: None,
        platform: PlatformBackend::Auto,
        nic_socket: None,
        net_policy_enforced: false,
        data_socket: None,
        data_worker_socket: None,
        data_namespace: None,
        guest_cgroup: None,
        gpus: None,
        gpu_resume_stall_ms: 180_000,
        export_root: None,
        export_root_from_job_dir: false,
        export_blob_dir: None,
        volumes: vec![],
        buckets: vec![],
    };
    let plat_for_server = Arc::clone(&platform);
    let server_thread = thread::spawn(move || {
        run_control_socket_with_launcher(&args, move |boot| {
            RunningSandbox::launch_with_platform(Arc::clone(&plat_for_server), boot)
        })
    });

    let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
    let start_msg = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
        job_id: JobId::new(3, 101),
        worker_id: 77,
        attempt: Attempt(2),
        epoch: PlacementEpoch(9),
        spec_blob: spec_id,
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start_msg.encode_frame(1).unwrap()).unwrap();
    let (_, ready) = read_warden_frame(&mut conn);
    assert_eq!(ready, RuntimeControlMessage::Ready);

    // Wait until guest installed its SIGTERM handler.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handler_installed.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "timed out waiting for handler");
        thread::sleep(Duration::from_millis(5));
    }

    // QueryStatus must report Running.
    conn.write_all(&RuntimeControlMessage::QueryStatus.encode_frame(2).unwrap())
        .unwrap();
    let (_, status) = read_warden_frame(&mut conn);
    assert_eq!(
        status,
        RuntimeControlMessage::Status(RuntimeStatus::Running)
    );

    // Send Terminate -> guest catches SIGTERM via trampoline, calls exit_group(0).
    conn.write_all(
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 5_000 })
            .encode_frame(3)
            .unwrap(),
    )
    .unwrap();

    let (_, exited) = read_warden_frame(&mut conn);
    let socket_rec = match exited {
        RuntimeControlMessage::Exited(rec) => rec,
        other => panic!("expected Exited, got {other:?}"),
    };
    assert_eq!(socket_rec.record_version, RECORD_VERSION);
    assert_eq!(socket_rec.job_id, JobId::new(3, 101));
    assert_eq!(socket_rec.worker_id, 77);
    assert_eq!(socket_rec.attempt, Attempt(2));
    assert_eq!(socket_rec.epoch, PlacementEpoch(9));
    assert_eq!(socket_rec.reason, ExitReason::Exited);
    assert_eq!(socket_rec.exit_code, 0);
    assert!(sigterm_handled.load(Ordering::Acquire));

    drop(conn);
    let outcome = server_thread.join().unwrap().unwrap();
    assert_eq!(outcome.exit_record, Some(socket_rec));
    assert_eq!(outcome.live_frames_after_teardown, 0);
    assert_eq!(platform.destroyed_spaces.load(Ordering::Relaxed), 1);
    assert_eq!(platform.destroyed_vcpus.load(Ordering::Relaxed), 1);

    // Atomic exit journal matches exactly with zero leftover temp files.
    let journal_rec = ExitJournal::read_file(&journal_path).unwrap();
    assert_eq!(journal_rec, socket_rec);
    assert!(!sock_path.exists());
}

#[test]
fn control_lifecycle_rvim_image_exits_with_code_42() {
    let tmp = TempDir::new("rvisor-warden-e2e-rvim");
    let sock_path = tmp.0.join("warden.sock");
    let blob_dir = tmp.0.join("blobs");
    let journal_path = tmp.0.join("exit.journal");
    let store = LocalDirStore::open(&blob_dir).unwrap();

    let elf = build_minimal_arm64_elf(0x40_0100);
    let cfg = ImageConfig {
        entrypoint: vec!["/usr/bin/app".into()],
        cmd: vec!["--flag".into()],
        env: vec!["MODE=test".into()],
        working_dir: "/".into(),
        user: "0:0".into(),
    };
    let ingested =
        ingest_single_binary(&store, "/usr/bin/app", &elf, cfg, &IngestOptions::default()).unwrap();
    let (spec_id, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: ingested.image_id,
            argv: vec![],
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .unwrap();

    let platform = MockPlatform::new();
    platform.push_step(|regs, _| {
        regs.pt.x[0] = 42;
        regs.pt.x[8] = arm64_sys::SYS_EXIT_GROUP;
        regs.pt.pc += 4;
        Exit::Syscall
    });

    let args = ControlSocketArgs {
        control_socket: sock_path.clone(),
        blob_dir: blob_dir.clone(),
        exit_journal: journal_path.clone(),
        pager_socket: None,
        platform: PlatformBackend::Auto,
        nic_socket: None,
        net_policy_enforced: false,
        data_socket: None,
        data_worker_socket: None,
        data_namespace: None,
        guest_cgroup: None,
        gpus: None,
        gpu_resume_stall_ms: 180_000,
        export_root: None,
        export_root_from_job_dir: false,
        export_blob_dir: None,
        volumes: vec![],
        buckets: vec![],
    };
    let plat_for_server = Arc::clone(&platform);
    let server_thread = thread::spawn(move || {
        run_control_socket_with_launcher(&args, move |boot| {
            assert_eq!(
                boot.argv,
                vec![b"/usr/bin/app".to_vec(), b"--flag".to_vec()]
            );
            assert_eq!(boot.envp, vec![b"MODE=test".to_vec()]);
            RunningSandbox::launch_with_platform(Arc::clone(&plat_for_server), boot)
        })
    });

    let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
    conn.write_all(
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: JobId::new(1, 42),
            worker_id: 2,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: spec_id,
            lease_deadline_ms: 30_000,
        })
        .encode_frame(1)
        .unwrap(),
    )
    .unwrap();

    // Even when guest exits instantaneously, Ready MUST precede Exited.
    let (_, first) = read_warden_frame(&mut conn);
    assert_eq!(first, RuntimeControlMessage::Ready);
    let (_, second) = read_warden_frame(&mut conn);
    match second {
        RuntimeControlMessage::Exited(rec) => {
            assert_eq!(rec.reason, ExitReason::Exited);
            assert_eq!(rec.exit_code, 42);
            assert_eq!(ExitJournal::read_file(&journal_path).unwrap(), rec);
        }
        other => panic!("expected Exited(42), got {other:?}"),
    }

    drop(conn);
    let outcome = server_thread.join().unwrap().unwrap();
    assert_eq!(outcome.live_frames_after_teardown, 0);
}

#[test]
fn control_lifecycle_terminate_grace_expiry_and_zero_grace_escalate_to_sigkill() {
    for grace_ms in [0u32, 60u32] {
        let tmp = TempDir::new("rvisor-warden-e2e-kill");
        let sock_path = tmp.0.join("warden.sock");
        let blob_dir = tmp.0.join("blobs");
        let journal_path = tmp.0.join("exit.journal");
        let store = LocalDirStore::open(&blob_dir).unwrap();

        // Build ELF with a `KernelSigAction { handler: SIG_IGN (1), ... }` so SIGTERM is ignored!
        let entry_pc = 0x40_0100u64;
        let kact_va = entry_pc + 32;
        let mut elf = build_minimal_arm64_elf(entry_pc);
        elf.resize((entry_pc - 0x40_0000) as usize + 64, 0);
        let new_len = elf.len() as u64;
        elf[ELF64_EHDR_SIZE + 32..ELF64_EHDR_SIZE + 40].copy_from_slice(&new_len.to_le_bytes());
        elf[ELF64_EHDR_SIZE + 40..ELF64_EHDR_SIZE + 48].copy_from_slice(&new_len.to_le_bytes());
        let kact_off = (kact_va - 0x40_0000) as usize;
        // SIG_IGN = 1
        elf[kact_off..kact_off + 8].copy_from_slice(&1u64.to_le_bytes());

        let (elf_id, _) = store.put_data(&elf).unwrap();
        let (spec_id, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image: elf_id,
                argv: vec!["stubborn".into()],
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .unwrap();

        let platform = MockPlatform::new();
        let ignored_ready = Arc::new(AtomicBool::new(false));
        let ignored_ready_bg = Arc::clone(&ignored_ready);
        platform.push_step(move |regs, _| {
            regs.pt.x[0] = SIGTERM as u64;
            regs.pt.x[1] = kact_va;
            regs.pt.x[2] = 0;
            regs.pt.x[3] = 8;
            regs.pt.x[8] = arm64_sys::SYS_RT_SIGACTION;
            regs.pt.pc += 4;
            Exit::Syscall
        });
        platform.set_fallback(move |_, slot| {
            ignored_ready_bg.store(true, Ordering::Release);
            slot.wait_kicked();
            Exit::Kicked
        });

        let args = ControlSocketArgs {
            control_socket: sock_path.clone(),
            blob_dir: blob_dir.clone(),
            exit_journal: journal_path.clone(),
            pager_socket: None,
            platform: PlatformBackend::Auto,
            nic_socket: None,
            net_policy_enforced: false,
            data_socket: None,
            data_worker_socket: None,
            data_namespace: None,
            guest_cgroup: None,
            gpus: None,
            gpu_resume_stall_ms: 180_000,
            export_root: None,
            export_root_from_job_dir: false,
            export_blob_dir: None,
            volumes: vec![],
            buckets: vec![],
        };
        let plat_for_server = Arc::clone(&platform);
        let server_thread = thread::spawn(move || {
            run_control_socket_with_launcher(&args, move |boot| {
                RunningSandbox::launch_with_platform(Arc::clone(&plat_for_server), boot)
            })
        });

        let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
        conn.write_all(
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id: JobId::new(2, u64::from(grace_ms) + 1),
                worker_id: 5,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: spec_id,
                lease_deadline_ms: 30_000,
            })
            .encode_frame(1)
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read_warden_frame(&mut conn).1, RuntimeControlMessage::Ready);

        let wait_dl = Instant::now() + Duration::from_secs(5);
        while !ignored_ready.load(Ordering::Acquire) {
            assert!(Instant::now() < wait_dl);
            thread::sleep(Duration::from_millis(5));
        }

        let t0 = Instant::now();
        conn.write_all(
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms })
                .encode_frame(2)
                .unwrap(),
        )
        .unwrap();
        let (_, exited) = read_warden_frame(&mut conn);
        let elapsed = t0.elapsed();
        if grace_ms > 0 {
            assert!(
                elapsed >= Duration::from_millis(u64::from(grace_ms).saturating_sub(15)),
                "expected grace wait of ~{grace_ms}ms before SIGKILL, elapsed={elapsed:?}"
            );
        }
        match exited {
            RuntimeControlMessage::Exited(rec) => {
                assert_eq!(rec.reason, ExitReason::Killed);
                assert_eq!(rec.exit_code, SIGKILL);
                assert_eq!(ExitJournal::read_file(&journal_path).unwrap(), rec);
            }
            other => panic!("expected Exited(Killed), got {other:?}"),
        }

        drop(conn);
        let outcome = server_thread.join().unwrap().unwrap();
        assert_eq!(outcome.live_frames_after_teardown, 0);
    }
}

#[test]
fn control_lifecycle_lease_fence_expiry_and_renewal() {
    // Part A: short lease expires without renewal -> warden fences guest with ExitReason::Failed.
    {
        let tmp = TempDir::new("rvisor-warden-e2e-lease-exp");
        let sock_path = tmp.0.join("warden.sock");
        let blob_dir = tmp.0.join("blobs");
        let journal_path = tmp.0.join("exit.journal");
        let store = LocalDirStore::open(&blob_dir).unwrap();

        let (elf_id, _) = store.put_data(&build_minimal_arm64_elf(0x40_0100)).unwrap();
        let (spec_id, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image: elf_id,
                argv: vec!["spinner".into()],
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .unwrap();

        let platform = MockPlatform::new();
        let args = ControlSocketArgs {
            control_socket: sock_path.clone(),
            blob_dir: blob_dir.clone(),
            exit_journal: journal_path.clone(),
            pager_socket: None,
            platform: PlatformBackend::Auto,
            nic_socket: None,
            net_policy_enforced: false,
            data_socket: None,
            data_worker_socket: None,
            data_namespace: None,
            guest_cgroup: None,
            gpus: None,
            gpu_resume_stall_ms: 180_000,
            export_root: None,
            export_root_from_job_dir: false,
            export_blob_dir: None,
            volumes: vec![],
            buckets: vec![],
        };
        let plat_for_server = Arc::clone(&platform);
        let server_thread = thread::spawn(move || {
            run_control_socket_with_launcher(&args, move |boot| {
                RunningSandbox::launch_with_platform(Arc::clone(&plat_for_server), boot)
            })
        });

        let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
        conn.write_all(
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id: JobId::new(4, 1),
                worker_id: 8,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: spec_id,
                lease_deadline_ms: 80,
            })
            .encode_frame(1)
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read_warden_frame(&mut conn).1, RuntimeControlMessage::Ready);

        let (_, exited) = read_warden_frame(&mut conn);
        match exited {
            RuntimeControlMessage::Exited(rec) => {
                assert_eq!(rec.reason, ExitReason::Failed);
                assert_eq!(rec.exit_code, -1);
                assert_eq!(ExitJournal::read_file(&journal_path).unwrap(), rec);
            }
            other => panic!("expected Exited(Failed) on lease expiry, got {other:?}"),
        }

        drop(conn);
        let outcome = server_thread.join().unwrap().unwrap();
        assert_eq!(outcome.live_frames_after_teardown, 0);
    }

    // Part B: RenewLease extends fence past initial deadline so guest stays Running.
    {
        let tmp = TempDir::new("rvisor-warden-e2e-lease-renew");
        let sock_path = tmp.0.join("warden.sock");
        let blob_dir = tmp.0.join("blobs");
        let journal_path = tmp.0.join("exit.journal");
        let store = LocalDirStore::open(&blob_dir).unwrap();

        let (elf_id, _) = store.put_data(&build_minimal_arm64_elf(0x40_0100)).unwrap();
        let (spec_id, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image: elf_id,
                argv: vec!["spinner".into()],
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .unwrap();

        let platform = MockPlatform::new();
        let args = ControlSocketArgs {
            control_socket: sock_path.clone(),
            blob_dir: blob_dir.clone(),
            exit_journal: journal_path.clone(),
            pager_socket: None,
            platform: PlatformBackend::Auto,
            nic_socket: None,
            net_policy_enforced: false,
            data_socket: None,
            data_worker_socket: None,
            data_namespace: None,
            guest_cgroup: None,
            gpus: None,
            gpu_resume_stall_ms: 180_000,
            export_root: None,
            export_root_from_job_dir: false,
            export_blob_dir: None,
            volumes: vec![],
            buckets: vec![],
        };
        let plat_for_server = Arc::clone(&platform);
        let server_thread = thread::spawn(move || {
            run_control_socket_with_launcher(&args, move |boot| {
                RunningSandbox::launch_with_platform(Arc::clone(&plat_for_server), boot)
            })
        });

        let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
        conn.write_all(
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id: JobId::new(4, 2),
                worker_id: 8,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: spec_id,
                lease_deadline_ms: 350,
            })
            .encode_frame(1)
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read_warden_frame(&mut conn).1, RuntimeControlMessage::Ready);

        // Renew lease for 5s before the 350ms fence expires.
        conn.write_all(
            &RuntimeControlMessage::RenewLease {
                lease_deadline_ms: 5_000,
            }
            .encode_frame(2)
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            read_warden_frame(&mut conn).1,
            RuntimeControlMessage::RenewLeaseAck
        );

        // Sleep past the original 350ms lease deadline and verify sandbox is still Running.
        thread::sleep(Duration::from_millis(420));
        conn.write_all(&RuntimeControlMessage::QueryStatus.encode_frame(3).unwrap())
            .unwrap();
        assert_eq!(
            read_warden_frame(&mut conn).1,
            RuntimeControlMessage::Status(RuntimeStatus::Running)
        );

        // Cleanly hard-kill and exit.
        conn.write_all(
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 })
                .encode_frame(4)
                .unwrap(),
        )
        .unwrap();
        let (_, exited) = read_warden_frame(&mut conn);
        assert!(matches!(
            exited,
            RuntimeControlMessage::Exited(rec) if rec.reason == ExitReason::Killed
        ));

        drop(conn);
        let outcome = server_thread.join().unwrap().unwrap();
        assert_eq!(outcome.live_frames_after_teardown, 0);
    }
}

#[test]
fn direct_run_forwards_argv_and_maps_normal_exit_and_fatal_signal_codes() {
    let tmp = TempDir::new("rvisor-warden-e2e-direct");
    let elf_path = tmp.0.join("guest.elf");
    fs::write(&elf_path, build_minimal_arm64_elf(0x40_0100)).unwrap();

    // 1. Normal exit_group(7) -> exit code 7; verifies argv[0] == elf_path + guest_args.
    let plat_ok = MockPlatform::new();
    plat_ok.push_step(|regs, _| {
        regs.pt.x[0] = 7;
        regs.pt.x[8] = arm64_sys::SYS_EXIT_GROUP;
        regs.pt.pc += 4;
        Exit::Syscall
    });
    let expected_argv0 = elf_path.to_string_lossy().into_owned().into_bytes();
    let code = run_direct_with_launcher(
        &DirectRunArgs {
            elf_path: elf_path.clone(),
            rootfs: None,
            platform: PlatformBackend::Auto,
            data_socket: None,
            data_worker_socket: None,
            data_namespace: None,
            guest_cgroup: None,
            tty: None,
            gpus: None,
            guest_args: vec![OsString::from("--flag"), OsString::from("val")],
            net: Default::default(),
        },
        move |boot| {
            assert_eq!(
                boot.argv,
                vec![expected_argv0.clone(), b"--flag".to_vec(), b"val".to_vec()]
            );
            RunningSandbox::launch_with_platform(Arc::clone(&plat_ok), boot)
        },
    )
    .unwrap();
    assert_eq!(code, 7);

    // 2. Fatal uncaught SIGSEGV -> exit code 128 + 11 == 139.
    let plat_segv = MockPlatform::new();
    plat_segv.push_step(|_, _| {
        Exit::Signal(SignalInfo {
            signo: SIGSEGV,
            code: 1,
            addr: 0xDEAD,
        })
    });
    let sig_code = run_direct_with_launcher(
        &DirectRunArgs {
            elf_path: elf_path.clone(),
            rootfs: None,
            platform: PlatformBackend::Auto,
            data_socket: None,
            data_worker_socket: None,
            data_namespace: None,
            guest_cgroup: None,
            tty: None,
            gpus: None,
            guest_args: vec![],
            net: Default::default(),
        },
        move |boot| RunningSandbox::launch_with_platform(Arc::clone(&plat_segv), boot),
    )
    .unwrap();
    assert_eq!(sig_code, 128 + SIGSEGV);

    // 3. Runner thread panic disconnects completion channel -> returns Err promptly
    //    (must NOT enter an infinite CPU spin loop on RecvTimeoutError::Disconnected).
    let plat_panic = MockPlatform::new();
    plat_panic.push_step(|_, _| panic!("simulated platform backend panic"));
    let start = Instant::now();
    let panic_res = run_direct_with_launcher(
        &DirectRunArgs {
            elf_path,
            rootfs: None,
            platform: PlatformBackend::Auto,
            data_socket: None,
            data_worker_socket: None,
            data_namespace: None,
            guest_cgroup: None,
            tty: None,
            gpus: None,
            guest_args: vec![],
            net: Default::default(),
        },
        move |boot| RunningSandbox::launch_with_platform(Arc::clone(&plat_panic), boot),
    );
    assert!(
        matches!(
            panic_res,
            Err(rvisor_warden::error::WardenError::RunLoop(_))
        ),
        "expected RunLoop error on runner panic, got {panic_res:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "direct run must return promptly when runner thread panics"
    );
}

#[test]
fn control_oversized_cold_boot_error_truncates_and_recovers_to_idle() {
    let tmp = TempDir::new("rvisor-warden-e2e-oversized-err");
    let blob_dir = tmp.0.join("blobs");
    let sock_path = tmp.0.join("warden.sock");
    let journal_path = tmp.0.join("exit.journal");
    fs::create_dir_all(&blob_dir).unwrap();

    let store = LocalDirStore::open(&blob_dir).unwrap();
    let ingested = ingest_single_binary(
        &store,
        "/usr/bin/app",
        &build_minimal_arm64_elf(0x40_0100),
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .unwrap();
    // > 65535-byte argv[0] triggers an oversized ImageResolve error string.
    let huge_prog = "x".repeat(70_000);
    let (bad_spec_id, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: ingested.image_id,
            argv: vec![huge_prog],
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .unwrap();

    let args = ControlSocketArgs {
        control_socket: sock_path.clone(),
        blob_dir: blob_dir.clone(),
        exit_journal: journal_path.clone(),
        pager_socket: None,
        platform: PlatformBackend::Auto,
        nic_socket: None,
        net_policy_enforced: false,
        data_socket: None,
        data_worker_socket: None,
        data_namespace: None,
        guest_cgroup: None,
        gpus: None,
        gpu_resume_stall_ms: 180_000,
        export_root: None,
        export_root_from_job_dir: false,
        export_blob_dir: None,
        volumes: vec![],
        buckets: vec![],
    };
    let server_thread = thread::spawn(move || {
        run_control_socket_with_launcher(&args, |_| {
            panic!("launcher must not be called for invalid image path")
        })
    });

    let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
    conn.write_all(
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: JobId::new(9, 1),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: bad_spec_id,
            lease_deadline_ms: 0,
        })
        .encode_frame(1)
        .unwrap(),
    )
    .unwrap();
    let (hdr, resp) = read_warden_frame(&mut conn);
    assert_eq!(hdr.correlation_id, 1);
    match resp {
        RuntimeControlMessage::Error { code, message } => {
            assert_eq!(code, error_codes::IMAGE_RESOLVE_FAILED);
            assert!(message.len() <= 4_096, "error message must be wire-bounded");
            assert!(message.ends_with("..."));
        }
        other => panic!("expected truncated Error reply, got {other:?}"),
    }

    // Warden must recover back to Idle (not wedged in Starting) and accept Terminate.
    conn.write_all(&RuntimeControlMessage::QueryStatus.encode_frame(2).unwrap())
        .unwrap();
    assert_eq!(
        read_warden_frame(&mut conn).1,
        RuntimeControlMessage::Status(RuntimeStatus::Idle)
    );
    conn.write_all(
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 })
            .encode_frame(3)
            .unwrap(),
    )
    .unwrap();
    drop(conn);
    let outcome = server_thread.join().unwrap().unwrap();
    assert!(outcome.exit_record.is_none());
}

#[test]
fn control_cold_boot_propagates_tty_flag_and_accepts_console_resize() {
    use rvisor_warden::control::run_control_socket_with_fs_launcher;
    use rvisor_warden::tty::TtySize;

    for want_tty in [false, true] {
        let tmp = TempDir::new(if want_tty {
            "rvisor-warden-e2e-tty-on"
        } else {
            "rvisor-warden-e2e-tty-off"
        });
        let blob_dir = tmp.0.join("blobs");
        let sock_path = tmp.0.join("warden.sock");
        let journal_path = tmp.0.join("exit.journal");
        fs::create_dir_all(&blob_dir).unwrap();

        let store = LocalDirStore::open(&blob_dir).unwrap();
        let elf = build_minimal_arm64_elf(0x40_0100);
        let (elf_id, _) = store.put_data(&elf).unwrap();
        let (spec_id, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image: elf_id,
                argv: vec!["/init".into()],
                env: vec![],
                tty: want_tty,
                options: Default::default(),
            })
            .unwrap();

        let observed_tty = Arc::new(Mutex::new(None::<Option<TtySize>>));
        let observed_tty_clone = Arc::clone(&observed_tty);
        let args = ControlSocketArgs {
            control_socket: sock_path.clone(),
            blob_dir: blob_dir.clone(),
            exit_journal: journal_path.clone(),
            pager_socket: None,
            platform: PlatformBackend::Auto,
            nic_socket: None,
            net_policy_enforced: false,
            data_socket: None,
            data_worker_socket: None,
            data_namespace: None,
            guest_cgroup: None,
            gpus: None,
            gpu_resume_stall_ms: 180_000,
            export_root: None,
            export_root_from_job_dir: false,
            export_blob_dir: None,
            volumes: vec![],
            buckets: vec![],
        };
        let server_thread = thread::spawn(move || {
            run_control_socket_with_fs_launcher(&args, move |boot, fs| {
                assert_eq!(boot.tty, want_tty);
                *observed_tty_clone.lock().unwrap() = Some(fs.tty);
                let plat = MockPlatform::new();
                plat.set_fallback(|_regs, kick| {
                    kick.wait_kicked();
                    Exit::Kicked
                });
                RunningSandbox::launch_with_platform(plat, boot)
            })
        });

        let mut conn = connect_with_retry(&sock_path, Duration::from_secs(3));
        conn.write_all(
            &RuntimeControlMessage::Hello {
                min_protocol_version: PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            }
            .encode_frame(1)
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            read_warden_frame(&mut conn).1,
            RuntimeControlMessage::HelloAck { .. }
        ));

        conn.write_all(
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id: JobId::new(42, u64::from(want_tty)),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: spec_id,
                lease_deadline_ms: 60_000,
            })
            .encode_frame(2)
            .unwrap(),
        )
        .unwrap();
        assert_eq!(read_warden_frame(&mut conn).1, RuntimeControlMessage::Ready);

        // Send ConsoleResize (valid and zero-dimension no-op) while running.
        conn.write_all(
            &RuntimeControlMessage::ConsoleResize {
                rows: 40,
                cols: 120,
            }
            .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 3)
            .unwrap(),
        )
        .unwrap();
        conn.write_all(
            &RuntimeControlMessage::ConsoleResize { rows: 0, cols: 0 }
                .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 4)
                .unwrap(),
        )
        .unwrap();

        conn.write_all(
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 })
                .encode_frame(5)
                .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            read_warden_frame(&mut conn).1,
            RuntimeControlMessage::Exited(_)
        ));
        drop(conn);

        let outcome = server_thread.join().unwrap().unwrap();
        assert!(outcome.exit_record.is_some());
        let expected = want_tty.then(TtySize::default);
        assert_eq!(*observed_tty.lock().unwrap(), Some(expected));
    }
}

#[test]
fn control_explicit_export_root_missing_parent_fails_before_binding_nic_socket() {
    let tmp = TempDir::new("rvisor-warden-export-missing");
    let blob_dir = tmp.0.join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    let nic_sock = tmp.0.join("nic.sock");
    let ctrl_dir = tmp.0.join("ctrl-dir");
    let journal_dir = tmp.0.join("journal-dir");
    let missing_dir = tmp.0.join("missing-parent");
    let export_path = missing_dir.join("out.id");

    let out = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
        .arg("--control-socket")
        .arg(ctrl_dir.join("warden.sock"))
        .arg("--exit-journal")
        .arg(journal_dir.join("exit.journal"))
        .arg("--blob-dir")
        .arg(&blob_dir)
        .arg("--nic-socket")
        .arg(&nic_sock)
        .arg("--export-root")
        .arg(&export_path)
        .output()
        .expect("run rvisor-warden with missing --export-root parent");

    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("does not exist"),
        "expected missing directory diagnostic, got stderr={stderr:?}"
    );
    assert!(
        !nic_sock.exists(),
        "--nic-socket must not be bound when explicit --export-root parent is missing"
    );
    assert!(!missing_dir.exists());
}

#[test]
fn control_explicit_export_root_non_directory_parent_fails_before_binding_nic_socket() {
    let tmp = TempDir::new("rvisor-warden-export-notdir");
    let blob_dir = tmp.0.join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    let not_a_dir = tmp.0.join("regular-file");
    fs::write(&not_a_dir, b"not a directory").unwrap();
    let nic_sock = tmp.0.join("nic.sock");
    let ctrl_dir = tmp.0.join("ctrl-dir");
    let journal_dir = tmp.0.join("journal-dir");
    let export_path = not_a_dir.join("out.id");

    // 1. In-process check verifies exact error variant (WardenError::Io with NotADirectory / ENOTDIR).
    let args = ControlSocketArgs {
        control_socket: ctrl_dir.join("warden.sock"),
        blob_dir: blob_dir.clone(),
        exit_journal: journal_dir.join("exit.journal"),
        pager_socket: None,
        platform: PlatformBackend::Auto,
        nic_socket: Some(nic_sock.clone()),
        net_policy_enforced: false,
        data_socket: None,
        data_worker_socket: None,
        data_namespace: None,
        guest_cgroup: None,
        gpus: None,
        gpu_resume_stall_ms: 180_000,
        export_root: Some(export_path.clone()),
        export_root_from_job_dir: false,
        export_blob_dir: None,
        volumes: vec![],
        buckets: vec![],
    };
    let err = run_control_socket_with_launcher(&args, |_| {
        panic!("launcher must not be called when --export-root parent is a regular file")
    })
    .expect_err("explicit --export-root under regular file must fail");
    match err {
        rvisor_warden::error::WardenError::Io { context, source } => {
            assert_eq!(context, "remove stale root export file");
            assert_eq!(
                source.kind(),
                std::io::ErrorKind::NotADirectory,
                "expected ENOTDIR/NotADirectory, got {source:?}"
            );
        }
        other => panic!("expected WardenError::Io(NotADirectory), got {other:?}"),
    }
    assert!(
        !nic_sock.exists(),
        "--nic-socket must not be bound when explicit --export-root parent is not a directory"
    );

    // 2. Black-box CLI check confirms clean exit code 1 and diagnostic without binding --nic-socket.
    let out = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
        .arg("--control-socket")
        .arg(ctrl_dir.join("warden.sock"))
        .arg("--exit-journal")
        .arg(journal_dir.join("exit.journal"))
        .arg("--blob-dir")
        .arg(&blob_dir)
        .arg("--nic-socket")
        .arg(&nic_sock)
        .arg("--export-root")
        .arg(&export_path)
        .output()
        .expect("run rvisor-warden with non-directory --export-root parent");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("remove stale root export file"),
        "expected export-root error in stderr, got stderr={stderr:?}"
    );
    assert!(!nic_sock.exists());
}

#[test]
fn control_job_dir_creates_missing_dir_for_explicit_export_root_inside_it() {
    let tmp = TempDir::new("rvisor-warden-jobdir-export");
    let blob_dir = tmp.0.join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    let job_dir = tmp.0.join("fresh-job-dir");
    let export_path = job_dir.join("custom.id");
    let ctrl_sock = job_dir.join("warden.sock");
    assert!(!job_dir.exists());

    let mut child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--job-dir")
            .arg(&job_dir)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&export_path),
    );
    let mut conn = connect_with_retry(&ctrl_sock, Duration::from_secs(5));
    assert!(
        job_dir.is_dir(),
        "--job-dir must be created ahead of explicit --export-root inside it"
    );
    conn.write_all(
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 })
            .encode_frame(1)
            .unwrap(),
    )
    .expect("send Terminate");
    let status = child
        .wait_timeout(Duration::from_secs(5))
        .expect("warden should exit cleanly on Idle Terminate");
    assert!(
        status.success(),
        "warden with --job-dir D --export-root D/custom.id must start and terminate cleanly, got {status:?}"
    );
}
