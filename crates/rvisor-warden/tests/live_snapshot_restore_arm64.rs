#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

//! Live arm64 snapshot and restore on `SeccompTrapPlatform` and `PtracePlatform`.
//!
//! The guest loads canaries into `x19`, `d8` and its stack, prints `READY`, sleeps
//! in `nanosleep`, then checks the canaries and prints `VERIFIED_OK`. The test
//! snapshots it mid-sleep, SIGKILLs it, restores it on the same or the other
//! backend and expects exit 0, a single `READY` and no leaked frames.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
};
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

const CANARY: u64 = 0xDEAD_BEEF_CAFE_F00D;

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

struct ConsoleCapture {
    buf: Mutex<Vec<u8>>,
    cv: Condvar,
}

impl ConsoleCapture {
    fn push(&self, bytes: &[u8]) {
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        g.extend_from_slice(bytes);
        self.cv.notify_all();
    }

    fn text(&self) -> String {
        let g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&g).into_owned()
    }

    fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        while !String::from_utf8_lossy(&g).contains(needle) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = self
                .cv
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

/// Serializes tests on the process-wide console sink and restores the default on drop.
struct ConsoleGuard {
    capture: Arc<ConsoleCapture>,
    _lock: MutexGuard<'static, ()>,
}

impl ConsoleGuard {
    fn install() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let capture = Arc::new(ConsoleCapture {
            buf: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        });
        let sink = Arc::clone(&capture);
        set_console_sink(Some(Arc::new(move |bytes| sink.push(bytes))));
        Self {
            capture,
            _lock: lock,
        }
    }
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

const BASE_VADDR: u64 = 0x40_0000;
const CODE_OFFSET: usize = 0x100;

/// Minimal arm64 assembler: fixed-width instructions plus `adr`/`b.ne` fixups.
#[derive(Default)]
struct Asm {
    code: Vec<u32>,
    data: Vec<u8>,
    adr_fixups: Vec<(usize, usize)>,
    bne_fixups: Vec<(usize, usize)>,
    labels: Vec<Option<usize>>,
}

impl Asm {
    fn movz(&mut self, rd: u32, imm: u16, shift: u32) {
        let opc = if shift == 0 { 0xD280_0000 } else { 0xF280_0000 };
        self.code
            .push(opc | ((shift / 16) << 21) | (u32::from(imm) << 5) | rd);
    }

    fn mov_imm64(&mut self, rd: u32, imm: u64) {
        for shift in [0, 16, 32, 48] {
            self.movz(rd, (imm >> shift) as u16, shift);
        }
    }

    fn svc(&mut self, nr: u16) {
        self.movz(8, nr, 0);
        self.code.push(0xD400_0001);
    }

    fn data(&mut self, bytes: &[u8]) -> usize {
        while !self.data.len().is_multiple_of(8) {
            self.data.push(0);
        }
        let off = self.data.len();
        self.data.extend_from_slice(bytes);
        off
    }

    fn adr(&mut self, rd: u32, data_off: usize) {
        self.adr_fixups.push((self.code.len(), data_off));
        self.code.push(0x1000_0000 | rd);
    }

    fn label(&mut self) -> usize {
        self.labels.push(None);
        self.labels.len() - 1
    }

    fn bind(&mut self, label: usize) {
        self.labels[label] = Some(self.code.len());
    }

    fn cmp_bne(&mut self, rn: u32, rm: u32, label: usize) {
        self.code.push(0xEB00_001F | (rm << 16) | (rn << 5));
        self.bne_fixups.push((self.code.len(), label));
        self.code.push(0x5400_0001);
    }

    fn write_stdout(&mut self, msg: &[u8]) {
        let off = self.data(msg);
        self.movz(0, 1, 0);
        self.adr(1, off);
        self.movz(2, msg.len() as u16, 0);
        self.svc(64);
    }

    fn exit_group(&mut self, code: u16) {
        self.movz(0, code, 0);
        self.svc(94);
    }

    fn build_elf(mut self) -> Vec<u8> {
        let data_start = self.code.len() * 4;
        for &(at, off) in &self.adr_fixups {
            let imm = (data_start + off - at * 4) as u32;
            self.code[at] |= ((imm & 3) << 29) | (((imm >> 2) & 0x7_FFFF) << 5);
        }
        for &(at, label) in &self.bne_fixups {
            let target = self.labels[label].expect("bound label") as i64;
            let imm19 = (target - at as i64) as u32 & 0x7_FFFF;
            self.code[at] |= imm19 << 5;
        }

        let total = CODE_OFFSET + data_start + self.data.len();
        let mut elf = vec![0u8; total];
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
            e_entry: BASE_VADDR + CODE_OFFSET as u64,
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
        let phdr = Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R | PF_X,
            p_offset: 0,
            p_vaddr: BASE_VADDR,
            p_paddr: BASE_VADDR,
            p_filesz: total as u64,
            p_memsz: total as u64,
            p_align: 4096,
        };
        elf[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
        elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());
        for (i, insn) in self.code.iter().enumerate() {
            let at = CODE_OFFSET + i * 4;
            elf[at..at + 4].copy_from_slice(&insn.to_le_bytes());
        }
        elf[CODE_OFFSET + data_start..].copy_from_slice(&self.data);
        elf
    }
}

fn canary_guest_elf(sleep_ms: u64) -> Vec<u8> {
    let mut a = Asm::default();
    let fail_gpr = a.label();
    let fail_fp = a.label();
    let fail_mem = a.label();

    a.mov_imm64(19, CANARY);
    a.code.push(0x9E67_0268); // fmov d8, x19
    a.code.push(0xD100_43FF); // sub sp, sp, #16
    a.code.push(0xF900_03F3); // str x19, [sp]
    a.write_stdout(b"READY\n");

    let mut ts = [0u8; 16];
    ts[0..8].copy_from_slice(&(sleep_ms / 1000).to_le_bytes());
    ts[8..16].copy_from_slice(&((sleep_ms % 1000) * 1_000_000).to_le_bytes());
    let ts_off = a.data(&ts);
    a.adr(0, ts_off);
    a.movz(1, 0, 0);
    a.svc(101);

    a.mov_imm64(9, CANARY);
    a.cmp_bne(19, 9, fail_gpr);
    a.code.push(0x9E66_010A); // fmov x10, d8
    a.cmp_bne(10, 9, fail_fp);
    a.code.push(0xF940_03EB); // ldr x11, [sp]
    a.cmp_bne(11, 9, fail_mem);
    a.write_stdout(b"VERIFIED_OK\n");
    a.exit_group(0);

    a.bind(fail_gpr);
    a.exit_group(30);
    a.bind(fail_fp);
    a.exit_group(40);
    a.bind(fail_mem);
    a.exit_group(20);
    a.build_elf()
}

fn boot(elf_bytes: Vec<u8>) -> ResolvedColdBoot {
    ResolvedColdBoot {
        elf_bytes,
        argv: vec![b"/guest".to_vec()],
        envp: Vec::new(),
        execfn: b"/guest".to_vec(),
        rootfs: None,
        tty: false,
    }
}

fn run_guest_to_completion(backend: PlatformBackend) {
    let console = ConsoleGuard::install();
    let mut sb = RunningSandbox::launch_on_backend(backend, boot(canary_guest_elf(1)))
        .expect("launch canary guest");
    let comp = sb
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("guest exits");
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "console={:?}",
        console.capture.text()
    );
    assert!(console.capture.text().contains("VERIFIED_OK\n"));
}

fn snapshot_kill_restore(launch: PlatformBackend, restore: PlatformBackend, seq: u64) {
    let console = ConsoleGuard::install();
    let dir = TempDir::new("rvisor-arm64-snap");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.0.join("blobs")).expect("open LocalDirStore"));

    let mut orig = RunningSandbox::launch_on_backend(launch, boot(canary_guest_elf(1500)))
        .expect("launch canary guest");
    assert!(
        console.capture.wait_for("READY\n", Duration::from_secs(10)),
        "guest never printed READY; console={:?}",
        console.capture.text()
    );
    let snap = orig
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(4, seq), HostArch::Arm64),
        )
        .expect("live Full snapshot");
    let _ = orig.send_sigkill();
    let orig_comp = orig
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("original terminates");
    assert_eq!(orig_comp.live_frames_after_teardown, 0);
    drop(orig);
    assert!(!console.capture.text().contains("VERIFIED_OK"));

    let (mut restored, _) = RunningSandbox::restore_on_backend(
        restore,
        &store,
        &snap.manifest_id,
        RestoreOptions::resume(1),
    )
    .expect("restore");
    let comp = restored
        .recv_completion_timeout(Duration::from_secs(10))
        .expect("restored guest exits");
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "console={:?}",
        console.capture.text()
    );
    let text = console.capture.text();
    assert!(text.contains("VERIFIED_OK\n"));
    assert_eq!(
        text.matches("READY").count(),
        1,
        "restore must resume, not re-run from the entry point; console={text:?}"
    );
    assert_eq!(comp.live_frames_after_teardown, 0);
}

#[test]
fn live_arm64_canary_guest_runs_to_exit_zero() {
    run_guest_to_completion(PlatformBackend::SeccompTrap);
    run_guest_to_completion(PlatformBackend::Ptrace);
}

#[test]
fn live_arm64_systrap_snapshot_restore_preserves_regs_fp_and_stack() {
    snapshot_kill_restore(
        PlatformBackend::SeccompTrap,
        PlatformBackend::SeccompTrap,
        41,
    );
}

#[test]
fn live_arm64_ptrace_snapshot_restore_preserves_regs_fp_and_stack() {
    snapshot_kill_restore(PlatformBackend::Ptrace, PlatformBackend::Ptrace, 42);
}

#[test]
fn live_arm64_ptrace_snapshot_restores_on_systrap() {
    snapshot_kill_restore(PlatformBackend::Ptrace, PlatformBackend::SeccompTrap, 43);
}

#[test]
fn live_arm64_systrap_snapshot_restores_on_ptrace() {
    snapshot_kill_restore(PlatformBackend::SeccompTrap, PlatformBackend::Ptrace, 44);
}

#[test]
fn live_arm64_ptrace_snapshot_restores_on_auto() {
    snapshot_kill_restore(PlatformBackend::Ptrace, PlatformBackend::Auto, 45);
}
