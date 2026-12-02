//! Acceptance and integration tests for the arm64 Vivid machine.
//!
//! Compiled only on `aarch64-unknown-linux-*` so non-arm64 builds see an empty test binary.
//! Tests requiring `/dev/kvm` with arm64 GICv3/PSCI support or the arm64 Linux fixture skip
//! cleanly with a printed reason when unavailable.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicUsize, Ordering};
use std::fs::{self, File, OpenOptions};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64VcpuConfig, Arm64VmConfig};
use rvisor_kernel_platform::{Kvm, MachineArch};
use rvisor_vivid::arm64::layout::{
    GIC_DIST_ADDR, GIC_REDIST_ADDR, IPA_LIMIT, MIN_RAM_BYTES, RAM_ALIGN, RAM_BASE, UART_ADDR,
};
use rvisor_vivid::arm64::{Arm64Machine, ConsoleConfig, MachineConfig, MachineExit};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::{Error, GuestAddress, console};

// Deadlines sized for KVM running inside QEMU TCG emulated EL2.
const TINY_DEADLINE: Duration = Duration::from_secs(60);
const PAUSE_DEADLINE: Duration = Duration::from_secs(60);
const LINUX_BOOT_DEADLINE: Duration = Duration::from_secs(300);
const LINUX_CMD_DEADLINE: Duration = Duration::from_secs(120);

const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
const UNCLAIMED_MMIO_ADDR: u64 = 0x0b00_0000;
const NISV_FAULT_ADDR: u64 = 0x0b00_0120;

const IMAGE_HEADER_SIZE: usize = 64;
const IMAGE_MAGIC: u32 = 0x644d_5241; // "ARM\x64"

// PSCI 0.2 function IDs (ARM DEN0022D).
const PSCI_CPU_OFF: u32 = 0x8400_0002;
const PSCI_SYSTEM_OFF: u32 = 0x8400_0008;
const PSCI_SYSTEM_RESET: u32 = 0x8400_0009;
const PSCI_CPU_ON_64: u32 = 0xc400_0003;

const COND_EQ: u32 = 0x0;
const COND_NE: u32 = 0x1;
const COND_HS: u32 = 0x2;

// ---------------------------------------------------------------------------
// Test isolation helpers
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-arm64-{tag}-{}-{id}",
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

fn kvm_available() -> bool {
    static SKIP_REASON: OnceLock<Option<&'static str>> = OnceLock::new();
    let reason = *SKIP_REASON.get_or_init(|| {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                return Some("/dev/kvm is not available on this host");
            }
            Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
        };
        let vm_cfg = Arm64VmConfig {
            ipa_bits: IPA_LIMIT.trailing_zeros() as u8,
            gic_dist_addr: GIC_DIST_ADDR.raw(),
            gic_redist_addr: GIC_REDIST_ADDR.raw(),
        };
        match Arm64::build(&kvm, &vm_cfg, &[Arm64VcpuConfig]) {
            Ok(_) => None,
            Err(PlatformError::Unsupported) => {
                Some("arm64 KVM with GICv3/PSCI/NISV is unsupported on this host")
            }
            Err(err) => panic!("unexpected Arm64::build() error: {err:?}"),
        }
    });
    if let Some(msg) = reason {
        eprintln!("skipping arm64 Vivid KVM test: {msg}");
        false
    } else {
        true
    }
}

fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
    if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
        let base = PathBuf::from(dir);
        let image = base.join("Image");
        let rootfs = base.join("rootfs.ext4");
        assert!(
            image.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            image.display()
        );
        assert!(
            rootfs.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            rootfs.display()
        );
        return Some((image, rootfs));
    }
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/arm64-vivid");
    let image = base.join("Image");
    let rootfs = base.join("rootfs.ext4");
    if image.is_file() && rootfs.is_file() {
        Some((image, rootfs))
    } else {
        eprintln!(
            "skipping arm64 Vivid boot test: RVISOR_VIVID_FIXTURE is unset and {} does not exist",
            base.display()
        );
        None
    }
}

fn copy_rootfs(fixture_rootfs: &Path, tag: &str) -> (TempDir, File) {
    let dir = TempDir::new(tag);
    let dst = dir.path().join("rootfs.ext4");
    fs::copy(fixture_rootfs, &dst).expect("copy rootfs.ext4 into temp dir");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&dst)
        .expect("open private rootfs copy");
    (dir, file)
}

fn read_guest_u64(machine: &Arm64Machine, addr: u64) -> u64 {
    let mut buf = [0u8; 8];
    machine
        .read_guest_memory(GuestAddress(addr), &mut buf)
        .expect("read_guest_memory u64");
    u64::from_le_bytes(buf)
}

fn write_all_console_input(machine: &Arm64Machine, bytes: &[u8], deadline: Instant) {
    let mut sent = 0usize;
    while sent < bytes.len() {
        let n = machine.write_console_input(&bytes[sent..]);
        if n > 0 {
            sent += n;
        } else {
            assert!(
                Instant::now() < deadline,
                "timed out queuing console input after {sent}/{} bytes",
                bytes.len()
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn wait_console_after(
    machine: &Arm64Machine,
    marker: &[u8],
    needle: &[u8],
    deadline: Instant,
) -> bool {
    let out = machine.console_output();
    loop {
        let snap = out.snapshot();
        if let Some(pos) = snap.windows(marker.len()).position(|w| w == marker) {
            let tail = &snap[pos + marker.len()..];
            if tail.windows(needle.len()).any(|w| w == needle) {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// Hand-assembled AArch64 flat `Image` builder
// ---------------------------------------------------------------------------

struct Asm64(Vec<u32>);

impl Asm64 {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn pos(&self) -> usize {
        self.0.len()
    }

    fn emit(&mut self, insn: u32) {
        self.0.push(insn);
    }

    fn words(&self) -> &[u32] {
        &self.0
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.0.len() * 4);
        for &w in &self.0 {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    // `b #offset_words`
    fn b_rel(offset_words: i32) -> u32 {
        0x1400_0000 | ((offset_words as u32) & 0x03ff_ffff)
    }

    // `b.<cond> #offset_words`
    fn b_cond_rel(cond: u32, offset_words: i32) -> u32 {
        0x5400_0000 | (((offset_words as u32) & 0x7_ffff) << 5) | (cond & 0xf)
    }

    fn b_placeholder(&mut self) -> usize {
        let idx = self.pos();
        self.emit(Self::b_rel(0));
        idx
    }

    fn patch_b(&mut self, idx: usize, target: usize) {
        let diff = (target as isize - idx as isize) as i32;
        self.0[idx] = Self::b_rel(diff);
    }

    fn b_back(&mut self, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(Self::b_rel(diff));
    }

    fn b_cond_placeholder(&mut self, cond: u32) -> usize {
        let idx = self.pos();
        self.emit(Self::b_cond_rel(cond, 0));
        idx
    }

    fn patch_b_cond(&mut self, idx: usize, cond: u32, target: usize) {
        let diff = (target as isize - idx as isize) as i32;
        self.0[idx] = Self::b_cond_rel(cond, diff);
    }

    fn b_cond_back(&mut self, cond: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(Self::b_cond_rel(cond, diff));
    }

    // `cbz xt, #offset_words`
    fn cbz_x_placeholder(&mut self, rt: u32) -> usize {
        let idx = self.pos();
        self.emit(0xb400_0000 | (rt & 31));
        idx
    }

    fn patch_cbz_x(&mut self, idx: usize, rt: u32, target: usize) {
        let diff = (target as isize - idx as isize) as i32;
        self.0[idx] = 0xb400_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31);
    }

    // `cbnz xt, #offset_words`
    fn cbnz_x_placeholder(&mut self, rt: u32) -> usize {
        let idx = self.pos();
        self.emit(0xb500_0000 | (rt & 31));
        idx
    }

    fn patch_cbnz_x(&mut self, idx: usize, rt: u32, target: usize) {
        let diff = (target as isize - idx as isize) as i32;
        self.0[idx] = 0xb500_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31);
    }

    // `cbz wt, target` (backwards)
    fn cbz_w_back(&mut self, rt: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0x3400_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31));
    }

    // `cbnz wt, target` (backwards)
    fn cbnz_w_back(&mut self, rt: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0x3500_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31));
    }

    // `movz xd, #imm16, lsl #(hw*16)`
    fn movz_x(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0xd280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }

    // `movk xd, #imm16, lsl #(hw*16)`
    fn movk_x(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0xf280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }

    // `movz wd, #imm16, lsl #(hw*16)`
    fn movz_w(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0x5280_0000 | ((hw & 1) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }

    // `movk wd, #imm16, lsl #(hw*16)`
    fn movk_w(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0x7280_0000 | ((hw & 1) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }

    // Materialize a 64-bit immediate into `xd` using `movz` + `movk`.
    fn mov_u64(&mut self, rd: u32, val: u64) {
        self.movz_x(rd, (val & 0xffff) as u16, 0);
        for hw in 1..4u32 {
            let chunk = ((val >> (hw * 16)) & 0xffff) as u16;
            if chunk != 0 {
                self.movk_x(rd, chunk, hw);
            }
        }
    }

    // Materialize a 32-bit immediate into `wd` (zero-extending to `xd`).
    fn mov_u32(&mut self, rd: u32, val: u32) {
        self.movz_w(rd, (val & 0xffff) as u16, 0);
        let hi = (val >> 16) as u16;
        if hi != 0 {
            self.movk_w(rd, hi, 1);
        }
    }

    // `mov xd, xm` (`orr xd, xzr, xm`)
    fn mov_x(&mut self, rd: u32, rm: u32) {
        self.emit(0xaa00_03e0 | ((rm & 31) << 16) | (rd & 31));
    }

    // `hvc #0`
    fn hvc0(&mut self) {
        self.emit(0xd400_0002);
    }

    // `strb wt, [xn, #imm12]`
    fn strb(&mut self, rt: u32, rn: u32, imm12: u32) {
        self.emit(0x3900_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldrb wt, [xn, #imm12]`
    fn ldrb(&mut self, rt: u32, rn: u32, imm12: u32) {
        self.emit(0x3940_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldrb wt, [xn], #imm9`
    fn ldrb_post(&mut self, rt: u32, rn: u32, imm9: i32) {
        self.emit(0x3840_0400 | (((imm9 as u32) & 0x1ff) << 12) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldr wt, [xn, #byte_off]` (byte_off multiple of 4)
    fn ldr_w(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(4));
        self.emit(0xb940_0000 | (((byte_off / 4) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldr xt, [xn, #byte_off]` (byte_off multiple of 8)
    fn ldr_x(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(8));
        self.emit(0xf940_0000 | (((byte_off / 8) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `str xt, [xn, #byte_off]` (byte_off multiple of 8)
    fn str_x(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(8));
        self.emit(0xf900_0000 | (((byte_off / 8) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldr xt, [xn], #imm9` (post-index load with writeback: ESR_EL2.ISV == 0 -> VmExit::Nisv)
    fn ldr_x_post(&mut self, rt: u32, rn: u32, imm9: i32) {
        self.emit(0xf840_0400 | (((imm9 as u32) & 0x1ff) << 12) | ((rn & 31) << 5) | (rt & 31));
    }

    // `stlrb wt, [xn]`
    fn stlrb(&mut self, rt: u32, rn: u32) {
        self.emit(0x089f_fc00 | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldarb wt, [xn]`
    fn ldarb(&mut self, rt: u32, rn: u32) {
        self.emit(0x08df_fc00 | ((rn & 31) << 5) | (rt & 31));
    }

    // `stlr xt, [xn]`
    fn stlr_x(&mut self, rt: u32, rn: u32) {
        self.emit(0xc89f_fc00 | ((rn & 31) << 5) | (rt & 31));
    }

    // `rev wd, wn` (32-bit byte swap)
    fn rev_w(&mut self, rd: u32, rn: u32) {
        self.emit(0x5ac0_0800 | ((rn & 31) << 5) | (rd & 31));
    }

    // `add xd, xn, #imm12`
    fn add_x_imm(&mut self, rd: u32, rn: u32, imm12: u32) {
        self.emit(0x9100_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rd & 31));
    }

    // `add xd, xn, xm`
    fn add_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x8b00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `add wd, wn, #imm12`
    fn add_w_imm(&mut self, rd: u32, rn: u32, imm12: u32) {
        self.emit(0x1100_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rd & 31));
    }

    // `cmp xn, xm` (`subs xzr, xn, xm`)
    fn cmp_x_reg(&mut self, rn: u32, rm: u32) {
        self.emit(0xeb00_001f | ((rm & 31) << 16) | ((rn & 31) << 5));
    }

    // `cmp wn, wm` (`subs wzr, wn, wm`)
    fn cmp_w_reg(&mut self, rn: u32, rm: u32) {
        self.emit(0x6b00_001f | ((rm & 31) << 16) | ((rn & 31) << 5));
    }

    // `cmp wn, #imm12` (`subs wzr, wn, #imm12`)
    fn cmp_w_imm(&mut self, rn: u32, imm12: u32) {
        self.emit(0x7100_001f | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5));
    }

    // `cmn xn, #imm12` (`adds xzr, xn, #imm12`)
    fn cmn_x_imm(&mut self, rn: u32, imm12: u32) {
        self.emit(0xb100_001f | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5));
    }

    // `and xd, xn, xm`
    fn and_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x8a00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `bic xd, xn, xm`
    fn bic_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x8a20_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `orr xd, xn, xm`
    fn orr_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0xaa00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `tst wn, wm` (`ands wzr, wn, wm`)
    fn tst_w_reg(&mut self, rn: u32, rm: u32) {
        self.emit(0x6a00_001f | ((rm & 31) << 16) | ((rn & 31) << 5));
    }

    // `lsr xd, xn, xm` (`lsrv`)
    fn lsr_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x9ac0_2400 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `lsl xd, xn, xm` (`lslv`)
    fn lsl_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x9ac0_2000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `msr vbar_el1, xt`
    fn msr_vbar_el1(&mut self, rt: u32) {
        self.emit(0xd518_c000 | (rt & 31));
    }

    // `mrs xt, esr_el1`
    fn mrs_esr_el1(&mut self, rt: u32) {
        self.emit(0xd538_5200 | (rt & 31));
    }

    // `mrs xt, far_el1`
    fn mrs_far_el1(&mut self, rt: u32) {
        self.emit(0xd538_6000 | (rt & 31));
    }

    // `mrs xt, mpidr_el1`
    fn mrs_mpidr_el1(&mut self, rt: u32) {
        self.emit(0xd538_00a0 | (rt & 31));
    }

    // `isb`
    fn isb(&mut self) {
        self.emit(0xd503_3fdf);
    }

    // Emits a string to the 8250 THR at `[uart_reg]`, using `scratch_reg` for bytes.
    fn emit_uart_str(&mut self, uart_reg: u32, scratch_reg: u32, s: &[u8]) {
        for &b in s {
            self.movz_w(scratch_reg, u16::from(b), 0); // movz w<scratch>, #b
            self.strb(scratch_reg, uart_reg, 0); // strb w<scratch>, [x<uart>, #0]
        }
    }

    // Emits a polled-LSR string to the 8250 THR at `[uart_reg]`.
    fn emit_uart_polled_str(
        &mut self,
        uart_reg: u32,
        byte_reg: u32,
        lsr_reg: u32,
        mask_reg: u32,
        s: &[u8],
    ) {
        self.movz_w(mask_reg, 0x20, 0); // movz w<mask>, #UART_LSR_THRE (0x20)
        for &b in s {
            let poll = self.pos();
            self.ldrb(lsr_reg, uart_reg, 5); // ldrb w<lsr>, [x<uart>, #5] (LSR)
            self.tst_w_reg(lsr_reg, mask_reg); // tst w<lsr>, w<mask>
            self.b_cond_back(COND_EQ, poll); // b.eq poll
            self.movz_w(byte_reg, u16::from(b), 0); // movz w<byte>, #b
            self.strb(byte_reg, uart_reg, 0); // strb w<byte>, [x<uart>, #0] (THR)
        }
    }

    // Invokes PSCI `SYSTEM_OFF` (`0x8400_0008`) via `hvc #0`, then `b .`.
    fn emit_psci_system_off(&mut self) {
        self.mov_u32(0, PSCI_SYSTEM_OFF); // mov w0, #0x84000008
        self.hvc0(); // hvc #0
        self.emit(Self::b_rel(0)); // b .
    }

    // Invokes PSCI `SYSTEM_RESET` (`0x8400_0009`) via `hvc #0`, then `b .`.
    fn emit_psci_system_reset(&mut self) {
        self.mov_u32(0, PSCI_SYSTEM_RESET); // mov w0, #0x84000009
        self.hvc0(); // hvc #0
        self.emit(Self::b_rel(0)); // b .
    }

    // Invokes PSCI `CPU_OFF` (`0x8400_0002`) via `hvc #0`, then `b .`.
    fn emit_psci_cpu_off(&mut self) {
        self.mov_u32(0, PSCI_CPU_OFF); // mov w0, #0x84000002
        self.hvc0(); // hvc #0
        self.emit(Self::b_rel(0)); // b .
    }
}

fn build_arm64_image(
    text_offset: u64,
    image_size: u64,
    flags: u64,
    code: &[u32],
    extras: &[(usize, &[u8])],
) -> Vec<u8> {
    let mut file_len = IMAGE_HEADER_SIZE + code.len() * 4;
    for &(off, data) in extras {
        file_len = file_len.max(off + data.len());
    }
    let mut img = vec![0u8; file_len];
    // code0: `b +0x40` (+16 words) jumps over the 64-byte header to `code[0]`.
    img[0..4].copy_from_slice(&Asm64::b_rel(16).to_le_bytes());
    img[8..16].copy_from_slice(&text_offset.to_le_bytes());
    img[16..24].copy_from_slice(&image_size.to_le_bytes());
    img[24..32].copy_from_slice(&flags.to_le_bytes());
    img[56..60].copy_from_slice(&IMAGE_MAGIC.to_le_bytes());

    for (i, &w) in code.iter().enumerate() {
        let off = IMAGE_HEADER_SIZE + i * 4;
        img[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
    for &(off, data) in extras {
        img[off..off + data.len()].copy_from_slice(data);
    }
    img
}

fn tiny_config(vcpus: u8) -> MachineConfig {
    MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: 0,
    }
}

// ---------------------------------------------------------------------------
// Test 1: 8250 over MMIO and power-off
// ---------------------------------------------------------------------------

#[test]
fn uart_8250_over_mmio_and_power_off() {
    if !kvm_available() {
        return;
    }

    let mut code = Asm64::new();
    code.mov_u64(1, UART_ADDR.raw()); // x1 = UART_ADDR

    // Polled 8250 initialization sequence:
    // 1. Set DLAB (LCR = 0x83), write divisor latch DLL = 0x01, DLM = 0x00 (must not emit TX).
    code.movz_w(2, 0x83, 0); // movz w2, #0x83 (LCR: DLAB | 8N1)
    code.strb(2, 1, 3); // strb w2, [x1, #3] (LCR)
    code.movz_w(2, 0x01, 0); // movz w2, #0x01 (DLL)
    code.strb(2, 1, 0); // strb w2, [x1, #0] (DLL)
    code.movz_w(2, 0x00, 0); // movz w2, #0x00 (DLM)
    code.strb(2, 1, 1); // strb w2, [x1, #1] (DLM)

    // 2. Clear DLAB (LCR = 0x03), disable interrupts (IER = 0), enable FIFO (FCR = 1),
    //    set DTR|RTS (MCR = 3).
    code.movz_w(2, 0x03, 0); // movz w2, #0x03 (LCR: 8N1)
    code.strb(2, 1, 3); // strb w2, [x1, #3] (LCR)
    code.movz_w(2, 0x00, 0); // movz w2, #0x00 (IER)
    code.strb(2, 1, 1); // strb w2, [x1, #1] (IER)
    code.movz_w(2, 0x01, 0); // movz w2, #0x01 (FCR: enable FIFO)
    code.strb(2, 1, 2); // strb w2, [x1, #2] (FCR)
    code.movz_w(2, 0x03, 0); // movz w2, #0x03 (MCR: DTR|RTS)
    code.strb(2, 1, 4); // strb w2, [x1, #4] (MCR)

    // 3. Verify IIR reports 16550A FIFO enabled ((IIR & 0xc0) == 0xc0).
    code.ldrb(2, 1, 2); // ldrb w2, [x1, #2] (IIR)
    code.movz_w(3, 0xc0, 0); // movz w3, #0xc0
    code.and_x_reg(2, 2, 3); // and x2, x2, x3
    code.cmp_w_imm(2, 0xc0); // cmp w2, #0xc0
    let bad_iir = code.b_cond_placeholder(COND_NE);

    // 4. Verify scratch register (SCR at offset 7) round-trips, and offset 8 reads as 0xff.
    code.movz_w(2, 0x5a, 0); // movz w2, #0x5a
    code.strb(2, 1, 7); // strb w2, [x1, #7] (SCR)
    code.ldrb(3, 1, 7); // ldrb w3, [x1, #7] (SCR)
    code.cmp_w_imm(3, 0x5a); // cmp w3, #0x5a
    let bad_scr = code.b_cond_placeholder(COND_NE);

    code.ldrb(3, 1, 8); // ldrb w3, [x1, #8] (non-register offset inside UART window)
    code.cmp_w_imm(3, 0xff); // cmp w3, #0xff
    let bad_gap = code.b_cond_placeholder(COND_NE);

    // 5. Transmit marker using polled LSR check, then PSCI SYSTEM_OFF.
    code.emit_uart_polled_str(1, 2, 3, 4, b"VIVID-ARM64-UART-OK\n");
    code.emit_psci_system_off();

    let fail_label = code.pos();
    code.patch_b_cond(bad_iir, COND_NE, fail_label);
    code.patch_b_cond(bad_scr, COND_NE, fail_label);
    code.patch_b_cond(bad_gap, COND_NE, fail_label);
    code.emit_uart_str(1, 2, b"UART-ERR\n");
    code.emit_psci_system_off();

    let img = build_arm64_image(0, 0x1_0000, 0, code.words(), &[]);
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
        .expect("Arm64Machine::start (uart)");
    let exit = machine.wait_exit(t0 + TINY_DEADLINE);
    eprintln!("arm64 tiny uart+poweroff completed in {:?}", t0.elapsed());

    assert_eq!(exit, Some(MachineExit::PowerOff));
    assert_eq!(
        machine.serial_output().snapshot(),
        b"VIVID-ARM64-UART-OK\n",
        "serial output mismatch: {:?}",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );
}

// ---------------------------------------------------------------------------
// Test 2: Reset (distinct from PowerOff)
// ---------------------------------------------------------------------------

#[test]
fn psci_reset_is_distinct_from_power_off() {
    if !kvm_available() {
        return;
    }

    let mut code = Asm64::new();
    code.emit_psci_system_reset();
    let img = build_arm64_image(0, 0x1_0000, 0, code.words(), &[]);

    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
        .expect("Arm64Machine::start (reset)");
    let exit = machine.wait_exit(t0 + TINY_DEADLINE);
    eprintln!("arm64 tiny reset completed in {:?}", t0.elapsed());

    assert_eq!(exit, Some(MachineExit::Reset));
    assert_ne!(exit, Some(MachineExit::PowerOff));
}

// ---------------------------------------------------------------------------
// Test 3: Unclaimed MMIO returns all ones and NISV injects external data abort
// ---------------------------------------------------------------------------

#[test]
fn unclaimed_mmio_and_nisv_external_data_abort() {
    if !kvm_available() {
        return;
    }

    const VBAR_OFF: usize = 0x2000; // 2 KiB aligned
    const HANDLER_OFF: usize = 0x3000;

    // Main guest code (loaded at RAM_BASE + 0x40):
    let mut main = Asm64::new();
    main.mov_u64(10, UART_ADDR.raw()); // x10 = UART_ADDR
    main.mov_u64(11, RAM_BASE.raw() + VBAR_OFF as u64); // x11 = VBAR_EL1
    main.msr_vbar_el1(11); // msr vbar_el1, x11
    main.isb(); // isb

    // 1. Read 64 bits from unclaimed MMIO (outside every device); expect all ones.
    main.mov_u64(5, UNCLAIMED_MMIO_ADDR); // x5 = UNCLAIMED_MMIO_ADDR
    main.ldr_x(4, 5, 0); // ldr x4, [x5]
    main.cmn_x_imm(4, 1); // cmn x4, #1 (sets Z iff x4 == u64::MAX)
    let mmio_bad = main.b_cond_placeholder(COND_NE);
    // Also check unclaimed MMIO write is ignored and execution continues.
    main.str_x(4, 5, 0); // str x4, [x5]
    main.emit_uart_str(10, 6, b"MMIO=ONES\n");
    let after_mmio = main.b_placeholder();

    let mmio_bad_lbl = main.pos();
    main.patch_b_cond(mmio_bad, COND_NE, mmio_bad_lbl);
    main.emit_uart_str(10, 6, b"MMIO=BAD\n");

    let after_mmio_lbl = main.pos();
    main.patch_b(after_mmio, after_mmio_lbl);

    // 2. Execute a post-index load with writeback from an unmapped address (`ESR_EL2.ISV == 0`).
    // KVM reports `VmExit::Nisv`, `Arm64::handle_exit` injects an external data abort, and
    // execution vectors to `VBAR_EL1 + 0x200`.
    main.mov_u64(3, NISV_FAULT_ADDR); // x3 = NISV_FAULT_ADDR
    main.ldr_x_post(1, 3, 8); // ldr x1, [x3], #8
    // Should not be reached: the abort redirects control to the vector handler.
    main.emit_uart_str(10, 6, b"DABT=MISSED\n");
    main.emit_psci_system_off();

    // EL1h synchronous vector stub at VBAR_OFF + 0x200: branch to HANDLER_OFF.
    let mut vec_stub = Asm64::new();
    let vec_branch_words = ((HANDLER_OFF - (VBAR_OFF + 0x200)) / 4) as i32;
    vec_stub.emit(Asm64::b_rel(vec_branch_words)); // b handler

    // Synchronous abort handler at HANDLER_OFF: verify EC=0x25 (data abort from current EL),
    // DFSC=0x10 (synchronous external abort), and FAR_EL1 == NISV_FAULT_ADDR.
    let mut handler = Asm64::new();
    handler.mov_u64(10, UART_ADDR.raw()); // x10 = UART_ADDR
    handler.mrs_esr_el1(1); // mrs x1, esr_el1
    handler.mrs_far_el1(2); // mrs x2, far_el1

    // Check EC == 0x25: (esr_el1 >> 26) & 0x3f == 0x25
    handler.movz_x(3, 26, 0); // mov x3, #26
    handler.lsr_x_reg(4, 1, 3); // lsr x4, x1, x3
    handler.movz_x(5, 0x3f, 0); // mov x5, #0x3f
    handler.and_x_reg(4, 4, 5); // and x4, x4, #0x3f
    handler.cmp_w_imm(4, 0x25); // cmp w4, #0x25
    let bad_ec = handler.b_cond_placeholder(COND_NE);

    // Check DFSC == 0x10: esr_el1 & 0x3f == 0x10
    handler.and_x_reg(4, 1, 5); // and x4, x1, #0x3f
    handler.cmp_w_imm(4, 0x10); // cmp w4, #0x10
    let bad_dfsc = handler.b_cond_placeholder(COND_NE);

    // Check FAR_EL1 == NISV_FAULT_ADDR
    handler.mov_u64(6, NISV_FAULT_ADDR); // x6 = NISV_FAULT_ADDR
    handler.cmp_x_reg(2, 6); // cmp x2, x6
    let bad_far = handler.b_cond_placeholder(COND_NE);

    handler.emit_uart_str(10, 6, b"DABT=OK\n");
    handler.emit_psci_system_off();

    let dabt_fail = handler.pos();
    handler.patch_b_cond(bad_ec, COND_NE, dabt_fail);
    handler.patch_b_cond(bad_dfsc, COND_NE, dabt_fail);
    handler.patch_b_cond(bad_far, COND_NE, dabt_fail);
    handler.emit_uart_str(10, 6, b"DABT=BAD\n");
    handler.emit_psci_system_off();

    let vec_bytes = vec_stub.bytes();
    let handler_bytes = handler.bytes();
    let img = build_arm64_image(
        0,
        0x1_0000,
        0,
        main.words(),
        &[
            (VBAR_OFF + 0x200, &vec_bytes),
            (HANDLER_OFF, &handler_bytes),
        ],
    );

    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
        .expect("Arm64Machine::start (unclaimed+nisv)");
    let exit = machine.wait_exit(t0 + TINY_DEADLINE);
    eprintln!("arm64 tiny unclaimed+nisv completed in {:?}", t0.elapsed());

    assert_eq!(exit, Some(MachineExit::PowerOff));
    assert_eq!(
        machine.serial_output().snapshot(),
        b"MMIO=ONES\nDABT=OK\n",
        "serial output mismatch: {:?}",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );
}

// ---------------------------------------------------------------------------
// Test 4: Every configured vCPU comes online (1, 2, 3 vCPUs, tiny guest)
// ---------------------------------------------------------------------------

#[test]
fn every_configured_vcpu_comes_online_tiny_guest() {
    if !kvm_available() {
        return;
    }

    const IMAGE_SIZE: u64 = 0x1_0000; // 64 KiB -> write_boot_data places DTB at RAM_BASE + 2 MiB
    const EXPECTED_DTB_ADDR: u64 = RAM_BASE.raw() + RAM_ALIGN;
    const SECONDARY_OFF: usize = 0x1000;
    const SECONDARY_ENTRY_ADDR: u64 = RAM_BASE.raw() + SECONDARY_OFF as u64;
    const OBSERVED_X0_ADDR: u64 = RAM_BASE.raw() + 0x8000;
    const DONE_FLAGS_ADDR: u64 = RAM_BASE.raw() + 0x8100;

    // Boot CPU:
    // 1. Saves x0 to OBSERVED_X0_ADDR and verifies x0 == EXPECTED_DTB_ADDR and FDT magic.
    // 2. Prints "DTB=OK\nC0\n" to the UART.
    // 3. Walks the DTB structure block, extracts every `/cpus/cpu@*/reg` 64-bit MPIDR,
    //    and for each MPIDR != boot_mpidr calls PSCI CPU_ON(mpidr, SECONDARY_ENTRY_ADDR, idx),
    //    waits for `[DONE_FLAGS_ADDR + idx] != 0`, then powers off.
    let mut boot = Asm64::new();
    boot.mov_x(19, 0); // x19 = x0 (DTB address)
    boot.mov_u64(20, UART_ADDR.raw()); // x20 = UART_ADDR

    boot.mov_u64(1, OBSERVED_X0_ADDR); // x1 = OBSERVED_X0_ADDR
    boot.str_x(19, 1, 0); // str x19, [x1]

    boot.mov_u64(1, EXPECTED_DTB_ADDR); // x1 = EXPECTED_DTB_ADDR
    boot.cmp_x_reg(19, 1); // cmp x19, x1
    let bad_dtb_addr = boot.b_cond_placeholder(COND_NE);

    // Check FDT header magic (big-endian 0xd00dfeed at [x19 + 0]).
    boot.ldr_w(1, 19, 0); // ldr w1, [x19, #0]
    boot.rev_w(1, 1); // rev w1, w1
    boot.mov_u32(2, 0xd00d_feed); // mov w2, #0xd00dfeed
    boot.cmp_w_reg(1, 2); // cmp w1, w2
    let bad_dtb_magic = boot.b_cond_placeholder(COND_NE);

    boot.emit_uart_str(20, 1, b"DTB=OK\nC0\n");

    // Read boot CPU affinity (MPIDR_EL1 & 0x0000_00ff_00ff_ffff) into x21.
    boot.mrs_mpidr_el1(21); // mrs x21, mpidr_el1
    boot.mov_u64(22, 0x0000_00ff_00ff_ffff); // x22 = MPIDR_AFFINITY_MASK
    boot.and_x_reg(21, 21, 22); // and x21, x21, x22

    // FDT structure and strings block pointers.
    boot.ldr_w(1, 19, 8); // ldr w1, [x19, #8] (off_dt_struct BE)
    boot.rev_w(1, 1); // rev w1, w1
    boot.add_x_reg(10, 19, 1); // x10 = dt_struct cursor
    boot.ldr_w(2, 19, 36); // ldr w2, [x19, #36] (size_dt_struct BE)
    boot.rev_w(2, 2); // rev w2, w2
    boot.add_x_reg(11, 10, 2); // x11 = dt_struct end
    boot.ldr_w(3, 19, 12); // ldr w3, [x19, #12] (off_dt_strings BE)
    boot.rev_w(3, 3); // rev w3, w3
    boot.add_x_reg(24, 19, 3); // x24 = dt_strings base

    boot.movz_x(23, 1, 0); // x23 = next secondary index (1, 2, ...)
    boot.movz_x(25, 0, 0); // x25 = in_cpu_node flag
    boot.movz_x(26, 3, 0); // x26 = 3 (4-byte alignment mask)
    boot.mov_u32(27, u32::from_le_bytes(*b"cpu@")); // w27 = "cpu@" LE
    boot.movz_x(28, 32, 0); // x28 = 32 (shift count for combining u64)

    let fdt_loop = boot.pos();
    boot.cmp_x_reg(10, 11); // cmp x10, x11
    let loop_done = boot.b_cond_placeholder(COND_HS);

    boot.ldr_w(12, 10, 0); // ldr w12, [x10] (token BE)
    boot.rev_w(12, 12); // rev w12, w12
    boot.add_x_imm(10, 10, 4); // x10 += 4

    // FDT_BEGIN_NODE (1)?
    boot.cmp_w_imm(12, 1);
    let not_begin = boot.b_cond_placeholder(COND_NE);
    boot.movz_x(25, 0, 0); // in_cpu = 0
    boot.ldr_w(13, 10, 0); // ldr w13, [x10] (first 4 bytes of node name; 4-byte aligned)
    boot.cmp_w_reg(13, 27); // cmp w13, "cpu@"
    let not_cpu_name = boot.b_cond_placeholder(COND_NE);
    boot.movz_x(25, 1, 0); // in_cpu = 1
    let after_cpu_check = boot.pos();
    boot.patch_b_cond(not_cpu_name, COND_NE, after_cpu_check);
    // Advance x10 past NUL-terminated node name, aligned up to 4 bytes.
    let name_scan = boot.pos();
    boot.ldrb_post(14, 10, 1); // ldrb w14, [x10], #1
    boot.cbnz_w_back(14, name_scan); // cbnz w14, name_scan
    boot.add_x_imm(10, 10, 3); // add x10, x10, #3
    boot.bic_x_reg(10, 10, 26); // bic x10, x10, #3
    boot.b_back(fdt_loop);

    // FDT_END_NODE (2)?
    let chk_end_node = boot.pos();
    boot.patch_b_cond(not_begin, COND_NE, chk_end_node);
    boot.cmp_w_imm(12, 2);
    let not_end_node = boot.b_cond_placeholder(COND_NE);
    boot.movz_x(25, 0, 0); // in_cpu = 0
    boot.b_back(fdt_loop);

    // FDT_PROP (3)?
    let chk_prop = boot.pos();
    boot.patch_b_cond(not_end_node, COND_NE, chk_prop);
    boot.cmp_w_imm(12, 3);
    let not_prop = boot.b_cond_placeholder(COND_NE);
    boot.ldr_w(13, 10, 0); // w13 = val_len BE
    boot.rev_w(13, 13);
    boot.ldr_w(14, 10, 4); // w14 = nameoff BE
    boot.rev_w(14, 14);
    boot.add_x_imm(10, 10, 8); // x10 -> property value

    // If in_cpu != 0 && val_len == 8 && prop_name == "reg\0", start that secondary CPU.
    let skip_not_cpu = boot.cbz_x_placeholder(25);
    boot.cmp_w_imm(13, 8);
    let skip_not_len8 = boot.b_cond_placeholder(COND_NE);
    boot.add_x_reg(15, 24, 14); // x15 = dt_strings + nameoff
    boot.ldrb(16, 15, 0);
    boot.cmp_w_imm(16, u32::from(b'r'));
    let skip_r = boot.b_cond_placeholder(COND_NE);
    boot.ldrb(16, 15, 1);
    boot.cmp_w_imm(16, u32::from(b'e'));
    let skip_e = boot.b_cond_placeholder(COND_NE);
    boot.ldrb(16, 15, 2);
    boot.cmp_w_imm(16, u32::from(b'g'));
    let skip_g = boot.b_cond_placeholder(COND_NE);
    boot.ldrb(16, 15, 3);
    boot.cmp_w_imm(16, 0);
    let skip_nul = boot.b_cond_placeholder(COND_NE);

    // Read big-endian 64-bit MPIDR as two 4-byte-aligned 32-bit loads (MMU is off).
    boot.ldr_w(15, 10, 0); // w15 = mpidr_hi BE
    boot.rev_w(15, 15);
    boot.ldr_w(16, 10, 4); // w16 = mpidr_lo BE
    boot.rev_w(16, 16);
    boot.lsl_x_reg(15, 15, 28); // x15 = mpidr_hi << 32
    boot.orr_x_reg(1, 15, 16); // x1 = target_mpidr

    // Skip the boot CPU itself.
    boot.cmp_x_reg(1, 21);
    let skip_boot_cpu = boot.b_cond_placeholder(COND_EQ);

    // Call PSCI CPU_ON(x1 = target_mpidr, x2 = SECONDARY_ENTRY_ADDR, x3 = x23).
    boot.mov_u64(2, SECONDARY_ENTRY_ADDR);
    boot.mov_x(3, 23);
    boot.mov_u32(0, PSCI_CPU_ON_64);
    boot.hvc0();
    let cpu_on_err = boot.cbnz_x_placeholder(0);

    // Wait for secondary CPU `x23` to report and set `[DONE_FLAGS_ADDR + x23] = 1`.
    boot.mov_u64(15, DONE_FLAGS_ADDR);
    boot.add_x_reg(15, 15, 23);
    let wait_sec = boot.pos();
    boot.ldarb(16, 15);
    boot.cbz_w_back(16, wait_sec);
    boot.add_x_imm(23, 23, 1);

    let prop_advance = boot.pos();
    boot.patch_cbz_x(skip_not_cpu, 25, prop_advance);
    boot.patch_b_cond(skip_not_len8, COND_NE, prop_advance);
    boot.patch_b_cond(skip_r, COND_NE, prop_advance);
    boot.patch_b_cond(skip_e, COND_NE, prop_advance);
    boot.patch_b_cond(skip_g, COND_NE, prop_advance);
    boot.patch_b_cond(skip_nul, COND_NE, prop_advance);
    boot.patch_b_cond(skip_boot_cpu, COND_EQ, prop_advance);
    boot.add_x_imm(15, 13, 3); // x15 = (val_len + 3) & ~3
    boot.bic_x_reg(15, 15, 26);
    boot.add_x_reg(10, 10, 15);
    boot.b_back(fdt_loop);

    // FDT_NOP (4) continues; FDT_END (9) or anything else finishes.
    let chk_nop = boot.pos();
    boot.patch_b_cond(not_prop, COND_NE, chk_nop);
    boot.cmp_w_imm(12, 4);
    boot.b_cond_back(COND_EQ, fdt_loop);

    let done_lbl = boot.pos();
    boot.patch_b_cond(loop_done, COND_HS, done_lbl);
    boot.emit_psci_system_off();

    let dtb_err_lbl = boot.pos();
    boot.patch_b_cond(bad_dtb_addr, COND_NE, dtb_err_lbl);
    boot.patch_b_cond(bad_dtb_magic, COND_NE, dtb_err_lbl);
    boot.emit_uart_str(20, 1, b"DTB=BAD\n");
    boot.emit_psci_system_off();

    let cpu_on_err_lbl = boot.pos();
    boot.patch_cbnz_x(cpu_on_err, 0, cpu_on_err_lbl);
    boot.emit_uart_str(20, 1, b"CPU_ON=ERR\n");
    boot.emit_psci_system_off();

    // Secondary CPU entry at SECONDARY_OFF: x0 holds context_id (1, 2, ...).
    // Emits "C<n>\n" to UART, sets `[DONE_FLAGS_ADDR + x0] = 1`, then calls PSCI CPU_OFF.
    let mut sec = Asm64::new();
    sec.mov_u64(1, UART_ADDR.raw()); // x1 = UART_ADDR
    sec.movz_w(2, u16::from(b'C'), 0);
    sec.strb(2, 1, 0);
    sec.add_w_imm(2, 0, u32::from(b'0')); // w2 = '0' + context_id
    sec.strb(2, 1, 0);
    sec.movz_w(2, u16::from(b'\n'), 0);
    sec.strb(2, 1, 0);
    sec.mov_u64(3, DONE_FLAGS_ADDR);
    sec.add_x_reg(3, 3, 0);
    sec.movz_w(4, 1, 0);
    sec.stlrb(4, 3); // stlrb w4, [x3]
    sec.emit_psci_cpu_off();

    let sec_bytes = sec.bytes();
    let img = build_arm64_image(
        0,
        IMAGE_SIZE,
        0,
        boot.words(),
        &[(SECONDARY_OFF, &sec_bytes)],
    );

    for (vcpus, expected) in [
        (1u8, b"DTB=OK\nC0\n".as_slice()),
        (2u8, b"DTB=OK\nC0\nC1\n".as_slice()),
        (3u8, b"DTB=OK\nC0\nC1\nC2\n".as_slice()),
    ] {
        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(tiny_config(vcpus), &mut Cursor::new(&img))
            .unwrap_or_else(|e| panic!("Arm64Machine::start ({vcpus} vCPUs): {e}"));
        let exit = machine.wait_exit(t0 + TINY_DEADLINE);
        eprintln!(
            "arm64 tiny {vcpus}-vCPU CPU_ON completed in {:?}",
            t0.elapsed()
        );

        assert_eq!(
            exit,
            Some(MachineExit::PowerOff),
            "vcpus={vcpus} serial={:?}",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );
        assert_eq!(
            read_guest_u64(&machine, OBSERVED_X0_ADDR),
            EXPECTED_DTB_ADDR,
            "boot CPU x0 must match write_boot_data DTB placement"
        );
        assert_eq!(
            machine.serial_output().snapshot(),
            expected,
            "vcpus={vcpus} serial output mismatch: {:?}",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );
    }
}

// ---------------------------------------------------------------------------
// Test 6: A malformed kernel image ends with an error; a faulting guest stops
// ---------------------------------------------------------------------------

#[test]
fn malformed_kernel_image_ends_with_an_error_and_a_faulting_guest_stops() {
    if !kvm_available() {
        return;
    }

    // 1. arm64 has no triple-fault exit: a guest faulting with `VBAR_EL1 = 0` loops inside KVM
    //    and never produces a fatal `VmExit`, so this checks only that `stop()` ends such a
    //    guest. The fatal-exit mapping is unit-tested in `arm64::machine`.
    {
        let mut code = Asm64::new();
        code.mov_u64(19, UART_ADDR.raw());
        code.emit_uart_str(19, 20, b"FAULT\n");
        code.emit(0x0000_0000); // udf #0 -> synchronous exception to unmapped VBAR_EL1=0

        let img = build_arm64_image(0, 0x1000, 0, code.words(), &[]);
        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .expect("Arm64Machine::start (fault loop)");
        assert!(
            machine.wait_serial(b"FAULT\n", t0 + TINY_DEADLINE),
            "guest did not reach fault instruction before deadline"
        );
        // Let the vCPU spin briefly in the unmapped-VBAR exception loop, then stop cleanly.
        thread::sleep(Duration::from_millis(50));
        let stop_start = Instant::now();
        let exit = machine.stop();
        assert_eq!(exit, MachineExit::Stopped);
        assert!(
            stop_start.elapsed() < TINY_DEADLINE,
            "stop() took {:?} on faulting guest",
            stop_start.elapsed()
        );
        eprintln!(
            "arm64 tiny unmapped-VBAR fault loop stopped cleanly in {:?}",
            t0.elapsed()
        );
    }

    // 2. Truncated image (shorter than 64-byte header).
    {
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(vec![0u8; 32]))
            .err()
            .expect("truncated image must fail before any vCPU runs");
        assert_eq!(err, Error::ImageTruncated);
    }

    // 3. Bad magic.
    {
        let mut img = build_arm64_image(0, 0x1000, 0, &[Asm64::b_rel(0)], &[]);
        img[56] ^= 0xff;
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("bad magic must fail before any vCPU runs");
        assert_eq!(err, Error::ImageBadMagic);
    }

    // 4. Big-endian image (`flags` bit 0 set).
    {
        let img = build_arm64_image(0, 0x1000, 1, &[Asm64::b_rel(0)], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("big-endian image must fail before any vCPU runs");
        assert_eq!(err, Error::ImageBigEndian);
    }

    // 5. Zero `image_size`.
    {
        let img = build_arm64_image(0, 0, 0, &[Asm64::b_rel(0)], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("zero image_size must fail before any vCPU runs");
        assert_eq!(err, Error::ImageZeroSize);
    }

    // 6. File length exceeds `image_size`.
    {
        let img = build_arm64_image(0, 64, 0, &[Asm64::b_rel(0); 8], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("file_len > image_size must fail before any vCPU runs");
        assert!(matches!(err, Error::ImageFileExceedsImageSize { .. }));
    }

    // 7. `text_offset >= 2 MiB`.
    {
        let img = build_arm64_image(RAM_ALIGN, 0x1000, 0, &[Asm64::b_rel(0)], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("text_offset >= 2 MiB must fail before any vCPU runs");
        assert_eq!(
            err,
            Error::ImageTextOffsetTooLarge {
                text_offset: RAM_ALIGN,
                limit: RAM_ALIGN,
            }
        );
    }

    // 8. Image extends past configured guest RAM.
    {
        let img = build_arm64_image(0, MIN_RAM_BYTES + 0x1000, 0, &[Asm64::b_rel(0)], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("image outside guest RAM must fail before any vCPU runs");
        assert_eq!(
            err,
            Error::OutOfRange {
                addr: RAM_BASE.raw(),
                len: MIN_RAM_BYTES + 0x1000,
            }
        );
    }
}

// ---------------------------------------------------------------------------
// Test 7: Linux boots to user space with its root on virtio block
// ---------------------------------------------------------------------------

#[test]
fn linux_boots_to_user_space_with_its_root_on_virtio_block() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // Boot 1: 256 MiB, 1 vCPU, wait for VIVID-FIXTURE-READY on the virtio console.
    {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "boot");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
            },
            &mut kernel,
        )
        .expect("Arm64Machine::start");

        let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE);
        let elapsed = t0.elapsed();
        if !saw_ready {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "arm64 guest did not print VIVID-FIXTURE-READY on virtio console within \
                 {LINUX_BOOT_DEADLINE:?} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        eprintln!("arm64 vivid 1-vCPU boot to VIVID-FIXTURE-READY: {elapsed:?}");
        assert_eq!(machine.stop(), MachineExit::Stopped);
        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "Linux boot must have zero QueueNotify vCPU exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "Linux boot must have non-zero MMIO exits (counters={counters:?})"
        );
    }

    // Boot 2: prove the root filesystem is the virtio block device via vivid.exit=reboot.
    {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "boot-reboot");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                extra_cmdline: String::from("init=/sbin/vivid-init vivid.exit=reboot"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
            },
            &mut kernel,
        )
        .expect("Arm64Machine::start (reboot)");

        let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE);
        let exit = machine.wait_exit(Instant::now() + LINUX_CMD_DEADLINE);
        if !saw_ready || exit != Some(MachineExit::Reset) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "expected VIVID-FIXTURE-READY and MachineExit::Reset \
                 (saw_ready={saw_ready}, exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "Linux boot+reboot must have zero QueueNotify vCPU exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "Linux boot+reboot must have non-zero MMIO exits (counters={counters:?})"
        );
        eprintln!(
            "arm64 vivid 1-vCPU boot+reboot completed in {:?}",
            t0.elapsed()
        );
    }
}

// ---------------------------------------------------------------------------
// Test 8: Every configured vCPU comes online in Linux (2 and 3 vCPUs)
// ---------------------------------------------------------------------------

#[test]
fn every_configured_vcpu_comes_online_in_the_guest() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    for vcpus in [2u8, 3u8] {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, &format!("smp{vcpus}"));
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus,
                extra_cmdline: String::from(
                    "console=ttyS0 console=hvc0 init=/sbin/vivid-init vivid.exit=reboot",
                ),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
            },
            &mut kernel,
        )
        .unwrap_or_else(|e| panic!("Arm64Machine::start ({vcpus} vCPUs): {e}"));

        let expected_smp = format!("smp: Brought up 1 node, {vcpus} CPUs");
        let saw_smp = machine.wait_serial(expected_smp.as_bytes(), t0 + LINUX_BOOT_DEADLINE);
        let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE);
        let exit = machine.wait_exit(Instant::now() + LINUX_CMD_DEADLINE);
        if !saw_smp || !saw_ready || exit != Some(MachineExit::Reset) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "{vcpus}-vCPU arm64 guest check failed (saw_smp={saw_smp}, saw_ready={saw_ready}, \
                 exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "{vcpus}-vCPU Linux boot must have zero QueueNotify vCPU exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "{vcpus}-vCPU Linux boot must have non-zero MMIO exits (counters={counters:?})"
        );
        eprintln!(
            "arm64 vivid {vcpus}-vCPU boot+SMP+reboot completed in {:?}",
            t0.elapsed()
        );
    }
}

// ---------------------------------------------------------------------------
// Test 9: Console input runs shell commands, poweroff -f, and reboot -f
// ---------------------------------------------------------------------------

#[test]
fn linux_console_input_runs_shell_commands_poweroff_and_reboot() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // Session 1: shell commands + `poweroff -f` -> `MachineExit::PowerOff`.
    {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "console-poweroff");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
            },
            &mut kernel,
        )
        .expect("Arm64Machine::start (console poweroff)");

        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest did not print VIVID-FIXTURE-READY within {LINUX_BOOT_DEADLINE:?} \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        let cmd_deadline = Instant::now() + LINUX_CMD_DEADLINE;
        if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest shell prompt did not appear after VIVID-FIXTURE-READY \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        write_all_console_input(&machine, b"echo vivid-$((6*7))\n", cmd_deadline);
        if !machine.wait_console(b"vivid-42", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "first shell command did not produce vivid-42 \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        write_all_console_input(&machine, b"echo sum-$((100+234))\n", cmd_deadline);
        if !machine.wait_console(b"sum-334", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "second shell command did not produce sum-334 \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        let exit_deadline = Instant::now() + LINUX_CMD_DEADLINE;
        write_all_console_input(&machine, b"poweroff -f\n", exit_deadline);
        let exit = machine.wait_exit(exit_deadline);
        if exit != Some(MachineExit::PowerOff) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "shell poweroff -f did not produce MachineExit::PowerOff \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        let counters = machine.exit_counters();
        assert_eq!(counters.queue_notify_exits, 0);
        assert!(counters.mmio_exits > 0);
        assert_eq!(machine.write_console_input(b"after-poweroff\n"), 0);
        eprintln!(
            "arm64 vivid console+poweroff completed in {:?}",
            t0.elapsed()
        );
    }

    // Session 2: shell command + `reboot -f` -> `MachineExit::Reset`.
    {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "console-reboot");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&image_path).expect("open Image");

        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
            },
            &mut kernel,
        )
        .expect("Arm64Machine::start (console reboot)");

        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest did not print VIVID-FIXTURE-READY within {LINUX_BOOT_DEADLINE:?} \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        let cmd_deadline = Instant::now() + LINUX_CMD_DEADLINE;
        if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest shell prompt did not appear after VIVID-FIXTURE-READY \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        write_all_console_input(&machine, b"echo reboot-$((3*9))\n", cmd_deadline);
        if !machine.wait_console(b"reboot-27", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "shell command before reboot did not produce reboot-27 \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }

        let exit_deadline = Instant::now() + LINUX_CMD_DEADLINE;
        write_all_console_input(&machine, b"reboot -f\n", exit_deadline);
        let exit = machine.wait_exit(exit_deadline);
        if exit != Some(MachineExit::Reset) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "shell reboot -f did not produce MachineExit::Reset \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        let counters = machine.exit_counters();
        assert_eq!(counters.queue_notify_exits, 0);
        assert!(counters.mmio_exits > 0);
        assert_eq!(machine.write_console_input(b"after-reboot\n"), 0);
        eprintln!("arm64 vivid console+reboot completed in {:?}", t0.elapsed());
    }
}

// ---------------------------------------------------------------------------
// Test 10: Pause stops every vCPU and device and resume continues
// ---------------------------------------------------------------------------

#[test]
fn pause_stops_every_vcpu_and_device_and_resume_continues() {
    if !kvm_available() {
        return;
    }

    // Part A (no fixture needed): 2-vCPU tiny counter guest proves pause freezes both vCPUs'
    // guest RAM counters, `save_isa_state` returns a non-empty blob while paused, resume
    // continues both counters, and `pause` + `stop` / `pause` + `drop` return promptly.
    {
        const SEC_OFF: usize = 0x1000;
        const SEC_ENTRY: u64 = RAM_BASE.raw() + SEC_OFF as u64;
        const COUNTER0_ADDR: u64 = RAM_BASE.raw() + 0x8000;
        const COUNTER1_ADDR: u64 = RAM_BASE.raw() + 0x8008;

        // Boot CPU: starts vCPU 1 via PSCI CPU_ON, then spins incrementing COUNTER0. MPIDR 1 is
        // what KVM gives vCPU 1; a wrong value fails the wait on COUNTER1 below.
        let mut boot = Asm64::new();
        boot.movz_x(1, 1, 0); // target_mpidr = 1
        boot.mov_u64(2, SEC_ENTRY); // entry_point = SEC_ENTRY
        boot.movz_x(3, 0, 0); // context_id = 0
        boot.mov_u32(0, PSCI_CPU_ON_64);
        boot.hvc0();
        boot.mov_u64(4, COUNTER0_ADDR);
        boot.movz_x(5, 0, 0);
        let loop0 = boot.pos();
        boot.add_x_imm(5, 5, 1);
        boot.stlr_x(5, 4);
        boot.b_back(loop0);

        // Secondary CPU: spins incrementing COUNTER1.
        let mut sec = Asm64::new();
        sec.mov_u64(4, COUNTER1_ADDR);
        sec.movz_x(5, 0, 0);
        let loop1 = sec.pos();
        sec.add_x_imm(5, 5, 1);
        sec.stlr_x(5, 4);
        sec.b_back(loop1);

        let sec_bytes = sec.bytes();
        let img = build_arm64_image(0, 0x1_0000, 0, boot.words(), &[(SEC_OFF, &sec_bytes)]);

        // Pause, check frozen counters and `save_isa_state`, resume, then pause+stop.
        {
            let t0 = Instant::now();
            let mut machine = Arm64Machine::start(tiny_config(2), &mut Cursor::new(&img))
                .expect("Arm64Machine::start (2-vCPU counter)");

            let deadline = t0 + PAUSE_DEADLINE;
            while read_guest_u64(&machine, COUNTER0_ADDR) == 0
                || read_guest_u64(&machine, COUNTER1_ADDR) == 0
            {
                assert!(
                    Instant::now() < deadline,
                    "both vCPUs did not advance counters before deadline"
                );
                thread::sleep(Duration::from_millis(1));
            }

            assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));
            machine.pause().expect("pause 2-vCPU counter guest");
            assert!(machine.is_paused());
            assert_eq!(machine.pause(), Ok(()));

            let paused0 = read_guest_u64(&machine, COUNTER0_ADDR);
            let paused1 = read_guest_u64(&machine, COUNTER1_ADDR);
            for sample in 0..4 {
                if sample > 0 {
                    thread::sleep(Duration::from_millis(50));
                }
                assert_eq!(
                    read_guest_u64(&machine, COUNTER0_ADDR),
                    paused0,
                    "vCPU 0 counter moved while paused (sample {sample})"
                );
                assert_eq!(
                    read_guest_u64(&machine, COUNTER1_ADDR),
                    paused1,
                    "vCPU 1 counter moved while paused (sample {sample})"
                );
            }

            assert_eq!(
                machine.wait_exit(Instant::now() + Duration::from_millis(25)),
                None
            );
            assert!(machine.is_paused());

            let blob = machine
                .save_isa_state()
                .expect("save_isa_state while paused");
            assert!(!blob.is_empty(), "saved ISA state blob must be non-empty");

            machine.resume();
            assert!(!machine.is_paused());
            machine.resume(); // no-op while running
            assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));

            let resume_deadline = Instant::now() + PAUSE_DEADLINE;
            while read_guest_u64(&machine, COUNTER0_ADDR) <= paused0
                || read_guest_u64(&machine, COUNTER1_ADDR) <= paused1
            {
                assert!(
                    Instant::now() < resume_deadline,
                    "both vCPUs did not advance after resume"
                );
                thread::sleep(Duration::from_millis(1));
            }

            machine.pause().expect("second pause before stop");
            let t_stop = Instant::now();
            assert_eq!(machine.stop(), MachineExit::Stopped);
            assert!(
                t_stop.elapsed() < PAUSE_DEADLINE,
                "stop while paused took {:?}",
                t_stop.elapsed()
            );
            assert_eq!(machine.pause(), Err(Error::MachineEnded));
            assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));
            eprintln!(
                "arm64 tiny 2-vCPU pause+resume+stop completed in {:?}",
                t0.elapsed()
            );
        }

        // Pause then drop returns promptly.
        {
            let mut machine = Arm64Machine::start(tiny_config(2), &mut Cursor::new(&img))
                .expect("Arm64Machine::start (pause+drop)");
            let deadline = Instant::now() + PAUSE_DEADLINE;
            while read_guest_u64(&machine, COUNTER0_ADDR) == 0
                || read_guest_u64(&machine, COUNTER1_ADDR) == 0
            {
                assert!(Instant::now() < deadline, "counters did not advance");
                thread::sleep(Duration::from_millis(1));
            }
            machine.pause().expect("pause before drop");
            assert!(machine.is_paused());
            let t_drop = Instant::now();
            drop(machine);
            assert!(
                t_drop.elapsed() < PAUSE_DEADLINE,
                "drop while paused took {:?}",
                t_drop.elapsed()
            );
        }
    }

    // Part B (Linux fixture): pause stops vCPUs and virtio devices; console input written while
    // paused stays buffered until resume; `save_isa_state` returns a non-empty blob; resume
    // delivers the buffered input, serves virtio-blk I/O, and powers off cleanly.
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "linux-pause");
    let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
    let mut kernel = File::open(&image_path).expect("open Image");

    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 2,
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(block),
            output_capacity: 0,
        },
        &mut kernel,
    )
    .expect("Arm64Machine::start (linux pause/resume)");

    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "guest did not print VIVID-FIXTURE-READY within {LINUX_BOOT_DEADLINE:?} \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }

    let cmd_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", cmd_deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "guest shell prompt did not appear after VIVID-FIXTURE-READY \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }

    assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));
    machine.pause().expect("pause Linux guest");
    assert!(machine.is_paused());

    let paused_hvc = machine.console_output().total_written();
    let paused_ser = machine.serial_output().total_written();
    let paused_exits = machine.exit_counters();

    // Queue console input while paused: must remain buffered without reaching the guest.
    let cmd = b"echo RESUMED-$((7*8))\n";
    assert_eq!(machine.write_console_input(cmd), cmd.len());

    for sample in 0..4 {
        if sample > 0 {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            machine.console_output().total_written(),
            paused_hvc,
            "virtio console output moved while paused (sample {sample})"
        );
        assert_eq!(
            machine.serial_output().total_written(),
            paused_ser,
            "serial output moved while paused (sample {sample})"
        );
        assert_eq!(
            machine.exit_counters(),
            paused_exits,
            "exit counters moved while paused (sample {sample})"
        );
    }

    let blob = machine
        .save_isa_state()
        .expect("save_isa_state while Linux guest is paused");
    assert!(
        !blob.is_empty(),
        "saved Linux ISA state blob must be non-empty"
    );

    // Resume with no further input write: the queued command must execute and produce output.
    machine.resume();
    assert!(!machine.is_paused());
    assert_eq!(machine.save_isa_state(), Err(Error::NotPaused));

    let resume_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    if !machine.wait_console(b"RESUMED-56", resume_deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "queued console command did not run after resume \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }

    // Exercise the virtio block device after resume to confirm its worker thread resumed cleanly.
    write_all_console_input(
        &machine,
        b"dd if=/dev/vda bs=512 count=1 >/dev/null 2>&1 && echo BLK-AFTER-RESUME\n",
        resume_deadline,
    );
    if !machine.wait_console(b"BLK-AFTER-RESUME", resume_deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "virtio block read did not complete after resume \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }

    let exit_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(&machine, b"poweroff -f\n", exit_deadline);
    let exit = machine.wait_exit(exit_deadline);
    if exit != Some(MachineExit::PowerOff) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let _ = machine.stop();
        panic!(
            "shell poweroff -f after resume did not produce MachineExit::PowerOff \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }
    assert_eq!(machine.exit_counters().queue_notify_exits, 0);
    assert_eq!(machine.pause(), Err(Error::MachineEnded));
    eprintln!(
        "arm64 vivid Linux pause+resume+poweroff completed in {:?}",
        t0.elapsed()
    );
}
