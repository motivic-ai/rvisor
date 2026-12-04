//! Acceptance and integration tests for the arm64 Vivid machine.
//!
//! Compiled only on `aarch64-unknown-linux-*` so non-arm64 builds see an empty test binary.
//! Tests requiring `/dev/kvm` with arm64 GICv3/PSCI support or the arm64 Linux fixture skip
//! cleanly with a printed reason when unavailable.

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64VcpuConfig, Arm64VmConfig};
use rvisor_kernel_platform::{GuestRam, Kvm, MachineArch, dirty_page_bytes};
use rvisor_vivid::arm64::layout::{
    GIC_DIST_ADDR, GIC_REDIST_ADDR, IPA_LIMIT, MIN_RAM_BYTES, RAM_ALIGN, RAM_BASE, UART_ADDR,
    device_memory_start, virtio_mmio_addr, virtio_mmio_spi,
};
use rvisor_vivid::arm64::{
    AgentChannelConfig, Arm64Machine, ConsoleConfig, ExtraDevices, FatalExit, LazyMapped,
    MAX_VIRTIO_DEVICES, MachineConfig, MachineExit, Mapped, MappedMemory, MappedPrepare,
    MappedResolver, PreparedMachine,
};
use rvisor_vivid::block::{
    Block, BlockBackend, FileBlockBackend, VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN,
};
use rvisor_vivid::mmio::{
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS,
    REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW,
    REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY,
    REG_QUEUE_SEL, REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK,
    STATUS_FEATURES_OK,
};
use rvisor_vivid::pmem::PMEM_ALIGN;
use rvisor_vivid::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use rvisor_vivid::{Error, GuestAddress, RamImage, RamPiece, console};

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/vivid/root_attributes.rs"
));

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

    // `cbz xt, target` (backwards)
    fn cbz_x_back(&mut self, rt: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0xb400_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31));
    }

    // `cbnz xt, target` (backwards)
    fn cbnz_x_back(&mut self, rt: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0xb500_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31));
    }

    // `tbnz wt, #bit, target` (backwards)
    fn tbnz_w_back(&mut self, rt: u32, bit: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0x3700_0000 | ((bit & 31) << 19) | (((diff as u32) & 0x3fff) << 5) | (rt & 31));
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

    fn svc0(&mut self) {
        self.emit(0xd400_0001); // svc #0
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

    // `ldrb wt, [xn, xm]`
    fn ldrb_reg(&mut self, rt: u32, rn: u32, rm: u32) {
        self.emit(0x3860_6800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rt & 31));
    }

    // `strb wt, [xn], #imm9`
    fn strb_post(&mut self, rt: u32, rn: u32, imm9: i32) {
        self.emit(0x3800_0400 | (((imm9 as u32) & 0x1ff) << 12) | ((rn & 31) << 5) | (rt & 31));
    }

    // `strh wt, [xn, xm]`
    fn strh_reg(&mut self, rt: u32, rn: u32, rm: u32) {
        self.emit(0x7820_6800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldr wt, [xn, #byte_off]` (byte_off multiple of 4)
    fn ldr_w(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(4));
        self.emit(0xb940_0000 | (((byte_off / 4) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `str wt, [xn, #byte_off]` (byte_off multiple of 4)
    fn str_w(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(4));
        self.emit(0xb900_0000 | (((byte_off / 4) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldr xt, [xn, #byte_off]` (byte_off multiple of 8)
    fn ldr_x(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(8));
        self.emit(0xf940_0000 | (((byte_off / 8) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldr xt, [xn, xm]`
    fn ldr_x_reg(&mut self, rt: u32, rn: u32, rm: u32) {
        self.emit(0xf860_6800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rt & 31));
    }

    // `str xt, [xn, #byte_off]` (byte_off multiple of 8)
    fn str_x(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(8));
        self.emit(0xf900_0000 | (((byte_off / 8) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `stp xt1, xt2, [sp, #-16]!`
    fn stp_sp_push(&mut self, rt1: u32, rt2: u32) {
        self.emit(0xa9bf_0000 | ((rt2 & 31) << 10) | (31 << 5) | (rt1 & 31));
    }

    // `ldp xt1, xt2, [sp], #16`
    fn ldp_sp_pop(&mut self, rt1: u32, rt2: u32) {
        self.emit(0xa8c1_0000 | ((rt2 & 31) << 10) | (31 << 5) | (rt1 & 31));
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

    // `ldarh wt, [xn]`
    fn ldarh(&mut self, rt: u32, rn: u32) {
        self.emit(0x48df_fc00 | ((rn & 31) << 5) | (rt & 31));
    }

    // `stlrh wt, [xn]`
    fn stlrh(&mut self, rt: u32, rn: u32) {
        self.emit(0x489f_fc00 | ((rn & 31) << 5) | (rt & 31));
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

    // `sub xd, xn, #imm12`
    fn sub_x_imm(&mut self, rd: u32, rn: u32, imm12: u32) {
        self.emit(0xd100_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rd & 31));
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

    // `bic wd, wn, wm`
    fn bic_w_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x0a20_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `orr xd, xn, xm`
    fn orr_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0xaa00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `eor xd, xn, xm`
    fn eor_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0xca00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `mul xd, xn, xm` (`madd xd, xn, xm, xzr`)
    fn mul_x(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x9b00_7c00 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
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

    // `dsb sy`
    fn dsb_sy(&mut self) {
        self.emit(0xd503_3f9f);
    }

    // `msr daifset, #imm4`
    fn msr_daifset(&mut self, imm4: u32) {
        self.emit(0xd503_40df | ((imm4 & 0xf) << 8));
    }

    // `msr daifclr, #imm4`
    fn msr_daifclr(&mut self, imm4: u32) {
        self.emit(0xd503_40ff | ((imm4 & 0xf) << 8));
    }

    // `msr icc_sre_el1, xt` (`S3_0_C12_C12_5`)
    fn msr_icc_sre_el1(&mut self, rt: u32) {
        self.emit(0xd518_cca0 | (rt & 31));
    }

    // `msr icc_pmr_el1, xt` (`S3_0_C4_C6_0`)
    fn msr_icc_pmr_el1(&mut self, rt: u32) {
        self.emit(0xd518_4600 | (rt & 31));
    }

    // `msr icc_igrpen1_el1, xt` (`S3_0_C12_C12_7`)
    fn msr_icc_igrpen1_el1(&mut self, rt: u32) {
        self.emit(0xd518_cce0 | (rt & 31));
    }

    // `mrs xt, icc_iar1_el1` (`S3_0_C12_C12_0`)
    fn mrs_icc_iar1_el1(&mut self, rt: u32) {
        self.emit(0xd538_cc00 | (rt & 31));
    }

    // `msr icc_eoir1_el1, xt` (`S3_0_C12_C12_1`)
    fn msr_icc_eoir1_el1(&mut self, rt: u32) {
        self.emit(0xd518_cc20 | (rt & 31));
    }

    // `eret`
    fn eret(&mut self) {
        self.emit(0xd69f_03e0);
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
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: 0,
        agent_channel: None,
        extra: Default::default(),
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
            Error::KernelOutsideRam {
                kernel_start: RAM_BASE.raw(),
                kernel_end: RAM_BASE.raw() + MIN_RAM_BYTES + 0x1000,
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
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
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
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init vivid.exit=reboot"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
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
                initrd: None,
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
                agent_channel: None,
                extra: Default::default(),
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
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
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
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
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

const INITRD_MARKER: &str = "VIVID-INITRD-INIT";

fn initrd_init_elf() -> Vec<u8> {
    const BASE: u64 = 0x40_0000;
    const HEADERS: usize = 64 + 56;
    let mut payload = INITRD_MARKER.as_bytes().to_vec();
    payload.push(b'\n');
    let marker_len = payload.len();
    payload.resize(marker_len.next_multiple_of(4), 0);
    let entry = BASE + (HEADERS + payload.len()) as u64;

    let mut code = Asm64::new();
    code.movz_x(0, 1, 0); // movz x0, #1
    code.movz_x(1, HEADERS as u16, 0); // movz x1, #0x78
    code.movk_x(1, (BASE >> 16) as u16, 1); // movk x1, #0x40, lsl #16 (marker)
    code.movz_x(2, marker_len as u16, 0); // movz x2, #18
    code.movz_x(8, 64, 0); // movz x8, #64 (write)
    code.svc0(); // svc #0
    let wait = code.pos();
    code.movz_x(0, 0, 0); // wait: movz x0, #0
    code.movz_x(1, 0, 0); // movz x1, #0
    code.movz_x(2, 0, 0); // movz x2, #0
    code.movz_x(3, 0, 0); // movz x3, #0
    code.movz_x(4, 0, 0); // movz x4, #0 (sigsetsize, unused with NULL mask)
    code.movz_x(8, 73, 0); // movz x8, #73 (ppoll)
    code.svc0(); // svc #0
    code.b_back(wait); // b wait
    payload.extend_from_slice(&code.bytes());

    let len = (HEADERS + payload.len()) as u64;
    let mut elf = Vec::new();
    elf.extend_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    elf.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf.extend_from_slice(&183u16.to_le_bytes()); // EM_AARCH64
    elf.extend_from_slice(&1u32.to_le_bytes());
    elf.extend_from_slice(&entry.to_le_bytes());
    elf.extend_from_slice(&64u64.to_le_bytes()); // e_phoff
    elf.extend_from_slice(&0u64.to_le_bytes());
    elf.extend_from_slice(&0u32.to_le_bytes());
    for half in [64u16, 56, 1, 0, 0, 0] {
        elf.extend_from_slice(&half.to_le_bytes());
    }
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    for word in [0, BASE, BASE, len, len, 1 << 16] {
        elf.extend_from_slice(&word.to_le_bytes());
    }
    elf.extend_from_slice(&payload);
    elf
}

fn newc_entry(out: &mut Vec<u8>, name: &str, mode: u32, rdev: (u32, u32), data: &[u8]) {
    let ino = out.len() as u32 + 1;
    out.extend_from_slice(b"070701");
    for field in [
        ino,
        mode,
        0,
        0,
        1,
        0,
        data.len() as u32,
        0,
        0,
        rdev.0,
        rdev.1,
        name.len() as u32 + 1,
        0,
    ] {
        write!(out, "{field:08x}").unwrap();
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

fn boot_initial_ram_disk(with_root_disk: bool, with_init: bool) {
    if !kvm_available() {
        return;
    }
    let Some((kernel, rootfs)) = locate_fixture() else {
        return;
    };
    let config = fs::read_to_string(kernel.with_file_name("kernel.config"))
        .expect("read Vivid fixture kernel.config");
    assert!(
        config.lines().any(|line| line == "CONFIG_BLK_DEV_INITRD=y"),
        "Vivid fixture is old: rebuild with CONFIG_BLK_DEV_INITRD=y"
    );

    let tmp = TempDir::new("initrd");
    let mut archive = Vec::new();
    newc_entry(&mut archive, "dev", 0o040755, (0, 0), &[]);
    newc_entry(&mut archive, "dev/console", 0o020600, (5, 1), &[]);
    let root_disk = with_root_disk.then(|| {
        let path = tmp.path().join("rootfs.ext4");
        fs::copy(rootfs, &path).expect("copy root disk");
        file_disk(open_disk(&path, true), false)
    });
    let marker = if with_init {
        newc_entry(&mut archive, "init", 0o100755, (0, 0), &initrd_init_elf());
        INITRD_MARKER
    } else {
        "VIVID-FIXTURE-READY"
    };
    newc_entry(&mut archive, "TRAILER!!!", 0, (0, 0), &[]);
    let mut machine = Arm64Machine::start(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: Some(archive),
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk,
            output_capacity: 0,
            agent_channel: None,
            extra: ExtraDevices::default(),
        },
        &mut File::open(kernel).expect("open Image"),
    )
    .expect("boot with initial RAM disk");
    if !machine.wait_console(marker.as_bytes(), Instant::now() + LINUX_BOOT_DEADLINE) {
        guest_failure(
            machine,
            &format!("arm64 guest did not print {marker} within {LINUX_BOOT_DEADLINE:?}"),
        );
    }
    assert_eq!(machine.stop(), MachineExit::Stopped);
}

#[test]
fn linux_guest_runs_init_from_an_initial_ram_disk() {
    boot_initial_ram_disk(false, true);
}

#[test]
fn linux_guest_runs_init_from_an_initial_ram_disk_before_its_root_disk() {
    boot_initial_ram_disk(true, true);
}

#[test]
fn linux_guest_boots_root_disk_when_initial_ram_disk_has_no_init() {
    boot_initial_ram_disk(true, false);
}

// ---------------------------------------------------------------------------
// A writable root on plain and quota images; overlayfs and EROFS in the guest
// ---------------------------------------------------------------------------

fn guest_failure(mut machine: Arm64Machine, what: &str) -> ! {
    let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
    let exit = machine.stop();
    panic!("{what} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}");
}

fn file_disk(file: File, read_only: bool) -> Block<Box<dyn BlockBackend>> {
    let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
    Block::new(Box::new(backend) as Box<dyn BlockBackend>, read_only, 256).expect("Block::new")
}

fn only_disks(disks: Vec<Block<Box<dyn BlockBackend>>>) -> ExtraDevices {
    ExtraDevices {
        disks,
        ..Default::default()
    }
}

/// A one-vCPU Linux machine on `root` with a shell on `hvc0`, and `extra` after the root disk
/// and the agent channel.
fn linux_config(
    root: File,
    agent_channel: Option<AgentChannelConfig>,
    extra: ExtraDevices,
) -> MachineConfig {
    MachineConfig {
        ram_bytes: GUEST_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::from("init=/sbin/vivid-init"),
        console: ConsoleConfig {
            output_capacity: 64 * 1024,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(file_disk(root, false)),
        output_capacity: 0,
        agent_channel,
        extra,
    }
}

/// Boots the Linux fixture on `rootfs_file` with a shell on `hvc0`, types `script`, waits for
/// `done` in the shell's output, reboots, and returns everything the console printed.
fn run_guest_script(image_path: &Path, rootfs_file: File, script: &str, done: &[u8]) -> String {
    run_guest_script_with(
        image_path,
        rootfs_file,
        ExtraDevices::default(),
        script,
        done,
    )
}

/// As [`run_guest_script`], with `extra` attached after the root disk.
fn run_guest_script_with(
    image_path: &Path,
    rootfs_file: File,
    extra: ExtraDevices,
    script: &str,
    done: &[u8],
) -> String {
    let then = |_: &Arm64Machine| {};
    run_guest_script_then(image_path, rootfs_file, extra, script, done, then)
}

/// As [`run_guest_script_with`], calling `then` on the machine between the script's end and the
/// reboot.
fn run_guest_script_then(
    image_path: &Path,
    rootfs_file: File,
    extra: ExtraDevices,
    script: &str,
    done: &[u8],
    then: impl FnOnce(&Arm64Machine),
) -> String {
    let mut kernel = File::open(image_path).expect("open Image");

    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(linux_config(rootfs_file, None, extra), &mut kernel)
        .expect("Arm64Machine::start (guest script)");

    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", deadline) {
        guest_failure(machine, "guest shell prompt did not appear");
    }
    write_all_console_input(&machine, script.as_bytes(), deadline);
    if !machine.wait_console(done, deadline) {
        guest_failure(machine, "guest script did not finish");
    }
    then(&machine);
    let reset_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(&machine, b"reboot -f\n", reset_deadline);
    if machine.wait_exit(reset_deadline) != Some(MachineExit::Reset) {
        guest_failure(machine, "reboot -f did not reset the machine");
    }
    let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    machine.stop();
    text
}

/// The read-only-compatible feature word of an ext4 image's superblock.
fn ext4_ro_compat_features(image: &File) -> u32 {
    let mut word = [0u8; 4];
    image
        .read_exact_at(&mut word, 1024 + 0x64)
        .expect("read the feature word");
    u32::from_le_bytes(word)
}

/// The Linux guest's root is mounted read-write and a file created there is written, synced and
/// read back, on both the plain fixture image and the image with the ext4 quota and project features.
#[test]
fn linux_root_is_writable_on_plain_and_quota_images() {
    const EXT4_RO_COMPAT_QUOTA: u32 = 0x0100;
    const EXT4_RO_COMPAT_PROJECT: u32 = 0x2000;
    // The shell echoes what is typed; the quotes keep the end marker out of that echo.
    const SCRIPT: &str = "while read d m f o r; do [ \"$m\" = / ] && echo \"WP-MOUNT=$o\"; \
        done < /proc/mounts; echo wp-data-$((6*7)) | dd of=/wprobe conv=fsync 2>/dev/null; \
        echo \"WP-DD=$?\"; echo \"WP-READ=$(cat /wprobe)\"; echo WP\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let quota_path = rootfs_path.with_file_name("rootfs-quota.ext4");
    assert!(
        quota_path.is_file(),
        "missing {}: rebuild with `cargo xtask fixtures --vivid`",
        quota_path.display()
    );

    let check = |what: &str, text: &str| {
        for needle in ["WP-MOUNT=rw", "WP-DD=0", "WP-READ=wp-data-42"] {
            assert!(
                text.contains(needle),
                "{what}: the guest did not print {needle}\n--- hvc0 ---\n{text}"
            );
        }
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "writable-plain");
    let text = run_guest_script(&image_path, rootfs_file, SCRIPT, b"WP-DONE");
    check("plain image", &text);

    let (_tmp, rootfs_file) = copy_rootfs(&quota_path, "writable-quota");
    let features = ext4_ro_compat_features(&rootfs_file);
    assert_eq!(
        features & (EXT4_RO_COMPAT_QUOTA | EXT4_RO_COMPAT_PROJECT),
        EXT4_RO_COMPAT_QUOTA | EXT4_RO_COMPAT_PROJECT,
        "the image does not have the quota and project features ({features:#x})"
    );
    let text = run_guest_script(&image_path, rootfs_file, SCRIPT, b"WP-DONE");
    check("image with the quota and project features", &text);
}

/// The guest kernel has ext4's security and ACL attributes: a file capability on the root disk
/// takes effect for an unprivileged user, and an ACL lets in a user the mode keeps out.
#[test]
fn linux_guest_honours_file_capabilities_and_acls_on_ext4() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };
    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "ext4-attributes");
    let script = format!(
        "echo 'u:x:{ACL_USER_ID}:{ACL_USER_ID}::/:/bin/sh' >> /etc/passwd; \
            echo 'while read k v; do [ \"$k\" = CapEff: ] && echo $v; done < /proc/self/status' \
            > /probe.sh; \
            echo \"XA-PLAIN=$(/bin/busybox su u -c '/bin/sh /probe.sh' 2>&1)\"; \
            echo \"XA-CAP=$(/bin/busybox su u -c '/cap/sh /probe.sh' 2>&1)\"; \
            echo \"XA-MODE=$(/bin/busybox su u -c 'cat /mode-file' 2>&1)\"; \
            echo \"XA-ACL=$(/bin/busybox su u -c 'cat /acl-file' 2>&1)\"; \
            echo \"XA-ROOT=$(cat /mode-file)\"; \
            echo \"XA-STAT=$(stat -c '%a %u %g' /acl-file)\"; \
            echo \"XA-ID=$(/bin/busybox su u -c 'id -u' 2>&1):$(/bin/busybox su u -c 'id -G' 2>&1):\"; \
            echo XA\"\"-DONE\n"
    );
    let text = run_guest_script(&image_path, rootfs_file, &script, b"XA-DONE");
    for needle in [
        // The user has no capability of its own, and gets the file's from `/cap/sh`.
        String::from("XA-PLAIN=0000000000000000"),
        format!("XA-CAP={CAP_NET_RAW:016x}"),
        // The mode keeps the user out, and the ACL lets it in.
        String::from("XA-MODE=cat: can't open '/mode-file': Permission denied"),
        // By its mode and owner `/acl-file` is root's alone, as `/mode-file` is, and the user
        // is in no group but its own.
        String::from("XA-STAT=640 0 0"),
        format!("XA-ID={ACL_USER_ID}:{ACL_USER_ID}:"),
        format!("XA-ACL={ROOT_FILE_LINE}"),
        format!("XA-ROOT={ROOT_FILE_LINE}"),
    ] {
        assert!(
            text.contains(&needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
}

/// The Linux guest mounts an overlay whose writes land in the upper and leave the lower alone,
/// and has EROFS among its filesystems.
#[test]
fn linux_guest_has_overlayfs_and_erofs() {
    // An overlay of a tmpfs upper over a directory of the root: a file is read through it,
    // a write to it lands in the upper, and the lower keeps its last line. EROFS has no
    // image here to mount, so the check is that the guest kernel registered it.
    const SCRIPT: &str = "mkdir /tmp/u /tmp/w /tmp/m; \
        mount -t overlay overlay -o lowerdir=/sbin,upperdir=/tmp/u,workdir=/tmp/w /tmp/m; \
        echo \"OV-MNT=$?\"; echo \"OV-LOWER=$(head -n 1 /tmp/m/vivid-init)\"; \
        echo ov-data-$((6*7)) >> /tmp/m/vivid-init; \
        echo \"OV-UPPER=$(tail -n 1 /tmp/u/vivid-init)\"; \
        echo \"OV-ROOT=$(tail -n 1 /sbin/vivid-init)\"; \
        while read a b; do [ \"$a\" = erofs ] && echo \"FS-BLOCK=$a\"; done < /proc/filesystems; \
        echo OV\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "overlay");
    let text = run_guest_script(&image_path, rootfs_file, SCRIPT, b"OV-DONE");
    for needle in [
        "OV-MNT=0",
        "OV-LOWER=#!/bin/sh",
        "OV-UPPER=ov-data-42",
        "OV-ROOT=exec /bin/sh",
        "FS-BLOCK=erofs",
    ] {
        assert!(
            text.contains(needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
}

// ---------------------------------------------------------------------------
// Extra block devices after the root disk
// ---------------------------------------------------------------------------

/// Creates `path` as a zero-filled disk of `sectors` sectors with `line` at each of `marked`
/// sectors, for a guest to read back.
fn create_marked_disk(path: &Path, sectors: u64, marked: &[(u64, &str)]) {
    let file = File::create_new(path).expect("create disk file");
    file.set_len(sectors * 512).expect("size disk file");
    for &(sector, line) in marked {
        file.write_all_at(line.as_bytes(), sector * 512)
            .expect("write disk marker");
    }
}

fn open_disk(path: &Path, writable: bool) -> File {
    OpenOptions::new()
        .read(true)
        .write(writable)
        .open(path)
        .expect("open disk file")
}

/// The text at the start of `sector`, up to its first NUL.
fn disk_line(path: &Path, sector: u64) -> String {
    let mut buf = [0u8; 512];
    open_disk(path, false)
        .read_exact_at(&mut buf, sector * 512)
        .expect("read disk sector");
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// The name Linux gives its `index`th virtio disk: `vda` to `vdz`, then `vdaa`.
fn virtio_disk_name(index: usize) -> String {
    let letter = |n: usize| char::from(b'a' + n as u8);
    if index < 26 {
        format!("vd{}", letter(index))
    } else {
        format!("vd{}{}", letter(index / 26 - 1), letter(index % 26))
    }
}

/// The guest names the extra disks `vdb`, `vdc`, in the order given, reads each and writes the
/// writable ones; a machine with more devices than virtio slots is refused.
#[test]
fn linux_guest_reads_and_writes_extra_disks_by_name() {
    // Each disk has its own size and its own line at sector 7, so what the guest reads under a
    // name says which backend the name got; the first is read-only.
    const SCRIPT: &str = "for d in vdb vdc vdd vde; do \
        echo \"XD-$d: size=$(cat /sys/block/$d/size) ro=$(cat /sys/block/$d/ro) \
        host=$(dd if=/dev/$d bs=512 skip=7 count=1 2>/dev/null | head -n 1)\"; \
        echo guest-$d-$((6*7)) | dd of=/dev/$d bs=512 seek=3 2>/dev/null; \
        echo \"XD-$d: write=$?\"; done; sync; echo XD\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks");
    let paths: Vec<PathBuf> = (0..4)
        .map(|i| tmp.path().join(format!("extra-{i}.img")))
        .collect();
    let mut disks = Vec::new();
    for (i, path) in (0u64..).zip(&paths) {
        create_marked_disk(path, (i + 1) * 2048, &[(7, &format!("host-disk-{i}\n"))]);
        disks.push(file_disk(open_disk(path, i != 0), i == 0));
    }

    let extra = only_disks(disks);
    let text = run_guest_script_with(&image_path, rootfs_file, extra, SCRIPT, b"XD-DONE");
    for needle in [
        "XD-vdb: size=2048 ro=1 host=host-disk-0",
        "XD-vdc: size=4096 ro=0 host=host-disk-1",
        "XD-vdd: size=6144 ro=0 host=host-disk-2",
        "XD-vde: size=8192 ro=0 host=host-disk-3",
        "XD-vdb: write=1",
        "XD-vdc: write=0",
        "XD-vdd: write=0",
        "XD-vde: write=0",
    ] {
        assert!(
            text.contains(needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    assert_eq!(disk_line(&paths[0], 3), "");
    assert_eq!(disk_line(&paths[1], 3), "guest-vdc-42\n");
    assert_eq!(disk_line(&paths[2], 3), "guest-vdd-42\n");
    assert_eq!(disk_line(&paths[3], 3), "guest-vde-42\n");

    // One device more than the machine has virtio slots has no address, and the machine says
    // so instead of starting.
    let (over_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks-over");
    let disks = (0..MAX_VIRTIO_DEVICES - 1)
        .map(|i| {
            let path = over_tmp.path().join(format!("extra-{i}.img"));
            create_marked_disk(&path, 8, &[]);
            file_disk(open_disk(&path, true), false)
        })
        .collect();
    let mut kernel = File::open(&image_path).expect("open Image");
    match Arm64Machine::start(
        linux_config(rootfs_file, None, only_disks(disks)),
        &mut kernel,
    ) {
        Err(err) => assert_eq!(
            err,
            Error::Device("no virtio-mmio address available for extra disk")
        ),
        Ok(_) => panic!("a machine with more devices than virtio slots started"),
    }
}

/// An overlay with its lower on one extra disk and its upper on another: a write through it
/// lands on the upper disk and the read-only lower disk is not written.
#[test]
fn linux_overlay_of_a_lower_disk_and_an_upper_disk() {
    // The shape of a root made of two devices: a read-only lower on `vdb` and a writable
    // upper on `vdc`, both copies of the fixture's ext4 image here.
    const SCRIPT: &str = "mkdir /tmp/lo /tmp/up /tmp/m; \
        mount -t ext4 -o ro /dev/vdb /tmp/lo; echo \"OD-LO=$?\"; \
        mount -t ext4 /dev/vdc /tmp/up; echo \"OD-UP=$?\"; mkdir /tmp/up/u /tmp/up/w; \
        mount -t overlay overlay \
        -o lowerdir=/tmp/lo/sbin,upperdir=/tmp/up/u,workdir=/tmp/up/w /tmp/m; \
        echo \"OD-MNT=$?\"; echo \"OD-READ=$(head -n 1 /tmp/m/vivid-init)\"; \
        echo od-data-$((6*7)) >> /tmp/m/vivid-init; \
        echo \"OD-UPPER=$(tail -n 1 /tmp/up/u/vivid-init)\"; \
        echo \"OD-LOWER=$(tail -n 1 /tmp/lo/sbin/vivid-init)\"; \
        umount /tmp/m; umount /tmp/up; echo \"OD-UMNT=$?\"; echo OD\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "overlay-disks");
    let lower_path = tmp.path().join("lower.ext4");
    let upper_path = tmp.path().join("upper.ext4");
    fs::copy(&rootfs_path, &lower_path).expect("copy the lower image");
    fs::copy(&rootfs_path, &upper_path).expect("copy the upper image");
    let disks = vec![
        file_disk(open_disk(&lower_path, false), true),
        file_disk(open_disk(&upper_path, true), false),
    ];

    let extra = only_disks(disks);
    let text = run_guest_script_with(&image_path, rootfs_file, extra, SCRIPT, b"OD-DONE");
    for needle in [
        "OD-LO=0",
        "OD-UP=0",
        "OD-MNT=0",
        "OD-READ=#!/bin/sh",
        "OD-UPPER=od-data-42",
        "OD-LOWER=exec /bin/sh",
        "OD-UMNT=0",
    ] {
        assert!(
            text.contains(needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    let fixture = fs::read(&rootfs_path).expect("read the fixture image");
    assert!(
        fs::read(&lower_path).expect("read the lower image") == fixture,
        "the read-only lower disk was written"
    );
    let upper = fs::read(&upper_path).expect("read the upper image");
    let written = b"od-data-42\n";
    assert!(
        upper.windows(written.len()).any(|w| w == written),
        "the line written through the overlay is not on the upper disk"
    );
}

/// A Linux guest gets a mapped file as `/dev/pmem0`, mounts the filesystem on it with `dax`, runs
/// a program from it and writes to it; the host's file is not written.
#[test]
fn linux_guest_maps_a_file_as_persistent_memory() {
    // The mapped file is a copy of the fixture's ext4 image, mounted with `dax`. A program run
    // from the mount is mapped straight from the device, a file written through the mount and
    // synced (a flush request to the device) reads back, and the host's file is unchanged
    // afterwards: the mapping is private. An extra disk sits in the slot before the mapped file
    // and still answers. A second, small mapped file is `/dev/pmem1`; the guest overwrites its
    // first line and the host's file keeps its own.
    const SCRIPT: &str = "echo \"PM-SIZE=$(cat /sys/block/pmem0/size)\"; mkdir /tmp/pm; \
        mount -t ext4 -o dax /dev/pmem0 /tmp/pm; echo \"PM-MNT=$?\"; \
        while read dev dir type opts rest; do \
        [ \"$dir\" = /tmp/pm ] && echo \"PM-OPTS=$opts\"; done < /proc/mounts; \
        echo \"PM-EXEC=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\"; \
        echo pm-data-$((6*7)) > /tmp/pm/pm-file; \
        dd if=/dev/zero of=/tmp/pm/pm-synced bs=4096 count=4 conv=fsync 2>/dev/null; \
        echo \"PM-FSYNC=$?\"; \
        echo \"PM-READ=$(cat /tmp/pm/pm-file)\"; \
        echo \"PM-DISK=$(head -n 1 /dev/vdb)\"; \
        echo \"PM1-SIZE=$(cat /sys/block/pmem1/size)\"; \
        echo \"PM1-HOST=$(head -n 1 /dev/pmem1)\"; \
        echo guest-pmem1-0 > /dev/pmem1; sync; \
        echo \"PM1-GUEST=$(head -n 1 /dev/pmem1)\"; \
        umount /tmp/pm; echo \"PM-UMNT=$?\"; echo PM\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-file");
    let mapped_path = tmp.path().join("mapped.ext4");
    fs::copy(&rootfs_path, &mapped_path).expect("copy the mapped image");
    let image_len = fs::metadata(&mapped_path).expect("mapped image").len();
    let mapped_len = image_len.next_multiple_of(PMEM_ALIGN);
    open_disk(&mapped_path, true)
        .set_len(mapped_len)
        .expect("pad the mapped image");
    let before = fs::read(&mapped_path).expect("read the mapped image");
    let sectors = mapped_len / 512;
    let disk_path = tmp.path().join("disk.img");
    create_marked_disk(&disk_path, 2048, &[(0, "host-disk-0\n")]);
    let small_path = tmp.path().join("small.img");
    create_marked_disk(&small_path, PMEM_ALIGN / 512, &[(0, "host-pmem1-0\n")]);
    let extra = ExtraDevices {
        disks: vec![file_disk(open_disk(&disk_path, false), true)],
        mapped: vec![
            open_disk(&mapped_path, false).into(),
            open_disk(&small_path, false).into(),
        ],
        ..Default::default()
    };

    let text = run_guest_script_with(&image_path, rootfs_file, extra, SCRIPT, b"PM-DONE");
    for needle in [
        format!("PM-SIZE={sectors}"),
        String::from("PM-MNT=0"),
        String::from("PM-EXEC=ran-42"),
        String::from("PM-FSYNC=0"),
        String::from("PM-READ=pm-data-42"),
        String::from("PM-DISK=host-disk-0"),
        format!("PM1-SIZE={}", PMEM_ALIGN / 512),
        String::from("PM1-HOST=host-pmem1-0"),
        String::from("PM1-GUEST=guest-pmem1-0"),
        String::from("PM-UMNT=0"),
    ] {
        assert!(
            text.contains(&needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    let opts = text
        .lines()
        .find_map(|l| l.strip_prefix("PM-OPTS="))
        .expect("the guest printed the mount's options");
    assert!(
        opts.split(',').any(|o| o.trim().starts_with("dax")),
        "{opts}"
    );
    assert!(
        fs::read(&mapped_path).expect("read the mapped image") == before,
        "the guest's writes reached the mapped file"
    );
    assert_eq!(disk_line(&small_path, 0), "host-pmem1-0\n");
}

/// Whether this host lets a process watch its own memory for first touches.
fn missing_watch_available() -> bool {
    let ram = GuestRam::reserve(PMEM_ALIGN).expect("reserve");
    match ram.watch_missing(&[(0, PMEM_ALIGN)], |_, _| Ok(())) {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 Vivid missing-memory test: no kernel-mode userfaultfd");
            false
        }
        Err(err) => panic!("watch_missing: {err:?}"),
    }
}

/// Mapped memory that starts empty is supplied by its resolver where it is first touched, by
/// the guest or by the monitor, by a copy or by mapping a file, and only there.
#[test]
fn linux_guest_uses_lazily_supplied_mapped_memory() {
    const UNIT: u64 = 64 * 1024;
    const SCRIPT: &str = "echo \"LZ-SIZE=$(cat /sys/block/pmem0/size)\"; mkdir /tmp/pm; \
        echo \"LZ-TAIL=$(dd if=/dev/pmem0 bs=4096 \
        skip=$(($(cat /sys/block/pmem0/size)/8-1)) count=1 2>/dev/null | head -n 1)\"; \
        mount -t ext4 -o dax /dev/pmem0 /tmp/pm; echo \"LZ-MNT=$?\"; \
        echo \"LZ-EXEC=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\"; \
        echo lz-data-$((6*7)) > /tmp/pm/lz-file; \
        dd if=/dev/zero of=/tmp/pm/lz-synced bs=4096 count=4 conv=fsync 2>/dev/null; \
        echo \"LZ-FSYNC=$?\"; echo \"LZ-READ=$(cat /tmp/pm/lz-file)\"; \
        umount /tmp/pm; echo \"LZ-UMNT=$?\"; echo LZ\"\"-DONE\n";

    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // The image is followed by 2 MiB the filesystem does not reach, with a line in its first
    // page, which the monitor reads, and one in its last page, the device's last, which the
    // guest reads: every part of the device is the resolver's to supply, whoever touches it.
    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "lazy-mapped");
    let mapped_path = tmp.path().join("image.ext4");
    fs::copy(&rootfs_path, &mapped_path).expect("copy the image");
    let len = fs::metadata(&mapped_path)
        .expect("image")
        .len()
        .next_multiple_of(PMEM_ALIGN)
        + PMEM_ALIGN;
    let (monitor_at, tail_at) = (len - PMEM_ALIGN, len - 4096);
    let padded = open_disk(&mapped_path, true);
    padded.set_len(len).expect("pad the image");
    padded
        .write_all_at(b"lz-monitor-0\n", monitor_at)
        .expect("write the monitor's line");
    padded
        .write_all_at(b"lz-tail-0\n", tail_at)
        .expect("write the last page's line");
    let before = fs::read(&mapped_path).expect("read the image");

    let asked = Arc::new(Mutex::new(Vec::new()));
    let image = open_disk(&mapped_path, false);
    let resolve = {
        let asked = Arc::clone(&asked);
        move |memory: &MappedMemory, offset: u64, fault_len: u64| {
            asked.lock().expect("asked").push((offset, fault_len));
            let unit = offset - offset % UNIT;
            if (unit / UNIT).is_multiple_of(2) {
                let mut bytes = vec![0u8; UNIT as usize];
                image
                    .read_exact_at(&mut bytes, unit)
                    .map_err(|_| PlatformError::InvalidArgument)?;
                memory.fill(unit, &bytes)
            } else {
                memory.map_piece(unit, image.as_fd(), unit, UNIT)
            }
        }
    };
    let extra = ExtraDevices {
        mapped: vec![Mapped::Lazy(LazyMapped {
            len,
            missing: None,
            prepare: None,
            resolve: Box::new(resolve),
        })],
        ..Default::default()
    };

    // A read by the monitor of a page nobody touched waits for the resolver as a vCPU does.
    let page = dirty_page_bytes();
    let monitor_reads = |machine: &Arm64Machine| {
        let asked_for = |offset| asked.lock().expect("asked").contains(&(offset, page));
        assert!(!asked_for(monitor_at), "the monitor's page was asked for");
        let mut line = [0u8; 13];
        let start = device_memory_start(GUEST_RAM_BYTES).expect("device memory start");
        machine
            .read_guest_memory(start.checked_add(monitor_at).expect("address"), &mut line)
            .expect("read the monitor's line");
        assert_eq!(&line, b"lz-monitor-0\n");
        assert!(asked_for(monitor_at), "the resolver was not asked");
    };
    let text = run_guest_script_then(
        &image_path,
        rootfs_file,
        extra,
        SCRIPT,
        b"LZ-DONE",
        monitor_reads,
    );
    for needle in [
        format!("LZ-SIZE={}", len / 512),
        String::from("LZ-TAIL=lz-tail-0"),
        String::from("LZ-MNT=0"),
        String::from("LZ-EXEC=ran-42"),
        String::from("LZ-FSYNC=0"),
        String::from("LZ-READ=lz-data-42"),
        String::from("LZ-UMNT=0"),
    ] {
        assert!(
            text.contains(&needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }

    let asked = asked.lock().expect("asked");
    assert!(!asked.is_empty(), "the resolver was never called");
    let mut units = std::collections::BTreeSet::new();
    for &(offset, fault_len) in asked.iter() {
        assert!(
            offset.is_multiple_of(page) && fault_len == page && offset + fault_len <= len,
            "asked for {offset:#x}+{fault_len:#x} of {len:#x}"
        );
        assert!(
            units.insert(offset / UNIT),
            "asked again for the unit at {offset:#x}, which was supplied"
        );
    }
    // Both ways of supplying were used, and most of the image was never asked for.
    assert!(units.iter().any(|u| u % 2 == 0) && units.iter().any(|u| u % 2 == 1));
    assert!(
        (units.len() as u64) < len / UNIT / 2,
        "{} of {} units were asked for",
        units.len(),
        len / UNIT
    );
    assert!(
        fs::read(&mapped_path).expect("read the image") == before,
        "the guest's writes reached the image"
    );
}

/// A resolver that fails leaves its page inaccessible: the vCPU that touches it ends the machine
/// with a platform error, and stopping the machine does not hang.
#[test]
fn lazy_mapped_resolver_failure_ends_the_machine() {
    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "lazy-mapped-fails");
    let calls = Arc::new(AtomicUsize::new(0));
    let resolve = {
        let calls = Arc::clone(&calls);
        move |_: &MappedMemory, _: u64, _: u64| {
            calls.fetch_add(1, Ordering::AcqRel);
            Err(PlatformError::Backend(5))
        }
    };
    let extra = ExtraDevices {
        mapped: vec![Mapped::Lazy(LazyMapped {
            len: PMEM_ALIGN,
            missing: None,
            prepare: None,
            resolve: Box::new(resolve),
        })],
        ..Default::default()
    };
    let mut kernel = File::open(&image_path).expect("open Image");
    let mut machine = Arm64Machine::start(linux_config(rootfs_file, None, extra), &mut kernel)
        .expect("Arm64Machine::start (failing resolver)");

    let exit = machine.wait_exit(Instant::now() + LINUX_BOOT_DEADLINE);
    assert!(
        matches!(
            exit,
            Some(MachineExit::Error {
                vcpu: 0,
                exit: FatalExit::Platform(_),
            })
        ),
        "{exit:?}"
    );
    assert!(calls.load(Ordering::Acquire) >= 1);
    machine.stop();
}

/// Mapped memory supplied from another thread before the machine starts is never asked of its
/// resolver, memory supplied while the guest runs is not asked for again, and supplying what is
/// there leaves the guest's writes.
#[test]
fn mapped_memory_is_supplied_ahead_of_the_guest() {
    // Three mapped devices. The first, an ext4 image, is supplied whole before the machine
    // starts. The second is left to its resolver until the guest has read its first line, then
    // supplied whole while the guest runs. The third is a file and has nothing to supply.
    const UNIT: u64 = 64 * 1024;
    const FIRST: &str = "echo \"AH-HOST=$(head -n 1 /dev/pmem1)\"; echo AH\"\"-FIRST\n";
    const SCRIPT: &str = "mkdir /tmp/pm; mount -t ext4 -o dax /dev/pmem0 /tmp/pm; \
        echo \"AH-MNT=$?\"; echo \"AH-EXEC=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\"; \
        echo ah-data-$((6*7)) > /tmp/pm/ah-file; sync; \
        echo \"AH-READ=$(cat /tmp/pm/ah-file)\"; \
        dd if=/dev/pmem1 of=/dev/null bs=1M 2>/dev/null; echo \"AH-DD=$?\"; \
        echo \"AH-END=$(dd if=/dev/pmem1 bs=512 skip=8191 count=1 2>/dev/null | head -n 1)\"; \
        echo guest-pmem1-0 > /dev/pmem1; sync; \
        echo \"AH-GUEST=$(head -n 1 /dev/pmem1)\"; echo AH\"\"-DONE\n";

    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((kernel_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-ahead");
    let image_path = tmp.path().join("image.ext4");
    fs::copy(&rootfs_path, &image_path).expect("copy the image");
    let len = fs::metadata(&image_path)
        .expect("image")
        .len()
        .next_multiple_of(PMEM_ALIGN);
    open_disk(&image_path, true)
        .set_len(len)
        .expect("pad the image");
    let image = fs::read(&image_path).expect("read the image");
    let second_path = tmp.path().join("second.img");
    let second_len = 2 * PMEM_ALIGN;
    create_marked_disk(
        &second_path,
        second_len / 512,
        &[(0, "host-pmem1-0\n"), (8191, "host-pmem1-end\n")],
    );
    let second = fs::read(&second_path).expect("read the second device's file");
    let small_path = tmp.path().join("small.img");
    create_marked_disk(&small_path, PMEM_ALIGN / 512, &[(0, "host-pmem2-0\n")]);

    // Each resolver maps 64 KiB of its file around the touch and counts its calls.
    let lazy = |path: &Path, len: u64, calls: &Arc<AtomicUsize>| {
        let (file, calls) = (open_disk(path, false), Arc::clone(calls));
        Mapped::Lazy(LazyMapped {
            len,
            missing: None,
            prepare: None,
            resolve: Box::new(move |memory, offset, _| {
                calls.fetch_add(1, Ordering::AcqRel);
                let unit = offset - offset % UNIT;
                memory.map_piece(unit, file.as_fd(), unit, UNIT)
            }),
        })
    };
    let (image_calls, second_calls) =
        (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let cfg = mapped_cfg(
        rootfs_file,
        vec![
            lazy(&image_path, len, &image_calls),
            lazy(&second_path, second_len, &second_calls),
            open_disk(&small_path, false).into(),
        ],
    );
    let lens = [len, second_len, PMEM_ALIGN];

    let mut kernel = File::open(&kernel_path).expect("open Image");
    let prepared = Arm64Machine::build(cfg, &mut kernel).expect("Arm64Machine::build");
    let image_memory = prepared
        .mapped_memory(0)
        .expect("the first device's memory");
    let second_memory = prepared
        .mapped_memory(1)
        .expect("the second device's memory");
    assert!(
        prepared.mapped_memory(2).is_none(),
        "a device given as a file has memory to supply"
    );
    assert!(prepared.mapped_memory(3).is_none());

    let supply_whole = |memory: &MappedMemory, path: &Path, len: u64| {
        let (memory, file) = (memory.clone(), open_disk(path, false));
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = memory.map_piece(0, file.as_fd(), 0, len);
            let _ = tx.send(result);
        });
        let result = match rx.recv_timeout(LINUX_CMD_DEADLINE) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!(
                    "supplying thread timed out after {LINUX_CMD_DEADLINE:?} mapping {}",
                    path.display()
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                handle.join().expect("supplying thread panicked");
                unreachable!("supplying thread exited without sending a result");
            }
        };
        handle.join().expect("supplying thread");
        result
    };
    assert_eq!(supply_whole(&image_memory, &image_path, len), Ok(()));

    let t0 = Instant::now();
    let mut machine = prepared.start().expect("PreparedMachine::start");
    assert!(machine.mapped_memory(2).is_none());
    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", deadline) {
        guest_failure(machine, "guest shell prompt did not appear");
    }
    write_all_console_input(&machine, FIRST.as_bytes(), deadline);
    if !machine.wait_console(b"AH-FIRST", deadline) {
        guest_failure(machine, "guest did not read the second device");
    }
    let calls_before = second_calls.load(Ordering::Acquire);
    assert!(
        calls_before >= 1,
        "the second device's resolver was never called"
    );

    // The handle the running machine gives is the same memory. Some of it is there already.
    let running_memory = machine
        .mapped_memory(1)
        .expect("the second device's memory");
    assert_eq!(
        supply_whole(&running_memory, &second_path, second_len),
        Ok(())
    );
    write_all_console_input(&machine, SCRIPT.as_bytes(), deadline);
    if !machine.wait_console(b"AH-DONE", deadline) {
        guest_failure(machine, "guest script did not finish");
    }
    let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    for needle in [
        "AH-HOST=host-pmem1-0",
        "AH-MNT=0",
        "AH-EXEC=ran-42",
        "AH-READ=ah-data-42",
        "AH-DD=0",
        "AH-END=host-pmem1-end",
        "AH-GUEST=guest-pmem1-0",
    ] {
        assert!(
            text.contains(needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    assert_eq!(
        image_calls.load(Ordering::Acquire),
        0,
        "the resolver of memory supplied before the start was called"
    );
    assert_eq!(
        second_calls.load(Ordering::Acquire),
        calls_before,
        "the resolver was called for memory that had been supplied"
    );

    // Supplying again, by a mapping or by a copy, leaves what the guest wrote.
    machine.pause().expect("pause");
    let image_now = read_mapped(&machine, &lens, 0);
    let second_now = read_mapped(&machine, &lens, 1);
    assert!(image_now != image, "the guest wrote nothing to the image");
    assert!(second_now.starts_with(b"guest-pmem1-0\n"));
    assert!(second_now[14..] == second[14..]);
    let page = dirty_page_bytes();
    // The guest read all of the second device. On arm64 a read leaves a page the file's even
    // when the vCPU waited for it, so the machine's own is the one page the guest wrote.
    let kept = capture_mapped(&machine, 1, second_len);
    assert_eq!(
        kept.iter()
            .map(|(at, bytes)| (*at, bytes.len()))
            .collect::<Vec<_>>(),
        [(0, page as usize)],
        "the machine's own pages of the second device after {calls_before} calls"
    );
    assert!(kept[0].1 == second_now[..page as usize]);
    assert_eq!(supply_whole(&image_memory, &image_path, len), Ok(()));
    assert_eq!(
        supply_whole(&second_memory, &second_path, second_len),
        Ok(())
    );
    assert_eq!(second_memory.fill(0, &vec![0xaa; page as usize]), Ok(()));
    assert!(read_mapped(&machine, &lens, 0) == image_now);
    assert!(read_mapped(&machine, &lens, 1) == second_now);
    machine.resume();

    let reset_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(&machine, b"reboot -f\n", reset_deadline);
    if machine.wait_exit(reset_deadline) != Some(MachineExit::Reset) {
        guest_failure(machine, "reboot -f did not reset the machine");
    }
    machine.stop();
    drop(machine);

    // A handle does not outlive the machine's memory.
    assert_eq!(
        supply_whole(&image_memory, &image_path, len),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        second_memory.fill(0, &vec![0u8; page as usize]),
        Err(PlatformError::InvalidArgument)
    );
    assert!(
        fs::read(&image_path).expect("read the image") == image,
        "the guest's writes reached the image"
    );
    assert!(fs::read(&second_path).expect("read the second device's file") == second);
}

/// A lazy device with ranges for its resolver watches those and nothing else: the rest holds
/// what `prepare` placed and reads as zeroes elsewhere, a save leaves out the zeroes nothing was
/// placed under, and a restore from the same parts and the saved pages reads as the save did.
#[test]
fn lazy_mapped_device_watches_only_its_missing_ranges() {
    // `pmem0` is 4 MiB in four parts of 1 MiB: nothing, a file piece placed while the
    // machine is built, the range its resolver supplies, nothing. `pmem1` has no range for
    // its resolver and is placed whole. The file behind `pmem0` has a line in every part,
    // so a part that has to read as zeroes shows if the file reaches it.
    const MIB: u64 = 1 << 20;
    const LEN: u64 = 4 * MIB;
    const FILLED_AT: u64 = 3 * MIB + 4196;
    const ZEROED_AT: u64 = 3 * MIB + 2 * 4096;
    const REFUSED: Result<(), PlatformError> = Err(PlatformError::InvalidArgument);

    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((kernel_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-ranges");
    let root_path = tmp.path().join("rootfs.ext4");
    let parts_path = tmp.path().join("parts.img");
    create_marked_disk(
        &parts_path,
        LEN / 512,
        &[
            (0, "host-hole-0\n"),
            (2048, "host-resident-0\n"),
            (2056, "host-resident-1\n"),
            (4096, "host-missing-0\n"),
            (6144, "host-hole-3\n"),
        ],
    );
    let whole_path = tmp.path().join("whole.img");
    create_marked_disk(&whole_path, PMEM_ALIGN / 512, &[(0, "host-whole-0\n")]);
    let lens = [LEN, PMEM_ALIGN];
    let parts = fs::read(&parts_path).expect("read the parts file");
    let page = dirty_page_bytes();
    if page != 4096 {
        eprintln!(
            "skipping arm64 Vivid lazy ranges test: written for 4 KiB host pages, not {page}"
        );
        return;
    }
    let pages_of = |kept: &Captured| -> Captured {
        kept.iter()
            .flat_map(|(at, bytes)| {
                (*at..)
                    .step_by(page as usize)
                    .zip(bytes.chunks(page as usize).map(<[u8]>::to_vec))
            })
            .collect()
    };

    // Ranges that are not whole pages inside the device and apart from each other are
    // refused by a start, and by a restore before the saved state or RAM is looked at.
    let lazy_cfg = |missing: Vec<(u64, u64)>, prepare: Option<MappedPrepare>| {
        mapped_cfg(
            open_disk(&root_path, true),
            vec![Mapped::Lazy(LazyMapped {
                len: LEN,
                missing: Some(missing),
                prepare,
                resolve: Box::new(|_, _, _| Ok(())),
            })],
        )
    };
    for (missing, error) in [
        (vec![(0, 0)], Error::RamPieceEmpty),
        (
            vec![(1, page)],
            Error::RamPieceNotAligned {
                field: "image_offset",
                value: 1,
                align: page,
            },
        ),
        (
            vec![(0, page + 1)],
            Error::RamPieceNotAligned {
                field: "len",
                value: page + 1,
                align: page,
            },
        ),
        (
            vec![(LEN, page)],
            Error::RamPieceOutOfBounds {
                image_offset: LEN,
                len: page,
                ram_bytes: LEN,
            },
        ),
        (vec![(0, 2 * page), (page, page)], Error::RamPieceOverlap),
    ] {
        let mut kernel = File::open(&kernel_path).expect("open Image");
        let started = Arm64Machine::start(lazy_cfg(missing.clone(), None), &mut kernel);
        assert_eq!(started.err(), Some(error), "{missing:?}");
        let mut ram = CountingReader::new(&[0u8; 16]);
        let restored = Arm64Machine::restore(
            lazy_cfg(missing.clone(), None),
            b"not a saved machine",
            &mut ram,
        );
        assert_eq!(restored.err(), Some(error), "{missing:?}");
        assert_eq!(ram.bytes_read, 0);
    }
    // A `prepare` that fails is the start's error.
    let mut kernel = File::open(&kernel_path).expect("open Image");
    let failing: MappedPrepare = Box::new(|_| Err(PlatformError::Backend(5)));
    let started = Arm64Machine::start(lazy_cfg(Vec::new(), Some(failing)), &mut kernel);
    assert_eq!(
        started.err(),
        Some(Error::Platform(PlatformError::Backend(5)))
    );

    // `pmem0` as a start or a restore gives it. While the machine is built: the file piece
    // and two lines copied in, the same at a restore as at the start, then the pages `kept`
    // has outside the resolver's range over them. The resolver has the rest, in 64 KiB
    // units, with `kept` over the file.
    let parts_device = |kept: &Captured, supplied: &Arc<Mutex<Vec<(u64, bool)>>>| {
        let file = open_disk(&parts_path, false);
        let outside: Captured = pages_of(kept)
            .into_iter()
            .filter(|(at, _)| !(2 * MIB..3 * MIB).contains(at))
            .collect();
        let prepare = move |memory: &MappedMemory| {
            // Nothing is placed in the resolver's range ahead of its watch.
            assert_eq!(
                memory.map_piece(2 * MIB, file.as_fd(), 2 * MIB, RESTORE_UNIT),
                REFUSED
            );
            assert_eq!(memory.fill(2 * MIB - 2, &[1, 2, 3, 4]), REFUSED);
            // The file piece in two halves, the upper first.
            for at in [MIB + MIB / 2, MIB] {
                memory.map_piece(at, file.as_fd(), at, MIB / 2)?;
            }
            memory.fill(FILLED_AT, b"host-filled-0\n")?;
            memory.fill(ZEROED_AT, b"host-zeroed-0\n")?;
            for (at, bytes) in &outside {
                memory.fill(*at, bytes)?;
            }
            Ok(())
        };
        Mapped::Lazy(LazyMapped {
            len: LEN,
            missing: Some(vec![(2 * MIB + MIB / 2, MIB / 2), (2 * MIB, MIB / 2)]),
            prepare: Some(Box::new(prepare)),
            resolve: restoring_resolver(open_disk(&parts_path, false), kept, supplied),
        })
    };
    let whole_calls = Arc::new(AtomicUsize::new(0));
    let whole_device = || {
        let (file, calls) = (open_disk(&whole_path, false), Arc::clone(&whole_calls));
        Mapped::Lazy(LazyMapped {
            len: PMEM_ALIGN,
            missing: Some(Vec::new()),
            prepare: Some(Box::new(move |memory| {
                memory.map_piece(0, file.as_fd(), 0, PMEM_ALIGN)
            })),
            resolve: Box::new(move |_, _, _| {
                calls.fetch_add(1, Ordering::AcqRel);
                Err(PlatformError::Backend(5))
            }),
        })
    };

    let supplied = Arc::new(Mutex::new(Vec::new()));
    let cfg = mapped_cfg(
        rootfs_file,
        vec![parts_device(&Captured::new(), &supplied), whole_device()],
    );
    let mut kernel = File::open(&kernel_path).expect("open Image");
    let prepared = Arm64Machine::build(cfg, &mut kernel).expect("Arm64Machine::build");

    // Built, a handle supplies the resolver's range and nothing else.
    let memory = prepared
        .mapped_memory(0)
        .expect("the first device's memory");
    let parts_file = open_disk(&parts_path, false);
    let a_page = vec![0xaa_u8; page as usize];
    let last_unit = 3 * MIB - RESTORE_UNIT;
    assert_eq!(memory.map_piece(0, parts_file.as_fd(), 0, page), REFUSED);
    assert_eq!(
        memory.map_piece(MIB, parts_file.as_fd(), MIB, page),
        REFUSED
    );
    assert_eq!(memory.fill(3 * MIB, &a_page), REFUSED);
    assert_eq!(
        memory.map_piece(3 * MIB - page, parts_file.as_fd(), 3 * MIB - page, 2 * page),
        REFUSED
    );
    assert_eq!(
        memory.map_piece(last_unit, parts_file.as_fd(), last_unit, RESTORE_UNIT),
        Ok(())
    );
    // The two ranges given are one: a supply across where they meet is inside it.
    let meet = 2 * MIB + MIB / 2 - page;
    assert_eq!(
        memory.map_piece(meet, parts_file.as_fd(), meet, 2 * page),
        Ok(())
    );
    let whole_memory = prepared
        .mapped_memory(1)
        .expect("the second device's memory");
    let whole_file = open_disk(&whole_path, false);
    assert_eq!(
        whole_memory.map_piece(0, whole_file.as_fd(), 0, page),
        REFUSED
    );
    assert_eq!(whole_memory.fill(0, &a_page), REFUSED);

    let t0 = Instant::now();
    let mut machine = prepared.start().expect("PreparedMachine::start");
    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + LINUX_BOOT_DEADLINE;
    wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");

    // The guest reads every part, writes a line where nothing was and zeroes over the
    // first page of the file piece and over the second line copied in, and then reads the
    // whole device.
    write_all_console_input(
        &machine,
        b"z() { dd if=/dev/pmem0 bs=512 skip=$1 count=$2 2>/dev/null | /bin/busybox tr -d '\\000' | wc -c; }\n\
          l() { dd if=/dev/pmem0 bs=512 skip=$1 count=1 2>/dev/null | head -n 1; }\n\
          f() { dd if=/dev/pmem0 bs=1 skip=3149924 count=14 2>/dev/null; }\n\
          H0=$(z 0 2048); H3=$(z 6144 8); C=$(z 2048 8); R=$(l 2048); M=$(l 4096); F=$(f)\n\
          P=$(head -n 1 /dev/pmem1); Y=$(l 6160)\n\
          echo guest-hole-0 | dd of=/dev/pmem0 bs=512 seek=16 conv=notrunc 2>/dev/null\n\
          dd if=/dev/zero of=/dev/pmem0 bs=4096 seek=256 count=1 conv=notrunc 2>/dev/null\n\
          dd if=/dev/zero of=/dev/pmem0 bs=4096 seek=770 count=1 conv=notrunc 2>/dev/null\n\
          sync; dd if=/dev/pmem0 of=/dev/null bs=1M 2>/dev/null; D=$?\n\
          echo \"HO\"\"LE:H0=$H0:H3=$H3:C=$C:R=$R:M=$M:F=$F:P=$P:Y=$Y:D=$D:G=$(l 16):Z=$(z 2048 8):X=$(z 6160 8):END\"\n",
        deadline,
    );
    let line = wait_console_line_containing(&mut machine, "HOLE:", ":END", deadline, "marker");
    wait_prompt_after(&mut machine, line.as_bytes(), deadline, "HOLE");
    for (key, value) in [
        ("H0=", "0"),
        ("H3=", "0"),
        // The count is of bytes that are not zero: the file piece's first page has its line.
        ("C=", "16"),
        ("R=", "host-resident-0"),
        ("M=", "host-missing-0"),
        ("F=", "host-filled-0"),
        ("P=", "host-whole-0"),
        ("Y=", "host-zeroed-0"),
        ("D=", "0"),
        ("G=", "guest-hole-0"),
        ("Z=", "0"),
        ("X=", "0"),
    ] {
        assert_eq!(extract_field(&line, key).trim(), value, "{key} in {line:?}");
    }
    let running = machine.mapped_memory(0).expect("the first device's memory");
    assert_eq!(running.map_piece(0, parts_file.as_fd(), 0, page), REFUSED);

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    let kept = capture_mapped(&machine, 0, LEN);

    // The device's memory is its parts with what was written: zeroes where nothing was
    // placed, whatever the file holds there.
    let mut base = vec![0u8; LEN as usize];
    base[MIB as usize..3 * MIB as usize].copy_from_slice(&parts[MIB as usize..3 * MIB as usize]);
    let mut expect = base.clone();
    expect[FILLED_AT as usize..][..14].copy_from_slice(b"host-filled-0\n");
    expect[8192..][..13].copy_from_slice(b"guest-hole-0\n");
    expect[MIB as usize..][..page as usize].fill(0);
    assert!(
        read_mapped(&machine, &lens, 0) == expect,
        "pmem0 does not read as its parts with the guest's writes over them"
    );
    // What was handed over, laid over the parts, is that memory.
    overlay(&mut base, &kept);
    assert!(
        base == expect,
        "the parts with the saved pages over them are not the device's memory"
    );
    // Outside the file piece and the resolver's range the guest read every page, and
    // three are handed over: the one it wrote and the two `prepare` copied bytes into. A
    // page of zeroes where nothing was placed is not.
    let kept_pages = pages_of(&kept);
    let outside: Vec<u64> = kept_pages
        .iter()
        .map(|&(at, _)| at)
        .filter(|at| !(MIB..3 * MIB).contains(at))
        .collect();
    assert_eq!(outside, [8192, 3 * MIB + 4096, ZEROED_AT]);
    // The pages of zeroes the guest wrote over the file piece and over the line copied in
    // are handed over: what a restore places there again is not zeroes.
    for zeroed in [MIB, ZEROED_AT] {
        assert!(
            kept_pages
                .iter()
                .any(|(at, bytes)| *at == zeroed && bytes.iter().all(|&byte| byte == 0)),
            "the zeroed page at {zeroed:#x} was not handed over"
        );
    }
    assert!(
        capture_mapped(&machine, 1, PMEM_ALIGN).is_empty(),
        "a device that was only read handed pages over"
    );
    // The resolver was asked for its range only, and not for the unit supplied ahead.
    let in_its_range = |supplied: &Arc<Mutex<Vec<(u64, bool)>>>| {
        let units: Vec<u64> = supplied
            .lock()
            .expect("supplied")
            .iter()
            .map(|&(unit, _)| unit)
            .collect();
        assert!(
            !units.is_empty() && units.iter().all(|unit| (2 * MIB..3 * MIB).contains(unit)),
            "the resolver supplied {units:x?}"
        );
        units
    };
    assert!(!in_its_range(&supplied).contains(&last_unit));
    assert_eq!(whole_calls.load(Ordering::Acquire), 0);
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert_eq!(
        memory.map_piece(last_unit, parts_file.as_fd(), last_unit, RESTORE_UNIT),
        REFUSED
    );
    assert!(fs::read(&parts_path).expect("read the parts file") == parts);

    // A restore gives the same parts and the saved pages, and the guest reads what it
    // read before.
    let supplied = Arc::new(Mutex::new(Vec::new()));
    let cfg = mapped_cfg(
        open_disk(&root_path, true),
        vec![parts_device(&kept, &supplied), whole_device()],
    );
    let mut machine = Arm64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with the saved mapped memory")
        .start()
        .expect("start the restored machine");
    let deadline = Instant::now() + LINUX_BOOT_DEADLINE;
    write_all_console_input(
        &machine,
        b"echo 3 > /proc/sys/vm/drop_caches\n\
          echo \"AG\"\"AIN:G=$(l 16):Z=$(z 2048 8):X=$(z 6160 8):S=$(l 2056):M=$(l 4096):F=$(f):P=$(head -n 1 /dev/pmem1):END\"\n",
        deadline,
    );
    let line = wait_console_line_containing(&mut machine, "AGAIN:", ":END", deadline, "marker");
    wait_prompt_after(&mut machine, line.as_bytes(), deadline, "AGAIN");
    for (key, value) in [
        ("G=", "guest-hole-0"),
        ("Z=", "0"),
        ("X=", "0"),
        ("S=", "host-resident-1"),
        ("M=", "host-missing-0"),
        ("F=", "host-filled-0"),
        ("P=", "host-whole-0"),
    ] {
        assert_eq!(extract_field(&line, key).trim(), value, "{key} in {line:?}");
    }
    machine.pause().expect("pause");
    assert!(
        read_mapped(&machine, &lens, 0) == expect,
        "the restored pmem0 does not read as it did at the save"
    );
    in_its_range(&supplied);
    assert_eq!(whole_calls.load(Ordering::Acquire), 0);
    assert_eq!(machine.stop(), MachineExit::Stopped);
}

/// What `save_mapped` handed over for one device, in the order given.
type Captured = Vec<(u64, Vec<u8>)>;

/// Runs `save_mapped` on a paused machine and checks the shape of what it hands over: whole host
/// pages inside the device, in ascending order.
fn capture_mapped(machine: &Arm64Machine, index: usize, len: u64) -> Captured {
    let page = dirty_page_bytes();
    let mut captured = Captured::new();
    let mut end = 0;
    machine
        .save_mapped(index, &mut |offset, bytes| {
            let bytes_len = bytes.len() as u64;
            assert!(
                offset >= end
                    && offset.is_multiple_of(page)
                    && bytes_len != 0
                    && bytes_len.is_multiple_of(page)
                    && offset + bytes_len <= len,
                "save_mapped gave {offset:#x}+{bytes_len:#x} after {end:#x} of {len:#x}"
            );
            end = offset + bytes_len;
            captured.push((offset, bytes.to_vec()));
            Ok(())
        })
        .expect("save_mapped");
    captured
}

fn overlay(image: &mut [u8], captured: &Captured) {
    for (offset, bytes) in captured {
        image[*offset as usize..][..bytes.len()].copy_from_slice(bytes);
    }
}

fn captured_holds(captured: &Captured, needle: &[u8]) -> bool {
    captured
        .iter()
        .any(|(_, bytes)| bytes.windows(needle.len()).any(|w| w == needle))
}

/// The memory of the `index`th mapped device of a machine whose devices are `lens` long.
fn read_mapped(machine: &Arm64Machine, lens: &[u64], index: usize) -> Vec<u8> {
    let start = device_memory_start(GUEST_RAM_BYTES).expect("device memory start");
    let before: u64 = lens[..index].iter().sum();
    let mut memory = vec![0u8; lens[index] as usize];
    machine
        .read_guest_memory(
            start.checked_add(before).expect("mapped device address"),
            &mut memory,
        )
        .expect("read a mapped device's memory");
    memory
}

const RESTORE_UNIT: u64 = 64 * 1024;

/// A resolver for memory that reads as `file` with `captured` over it. A 64 KiB unit that holds
/// a captured page is copied in, any other is mapped from the file; each unit supplied is noted
/// in `supplied` with whether it was copied.
fn restoring_resolver(
    file: File,
    captured: &Captured,
    supplied: &Arc<Mutex<Vec<(u64, bool)>>>,
) -> MappedResolver {
    let captured = captured.clone();
    let supplied = Arc::clone(supplied);
    Box::new(move |memory, offset, _| {
        let unit = offset - offset % RESTORE_UNIT;
        let mut bytes = vec![0u8; RESTORE_UNIT as usize];
        file.read_exact_at(&mut bytes, unit)
            .map_err(|_| PlatformError::InvalidArgument)?;
        let mut copied = false;
        for (start, page) in &captured {
            let end = start + page.len() as u64;
            let (from, to) = ((*start).max(unit), end.min(unit + RESTORE_UNIT));
            if from < to {
                bytes[(from - unit) as usize..(to - unit) as usize]
                    .copy_from_slice(&page[(from - start) as usize..(to - start) as usize]);
                copied = true;
            }
        }
        supplied.lock().expect("supplied").push((unit, copied));
        if copied {
            memory.fill(unit, &bytes)
        } else {
            memory.map_piece(unit, file.as_fd(), unit, RESTORE_UNIT)
        }
    })
}

fn mapped_cfg(root: File, mapped: Vec<Mapped>) -> MachineConfig {
    let extra = ExtraDevices {
        mapped,
        ..Default::default()
    };
    linux_config(root, None, extra)
}

/// A mapped file the guest cannot map or the machine cannot place is refused by a start and by a
/// restore, and a save keeps nothing of mapped memory that was only read.
#[test]
fn mapped_file_length_is_checked_and_memory_only_read_is_not_saved() {
    const BAD_LENGTH: Error =
        Error::Device("a mapped file's length is not a non-zero multiple of 2 MiB");
    const TOO_LONG: Error =
        Error::Device("a mapped file does not fit in the guest's address space");

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-file-checks");
    let root_path = tmp.path().join("rootfs.ext4");
    let mapped_path = tmp.path().join("mapped.img");
    File::create_new(&mapped_path).expect("create the mapped file");
    let make_cfg = |root: File, mapped_len: u64| {
        let mapped = open_disk(&mapped_path, true);
        mapped.set_len(mapped_len).expect("size the mapped file");
        if mapped_len != 0 {
            mapped
                .write_all_at(b"host-mapped-0\n", 0)
                .expect("mark the mapped file");
        }
        mapped_cfg(root, vec![mapped.into()])
    };

    // Refused for what the configuration asks: by a start, and by a restore before the saved
    // state or RAM is looked at. The last length would end above the guest's physical address
    // limit; that file is sparse and takes no space on the host.
    let start = device_memory_start(GUEST_RAM_BYTES).expect("device memory start");
    let too_long = IPA_LIMIT - start.raw() + PMEM_ALIGN;
    for (len, refusal) in [
        (0, BAD_LENGTH),
        (4096, BAD_LENGTH),
        (PMEM_ALIGN - 4096, BAD_LENGTH),
        (PMEM_ALIGN + 4096, BAD_LENGTH),
        (too_long, TOO_LONG),
    ] {
        let mut kernel = File::open(&image_path).expect("open Image");
        let started = Arm64Machine::start(make_cfg(open_disk(&root_path, true), len), &mut kernel);
        assert_eq!(started.err().as_ref(), Some(&refusal), "length {len}");

        let mut ram = CountingReader::new(&[0u8; 16]);
        let restored = Arm64Machine::restore(
            make_cfg(open_disk(&root_path, true), len),
            b"not a saved machine",
            &mut ram,
        );
        assert_eq!(restored.err().as_ref(), Some(&refusal), "length {len}");
        assert_eq!(ram.bytes_read, 0);
        let restored = Arm64Machine::restore_mapped(
            make_cfg(open_disk(&root_path, true), len),
            b"not a saved machine",
            &[],
        );
        assert_eq!(restored.err().as_ref(), Some(&refusal), "length {len}");
    }

    let mut kernel = File::open(&image_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(make_cfg(rootfs_file, PMEM_ALIGN), &mut kernel)
        .expect("Arm64Machine::start (mapped file checks)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"echo \"RE\"\"AD:L=$(head -n 1 /dev/pmem0):END\"\n",
        deadline,
    );
    let read = wait_console_line_containing(&mut machine, "READ:", ":END", deadline, "read marker");
    assert_eq!(extract_field(&read, "L="), "host-mapped-0");

    // A device may be handed a buffer in the mapped file's memory, so the monitor reads it like
    // RAM, at the address the layout gives the first mapped file.
    let memory = read_mapped(&machine, &[PMEM_ALIGN], 0);
    assert_eq!(&memory[..14], b"host-mapped-0\n");

    let refused = machine.save_mapped(0, &mut |_, _| panic!("handed a page while running"));
    assert_eq!(refused, Err(Error::NotPaused));
    machine.pause().expect("pause");
    let refused = machine.save_mapped(1, &mut |_, _| panic!("handed a page of no device"));
    assert_eq!(
        refused,
        Err(Error::Device("no mapped device at this index"))
    );
    // The guest's driver, the guest's read and the monitor's read all left the pages the file's
    // own, so there is nothing to keep, and the machine saves like any other.
    assert_eq!(capture_mapped(&machine, 0, PMEM_ALIGN), Captured::new());
    machine.save_state().expect("save_state");
    machine.resume();
    machine.stop();
}

/// A save hands over the mapped memory the guest wrote. A machine restored with resolvers that
/// supply the files with those pages over them keeps its mount and its open file, and its own
/// save keeps what it holds alone.
#[test]
fn snapshot_and_restore_keep_mapped_memory() {
    if !kvm_available() || !missing_watch_available() {
        return;
    }
    let Some((kernel_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    // `pmem0` is a copy of the fixture's ext4 image, `pmem1` a small file with one line.
    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-snapshot");
    let root_path = tmp.path().join("rootfs.ext4");
    let image_path = tmp.path().join("image.ext4");
    fs::copy(&rootfs_path, &image_path).expect("copy the image");
    let len = fs::metadata(&image_path)
        .expect("image")
        .len()
        .next_multiple_of(PMEM_ALIGN);
    open_disk(&image_path, true)
        .set_len(len)
        .expect("pad the image");
    let small_path = tmp.path().join("small.img");
    create_marked_disk(&small_path, PMEM_ALIGN / 512, &[(0, "host-pmem1-0\n")]);
    let lens = [len, PMEM_ALIGN];
    let image = fs::read(&image_path).expect("read the image");
    let small = fs::read(&small_path).expect("read the small file");
    let image_file = || Mapped::from(open_disk(&image_path, false));
    let small_file = || Mapped::from(open_disk(&small_path, false));

    let mut kernel = File::open(&kernel_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(
        mapped_cfg(rootfs_file, vec![image_file(), small_file()]),
        &mut kernel,
    )
    .expect("Arm64Machine::start (mapped snapshot)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );

    // The guest has the filesystem mounted with `dax`, a file it wrote there open on fd 4, and
    // its own first line on `pmem1`.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"mkdir /tmp/pm; mount -t ext4 -o dax /dev/pmem0 /tmp/pm; M=$?\n\
          echo before-$((6*7)) > /tmp/pm/kept; sync\n\
          exec 4</tmp/pm/kept\n\
          echo guest-pmem1-0 > /dev/pmem1; sync\n\
          echo \"PR\"\"EP:M=$M:END\"\n",
        deadline,
    );
    let prep =
        wait_console_line_containing(&mut machine, "PREP:", ":END", deadline, "setup marker");
    wait_prompt_after(&mut machine, prep.as_bytes(), deadline, "PREP");
    assert_eq!(extract_field(&prep, "M="), "0");

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    let kept = [
        capture_mapped(&machine, 0, lens[0]),
        capture_mapped(&machine, 1, lens[1]),
    ];
    // An error from the sink ends the save with that error.
    let mut calls = 0;
    let failed = machine.save_mapped(0, &mut |_, _| {
        calls += 1;
        Err(Error::Io(io::ErrorKind::StorageFull))
    });
    assert_eq!(failed, Err(Error::Io(io::ErrorKind::StorageFull)));
    assert_eq!(calls, 1);

    // What was handed over, laid over the files, is the devices' memory: nothing the guest
    // wrote is missing. It is the guest's writes and little else.
    let mut expect = [image.clone(), small.clone()];
    for index in 0..2 {
        overlay(&mut expect[index], &kept[index]);
        assert!(
            read_mapped(&machine, &lens, index) == expect[index],
            "pmem{index}: the file with the saved pages over it is not the device's memory"
        );
    }
    assert!(captured_holds(&kept[0], b"before-42\n"));
    let kept_bytes: u64 = kept[0].iter().map(|(_, b)| b.len() as u64).sum();
    assert!(
        kept_bytes < lens[0] / 2,
        "{kept_bytes} of {} bytes were kept",
        lens[0]
    );
    let page = dirty_page_bytes() as usize;
    assert_eq!(kept[1].len(), 1, "{:?}", kept[1].iter().map(|k| k.0));
    assert_eq!(kept[1][0].0, 0);
    assert_eq!(kept[1][0].1.len(), page);
    assert!(kept[1][0].1.starts_with(b"guest-pmem1-0\n"));
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert!(fs::read(&image_path).expect("read the image") == image);
    assert_eq!(disk_line(&small_path, 0), "host-pmem1-0\n");

    // A machine with another list of mapped devices is not the one that was saved.
    let refused = |mapped: Vec<Mapped>, field: &'static str| {
        let cfg = mapped_cfg(open_disk(&root_path, true), mapped);
        let mut reader = CountingReader::new(&ram);
        match Arm64Machine::restore(cfg, &state, &mut reader) {
            Err(err) => assert_eq!(err, Error::SnapshotConfigMismatch { field }),
            Ok(_) => panic!("restore with a differing {field} was accepted"),
        }
        assert_eq!(reader.bytes_read, 0);
    };
    refused(Vec::new(), "extra.mapped");
    refused(vec![image_file()], "extra.mapped");
    refused(
        vec![image_file(), small_file(), small_file()],
        "extra.mapped",
    );
    refused(vec![small_file(), image_file()], "extra.mapped.len");
    refused(vec![image_file(), image_file()], "extra.mapped.len");

    // Each mapped device's saved transport is checked against the device it is restored into,
    // before any RAM is read: with the root disk's record in its place, each mapped device in
    // turn is handed the state of a block device.
    let mut pos = snapshot_section_bounds(&state)[3].0 + 7 + 4;
    let mut records = Vec::new();
    for _ in 0..4 {
        let len = u32::from_le_bytes(state[pos..pos + 4].try_into().expect("u32")) as usize;
        records.push(pos + 4..pos + 4 + len);
        pos += 4 + len;
    }
    for mapped_record in &records[2..] {
        assert_eq!(records[1].len(), mapped_record.len());
        let mut replaced = state.clone();
        replaced.copy_within(records[1].clone(), mapped_record.start);
        let cfg = mapped_cfg(
            open_disk(&root_path, true),
            vec![image_file(), small_file()],
        );
        let mut reader = CountingReader::new(&ram);
        match Arm64Machine::restore(cfg, &replaced, &mut reader) {
            Err(Error::SnapshotMalformed(_)) => {}
            Err(err) => panic!("replaced mapped transport: unexpected error {err:?}"),
            Ok(_) => panic!("a block device's state for a mapped device was accepted"),
        }
        assert_eq!(reader.bytes_read, 0);
    }

    // The restored machine's mapped memory starts empty. Each resolver supplies what its file
    // holds with the saved pages over it.
    let supplied = [
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    ];
    let cfg = mapped_cfg(
        open_disk(&root_path, true),
        vec![
            Mapped::Lazy(LazyMapped {
                len: lens[0],
                missing: None,
                prepare: None,
                resolve: restoring_resolver(open_disk(&image_path, false), &kept[0], &supplied[0]),
            }),
            Mapped::Lazy(LazyMapped {
                len: lens[1],
                missing: None,
                prepare: None,
                resolve: restoring_resolver(open_disk(&small_path, false), &kept[1], &supplied[1]),
            }),
        ],
    );
    let mut machine = Arm64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with the saved mapped memory")
        .start()
        .expect("start the restored machine");

    // The open file still reads what was written before the save, a program the guest had not
    // run yet runs from the mount, the line on `pmem1` is the guest's, and a write and a flush
    // after the restore succeed.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"K=$(cat <&4)\n\
          X=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\n\
          echo 3 > /proc/sys/vm/drop_caches\n\
          P=$(head -n 1 /dev/pmem1)\n\
          echo after-$((6*7)) > /tmp/pm/later; sync; W=$?\n\
          echo \"CH\"\"K:K=$K:X=$X:P=$P:W=$W:END\"\n",
        deadline,
    );
    let chk = wait_console_line_containing(&mut machine, "CHK:", ":END", deadline, "check marker");
    wait_prompt_after(&mut machine, chk.as_bytes(), deadline, "CHK");
    assert_eq!(extract_field(&chk, "K="), "before-42");
    assert_eq!(extract_field(&chk, "X="), "ran-42");
    assert_eq!(extract_field(&chk, "P="), "guest-pmem1-0");
    assert_eq!(extract_field(&chk, "W="), "0");
    assert_eq!(
        *supplied[1].lock().expect("supplied"),
        [(0, true)],
        "the read of pmem1 after the restore did not come from its resolver"
    );

    // A second save keeps the pages this machine holds alone. The rest of a unit mapped from
    // the file is not kept, and neither is a unit nobody has touched.
    machine.pause().expect("pause");
    let before_save = supplied[0].lock().expect("supplied").clone();
    let kept_again = capture_mapped(&machine, 0, lens[0]);
    assert!(captured_holds(&kept_again, b"after-42\n"));
    let mapped_units = before_save.iter().filter(|&&(_, copied)| !copied).count() as u64;
    let mut kept_of_mapped = 0;
    for (start, bytes) in &kept_again {
        for at in (*start..start + bytes.len() as u64).step_by(page) {
            let unit = at - at % RESTORE_UNIT;
            match before_save.iter().find(|&&(u, _)| u == unit) {
                Some(&(_, copied)) => kept_of_mapped += u64::from(!copied),
                None => panic!("kept {at:#x}, in a unit that was never supplied"),
            }
        }
    }
    assert!(mapped_units != 0, "no unit was mapped from the file");
    assert!(
        kept_of_mapped * page as u64 * 2 < mapped_units * RESTORE_UNIT,
        "{kept_of_mapped} pages were kept of {mapped_units} units mapped from the file"
    );
    overlay(&mut expect[0], &kept_again);
    assert!(
        read_mapped(&machine, &lens, 0) == expect[0],
        "pmem0: the second save's pages over the first's are not the device's memory"
    );
    let units: Vec<u64> = supplied[0]
        .lock()
        .expect("supplied")
        .iter()
        .map(|&(unit, _)| unit)
        .collect();
    let distinct: std::collections::BTreeSet<u64> = units.iter().copied().collect();
    assert_eq!(units.len(), distinct.len(), "a unit was supplied twice");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert!(fs::read(&image_path).expect("read the image") == image);
    assert_eq!(disk_line(&small_path, 0), "host-pmem1-0\n");
}

/// Scratch probe, not for a pull request: what a second task in a one-vCPU guest gets done while
/// a first waits for a cold page of lazily supplied mapped memory, by who touches the page.
/// A machine saved with extra disks is restored only into the same list of disks, and the
/// restored guest goes on reading and writing them.
#[test]
fn snapshot_and_restore_keep_extra_disks() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks-snapshot");
    let root_path = tmp.path().join("rootfs.ext4");
    let ro_path = tmp.path().join("ro.img");
    let rw_path = tmp.path().join("rw.img");
    // Sector 2000 of the read-only disk is far from anything the guest reads before the save,
    // so reading it afterwards is a request to the restored device.
    create_marked_disk(&ro_path, 4096, &[(2000, "host-ro-2000\n")]);
    create_marked_disk(&rw_path, 2048, &[(0, "host-rw-0\n"), (1, "host-rw-1\n")]);
    let ro_disk = || file_disk(open_disk(&ro_path, false), true);
    let rw_disk = || file_disk(open_disk(&rw_path, true), false);

    let mut kernel = File::open(&image_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(
        linux_config(rootfs_file, None, only_disks(vec![ro_disk(), rw_disk()])),
        &mut kernel,
    )
    .expect("Arm64Machine::start (extra disks snapshot)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );

    // The guest keeps `vdc` open on fd 4, one sector in, and has written sector 3.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"exec 4</dev/vdc\n\
          S0=$(dd bs=512 count=1 <&4 2>/dev/null | head -n 1)\n\
          echo before-$((6*7)) | dd of=/dev/vdc bs=512 seek=3 2>/dev/null; W0=$?; sync\n\
          echo \"PR\"\"EP:S0=$S0:W0=$W0:END\"\n",
        deadline,
    );
    let prep =
        wait_console_line_containing(&mut machine, "PREP:", ":END", deadline, "setup marker");
    wait_prompt_after(&mut machine, prep.as_bytes(), deadline, "PREP");
    assert_eq!(extract_field(&prep, "S0="), "host-rw-0");
    assert_eq!(extract_field(&prep, "W0="), "0");

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert_eq!(disk_line(&rw_path, 3), "before-42\n");

    // A machine with another list of extra disks is not the one that was saved.
    let refused = |disks: Vec<Block<Box<dyn BlockBackend>>>, field: &'static str| {
        let cfg = linux_config(open_disk(&root_path, true), None, only_disks(disks));
        match Arm64Machine::restore(cfg, &state, &mut Cursor::new(&ram)) {
            Err(err) => assert_eq!(err, Error::SnapshotConfigMismatch { field }),
            Ok(_) => panic!("restore with a differing {field} was accepted"),
        }
    };
    refused(Vec::new(), "extra.disks");
    refused(vec![ro_disk()], "extra.disks");
    refused(vec![rw_disk(), ro_disk()], "extra.disks.sectors");
    refused(
        vec![file_disk(open_disk(&ro_path, true), false), rw_disk()],
        "extra.disks.read_only",
    );
    let small_queue = Block::new(
        Box::new(FileBlockBackend::new(open_disk(&rw_path, true)).expect("FileBlockBackend"))
            as Box<dyn BlockBackend>,
        false,
        128,
    )
    .expect("Block::new");
    refused(vec![ro_disk(), small_queue], "extra.disks.queue_size");

    // Each extra disk's saved transport is checked against the disk it is restored into, before
    // any RAM is read: with the two records exchanged, the writable disk is handed the
    // read-only feature it never offered.
    let mut pos = snapshot_section_bounds(&state)[3].0 + 7 + 4;
    let mut records = Vec::new();
    for _ in 0..4 {
        let len = u32::from_le_bytes(state[pos..pos + 4].try_into().expect("u32")) as usize;
        records.push(pos + 4..pos + 4 + len);
        pos += 4 + len;
    }
    assert_eq!(records[2].len(), records[3].len());
    let mut exchanged = state.clone();
    exchanged[records[2].clone()].copy_from_slice(&state[records[3].clone()]);
    exchanged[records[3].clone()].copy_from_slice(&state[records[2].clone()]);
    let cfg = linux_config(
        open_disk(&root_path, true),
        None,
        only_disks(vec![ro_disk(), rw_disk()]),
    );
    let mut reader = CountingReader::new(&ram);
    match Arm64Machine::restore(cfg, &exchanged, &mut reader) {
        Err(Error::SnapshotMalformed(_)) => {}
        Err(err) => panic!("exchanged disk transports: unexpected error {err:?}"),
        Ok(_) => panic!("restore with exchanged disk transports was accepted"),
    }
    assert_eq!(reader.bytes_read, 0);

    let cfg = linux_config(
        open_disk(&root_path, true),
        None,
        only_disks(vec![ro_disk(), rw_disk()]),
    );
    let mut machine = Arm64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with the saved disks")
        .start()
        .expect("start the restored machine");

    // The open file is still one sector in, the read-only disk answers a read it has not served
    // before, and a write to the writable disk reaches its file.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"S1=$(dd bs=512 count=1 <&4 2>/dev/null | head -n 1)\n\
          R=$(dd if=/dev/vdb bs=512 skip=2000 count=1 2>/dev/null | head -n 1)\n\
          echo after-$((6*7)) | dd of=/dev/vdc bs=512 seek=5 2>/dev/null; W1=$?; sync\n\
          echo \"CH\"\"K:S1=$S1:R=$R:W1=$W1:END\"\n",
        deadline,
    );
    let chk = wait_console_line_containing(&mut machine, "CHK:", ":END", deadline, "check marker");
    assert_eq!(extract_field(&chk, "S1="), "host-rw-1");
    assert_eq!(extract_field(&chk, "R="), "host-ro-2000");
    assert_eq!(extract_field(&chk, "W1="), "0");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert_eq!(disk_line(&rw_path, 3), "before-42\n");
    assert_eq!(disk_line(&rw_path, 5), "after-42\n");
}

/// Every virtio slot the arm64 machine has is in use: the console, the root disk, the agent
/// channel, and disks up to the last slot. The guest finds the channel third and the disks
/// after it in the order given, and the machine is saved and restored with its last disk still
/// answering.
#[test]
fn linux_machine_with_every_virtio_slot_in_use_runs_and_is_restored() {
    const SCRIPT: &str = "echo \"FS-CH\"\"AN=$(cat /sys/bus/virtio/devices/virtio2/device)\"; \
        for b in /sys/block/vd*; do d=${b##*/}; [ $d = vda ] && continue; \
        echo \"FS-$d: size=$(cat $b/size) \
        host=$(dd if=/dev/$d bs=512 skip=7 count=1 2>/dev/null | head -n 1)\"; done; \
        echo FS\"\"-DONE\n";

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "every-slot");
    let root_path = tmp.path().join("rootfs.ext4");
    let count = MAX_VIRTIO_DEVICES as usize - 3;
    let paths: Vec<PathBuf> = (0..count)
        .map(|i| tmp.path().join(format!("extra-{i}.img")))
        .collect();
    // Each disk has its own size and its own line at sector 7. Sector 2000 of the last one is
    // far from anything the guest reads before the save.
    for (i, path) in (0u64..).zip(&paths) {
        create_marked_disk(path, 2048 + 8 * i, &[(7, &format!("host-disk-{i}\n"))]);
    }
    let last_path = &paths[count - 1];
    open_disk(last_path, true)
        .write_all_at(b"host-late-2000\n", 2000 * 512)
        .expect("write the late marker");
    let last = virtio_disk_name(count);
    let config = |root: File| {
        let disks = paths
            .iter()
            .map(|path| file_disk(open_disk(path, true), false))
            .collect();
        linux_config(root, Some(AgentChannelConfig::default()), only_disks(disks))
    };

    let mut kernel = File::open(&image_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(config(rootfs_file), &mut kernel)
        .expect("Arm64Machine::start (every slot)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(&machine, SCRIPT.as_bytes(), deadline);
    wait_prompt_after(&mut machine, b"FS-DONE", deadline, "the list of disks");
    let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    assert!(
        text.contains("FS-CHAN=0x0003"),
        "the third device is not the channel\n--- hvc0 ---\n{text}"
    );
    for (i, sectors) in (0..count).zip((2048u64..).step_by(8)) {
        let needle = format!(
            "FS-{}: size={sectors} host=host-disk-{i}",
            virtio_disk_name(i + 1)
        );
        assert!(
            text.contains(&needle),
            "the guest did not print {needle}\n--- hvc0 ---\n{text}"
        );
    }
    assert!(
        !text.contains(&format!("FS-{}:", virtio_disk_name(count + 1))),
        "the guest has a disk more than it was given\n--- hvc0 ---\n{text}"
    );

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let mut machine = Arm64Machine::restore(
        config(open_disk(&root_path, true)),
        &state,
        &mut Cursor::new(&ram),
    )
    .expect("restore with every slot in use")
    .start()
    .expect("start the restored machine");

    // The disk in the last slot answers a read it has not served before and takes a write.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    let check = format!(
        "L=$(dd if=/dev/{last} bs=512 skip=2000 count=1 2>/dev/null | head -n 1)\n\
         echo after-$((6*7)) | dd of=/dev/{last} bs=512 seek=3 2>/dev/null; W=$?; sync\n\
         echo \"FS\"\"CHK:L=$L:W=$W:END\"\n"
    );
    write_all_console_input(&machine, check.as_bytes(), deadline);
    let chk =
        wait_console_line_containing(&mut machine, "FSCHK:", ":END", deadline, "check marker");
    assert_eq!(extract_field(&chk, "L="), "host-late-2000");
    assert_eq!(extract_field(&chk, "W="), "0");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);
    assert_eq!(disk_line(last_path, 3), "after-42\n");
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
            initrd: None,
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(block),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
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
        b"echo 3 > /proc/sys/vm/drop_caches && dd if=/dev/vda bs=512 count=1 >/dev/null 2>&1 && echo BLK-AFTER-RESUME-$((3*7))\n",
        resume_deadline,
    );
    if !machine.wait_console(b"BLK-AFTER-RESUME-21", resume_deadline) {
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

// ---------------------------------------------------------------------------
// Snapshot/restore test helpers
// ---------------------------------------------------------------------------

struct CountingReader<'a> {
    inner: Cursor<&'a [u8]>,
    bytes_read: usize,
}

impl<'a> CountingReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            inner: Cursor::new(data),
            bytes_read: 0,
        }
    }
}

impl Read for CountingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes_read += n;
        Ok(n)
    }
}

struct SliceBlockBackend {
    disk: Arc<Vec<u8>>,
}

impl BlockBackend for SliceBlockBackend {
    fn len(&self) -> u64 {
        self.disk.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
        let slice = self
            .disk
            .get(start..end)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "past end of disk"))?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only disk",
        ))
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

fn make_pattern_disk(sectors: usize) -> Vec<u8> {
    let mut disk = vec![0u8; sectors * 512];
    for s in 0..sectors {
        for w in 0..64usize {
            let val: u64 = ((s as u64 + 1) << 40)
                ^ ((w as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))
                ^ 0x517c_c1b7_2722_0a95;
            let off = s * 512 + w * 8;
            disk[off..off + 8].copy_from_slice(&val.to_le_bytes());
        }
    }
    disk
}

fn make_block(
    disk: &Arc<Vec<u8>>,
    read_only: bool,
    queue_size: u16,
) -> Block<Box<dyn BlockBackend>> {
    Block::new(
        Box::new(SliceBlockBackend {
            disk: Arc::clone(disk),
        }) as Box<dyn BlockBackend>,
        read_only,
        queue_size,
    )
    .expect("Block::new")
}

fn snapshot_section_bounds(blob: &[u8]) -> [(usize, usize); 5] {
    let mut pos = 44usize;
    let mut bounds = [(0usize, 0usize); 5];
    for slot in &mut bounds {
        let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().expect("section len")) as usize;
        let start = pos + 4;
        let end = start + len;
        *slot = (start, end);
        pos = end;
    }
    assert_eq!(pos, blob.len(), "snapshot sections must cover entire blob");
    bounds
}

fn write_vq_desc(buf: &mut [u8], desc_idx: usize, addr: u64, len: u32, flags: u16, next: u16) {
    let off = desc_idx * 16;
    buf[off..off + 8].copy_from_slice(&addr.to_le_bytes());
    buf[off + 8..off + 12].copy_from_slice(&len.to_le_bytes());
    buf[off + 12..off + 14].copy_from_slice(&flags.to_le_bytes());
    buf[off + 14..off + 16].copy_from_slice(&next.to_le_bytes());
}

fn encode_blk_hdr(req_type: u32, sector: u64) -> [u8; 16] {
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&req_type.to_le_bytes());
    hdr[8..16].copy_from_slice(&sector.to_le_bytes());
    hdr
}

fn emit_virtio_mmio_write(code: &mut Asm64, base_reg: u32, offset: u64, val: u32) {
    code.mov_u32(1, val);
    code.str_w(1, base_reg, offset as u32);
}

fn emit_virtio_queue_setup(
    code: &mut Asm64,
    base_reg: u32,
    queue_sel: u32,
    queue_size: u32,
    desc_addr: u64,
    avail_addr: u64,
    used_addr: u64,
) {
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_SEL, queue_sel);
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_NUM, queue_size);
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_DESC_LOW, desc_addr as u32);
    emit_virtio_mmio_write(
        code,
        base_reg,
        REG_QUEUE_DESC_HIGH,
        (desc_addr >> 32) as u32,
    );
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_DRIVER_LOW, avail_addr as u32);
    emit_virtio_mmio_write(
        code,
        base_reg,
        REG_QUEUE_DRIVER_HIGH,
        (avail_addr >> 32) as u32,
    );
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_DEVICE_LOW, used_addr as u32);
    emit_virtio_mmio_write(
        code,
        base_reg,
        REG_QUEUE_DEVICE_HIGH,
        (used_addr >> 32) as u32,
    );
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_READY, 1);
}

fn emit_hex_nibbles(
    code: &mut Asm64,
    val_reg: u32,
    dst_reg: u32,
    lut_reg: u32,
    mask_f_reg: u32,
    count: usize,
) {
    for i in (0..count).rev() {
        code.movz_x(3, (i * 4) as u16, 0);
        code.lsr_x_reg(2, val_reg, 3);
        code.and_x_reg(2, 2, mask_f_reg);
        code.ldrb_reg(2, lut_reg, 2);
        code.strb_post(2, dst_reg, 1);
    }
}

struct SnapshotRoundTripGuest {
    image: Vec<u8>,
    disk: Arc<Vec<u8>>,
    sector_sums: Vec<u64>,
    bsp_counter_addr: u64,
    ap_counter_addr: u64,
    blk_irq_count_addr: u64,
    con_irq_count_addr: u64,
    blk_reads_done_addr: u64,
    pending_irq_armed_addr: u64,
    error_addr: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase1Mode {
    // ACK virtio-blk InterruptStatus while GICD_ISPENDR1 keeps the SPI pending, so only
    // the restored vGICv3 can deliver it after cut 0.
    GicPendingOnly,
    // Keep virtio-blk InterruptStatus non-zero and clear GICD_ICPENDR1, so only
    // restore_into_shared pulsing irqfd can deliver it after restore.
    DevicePendingOnly,
}

fn build_snapshot_round_trip_guest_image(
    num_sectors: usize,
    mode: Phase1Mode,
) -> SnapshotRoundTripGuest {
    assert!(num_sectors.is_power_of_two() && num_sectors <= 32);
    let sector_mask = (num_sectors - 1) as u64;
    let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
    let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();
    let con_spi = virtio_mmio_spi(0).expect("console spi");
    let blk_spi = virtio_mmio_spi(1).expect("block spi");
    assert!(con_spi < 4 && blk_spi < 4);
    let con_intid = 32 + con_spi;
    let blk_intid = 32 + blk_spi;

    const Q_SIZE: u32 = 16;
    const IMAGE_SIZE: u64 = 0x2_0000;
    const SEC_OFF: usize = 0x1000;
    const VBAR_OFF: usize = 0x2000;
    const IRQ_HANDLER_OFF: usize = 0x3000;
    const SYNC_HANDLER_OFF: usize = 0x3800;
    const STACK_TOP_OFF: usize = 0x5000;
    const DATA_OFF: usize = 0x5000;
    const BLK_DESC_OFF: usize = 0x6000;
    const BLK_AVAIL_OFF: usize = 0x7000;
    const BLK_USED_OFF: usize = 0x8000;
    const BLK_BUF_OFF: usize = 0x9000;
    const CON_RX_DESC_OFF: usize = 0xa000;
    const CON_RX_AVAIL_OFF: usize = 0xb000;
    const CON_RX_USED_OFF: usize = 0xc000;
    const CON_RX_BUF_OFF: usize = 0xd000;
    const CON_TX_DESC_OFF: usize = 0xe000;
    const CON_TX_AVAIL_OFF: usize = 0xf000;
    const CON_TX_USED_OFF: usize = 0x1_0000;
    const CON_TX_BUF_OFF: usize = 0x1_1000;

    let base = RAM_BASE.raw();
    let sec_entry = base + SEC_OFF as u64;
    let vbar_addr = base + VBAR_OFF as u64;
    let stack_top = base + STACK_TOP_OFF as u64;
    let bsp_counter_addr = base + DATA_OFF as u64;
    let ap_counter_addr = base + DATA_OFF as u64 + 0x08;
    let blk_irq_count_addr = base + DATA_OFF as u64 + 0x10;
    let con_irq_count_addr = base + DATA_OFF as u64 + 0x18;
    let blk_reads_done_addr = base + DATA_OFF as u64 + 0x20;
    let seq_addr = base + DATA_OFF as u64 + 0x28;
    let pending_irq_armed_addr = base + DATA_OFF as u64 + 0x30;
    let error_addr = base + DATA_OFF as u64 + 0x38;
    let hex_lut_addr = base + DATA_OFF as u64 + 0x40;
    let expected_sums_addr = base + DATA_OFF as u64 + 0x100;

    let blk_desc_addr = base + BLK_DESC_OFF as u64;
    let blk_avail_addr = base + BLK_AVAIL_OFF as u64;
    let blk_used_addr = base + BLK_USED_OFF as u64;
    let blk_hdr_addr = base + BLK_BUF_OFF as u64;
    let blk_status_addr = base + BLK_BUF_OFF as u64 + 0x100;
    let blk_data_addr = base + BLK_BUF_OFF as u64 + 0x200;

    let con_rx_desc_addr = base + CON_RX_DESC_OFF as u64;
    let con_rx_avail_addr = base + CON_RX_AVAIL_OFF as u64;
    let con_rx_used_addr = base + CON_RX_USED_OFF as u64;
    let con_rx_buf_addr = base + CON_RX_BUF_OFF as u64;
    let con_tx_desc_addr = base + CON_TX_DESC_OFF as u64;
    let con_tx_avail_addr = base + CON_TX_AVAIL_OFF as u64;
    let con_tx_used_addr = base + CON_TX_USED_OFF as u64;
    let con_tx_buf_addr = base + CON_TX_BUF_OFF as u64;

    let disk = make_pattern_disk(num_sectors);
    let mut sector_sums = Vec::with_capacity(num_sectors);
    let mut data_page = vec![0u8; 0x300];
    data_page[0x40..0x50].copy_from_slice(b"0123456789abcdef");
    for s in 0..num_sectors {
        let mut sum = 0u64;
        for w in 0..64usize {
            let off = s * 512 + w * 8;
            sum = sum.wrapping_add(u64::from_le_bytes(
                disk[off..off + 8].try_into().expect("u64"),
            ));
        }
        sector_sums.push(sum);
        data_page[0x100 + s * 8..0x100 + (s + 1) * 8].copy_from_slice(&sum.to_le_bytes());
    }

    // Pre-populated virtqueue descriptors and initial probe request.
    let mut blk_desc = vec![0u8; 16 * 16];
    write_vq_desc(&mut blk_desc, 0, blk_hdr_addr, 16, VIRTQ_DESC_F_NEXT, 1);
    write_vq_desc(
        &mut blk_desc,
        1,
        blk_data_addr,
        512,
        VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
        2,
    );
    write_vq_desc(&mut blk_desc, 2, blk_status_addr, 1, VIRTQ_DESC_F_WRITE, 0);

    let mut blk_avail = vec![0u8; 64];
    blk_avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    blk_avail[4..6].copy_from_slice(&0u16.to_le_bytes());

    let mut blk_buf = vec![0u8; 0x400];
    blk_buf[0..16].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, 0));
    blk_buf[0x100] = 0xff;

    let mut con_rx_desc = vec![0u8; 16 * 16];
    write_vq_desc(
        &mut con_rx_desc,
        0,
        con_rx_buf_addr,
        64,
        VIRTQ_DESC_F_WRITE,
        0,
    );
    let mut con_rx_avail = vec![0u8; 64];
    con_rx_avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    con_rx_avail[4..6].copy_from_slice(&0u16.to_le_bytes());

    let mut con_tx_desc = vec![0u8; 16 * 16];
    write_vq_desc(&mut con_tx_desc, 0, con_tx_buf_addr, 16, 0, 0);

    // Secondary vCPU (vCPU 1): spin incrementing AP_COUNTER_ADDR.
    let mut sec = Asm64::new();
    sec.mov_u64(4, ap_counter_addr);
    sec.movz_x(5, 0, 0);
    let sec_loop = sec.pos();
    sec.add_x_imm(5, 5, 1);
    sec.stlr_x(5, 4);
    sec.b_back(sec_loop);

    // Vector stubs at VBAR_OFF + 0x200 (EL1h sync) and VBAR_OFF + 0x280 (EL1h IRQ).
    let mut sync_stub = Asm64::new();
    sync_stub.emit(Asm64::b_rel(
        ((SYNC_HANDLER_OFF - (VBAR_OFF + 0x200)) / 4) as i32,
    ));
    let mut irq_stub = Asm64::new();
    irq_stub.emit(Asm64::b_rel(
        ((IRQ_HANDLER_OFF - (VBAR_OFF + 0x280)) / 4) as i32,
    ));

    // Sync exception handler: record 0xDEAD_0001 and power off loudly.
    let mut sync_handler = Asm64::new();
    sync_handler.mov_u64(1, error_addr);
    sync_handler.mov_u32(2, 0xdead_0001);
    sync_handler.stlr_x(2, 1);
    sync_handler.emit_psci_system_off();

    // IRQ handler: save x0..x3, read ICC_IAR1_EL1, ACK virtio InterruptStatus, bump counter, EOI.
    let mut irq = Asm64::new();
    irq.stp_sp_push(0, 1);
    irq.stp_sp_push(2, 3);
    irq.mrs_icc_iar1_el1(0);

    irq.cmp_w_imm(0, blk_intid);
    let not_blk = irq.b_cond_placeholder(COND_NE);
    irq.mov_u64(1, blk_base);
    irq.ldr_w(2, 1, REG_INTERRUPT_STATUS as u32);
    irq.str_w(2, 1, REG_INTERRUPT_ACK as u32);
    irq.mov_u64(1, blk_irq_count_addr);
    irq.ldr_x(2, 1, 0);
    irq.add_x_imm(2, 2, 1);
    irq.stlr_x(2, 1);
    let blk_to_eoi = irq.b_placeholder();

    let check_con = irq.pos();
    irq.patch_b_cond(not_blk, COND_NE, check_con);
    irq.cmp_w_imm(0, con_intid);
    let not_con = irq.b_cond_placeholder(COND_NE);
    irq.mov_u64(1, con_base);
    irq.ldr_w(2, 1, REG_INTERRUPT_STATUS as u32);
    irq.str_w(2, 1, REG_INTERRUPT_ACK as u32);
    irq.mov_u64(1, con_irq_count_addr);
    irq.ldr_x(2, 1, 0);
    irq.add_x_imm(2, 2, 1);
    irq.stlr_x(2, 1);

    let eoi_lbl = irq.pos();
    irq.patch_b(blk_to_eoi, eoi_lbl);
    irq.msr_icc_eoir1_el1(0);
    irq.isb();

    let done_irq = irq.pos();
    irq.patch_b_cond(not_con, COND_NE, done_irq);
    irq.ldp_sp_pop(2, 3);
    irq.ldp_sp_pop(0, 1);
    irq.eret();

    // BSP main code.
    let mut code = Asm64::new();
    code.msr_daifset(2); // keep IRQs masked during Phase 1
    code.mov_u64(1, stack_top);
    code.add_x_imm(31, 1, 0); // mov sp, x1
    code.mov_u64(1, vbar_addr);
    code.msr_vbar_el1(1);
    code.isb();

    // Wake redistributor 0 (GICR_WAKER at GIC_REDIST_ADDR + 0x14).
    code.mov_u64(2, GIC_REDIST_ADDR.raw());
    code.movz_w(3, 2, 0);
    code.ldr_w(4, 2, 0x14);
    code.bic_w_reg(4, 4, 3);
    code.str_w(4, 2, 0x14);
    let wait_waker = code.pos();
    code.ldr_w(4, 2, 0x14);
    code.tbnz_w_back(4, 2, wait_waker);

    // Configure GICv3 distributor for con_intid and blk_intid (Group 1, prio 0, edge, routed to BSP).
    let spi_mask = (1u32 << con_spi) | (1u32 << blk_spi);
    let icfgr_val = (2u32 << (2 * con_spi)) | (2u32 << (2 * blk_spi));
    code.mov_u64(1, GIC_DIST_ADDR.raw());
    code.mov_u32(4, spi_mask);
    code.str_w(4, 1, 0x084); // GICD_IGROUPR1
    code.movz_w(4, 0, 0);
    code.str_w(4, 1, 0x420); // GICD_IPRIORITYR for INTIDs 32..35
    code.mov_u32(4, icfgr_val);
    code.str_w(4, 1, 0xc08); // GICD_ICFGR2 (edge-triggered)

    code.mrs_mpidr_el1(5);
    code.mov_u64(6, 0x0000_00ff_00ff_ffff);
    code.and_x_reg(5, 5, 6);
    code.mov_u64(7, GIC_DIST_ADDR.raw() + 0x6000 + 8 * u64::from(con_intid));
    code.str_x(5, 7, 0);
    code.mov_u64(7, GIC_DIST_ADDR.raw() + 0x6000 + 8 * u64::from(blk_intid));
    code.str_x(5, 7, 0);

    code.mov_u32(4, spi_mask);
    code.str_w(4, 1, 0x104); // GICD_ISENABLER1
    code.mov_u32(4, 0x12); // ARE_NS | EnableGrp1A
    code.str_w(4, 1, 0x000); // GICD_CTLR
    code.dsb_sy();

    // GICv3 CPU system register interface.
    code.movz_x(4, 1, 0);
    code.msr_icc_sre_el1(4);
    code.isb();
    code.movz_x(4, 0xff, 0);
    code.msr_icc_pmr_el1(4);
    code.isb();
    code.movz_x(4, 1, 0);
    code.msr_icc_igrpen1_el1(4);
    code.isb();

    // Program non-default 8250 registers so serial state is exercised in snapshots.
    code.mov_u64(1, UART_ADDR.raw());
    for (reg_off, val) in [
        (3u32, 0x83u16),
        (0, 0x05),
        (1, 0x01),
        (3, 0x03),
        (2, 0x01),
        (4, 0x03),
        (7, 0x5a),
    ] {
        code.movz_w(2, val, 0);
        code.strb(2, 1, reg_off);
    }

    // Start secondary vCPU (vCPU 1, MPIDR 1) via PSCI CPU_ON.
    code.movz_x(1, 1, 0);
    code.mov_u64(2, sec_entry);
    code.movz_x(3, 0, 0);
    code.mov_u32(0, PSCI_CPU_ON_64);
    code.hvc0();

    // Save invariant pointers in callee-saved registers.
    code.mov_u64(22, hex_lut_addr);
    code.mov_u64(23, blk_base);
    code.mov_u64(24, con_base);
    code.mov_u64(25, bsp_counter_addr);
    code.mov_u64(26, sector_mask);
    code.movz_x(28, 0xf, 0);

    // Bring up virtio-blk (queue 0).
    emit_virtio_mmio_write(&mut code, 23, REG_STATUS, 0);
    emit_virtio_mmio_write(&mut code, 23, REG_STATUS, STATUS_ACKNOWLEDGE);
    emit_virtio_mmio_write(
        &mut code,
        23,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
    );
    emit_virtio_mmio_write(&mut code, 23, REG_DRIVER_FEATURES_SEL, 0);
    emit_virtio_mmio_write(&mut code, 23, REG_DRIVER_FEATURES, 0);
    emit_virtio_mmio_write(&mut code, 23, REG_DRIVER_FEATURES_SEL, 1);
    emit_virtio_mmio_write(&mut code, 23, REG_DRIVER_FEATURES, 1);
    emit_virtio_mmio_write(
        &mut code,
        23,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    emit_virtio_queue_setup(
        &mut code,
        23,
        0,
        Q_SIZE,
        blk_desc_addr,
        blk_avail_addr,
        blk_used_addr,
    );
    emit_virtio_mmio_write(
        &mut code,
        23,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );

    // Bring up virtio-console (queue 0 RX + queue 1 TX).
    emit_virtio_mmio_write(&mut code, 24, REG_STATUS, 0);
    emit_virtio_mmio_write(&mut code, 24, REG_STATUS, STATUS_ACKNOWLEDGE);
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
    );
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES_SEL, 0);
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES, 0);
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES_SEL, 1);
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES, 1);
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    emit_virtio_queue_setup(
        &mut code,
        24,
        0,
        Q_SIZE,
        con_rx_desc_addr,
        con_rx_avail_addr,
        con_rx_used_addr,
    );
    emit_virtio_queue_setup(
        &mut code,
        24,
        1,
        Q_SIZE,
        con_tx_desc_addr,
        con_tx_avail_addr,
        con_tx_used_addr,
    );
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
    emit_virtio_mmio_write(&mut code, 24, REG_QUEUE_NOTIFY, 0);

    // Phase 1 (IRQs masked): complete 1 probe block read, wait until GICD_ISPENDR1 latches
    // blk_intid, ACK virtio-blk InterruptStatus so only GICv3 holds the pending IRQ, arm host
    // flag, wait for console RX byte after cut 0 restore, then unmask IRQs.
    code.dsb_sy();
    emit_virtio_mmio_write(&mut code, 23, REG_QUEUE_NOTIFY, 0);
    let wait_probe_blk = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);
    code.mov_u64(1, blk_used_addr + 2);
    code.ldarh(2, 1);
    code.cmp_w_imm(2, 1);
    code.b_cond_back(COND_NE, wait_probe_blk);

    code.mov_u64(1, GIC_DIST_ADDR.raw());
    code.mov_u32(3, 1u32 << blk_spi);
    let wait_ispendr = code.pos();
    code.ldr_w(2, 1, 0x204); // GICD_ISPENDR1
    code.tst_w_reg(2, 3);
    code.b_cond_back(COND_EQ, wait_ispendr);

    let mut bad_dev_status: Option<usize> = None;
    let mut gic_not_cleared: Option<usize> = None;
    match mode {
        Phase1Mode::GicPendingOnly => {
            // Clear virtio-blk InterruptStatus while blk_intid stays pending in GICD_ISPENDR1.
            code.ldr_w(2, 23, REG_INTERRUPT_STATUS as u32);
            code.str_w(2, 23, REG_INTERRUPT_ACK as u32);
        }
        Phase1Mode::DevicePendingOnly => {
            // Keep virtio-blk InterruptStatus non-zero, clear blk_intid in GICD_ICPENDR1,
            // and verify through GICD_ISPENDR1 that the distributor no longer holds it.
            code.ldr_w(2, 23, REG_INTERRUPT_STATUS as u32);
            code.cmp_w_imm(2, 0);
            bad_dev_status = Some(code.b_cond_placeholder(COND_EQ));
            code.str_w(3, 1, 0x284); // GICD_ICPENDR1
            code.dsb_sy();
            code.ldr_w(2, 1, 0x204); // GICD_ISPENDR1
            code.tst_w_reg(2, 3);
            gic_not_cleared = Some(code.b_cond_placeholder(COND_NE));
        }
    }

    code.mov_u64(1, pending_irq_armed_addr);
    code.movz_x(2, 1, 0);
    code.stlr_x(2, 1);

    let wait_go = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);
    code.mov_u64(1, con_rx_used_addr + 2);
    code.ldarh(2, 1);
    code.cmp_w_imm(2, 1);
    code.b_cond_back(COND_NE, wait_go);

    // Unmask IRQs and wait for the pending block SPI to deliver before Phase 2 issues any new
    // block request; a dropped pending SPI stalls here until the host deadline.
    code.msr_daifclr(2);
    code.isb();
    code.mov_u64(1, blk_irq_count_addr);
    let wait_pending_blk_irq = code.pos();
    code.ldr_x(2, 1, 0);
    code.cbz_x_back(2, wait_pending_blk_irq);

    // Phase 2: continuous loop with IRQs enabled reading sectors, checking sums, and writing
    // self-describing 16-byte console records `XXXXXXXX:SSCCCC\n`.
    code.movz_x(19, 0, 0); // seq = 0
    code.movz_x(20, 1, 0); // blk_avail_idx = 1
    code.movz_x(21, 0, 0); // con_tx_avail_idx = 0

    let main_loop = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);

    // Prepare virtio-blk header for sector = seq & sector_mask.
    code.mov_u64(4, blk_hdr_addr);
    code.mov_u32(5, VIRTIO_BLK_T_IN);
    code.str_w(5, 4, 0);
    code.movz_w(5, 0, 0);
    code.str_w(5, 4, 4);
    code.and_x_reg(5, 19, 26);
    code.str_x(5, 4, 8);
    code.mov_u64(4, blk_status_addr);
    code.movz_w(5, 0xff, 0);
    code.strb(5, 4, 0);

    // Submit block descriptor 0 at slot (x20 & 15), increment x20, notify queue 0.
    code.and_x_reg(4, 20, 28);
    code.add_x_reg(4, 4, 4);
    code.mov_u64(5, blk_avail_addr + 4);
    code.movz_w(6, 0, 0);
    code.strh_reg(6, 5, 4);
    code.add_x_imm(20, 20, 1);
    code.mov_u64(5, blk_avail_addr + 2);
    code.stlrh(20, 5);
    code.dsb_sy();
    code.str_w(6, 23, REG_QUEUE_NOTIFY as u32);

    // Wait for BLK_USED.idx == (x20 & 0xffff).
    let wait_blk = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);
    code.mov_u64(4, blk_used_addr + 2);
    code.ldarh(5, 4);
    code.movz_x(6, 0xffff, 0);
    code.and_x_reg(6, 20, 6);
    code.cmp_w_reg(5, 6);
    code.b_cond_back(COND_NE, wait_blk);

    // Verify BLK_STATUS == VIRTIO_BLK_S_OK.
    code.mov_u64(4, blk_status_addr);
    code.ldrb(5, 4, 0);
    code.cmp_w_imm(5, u32::from(VIRTIO_BLK_S_OK));
    let bad_status = code.b_cond_placeholder(COND_NE);

    // Compute wrapping sum of 64 u64 words in BLK_DATA_ADDR and check against expected table.
    code.movz_x(27, 0, 0);
    code.mov_u64(4, blk_data_addr);
    code.movz_x(5, 64, 0);
    let sum_loop = code.pos();
    code.ldr_x(6, 4, 0);
    code.add_x_reg(27, 27, 6);
    code.add_x_imm(4, 4, 8);
    code.sub_x_imm(5, 5, 1);
    code.cbnz_x_back(5, sum_loop);

    code.and_x_reg(4, 19, 26);
    code.movz_x(5, 3, 0);
    code.lsl_x_reg(4, 4, 5);
    code.mov_u64(5, expected_sums_addr);
    code.ldr_x_reg(6, 5, 4);
    code.cmp_x_reg(27, 6);
    let bad_sum = code.b_cond_placeholder(COND_NE);

    // Increment BLK_READS_DONE_ADDR.
    code.mov_u64(4, blk_reads_done_addr);
    code.ldr_x(5, 4, 0);
    code.add_x_imm(5, 5, 1);
    code.stlr_x(5, 4);

    // Format `XXXXXXXX:SSCCCC\n` (16 bytes) into CON_TX_BUF_ADDR.
    code.mov_u64(4, con_tx_buf_addr);
    emit_hex_nibbles(&mut code, 19, 4, 22, 28, 8);
    code.movz_w(5, u16::from(b':'), 0);
    code.strb_post(5, 4, 1);
    code.and_x_reg(6, 19, 26);
    emit_hex_nibbles(&mut code, 6, 4, 22, 28, 2);
    emit_hex_nibbles(&mut code, 27, 4, 22, 28, 4);
    code.movz_w(5, u16::from(b'\n'), 0);
    code.strb_post(5, 4, 1);

    // Submit console TX descriptor 0 at slot (x21 & 15), increment x21, notify queue 1.
    code.and_x_reg(4, 21, 28);
    code.add_x_reg(4, 4, 4);
    code.mov_u64(5, con_tx_avail_addr + 4);
    code.movz_w(6, 0, 0);
    code.strh_reg(6, 5, 4);
    code.add_x_imm(21, 21, 1);
    code.mov_u64(5, con_tx_avail_addr + 2);
    code.stlrh(21, 5);
    code.dsb_sy();
    code.movz_w(6, 1, 0);
    code.str_w(6, 24, REG_QUEUE_NOTIFY as u32);

    // Wait for CON_TX_USED.idx == (x21 & 0xffff).
    let wait_con = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);
    code.mov_u64(4, con_tx_used_addr + 2);
    code.ldarh(5, 4);
    code.movz_x(6, 0xffff, 0);
    code.and_x_reg(6, 21, 6);
    code.cmp_w_reg(5, 6);
    code.b_cond_back(COND_NE, wait_con);

    // seq += 1; SEQ_ADDR = seq; repeat forever.
    code.add_x_imm(19, 19, 1);
    code.mov_u64(4, seq_addr);
    code.stlr_x(19, 4);
    code.b_back(main_loop);

    // Failure exits.
    let status_fail = code.pos();
    code.patch_b_cond(bad_status, COND_NE, status_fail);
    code.mov_u64(4, error_addr);
    code.mov_u32(5, 0xdead_0002);
    code.stlr_x(5, 4);
    code.emit_psci_system_off();

    let sum_fail = code.pos();
    code.patch_b_cond(bad_sum, COND_NE, sum_fail);
    code.mov_u64(4, error_addr);
    code.mov_u32(5, 0xdead_0003);
    code.stlr_x(5, 4);
    code.emit_psci_system_off();

    if let Some(idx) = bad_dev_status {
        let lbl = code.pos();
        code.patch_b_cond(idx, COND_EQ, lbl);
        code.mov_u64(4, error_addr);
        code.mov_u32(5, 0xdead_0004);
        code.stlr_x(5, 4);
        code.emit_psci_system_off();
    }
    if let Some(idx) = gic_not_cleared {
        let lbl = code.pos();
        code.patch_b_cond(idx, COND_NE, lbl);
        code.mov_u64(4, error_addr);
        code.mov_u32(5, 0xdead_0005);
        code.stlr_x(5, 4);
        code.emit_psci_system_off();
    }

    assert!(
        IMAGE_HEADER_SIZE + code.words().len() * 4 <= SEC_OFF,
        "main code exceeded SEC_OFF: {} bytes",
        code.words().len() * 4
    );
    let sec_bytes = sec.bytes();
    let sync_stub_bytes = sync_stub.bytes();
    let irq_stub_bytes = irq_stub.bytes();
    let irq_bytes = irq.bytes();
    let sync_bytes = sync_handler.bytes();
    assert!(sec_bytes.len() <= 0x1000);
    assert!(irq_bytes.len() <= 0x800);
    assert!(sync_bytes.len() <= 0x800);

    let image = build_arm64_image(
        0,
        IMAGE_SIZE,
        0,
        code.words(),
        &[
            (SEC_OFF, &sec_bytes),
            (VBAR_OFF + 0x200, &sync_stub_bytes),
            (VBAR_OFF + 0x280, &irq_stub_bytes),
            (IRQ_HANDLER_OFF, &irq_bytes),
            (SYNC_HANDLER_OFF, &sync_bytes),
            (DATA_OFF, &data_page),
            (BLK_DESC_OFF, &blk_desc),
            (BLK_AVAIL_OFF, &blk_avail),
            (BLK_BUF_OFF, &blk_buf),
            (CON_RX_DESC_OFF, &con_rx_desc),
            (CON_RX_AVAIL_OFF, &con_rx_avail),
            (CON_TX_DESC_OFF, &con_tx_desc),
        ],
    );

    SnapshotRoundTripGuest {
        image,
        disk: Arc::new(disk),
        sector_sums,
        bsp_counter_addr,
        ap_counter_addr,
        blk_irq_count_addr,
        con_irq_count_addr,
        blk_reads_done_addr,
        pending_irq_armed_addr,
        error_addr,
    }
}

// ---------------------------------------------------------------------------
// Test 11: Snapshot and restore round-trip across cuts (2-vCPU tiny guest)
// ---------------------------------------------------------------------------

#[test]
fn snapshot_and_restore_round_trip_across_cuts() {
    if !kvm_available() {
        return;
    }

    const NUM_SECTORS: usize = 32;
    const CUTS: usize = 20;
    const RECORD_LEN: usize = 16;

    let t0 = Instant::now();
    let guest = build_snapshot_round_trip_guest_image(NUM_SECTORS, Phase1Mode::GicPendingOnly);
    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 2,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 256 * 1024,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(make_block(&guest.disk, true, 16)),
        output_capacity: 1024 * 1024,
        agent_channel: None,
        extra: Default::default(),
    };

    let mut all_console_bytes: Vec<u8> = Vec::new();
    let mut ram_buf: Vec<u8> = Vec::with_capacity(MIN_RAM_BYTES as usize);

    // Cut 0: deterministic pending SPI in GICD_ISPENDR1 while IRQs are masked and virtio-blk
    // InterruptStatus is already cleared, so only the restored GICv3 can deliver it.
    let (state0, bsp_at_cut0, ap_at_cut0) = {
        let deadline = Instant::now() + TINY_DEADLINE;
        let mut m = Arm64Machine::start(make_cfg(), &mut Cursor::new(&guest.image))
            .expect("start initial 2-vCPU arm64 guest");

        while read_guest_u64(&m, guest.pending_irq_armed_addr) == 0
            || read_guest_u64(&m, guest.ap_counter_addr) == 0
            || read_guest_u64(&m, guest.bsp_counter_addr) == 0
        {
            assert_eq!(
                read_guest_u64(&m, guest.error_addr),
                0,
                "guest reported error {:#x}",
                read_guest_u64(&m, guest.error_addr)
            );
            assert!(
                Instant::now() < deadline,
                "guest did not arm pending IRQ (armed={}, bsp={}, ap={}, err={:#x})",
                read_guest_u64(&m, guest.pending_irq_armed_addr),
                read_guest_u64(&m, guest.bsp_counter_addr),
                read_guest_u64(&m, guest.ap_counter_addr),
                read_guest_u64(&m, guest.error_addr),
            );
            thread::sleep(Duration::from_millis(1));
        }

        m.pause().expect("pause at pending IRQ");
        assert_eq!(
            read_guest_u64(&m, guest.blk_irq_count_addr),
            0,
            "block IRQ must still be pending (undelivered) at pause"
        );
        let bsp = read_guest_u64(&m, guest.bsp_counter_addr);
        let ap = read_guest_u64(&m, guest.ap_counter_addr);
        let st = m.save_state().expect("save_state at cut 0");
        ram_buf.clear();
        m.save_ram(&mut ram_buf).expect("save_ram at cut 0");
        assert_eq!(m.stop(), MachineExit::Stopped);
        (st, bsp, ap)
    };

    let mut machine = Arm64Machine::restore(make_cfg(), &state0, &mut Cursor::new(&ram_buf))
        .expect("restore from pending-IRQ cut")
        .start()
        .expect("start restored machine after cut 0");

    let deadline = Instant::now() + TINY_DEADLINE;
    assert!(
        read_guest_u64(&machine, guest.bsp_counter_addr) >= bsp_at_cut0,
        "BSP counter regressed after cut 0"
    );
    assert!(
        read_guest_u64(&machine, guest.ap_counter_addr) >= ap_at_cut0,
        "AP counter regressed after cut 0"
    );
    assert_eq!(machine.write_console_input(b"G"), 1);
    while read_guest_u64(&machine, guest.blk_irq_count_addr) == 0
        || read_guest_u64(&machine, guest.con_irq_count_addr) == 0
        || read_guest_u64(&machine, guest.blk_reads_done_addr) < 2
        || machine.console_output().total_written() < (2 * RECORD_LEN) as u64
        || read_guest_u64(&machine, guest.bsp_counter_addr) <= bsp_at_cut0
        || read_guest_u64(&machine, guest.ap_counter_addr) <= ap_at_cut0
    {
        assert_eq!(
            read_guest_u64(&machine, guest.error_addr),
            0,
            "guest reported error {:#x} after cut 0",
            read_guest_u64(&machine, guest.error_addr)
        );
        assert!(
            Instant::now() < deadline,
            "restored guest did not deliver the restored pending block SPI (stalled before \
             Phase 2 if blk_irq == 0) or advance both vCPUs \
             (blk_irq={}, con_irq={}, blk_reads={}, console_bytes={}, bsp={}, ap={}, err={:#x})",
            read_guest_u64(&machine, guest.blk_irq_count_addr),
            read_guest_u64(&machine, guest.con_irq_count_addr),
            read_guest_u64(&machine, guest.blk_reads_done_addr),
            machine.console_output().total_written(),
            read_guest_u64(&machine, guest.bsp_counter_addr),
            read_guest_u64(&machine, guest.ap_counter_addr),
            read_guest_u64(&machine, guest.error_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }

    // 20 live cuts at varied delays while IRQs are enabled, both vCPUs are counting, block reads
    // are looping, and console TX is streaming.
    let delays_ms: [u64; CUTS] = [0, 1, 2, 0, 3, 1, 4, 0, 2, 5, 1, 0, 3, 2, 1, 0, 4, 2, 1, 3];
    let min_records_before_cut: [u64; CUTS] =
        [1, 2, 1, 3, 1, 4, 2, 1, 5, 2, 1, 3, 2, 4, 1, 2, 3, 1, 2, 3];

    let mut last_bsp = bsp_at_cut0;
    let mut last_ap = ap_at_cut0;
    let mut last_blk_reads = 0u64;

    for cut in 0..CUTS {
        let cut_deadline = Instant::now() + TINY_DEADLINE;
        let target_bytes = min_records_before_cut[cut] * RECORD_LEN as u64;
        while machine.console_output().total_written() < target_bytes
            || read_guest_u64(&machine, guest.bsp_counter_addr) <= last_bsp
            || read_guest_u64(&machine, guest.ap_counter_addr) <= last_ap
            || read_guest_u64(&machine, guest.blk_reads_done_addr) <= last_blk_reads
        {
            assert_eq!(
                read_guest_u64(&machine, guest.error_addr),
                0,
                "guest reported error {:#x} before cut {cut}",
                read_guest_u64(&machine, guest.error_addr)
            );
            assert!(
                Instant::now() < cut_deadline,
                "guest stalled before cut {cut} (bsp={}, ap={}, blk_reads={}, console_bytes={})",
                read_guest_u64(&machine, guest.bsp_counter_addr),
                read_guest_u64(&machine, guest.ap_counter_addr),
                read_guest_u64(&machine, guest.blk_reads_done_addr),
                machine.console_output().total_written(),
            );
            thread::sleep(Duration::from_millis(1));
        }
        if delays_ms[cut] > 0 {
            thread::sleep(Duration::from_millis(delays_ms[cut]));
        }

        machine.pause().expect("pause before cut");
        let chunk = machine.console_output().snapshot();
        assert_eq!(
            machine.console_output().total_written(),
            chunk.len() as u64,
            "console capture buffer overflowed before cut {cut}"
        );
        all_console_bytes.extend_from_slice(&chunk);

        let paused_bsp = read_guest_u64(&machine, guest.bsp_counter_addr);
        let paused_ap = read_guest_u64(&machine, guest.ap_counter_addr);
        let paused_blk = read_guest_u64(&machine, guest.blk_reads_done_addr);
        assert!(
            paused_bsp > last_bsp,
            "cut {cut}: BSP counter did not advance ({paused_bsp} <= {last_bsp})"
        );
        assert!(
            paused_ap > last_ap,
            "cut {cut}: AP counter did not advance ({paused_ap} <= {last_ap})"
        );
        assert!(
            paused_blk > last_blk_reads,
            "cut {cut}: block reads did not advance ({paused_blk} <= {last_blk_reads})"
        );

        let state = machine.save_state().expect("save_state at cut");
        ram_buf.clear();
        machine.save_ram(&mut ram_buf).expect("save_ram at cut");
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);

        machine = Arm64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram_buf))
            .expect("restore at cut")
            .start()
            .expect("start restored machine at cut");

        let immediate_bsp = read_guest_u64(&machine, guest.bsp_counter_addr);
        let immediate_ap = read_guest_u64(&machine, guest.ap_counter_addr);
        let immediate_blk = read_guest_u64(&machine, guest.blk_reads_done_addr);
        assert!(
            immediate_bsp >= paused_bsp,
            "cut {cut}: BSP counter regressed ({immediate_bsp} < {paused_bsp})"
        );
        assert!(
            immediate_ap >= paused_ap,
            "cut {cut}: AP counter regressed ({immediate_ap} < {paused_ap})"
        );
        assert!(
            immediate_blk >= paused_blk,
            "cut {cut}: block reads regressed ({immediate_blk} < {paused_blk})"
        );

        last_bsp = paused_bsp;
        last_ap = paused_ap;
        last_blk_reads = paused_blk;
    }

    let final_deadline = Instant::now() + TINY_DEADLINE;
    while machine.console_output().total_written() < (3 * RECORD_LEN) as u64
        || read_guest_u64(&machine, guest.bsp_counter_addr) <= last_bsp
        || read_guest_u64(&machine, guest.ap_counter_addr) <= last_ap
        || read_guest_u64(&machine, guest.blk_reads_done_addr) <= last_blk_reads
    {
        assert_eq!(
            read_guest_u64(&machine, guest.error_addr),
            0,
            "guest reported error {:#x} after final cut",
            read_guest_u64(&machine, guest.error_addr)
        );
        assert!(
            Instant::now() < final_deadline,
            "guest stalled after final cut \
             (bsp={}, ap={}, blk_reads={}, console_bytes={}, err={:#x})",
            read_guest_u64(&machine, guest.bsp_counter_addr),
            read_guest_u64(&machine, guest.ap_counter_addr),
            read_guest_u64(&machine, guest.blk_reads_done_addr),
            machine.console_output().total_written(),
            read_guest_u64(&machine, guest.error_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }
    machine.pause().expect("final pause");
    let final_chunk = machine.console_output().snapshot();
    assert_eq!(
        machine.console_output().total_written(),
        final_chunk.len() as u64,
        "final console capture buffer overflowed"
    );
    all_console_bytes.extend_from_slice(&final_chunk);
    assert!(read_guest_u64(&machine, guest.blk_irq_count_addr) > 1);
    assert!(read_guest_u64(&machine, guest.con_irq_count_addr) > 1);
    assert_eq!(read_guest_u64(&machine, guest.error_addr), 0);
    assert_eq!(machine.stop(), MachineExit::Stopped);

    assert!(
        all_console_bytes.len() >= (CUTS + 3) * RECORD_LEN,
        "too few console bytes captured: {}",
        all_console_bytes.len()
    );
    assert_eq!(
        all_console_bytes.len() % RECORD_LEN,
        0,
        "concatenated console output length {} is not a multiple of {RECORD_LEN}",
        all_console_bytes.len()
    );
    let record_count = all_console_bytes.len() / RECORD_LEN;
    for seq in 0..record_count {
        let sec = seq % NUM_SECTORS;
        let chk = (guest.sector_sums[sec] & 0xffff) as u16;
        let expected = format!("{seq:08x}:{sec:02x}{chk:04x}\n");
        let actual = &all_console_bytes[seq * RECORD_LEN..(seq + 1) * RECORD_LEN];
        assert_eq!(
            actual,
            expected.as_bytes(),
            "console record {seq} mismatch across snapshot/restore cuts \
             (got {:?}, expected {:?})",
            String::from_utf8_lossy(actual),
            expected
        );
    }
    eprintln!(
        "arm64 tiny snapshot/restore across 1 pending-IRQ + {CUTS} live cuts ({record_count} records) completed in {:?}",
        t0.elapsed()
    );
}

// ---------------------------------------------------------------------------
// Test 12: Linux snapshot/restore keeps memory, fd offset, disk, and clock
// ---------------------------------------------------------------------------

fn wait_console_line_containing(
    machine: &mut Arm64Machine,
    prefix: &str,
    suffix: &str,
    deadline: Instant,
    context: &str,
) -> String {
    let out = machine.console_output();
    loop {
        let snap = out.snapshot();
        let text = String::from_utf8_lossy(&snap);
        for raw_line in text.split('\n') {
            let line = raw_line.trim_end_matches('\r');
            if let Some(start) = line.find(prefix) {
                let rest = &line[start..];
                if let Some(end) = rest.find(suffix) {
                    return rest[..end + suffix.len()].to_owned();
                }
            }
        }
        if Instant::now() >= deadline {
            let hvc = String::from_utf8_lossy(&snap).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "timed out waiting for {context} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_prompt_after(machine: &mut Arm64Machine, marker: &[u8], deadline: Instant, context: &str) {
    if !wait_console_after(machine, marker, b"# ", deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "timed out waiting for shell prompt after {context} \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }
}

fn extract_field<'a>(line: &'a str, key: &str) -> &'a str {
    for part in line.split(':') {
        if let Some(val) = part.strip_prefix(key) {
            return val;
        }
    }
    panic!("missing field {key:?} in line {line:?}");
}

fn parse_uptime_cs(s: &str, line: &str) -> u64 {
    let (sec, frac) = s
        .split_once('.')
        .unwrap_or_else(|| panic!("expected decimal uptime {s:?} in line {line:?}"));
    assert!(
        frac.len() == 2,
        "expected 2 fractional digits in uptime {s:?} in line {line:?}"
    );
    let secs: u64 = sec
        .parse()
        .unwrap_or_else(|e| panic!("bad uptime seconds {s:?} in line {line:?}: {e}"));
    let cs: u64 = frac
        .parse()
        .unwrap_or_else(|e| panic!("bad uptime centiseconds {s:?} in line {line:?}: {e}"));
    secs.checked_mul(100)
        .and_then(|v| v.checked_add(cs))
        .unwrap_or_else(|| panic!("uptime out of range {s:?} in line {line:?}"))
}

fn dur_ceil_cs(d: Duration) -> u64 {
    u64::try_from(d.as_nanos().div_ceil(10_000_000)).expect("duration centiseconds overflow")
}

#[test]
fn snapshot_and_restore_keep_guest_memory_and_an_open_file_offset() {
    const DOWNTIME: Duration = Duration::from_secs(4);
    const RESTORE_CLOCK_MARGIN_CS: u64 = 50;
    const SLEEP_CLOCK_MARGIN_CS: u64 = 50;
    const SLEEP_MIN_CS: u64 = 80;
    const SLEEP_MIN_WALL: Duration = Duration::from_millis(800);
    const SLEEP_MAX_WALL: Duration = Duration::from_secs(5);
    const _: () = assert!(RESTORE_CLOCK_MARGIN_CS * 4 < DOWNTIME.as_secs() * 100);

    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let tmp = TempDir::new("linux-snapshot");
    let rootfs_copy = tmp.path().join("rootfs.ext4");
    fs::copy(&rootfs_path, &rootfs_copy).expect("copy rootfs.ext4");
    let ram_path = tmp.path().join("ram.bin");

    let open_block = |path: &Path| {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .expect("open rootfs copy");
        let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new")
    };

    let save_and_restore_paused = |mut m: Arm64Machine,
                                   tag: &str,
                                   extra_cmdline: &str,
                                   output_capacity: usize,
                                   pre_start: Instant|
     -> (Arm64Machine, Duration, Duration, Instant) {
        let state = m
            .save_state()
            .unwrap_or_else(|e| panic!("save_state ({tag}): {e:?}"));
        let pre_run = pre_start.elapsed();
        let off_start = Instant::now();
        {
            let ram_file =
                File::create(&ram_path).unwrap_or_else(|e| panic!("create ram.bin ({tag}): {e}"));
            let mut writer = BufWriter::new(ram_file);
            m.save_ram(&mut writer)
                .unwrap_or_else(|e| panic!("save_ram ({tag}): {e:?}"));
            writer
                .flush()
                .unwrap_or_else(|e| panic!("flush ram.bin ({tag}): {e}"));
        }
        assert_eq!(
            fs::metadata(&ram_path)
                .unwrap_or_else(|e| panic!("ram.bin metadata ({tag}): {e}"))
                .len(),
            GUEST_RAM_BYTES,
            "saved RAM file size mismatch ({tag})"
        );
        assert_eq!(m.stop(), MachineExit::Stopped);
        drop(m);

        thread::sleep(DOWNTIME);

        let mut ram_reader = BufReader::new(
            File::open(&ram_path).unwrap_or_else(|e| panic!("open ram.bin ({tag}): {e}")),
        );
        let prepared = Arm64Machine::restore(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 2,
                initrd: None,
                extra_cmdline: String::from(extra_cmdline),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(open_block(&rootfs_copy)),
                output_capacity,
                agent_channel: None,
                extra: Default::default(),
            },
            &state,
            &mut ram_reader,
        )
        .unwrap_or_else(|e| panic!("Arm64Machine::restore ({tag}): {e:?}"));
        let off_wall = off_start.elapsed();
        let post_start = Instant::now();
        let restored = prepared
            .start()
            .unwrap_or_else(|e| panic!("start restored Linux guest ({tag}): {e:?}"));
        (restored, pre_run, off_wall, post_start)
    };

    let t0 = Instant::now();
    let mut kernel = File::open(&image_path).expect("open Image");
    let mut machine = Arm64Machine::start(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 2,
            initrd: None,
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(open_block(&rootfs_copy)),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut kernel,
    )
    .expect("Arm64Machine::start (linux snapshot)");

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
    wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", cmd_deadline, "boot");

    write_all_console_input(
        &machine,
        b"MEM_VAL=vivid-mem-918273\n\
          ORIG_PID=$$\n\
          printf 'PART1-ALPHA_PART2-BRAVO_PART3-CHARLI' > /tmp/fd3.txt\n\
          exec 3</tmp/fd3.txt\n\
          P1=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
          CS0=$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)\n\
          echo \"PR\"\"EP:PID=$ORIG_PID:V=$MEM_VAL:P1=$P1:CS0=$CS0:END\"\n",
        cmd_deadline,
    );
    let prep = wait_console_line_containing(
        &mut machine,
        "PREP:",
        ":END",
        cmd_deadline,
        "initial shell setup",
    );
    wait_prompt_after(&mut machine, prep.as_bytes(), cmd_deadline, "PREP");
    let orig_pid = extract_field(&prep, "PID=").to_owned();
    assert!(
        !orig_pid.is_empty() && orig_pid.bytes().all(|b| b.is_ascii_digit()),
        "expected numeric PID in {prep:?}"
    );
    assert_eq!(
        extract_field(&prep, "V="),
        "vivid-mem-918273",
        "initial MEM_VAL mismatch in {prep:?}"
    );
    assert_eq!(
        extract_field(&prep, "P1="),
        "PART1-ALPHA_",
        "initial fd 3 part 1 mismatch in {prep:?}"
    );
    let cs0 = extract_field(&prep, "CS0=").to_owned();
    assert_eq!(
        cs0, "arch_sys_counter",
        "unexpected clocksource before save 1 in {prep:?}"
    );

    let pre1_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    let pre1_start = Instant::now();
    write_all_console_input(
        &machine,
        b"read -r UP _ < /proc/uptime; echo \"U0\"\"R:UP=$UP:END\"\n",
        pre1_deadline,
    );
    let u0_line = wait_console_line_containing(
        &mut machine,
        "U0R:",
        ":END",
        pre1_deadline,
        "pre-save-1 uptime",
    );
    wait_prompt_after(&mut machine, u0_line.as_bytes(), pre1_deadline, "U0R");
    machine.pause().expect("pause Linux guest (cycle 1)");
    let up0_cs = parse_uptime_cs(extract_field(&u0_line, "UP="), &u0_line);
    assert!(
        up0_cs > 0,
        "expected positive uptime before save 1 in {u0_line:?}"
    );

    let (mut machine, pre1_run, off1_wall, post1_start) = save_and_restore_paused(
        machine,
        "cycle-1",
        "host-only=ignored-on-restore-1",
        128 * 1024,
        pre1_start,
    );
    assert!(
        off1_wall >= DOWNTIME,
        "cycle 1 off wall time {off1_wall:?} was shorter than DOWNTIME {DOWNTIME:?}"
    );

    let r1_deadline = post1_start + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"read -r UP _ < /proc/uptime; echo \"U1\"\"I:UP=$UP:END\"\n",
        r1_deadline,
    );
    let u1i_line = wait_console_line_containing(
        &mut machine,
        "U1I:",
        ":END",
        r1_deadline,
        "post-restore-1 uptime",
    );
    let post1_run = post1_start.elapsed();
    wait_prompt_after(&mut machine, u1i_line.as_bytes(), r1_deadline, "U1I");
    let u1i_cs = parse_uptime_cs(extract_field(&u1i_line, "UP="), &u1i_line);
    let run1_wall = pre1_run + post1_run;
    let run1_bound_cs = dur_ceil_cs(run1_wall) + RESTORE_CLOCK_MARGIN_CS;
    assert!(
        run1_bound_cs < dur_ceil_cs(off1_wall),
        "cycle 1 is inconclusive: the guest ran for {run1_wall:?} around an absence of \
         {off1_wall:?}, so bound={run1_bound_cs} cs could hide a jump by the absence"
    );
    assert!(
        u1i_cs >= up0_cs,
        "uptime went backwards across restore 1: u1i={u1i_cs} < up0={up0_cs} \
         (pre={u0_line:?}, post={u1i_line:?})"
    );
    assert!(
        u1i_cs - up0_cs <= run1_bound_cs,
        "uptime jumped across restore 1: delta={} cs > bound={run1_bound_cs} cs \
         (up0={up0_cs}, u1i={u1i_cs}, run_wall={run1_wall:?}, off_wall={off1_wall:?}, \
         pre={u0_line:?}, post={u1i_line:?})",
        u1i_cs - up0_cs
    );

    write_all_console_input(
        &machine,
        b"P2=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
          echo disk-check-1 > /persist_snap1.txt && sync\n\
          echo 3 > /proc/sys/vm/drop_caches && DC1=ok || DC1=fail\n\
          D1=$(cat /persist_snap1.txt)\n\
          dd if=/dev/vda bs=512 count=1 >/dev/null 2>&1 && BLK1=ok || BLK1=fail\n\
          dmesg > /tmp/dmesg1.log\n\
          DMOK1=$(grep -c 'Linux version' /tmp/dmesg1.log)\n\
          W1=$(grep -ciE 'marking .*unstable|soft lockup|hard lockup|rcu_.*stall|(^|[^a-z])BUG:|Call Trace:' /tmp/dmesg1.log)\n\
          MEM_VAL2=second-round-8426\n\
          echo \"CH\"\"K1:PID=$$:V=$MEM_VAL:F=$P2:D1=$D1:DC=$DC1:BLK=$BLK1:DMOK=$DMOK1:W=$W1:END\"\n",
        r1_deadline,
    );
    let chk1 = wait_console_line_containing(
        &mut machine,
        "CHK1:",
        ":END",
        r1_deadline,
        "restore 1 checks",
    );
    wait_prompt_after(&mut machine, chk1.as_bytes(), r1_deadline, "CHK1");
    assert_eq!(
        extract_field(&chk1, "PID="),
        orig_pid,
        "shell PID changed across restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "V="),
        "vivid-mem-918273",
        "MEM_VAL lost across restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "F="),
        "PART2-BRAVO_",
        "fd 3 part 2 mismatch across restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "D1="),
        "disk-check-1",
        "disk write 1 mismatch after restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "DC="),
        "ok",
        "dropping the page cache failed after restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "BLK="),
        "ok",
        "virtio-blk read failed after restore 1 in {chk1:?}"
    );
    let dmok1: u64 = extract_field(&chk1, "DMOK=")
        .parse()
        .unwrap_or_else(|e| panic!("bad DMOK in {chk1:?}: {e}"));
    assert!(
        dmok1 > 0,
        "dmesg did not contain Linux version after restore 1 in {chk1:?}"
    );
    assert_eq!(
        extract_field(&chk1, "W="),
        "0",
        "kernel logged clock/lockup/BUG warning after restore 1 in {chk1:?}"
    );

    let s1_start = Instant::now();
    write_all_console_input(
        &machine,
        b"read -r UA _ < /proc/uptime; sleep 1; read -r UB _ < /proc/uptime; echo \"S1\"\"T:A=$UA:B=$UB:END\"\n",
        r1_deadline,
    );
    let s1_line = wait_console_line_containing(
        &mut machine,
        "S1T:",
        ":END",
        r1_deadline,
        "restore 1 sleep 1",
    );
    let s1_wall = s1_start.elapsed();
    wait_prompt_after(&mut machine, s1_line.as_bytes(), r1_deadline, "S1T");
    let u1a_cs = parse_uptime_cs(extract_field(&s1_line, "A="), &s1_line);
    let u1b_cs = parse_uptime_cs(extract_field(&s1_line, "B="), &s1_line);
    let s1_bound_cs = dur_ceil_cs(s1_wall) + SLEEP_CLOCK_MARGIN_CS;
    assert!(
        s1_wall >= SLEEP_MIN_WALL && s1_wall <= SLEEP_MAX_WALL,
        "sleep 1 after restore 1 took {s1_wall:?} on the host, outside \
         [{SLEEP_MIN_WALL:?}, {SLEEP_MAX_WALL:?}]: the guest's clock runs fast or slow \
         (line={s1_line:?})"
    );
    assert!(
        u1a_cs >= u1i_cs,
        "uptime went backwards after restore 1: u1a={u1a_cs} < u1i={u1i_cs} \
         (post={u1i_line:?}, sleep={s1_line:?})"
    );
    assert!(
        u1b_cs >= u1a_cs + SLEEP_MIN_CS && u1b_cs <= u1a_cs + s1_bound_cs,
        "sleep 1 after restore 1 out of bounds: u1a={u1a_cs}, u1b={u1b_cs}, \
         delta={} cs, min={SLEEP_MIN_CS} cs, max={s1_bound_cs} cs, host_wall={s1_wall:?} (line={s1_line:?})",
        u1b_cs.saturating_sub(u1a_cs)
    );

    let pre2_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    let pre2_start = Instant::now();
    write_all_console_input(
        &machine,
        b"read -r UP _ < /proc/uptime; echo \"U1\"\"R:UP=$UP:END\"\n",
        pre2_deadline,
    );
    let u1r_line = wait_console_line_containing(
        &mut machine,
        "U1R:",
        ":END",
        pre2_deadline,
        "pre-save-2 uptime",
    );
    wait_prompt_after(&mut machine, u1r_line.as_bytes(), pre2_deadline, "U1R");
    machine.pause().expect("pause Linux guest (cycle 2)");
    let up1_cs = parse_uptime_cs(extract_field(&u1r_line, "UP="), &u1r_line);
    assert!(
        up1_cs >= u1b_cs,
        "uptime went backwards before save 2: up1={up1_cs} < u1b={u1b_cs} \
         (sleep={s1_line:?}, pre2={u1r_line:?})"
    );

    let (mut machine, pre2_run, off2_wall, post2_start) = save_and_restore_paused(
        machine,
        "cycle-2",
        "host-only=ignored-on-restore-2",
        64 * 1024,
        pre2_start,
    );
    assert!(
        off2_wall >= DOWNTIME,
        "cycle 2 off wall time {off2_wall:?} was shorter than DOWNTIME {DOWNTIME:?}"
    );

    let r2_deadline = post2_start + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"read -r UP _ < /proc/uptime; echo \"U2\"\"I:UP=$UP:END\"\n",
        r2_deadline,
    );
    let u2i_line = wait_console_line_containing(
        &mut machine,
        "U2I:",
        ":END",
        r2_deadline,
        "post-restore-2 uptime",
    );
    let post2_run = post2_start.elapsed();
    wait_prompt_after(&mut machine, u2i_line.as_bytes(), r2_deadline, "U2I");
    let u2i_cs = parse_uptime_cs(extract_field(&u2i_line, "UP="), &u2i_line);
    let run2_wall = pre2_run + post2_run;
    let run2_bound_cs = dur_ceil_cs(run2_wall) + RESTORE_CLOCK_MARGIN_CS;
    assert!(
        run2_bound_cs < dur_ceil_cs(off2_wall),
        "cycle 2 is inconclusive: the guest ran for {run2_wall:?} around an absence of \
         {off2_wall:?}, so bound={run2_bound_cs} cs could hide a jump by the absence"
    );
    assert!(
        u2i_cs >= up1_cs,
        "uptime went backwards across restore 2: u2i={u2i_cs} < up1={up1_cs} \
         (pre={u1r_line:?}, post={u2i_line:?})"
    );
    assert!(
        u2i_cs - up1_cs <= run2_bound_cs,
        "uptime jumped across restore 2: delta={} cs > bound={run2_bound_cs} cs \
         (up1={up1_cs}, u2i={u2i_cs}, run_wall={run2_wall:?}, off_wall={off2_wall:?}, \
         pre={u1r_line:?}, post={u2i_line:?})",
        u2i_cs - up1_cs
    );

    write_all_console_input(
        &machine,
        b"P3=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
          exec 3<&-\n\
          echo disk-check-2 > /persist_snap2.txt && sync\n\
          echo 3 > /proc/sys/vm/drop_caches && DC2=ok || DC2=fail\n\
          D1=$(cat /persist_snap1.txt)\n\
          D2=$(cat /persist_snap2.txt)\n\
          dd if=/dev/vda bs=512 count=1 >/dev/null 2>&1 && BLK2=ok || BLK2=fail\n\
          CS2=$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)\n\
          dmesg > /tmp/dmesg2.log\n\
          DMOK2=$(grep -c 'Linux version' /tmp/dmesg2.log)\n\
          W2=$(grep -ciE 'marking .*unstable|soft lockup|hard lockup|rcu_.*stall|(^|[^a-z])BUG:|Call Trace:' /tmp/dmesg2.log)\n\
          echo \"CH\"\"K2:PID=$$:V=$MEM_VAL:V2=$MEM_VAL2:F=$P3:D1=$D1:D2=$D2:DC=$DC2:BLK=$BLK2:CS2=$CS2:DMOK=$DMOK2:W=$W2:END\"\n",
        r2_deadline,
    );
    let chk2 = wait_console_line_containing(
        &mut machine,
        "CHK2:",
        ":END",
        r2_deadline,
        "restore 2 checks",
    );
    wait_prompt_after(&mut machine, chk2.as_bytes(), r2_deadline, "CHK2");
    assert_eq!(
        extract_field(&chk2, "PID="),
        orig_pid,
        "shell PID changed across restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "V="),
        "vivid-mem-918273",
        "MEM_VAL lost across restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "V2="),
        "second-round-8426",
        "MEM_VAL2 lost across restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "F="),
        "PART3-CHARLI",
        "fd 3 part 3 mismatch across restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "D1="),
        "disk-check-1",
        "disk write 1 mismatch after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "D2="),
        "disk-check-2",
        "disk write 2 mismatch after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "DC="),
        "ok",
        "dropping the page cache failed after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "BLK="),
        "ok",
        "virtio-blk read failed after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "CS2="),
        cs0,
        "clocksource changed across restores in {chk2:?}"
    );
    let dmok2: u64 = extract_field(&chk2, "DMOK=")
        .parse()
        .unwrap_or_else(|e| panic!("bad DMOK in {chk2:?}: {e}"));
    assert!(
        dmok2 > 0,
        "dmesg did not contain Linux version after restore 2 in {chk2:?}"
    );
    assert_eq!(
        extract_field(&chk2, "W="),
        "0",
        "kernel logged clock/lockup/BUG warning after restore 2 in {chk2:?}"
    );

    let s2_start = Instant::now();
    write_all_console_input(
        &machine,
        b"read -r UA _ < /proc/uptime; sleep 1; read -r UB _ < /proc/uptime; echo \"S2\"\"T:A=$UA:B=$UB:END\"\n",
        r2_deadline,
    );
    let s2_line = wait_console_line_containing(
        &mut machine,
        "S2T:",
        ":END",
        r2_deadline,
        "restore 2 sleep 1",
    );
    let s2_wall = s2_start.elapsed();
    wait_prompt_after(&mut machine, s2_line.as_bytes(), r2_deadline, "S2T");
    let u2a_cs = parse_uptime_cs(extract_field(&s2_line, "A="), &s2_line);
    let u2b_cs = parse_uptime_cs(extract_field(&s2_line, "B="), &s2_line);
    let s2_bound_cs = dur_ceil_cs(s2_wall) + SLEEP_CLOCK_MARGIN_CS;
    assert!(
        s2_wall >= SLEEP_MIN_WALL && s2_wall <= SLEEP_MAX_WALL,
        "sleep 1 after restore 2 took {s2_wall:?} on the host, outside \
         [{SLEEP_MIN_WALL:?}, {SLEEP_MAX_WALL:?}]: the guest's clock runs fast or slow \
         (line={s2_line:?})"
    );
    assert!(
        u2a_cs >= u2i_cs,
        "uptime went backwards after restore 2: u2a={u2a_cs} < u2i={u2i_cs} \
         (post={u2i_line:?}, sleep={s2_line:?})"
    );
    assert!(
        u2b_cs >= u2a_cs + SLEEP_MIN_CS && u2b_cs <= u2a_cs + s2_bound_cs,
        "sleep 1 after restore 2 out of bounds: u2a={u2a_cs}, u2b={u2b_cs}, \
         delta={} cs, min={SLEEP_MIN_CS} cs, max={s2_bound_cs} cs, host_wall={s2_wall:?} (line={s2_line:?})",
        u2b_cs.saturating_sub(u2a_cs)
    );

    let exit_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(&machine, b"poweroff -f\n", exit_deadline);
    let exit = machine.wait_exit(exit_deadline);
    if exit != Some(MachineExit::PowerOff) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let _ = machine.stop();
        panic!(
            "restored Linux guest did not power off cleanly (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }
    let counters = machine.exit_counters();
    assert_eq!(
        counters.queue_notify_exits, 0,
        "restored Linux session must have zero QueueNotify vCPU exits (counters={counters:?})"
    );
    assert!(
        counters.mmio_exits > 0,
        "restored Linux session must have non-zero MMIO exits (counters={counters:?})"
    );
    eprintln!(
        "arm64 vivid Linux 2x snapshot+restore+poweroff completed in {:?} \
         (c1: up0={up0_cs}cs u1i={u1i_cs}cs delta={}cs bound={run1_bound_cs}cs pre={pre1_run:?} post={post1_run:?} off={off1_wall:?}, \
         s1: u1a={u1a_cs}cs u1b={u1b_cs}cs delta={}cs bound={s1_bound_cs}cs wall={s1_wall:?}; \
         c2: up1={up1_cs}cs u2i={u2i_cs}cs delta={}cs bound={run2_bound_cs}cs pre={pre2_run:?} post={post2_run:?} off={off2_wall:?}, \
         s2: u2a={u2a_cs}cs u2b={u2b_cs}cs delta={}cs bound={s2_bound_cs}cs wall={s2_wall:?}; \
         counters={counters:?})",
        t0.elapsed(),
        u1i_cs - up0_cs,
        u1b_cs - u1a_cs,
        u2i_cs - up1_cs,
        u2b_cs - u2a_cs,
    );
}

#[test]
fn restore_checks_machine_view_before_ram() {
    use rvisor_kernel_platform::kvm::machine::MachineMismatch;
    use sha2::Digest;

    if !kvm_available() {
        return;
    }
    let image = build_arm64_image(0, 0x1000, 0, &[Asm64::b_rel(0)], &[]);
    let mut machine = Arm64Machine::start(tiny_config(2), &mut Cursor::new(image)).unwrap();
    machine.pause().unwrap();
    let state = machine.save_state().unwrap();
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).unwrap();
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let (start, end) = snapshot_section_bounds(&state)[4];
    let view = &state[start..end];
    let id_count = u32::from_le_bytes(view[32..36].try_into().unwrap()) as usize;
    let count_offset = 36 + id_count * 8;
    let first = count_offset + 4;
    assert_ne!(
        u32::from_le_bytes(view[count_offset..first].try_into().unwrap()),
        0
    );
    let id = u64::from_le_bytes(view[first..first + 8].try_into().unwrap());
    let host = u64::from_le_bytes(view[first + 8..first + 16].try_into().unwrap());
    let mut changed = state.clone();
    changed[start + first + 8] ^= 1;
    let digest = sha2::Sha256::digest([&state[..8], &changed[start..end]].concat());
    changed[12..44].copy_from_slice(&digest);
    let expected = Error::SnapshotMachineMismatch(MachineMismatch::Register {
        id,
        saved: host ^ 1,
        host,
    });

    let mut reader = CountingReader::new(&ram);
    assert_eq!(
        Arm64Machine::restore(tiny_config(2), &changed, &mut reader).err(),
        Some(expected)
    );
    assert_eq!(reader.bytes_read, 0);

    // The piece passes planning, but mmap would refuse the write-only descriptor.
    let dir = TempDir::new("restore-before-ram");
    let file = File::create(dir.path().join("ram")).unwrap();
    let page = dirty_page_bytes();
    file.set_len(page).unwrap();
    let pieces = [RamPiece {
        image_offset: 0,
        file: file.as_fd(),
        file_offset: 0,
        len: page,
    }];
    assert_eq!(
        Arm64Machine::restore_mapped(tiny_config(2), &changed, &pieces).err(),
        Some(expected)
    );

    let mut prepared = false;
    let partial = Arm64Machine::restore_partial(tiny_config(2), &changed, &[], |_| {
        prepared = true;
        Ok(|_, _| Ok(()))
    });
    assert_eq!(partial.err(), Some(expected));
    assert!(!prepared);

    let mut restored = Arm64Machine::restore(tiny_config(2), &state, &mut Cursor::new(ram))
        .unwrap()
        .start()
        .unwrap();
    assert_eq!(restored.stop(), MachineExit::Stopped);
}

// ---------------------------------------------------------------------------
// Test 13: Refusals for running saves, config mismatches, and malformed blobs
// ---------------------------------------------------------------------------

#[test]
fn save_is_refused_unless_paused_and_restore_refuses_a_mismatched_or_malformed_state() {
    if !kvm_available() {
        return;
    }

    let t0 = Instant::now();
    let guest = build_snapshot_round_trip_guest_image(16, Phase1Mode::GicPendingOnly);

    let base_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 2,
        initrd: None,
        extra_cmdline: String::from("foo=bar"),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(make_block(&guest.disk, true, 64)),
        output_capacity: 8192,
        agent_channel: None,
        extra: Default::default(),
    };

    let deadline = Instant::now() + TINY_DEADLINE;
    let mut machine = Arm64Machine::start(base_cfg(), &mut Cursor::new(&guest.image))
        .expect("start guest for refusal checks");
    while read_guest_u64(&machine, guest.pending_irq_armed_addr) == 0 {
        assert!(Instant::now() < deadline, "guest did not arm pending IRQ");
        thread::sleep(Duration::from_millis(1));
    }

    // Running machine must refuse both save_state and save_ram with Error::NotPaused.
    assert_eq!(machine.save_state(), Err(Error::NotPaused));
    let mut scratch = Vec::new();
    assert_eq!(machine.save_ram(&mut scratch), Err(Error::NotPaused));
    assert!(scratch.is_empty());

    machine.pause().expect("pause guest");
    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");
    assert_eq!(machine.stop(), MachineExit::Stopped);

    // Ended machine must also refuse save_state and save_ram with Error::NotPaused.
    assert_eq!(machine.save_state(), Err(Error::NotPaused));
    scratch.clear();
    assert_eq!(machine.save_ram(&mut scratch), Err(Error::NotPaused));
    drop(machine);

    let check_mismatch = |cfg: MachineConfig, blob: &[u8], expected_field: &'static str| {
        let mut reader = CountingReader::new(&ram);
        let err = match Arm64Machine::restore(cfg, blob, &mut reader) {
            Ok(_) => panic!("expected SnapshotConfigMismatch({expected_field}), got Ok"),
            Err(err) => err,
        };
        assert_eq!(
            err,
            Error::SnapshotConfigMismatch {
                field: expected_field
            },
            "wrong error for differing {expected_field}"
        );
        assert_eq!(
            reader.bytes_read, 0,
            "restore read {} bytes from RAM despite {expected_field} mismatch",
            reader.bytes_read
        );
    };

    // Every differing MachineConfig field is refused before reading RAM.
    let mut cfg = base_cfg();
    cfg.ram_bytes = MIN_RAM_BYTES + RAM_ALIGN;
    check_mismatch(cfg, &state, "ram_bytes");

    let mut cfg = base_cfg();
    cfg.vcpus = 1;
    check_mismatch(cfg, &state, "vcpus");

    let mut cfg = base_cfg();
    cfg.console.output_capacity = 8192;
    check_mismatch(cfg, &state, "console.output_capacity");

    let mut cfg = base_cfg();
    cfg.console.input_capacity = 8192;
    check_mismatch(cfg, &state, "console.input_capacity");

    let mut cfg = base_cfg();
    cfg.console.input_queue_size = console::DEFAULT_INPUT_QUEUE_SIZE * 2;
    check_mismatch(cfg, &state, "console.input_queue_size");

    let mut cfg = base_cfg();
    cfg.root_disk = None;
    check_mismatch(cfg, &state, "root_disk");

    let bigger_disk = Arc::new(make_pattern_disk(32));
    let mut cfg = base_cfg();
    cfg.root_disk = Some(make_block(&bigger_disk, true, 64));
    check_mismatch(cfg, &state, "root_disk.sectors");

    let mut cfg = base_cfg();
    cfg.root_disk = Some(make_block(&guest.disk, false, 64));
    check_mismatch(cfg, &state, "root_disk.read_only");

    let mut cfg = base_cfg();
    cfg.root_disk = Some(make_block(&guest.disk, true, 32));
    check_mismatch(cfg, &state, "root_disk.queue_size");

    // Platform config tampering: vCPU count mismatch and arm64 VM config (ipa_bits) mismatch.
    let bounds = snapshot_section_bounds(&state);
    let (pc_start, pc_end) = bounds[1];
    assert_eq!(pc_end - pc_start, 29, "arm64 platform config is 29 bytes");

    let mut bad_pc_vcpus = state.clone();
    bad_pc_vcpus[pc_start + 25..pc_start + 29].copy_from_slice(&1u32.to_le_bytes());
    check_mismatch(base_cfg(), &bad_pc_vcpus, "platform_config.vcpus");

    let mut bad_pc_vm = state.clone();
    bad_pc_vm[pc_start + 8] = 36; // ipa_bits differs from Vivid's 40-bit layout
    check_mismatch(base_cfg(), &bad_pc_vm, "platform_config.vm");

    // Root disk attached when snapshot had none.
    let mut spin = Asm64::new();
    spin.emit(Asm64::b_rel(0));
    let spin_img = build_arm64_image(0, 0x1000, 0, spin.words(), &[]);
    let mut no_disk_m = Arm64Machine::start(
        MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 2,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut Cursor::new(spin_img),
    )
    .expect("start no-disk machine");
    no_disk_m.pause().expect("pause no-disk machine");
    let no_disk_state = no_disk_m.save_state().expect("save no-disk state");
    assert_eq!(no_disk_m.stop(), MachineExit::Stopped);
    drop(no_disk_m);
    check_mismatch(base_cfg(), &no_disk_state, "root_disk");

    // Malformed state blobs refused by Arm64Machine::restore before reading RAM.
    // (Exhaustive per-byte truncation and nested-count checks live in `snapshot::tests`.)
    let check_restore_err = |blob: &[u8], expected: &dyn Fn(&Error) -> bool, label: &str| {
        let mut reader = CountingReader::new(&ram);
        let err = match Arm64Machine::restore(base_cfg(), blob, &mut reader) {
            Ok(_) => panic!("expected error for {label}, got Ok"),
            Err(err) => err,
        };
        assert!(expected(&err), "unexpected error for {label}: {err:?}");
        assert_eq!(
            reader.bytes_read, 0,
            "restore read {} bytes from RAM for {label}",
            reader.bytes_read
        );
    };

    for cut in [0usize, 4, 11, 16, 43, 44, state.len() / 2, state.len() - 1] {
        check_restore_err(
            &state[..cut],
            &|e| matches!(e, Error::SnapshotTruncated),
            &format!("truncation at {cut}"),
        );
    }

    let mut bad_magic = state.clone();
    bad_magic[0] ^= 0xff;
    check_restore_err(
        &bad_magic,
        &|e| matches!(e, Error::SnapshotBadMagic),
        "corrupted magic",
    );

    let mut x86_magic = state.clone();
    x86_magic[..8].copy_from_slice(b"RVVMDX64");
    check_restore_err(
        &x86_magic,
        &|e| matches!(e, Error::SnapshotBadMagic),
        "x86-64 magic on arm64",
    );

    for ver in [0u32, 1, 2, 3, 5, u32::MAX] {
        let mut bad_ver = state.clone();
        bad_ver[8..12].copy_from_slice(&ver.to_le_bytes());
        check_restore_err(
            &bad_ver,
            &|e| matches!(e, Error::SnapshotUnsupportedVersion(v) if *v == ver),
            &format!("bad version {ver}"),
        );
    }

    // Corrupted section length prefix (each of the 5 top-level sections).
    for (sec_idx, &(sec_start, _)) in bounds.iter().enumerate() {
        let mut bad_len = state.clone();
        bad_len[sec_start - 4..sec_start].copy_from_slice(&u32::MAX.to_le_bytes());
        check_restore_err(
            &bad_len,
            &|e| matches!(e, Error::SnapshotTruncated),
            &format!("corrupted section {sec_idx} length"),
        );
    }

    // Truncated RAM stream fails with Error::Io.
    let short_ram = &ram[..ram.len() / 2];
    let short_err = match Arm64Machine::restore(base_cfg(), &state, &mut Cursor::new(short_ram)) {
        Ok(_) => panic!("expected Error::Io for truncated RAM stream"),
        Err(err) => err,
    };
    assert!(
        matches!(short_err, Error::Io(_)),
        "expected Error::Io for truncated RAM, got {short_err:?}"
    );

    // Differing host-only fields (extra_cmdline and output_capacity) are accepted.
    let mut different_host_cfg = base_cfg();
    different_host_cfg.extra_cmdline = String::from("completely=different");
    different_host_cfg.output_capacity = 65536;
    let mut restored = Arm64Machine::restore(different_host_cfg, &state, &mut Cursor::new(&ram))
        .expect("restore with differing extra_cmdline and output_capacity must succeed")
        .start()
        .expect("start restored machine");
    assert_eq!(restored.stop(), MachineExit::Stopped);

    eprintln!(
        "arm64 save/restore refusal checks completed in {:?}",
        t0.elapsed()
    );
}

// ---------------------------------------------------------------------------
// Test 14: Restore re-asserts a device interrupt the saved state still holds
// ---------------------------------------------------------------------------

#[test]
fn restore_raises_a_device_interrupt_the_saved_state_still_holds() {
    if !kvm_available() {
        return;
    }

    let t0 = Instant::now();
    let guest = build_snapshot_round_trip_guest_image(16, Phase1Mode::DevicePendingOnly);
    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 2,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 64 * 1024,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(make_block(&guest.disk, true, 16)),
        output_capacity: 64 * 1024,
        agent_channel: None,
        extra: Default::default(),
    };

    let deadline = Instant::now() + TINY_DEADLINE;
    let mut orig = Arm64Machine::start(make_cfg(), &mut Cursor::new(&guest.image))
        .expect("start guest for device-pending-only cut");

    while read_guest_u64(&orig, guest.pending_irq_armed_addr) == 0
        || read_guest_u64(&orig, guest.ap_counter_addr) == 0
        || read_guest_u64(&orig, guest.bsp_counter_addr) == 0
    {
        assert_eq!(
            read_guest_u64(&orig, guest.error_addr),
            0,
            "guest reported error {:#x} while clearing GICD_ICPENDR1 \
             (0xdead_0004 = zero device InterruptStatus, 0xdead_0005 = GICD_ICPENDR1 did not clear GICD_ISPENDR1)",
            read_guest_u64(&orig, guest.error_addr)
        );
        assert!(
            Instant::now() < deadline,
            "guest did not reach device-pending-only state (armed={}, bsp={}, ap={}, err={:#x})",
            read_guest_u64(&orig, guest.pending_irq_armed_addr),
            read_guest_u64(&orig, guest.bsp_counter_addr),
            read_guest_u64(&orig, guest.ap_counter_addr),
            read_guest_u64(&orig, guest.error_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }

    orig.pause().expect("pause at device-pending-only state");
    assert_eq!(read_guest_u64(&orig, guest.blk_irq_count_addr), 0);
    assert_eq!(read_guest_u64(&orig, guest.con_irq_count_addr), 0);
    let state = orig.save_state().expect("save_state");
    let mut ram = Vec::with_capacity(MIN_RAM_BYTES as usize);
    orig.save_ram(&mut ram).expect("save_ram");

    // Control: resume the original machine (whose vGIC had GICD_ICPENDR1 cleared) and release
    // wait_go. The console IRQ delivers, proving IRQs are unmasked, while the block IRQ must not
    // deliver without restore re-asserting the device's held InterruptStatus.
    orig.resume();
    assert_eq!(orig.write_console_input(b"G"), 1);
    let ctrl_deadline = Instant::now() + TINY_DEADLINE;
    while read_guest_u64(&orig, guest.con_irq_count_addr) == 0 {
        assert_eq!(
            read_guest_u64(&orig, guest.error_addr),
            0,
            "guest reported error {:#x} during control check",
            read_guest_u64(&orig, guest.error_addr)
        );
        assert!(
            Instant::now() < ctrl_deadline,
            "control guest did not take console IRQ after unmasking"
        );
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(50));
    orig.pause().expect("pause control machine");
    assert_eq!(
        read_guest_u64(&orig, guest.blk_irq_count_addr),
        0,
        "control failed: cleared block SPI still delivered without restore"
    );
    assert_eq!(read_guest_u64(&orig, guest.blk_reads_done_addr), 0);
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(orig);

    // Restoring from the saved state must pulse the block irqfd because the saved virtio-blk
    // transport holds InterruptStatus != 0, unblocking the guest before Phase 2 issues any new
    // block request.
    let mut restored = Arm64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram))
        .expect("restore with held device InterruptStatus")
        .start()
        .expect("start restored machine");
    assert_eq!(restored.write_console_input(b"G"), 1);

    let restore_deadline = Instant::now() + TINY_DEADLINE;
    while read_guest_u64(&restored, guest.blk_irq_count_addr) == 0
        || read_guest_u64(&restored, guest.con_irq_count_addr) == 0
        || read_guest_u64(&restored, guest.blk_reads_done_addr) == 0
    {
        assert_eq!(
            read_guest_u64(&restored, guest.error_addr),
            0,
            "restored guest reported error {:#x}",
            read_guest_u64(&restored, guest.error_addr)
        );
        assert!(
            Instant::now() < restore_deadline,
            "restored guest did not receive re-asserted block SPI before Phase 2 \
             (blk_irq={}, con_irq={}, blk_reads={}, err={:#x})",
            read_guest_u64(&restored, guest.blk_irq_count_addr),
            read_guest_u64(&restored, guest.con_irq_count_addr),
            read_guest_u64(&restored, guest.blk_reads_done_addr),
            read_guest_u64(&restored, guest.error_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }

    restored.pause().expect("pause restored machine");
    assert!(read_guest_u64(&restored, guest.blk_irq_count_addr) >= 1);
    assert!(read_guest_u64(&restored, guest.blk_reads_done_addr) >= 1);
    assert_eq!(read_guest_u64(&restored, guest.error_addr), 0);
    assert_eq!(restored.stop(), MachineExit::Stopped);

    eprintln!(
        "arm64 restore re-asserts held device interrupt completed in {:?}",
        t0.elapsed()
    );
}

// ---------------------------------------------------------------------------
// Tests 15..17: Private file-backed mapped restore (`Arm64Machine::restore_mapped`)
// ---------------------------------------------------------------------------

const MAPPED_TARGET_OFF: u64 = 0x40_0000;
const MAPPED_SENTINEL_OFF: u64 = 0x41_0000;
const MAPPED_SENTINEL_VAL: u64 = 0x1122_3344_5566_7788;

fn build_mapped_sibling_guest_image() -> Vec<u8> {
    let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
    const Q_SIZE: u32 = 16;
    const IMAGE_SIZE: u64 = 0x2_0000;
    const CON_RX_DESC_OFF: usize = 0x1_0000;
    const CON_RX_AVAIL_OFF: usize = 0x1_1000;
    const CON_RX_USED_OFF: usize = 0x1_2000;
    const CON_RX_BUF_OFF: usize = 0x1_3000;

    let base = RAM_BASE.raw();
    let con_rx_desc_addr = base + CON_RX_DESC_OFF as u64;
    let con_rx_avail_addr = base + CON_RX_AVAIL_OFF as u64;
    let con_rx_used_addr = base + CON_RX_USED_OFF as u64;
    let con_rx_buf_addr = base + CON_RX_BUF_OFF as u64;
    let target_addr = base + MAPPED_TARGET_OFF;
    let sentinel_addr = base + MAPPED_SENTINEL_OFF;

    let mut con_rx_desc = vec![0u8; 16 * 16];
    write_vq_desc(
        &mut con_rx_desc,
        0,
        con_rx_buf_addr,
        64,
        VIRTQ_DESC_F_WRITE,
        0,
    );
    let mut con_rx_avail = vec![0u8; 64];
    con_rx_avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    con_rx_avail[4..6].copy_from_slice(&0u16.to_le_bytes());

    let mut code = Asm64::new();
    // Write a sentinel word on a separate 64 KiB-aligned page from target_addr.
    code.mov_u64(1, sentinel_addr);
    code.mov_u64(2, MAPPED_SENTINEL_VAL);
    code.stlr_x(2, 1);

    // Bring up virtio-console RX queue (queue 0).
    code.mov_u64(24, con_base);
    emit_virtio_mmio_write(&mut code, 24, REG_STATUS, 0);
    emit_virtio_mmio_write(&mut code, 24, REG_STATUS, STATUS_ACKNOWLEDGE);
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
    );
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES_SEL, 0);
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES, 0);
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES_SEL, 1);
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES, 1);
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    emit_virtio_queue_setup(
        &mut code,
        24,
        0,
        Q_SIZE,
        con_rx_desc_addr,
        con_rx_avail_addr,
        con_rx_used_addr,
    );
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
    code.dsb_sy();
    emit_virtio_mmio_write(&mut code, 24, REG_QUEUE_NOTIFY, 0);

    // Emit 'R' on the 8250 UART, then spin until 1 console RX buffer completes.
    code.mov_u64(10, UART_ADDR.raw());
    code.emit_uart_str(10, 2, b"R");

    code.mov_u64(1, con_rx_used_addr + 2);
    let wait_rx = code.pos();
    code.ldarh(2, 1);
    code.cmp_w_imm(2, 1);
    code.b_cond_back(COND_NE, wait_rx);

    // Store (0x5544_3322_1100_0000 | byte) at target_addr, read back its low byte, emit 'D'+byte.
    code.mov_u64(1, con_rx_buf_addr);
    code.ldrb(3, 1, 0);
    code.mov_u64(4, 0x5544_3322_1100_0000);
    code.orr_x_reg(4, 4, 3);
    code.mov_u64(5, target_addr);
    code.stlr_x(4, 5);
    code.ldrb(6, 5, 0);
    code.emit_uart_str(10, 2, b"D");
    code.strb(6, 10, 0);
    code.emit(Asm64::b_rel(0));

    build_arm64_image(
        0,
        IMAGE_SIZE,
        0,
        code.words(),
        &[
            (CON_RX_DESC_OFF, &con_rx_desc),
            (CON_RX_AVAIL_OFF, &con_rx_avail),
        ],
    )
}

#[test]
fn mapped_restore_isolates_siblings_preserves_image_and_matches_reader() {
    if !kvm_available() {
        return;
    }

    let t0 = Instant::now();
    let tmp = TempDir::new("mapped-siblings");
    let img_path = tmp.path().join("ram.img");
    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: 4096,
        agent_channel: None,
        extra: Default::default(),
    };

    let image = build_mapped_sibling_guest_image();
    let mut orig = Arm64Machine::start(make_cfg(), &mut Cursor::new(&image))
        .expect("start original sibling guest");
    assert!(
        orig.wait_serial(b"R", Instant::now() + TINY_DEADLINE),
        "original guest did not reach ready marker"
    );
    orig.pause().expect("pause original guest");
    let state = orig.save_state().expect("save_state");
    {
        let mut img_file = File::create(&img_path).expect("create ram.img");
        orig.save_ram(&mut img_file).expect("save_ram to file");
        img_file.flush().expect("flush ram.img");
    }
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(orig);

    let original_bytes = fs::read(&img_path).expect("read original image");
    assert_eq!(original_bytes.len() as u64, MIN_RAM_BYTES);
    let img_fd = File::open(&img_path).expect("open image ro");
    let whole_piece = [RamPiece {
        image_offset: 0,
        file: img_fd.as_fd(),
        file_offset: 0,
        len: MIN_RAM_BYTES,
    }];

    // Restore two sibling machines concurrently from the same image file.
    let prep_a =
        Arm64Machine::restore_mapped(make_cfg(), &state, &whole_piece).expect("restore_mapped A");
    prep_a
        .populate_ram(0, 2 * dirty_page_bytes())
        .expect("populate_ram A");
    let mut mach_a = prep_a.start().expect("start A");
    let mut mach_b = Arm64Machine::restore_mapped(make_cfg(), &state, &whole_piece)
        .expect("restore_mapped B")
        .start()
        .expect("start B");

    assert_eq!(mach_a.write_console_input(b"A"), 1);
    assert_eq!(mach_b.write_console_input(b"B"), 1);
    assert!(
        mach_a.wait_serial(b"DA", Instant::now() + TINY_DEADLINE),
        "machine A did not emit read-back byte (serial={:?})",
        String::from_utf8_lossy(&mach_a.serial_output().snapshot())
    );
    assert!(
        mach_b.wait_serial(b"DB", Instant::now() + TINY_DEADLINE),
        "machine B did not emit read-back byte (serial={:?})",
        String::from_utf8_lossy(&mach_b.serial_output().snapshot())
    );

    mach_a.pause().expect("pause A");
    mach_b.pause().expect("pause B");

    let target_addr = RAM_BASE.raw() + MAPPED_TARGET_OFF;
    assert_eq!(
        read_guest_u64(&mach_a, target_addr),
        0x5544_3322_1100_0000 | u64::from(b'A')
    );
    assert_eq!(
        read_guest_u64(&mach_b, target_addr),
        0x5544_3322_1100_0000 | u64::from(b'B')
    );

    // Save RAM of A after its write and verify it reflects A's write and matches original elsewhere.
    let mut saved_a = Vec::new();
    mach_a.save_ram(&mut saved_a).expect("save_ram of A");
    assert_eq!(saved_a.len() as u64, MIN_RAM_BYTES);
    let target_off = MAPPED_TARGET_OFF as usize;
    assert_eq!(
        &saved_a[target_off..target_off + 8],
        &(0x5544_3322_1100_0000u64 | u64::from(b'A')).to_le_bytes()
    );
    let sentinel_off = MAPPED_SENTINEL_OFF as usize;
    assert_eq!(
        &saved_a[sentinel_off..sentinel_off + 8],
        &original_bytes[sentinel_off..sentinel_off + 8]
    );
    assert_eq!(&saved_a[..64], &original_bytes[..64]);

    assert_eq!(mach_a.stop(), MachineExit::Stopped);
    assert_eq!(mach_b.stop(), MachineExit::Stopped);
    drop(mach_a);
    drop(mach_b);

    // Backing image file is byte-for-byte unchanged after both siblings ran and stopped.
    assert_eq!(
        fs::read(&img_path).expect("re-read image"),
        original_bytes,
        "backing image file was modified by restored siblings"
    );

    // Mapped restore and reader restore from the same image reach the same guest-visible result.
    let mut reader_file = File::open(&img_path).expect("open image for reader");
    let mut mach_reader = Arm64Machine::restore(make_cfg(), &state, &mut reader_file)
        .expect("reader restore")
        .start()
        .expect("start reader");
    let mut mach_mapped = Arm64Machine::restore_mapped(make_cfg(), &state, &whole_piece)
        .expect("mapped restore")
        .start()
        .expect("start mapped");
    assert_eq!(mach_reader.write_console_input(b"Z"), 1);
    assert_eq!(mach_mapped.write_console_input(b"Z"), 1);
    assert!(mach_reader.wait_serial(b"DZ", Instant::now() + TINY_DEADLINE));
    assert!(mach_mapped.wait_serial(b"DZ", Instant::now() + TINY_DEADLINE));
    mach_reader.pause().expect("pause reader");
    mach_mapped.pause().expect("pause mapped");
    assert_eq!(
        read_guest_u64(&mach_reader, target_addr),
        read_guest_u64(&mach_mapped, target_addr)
    );
    assert_eq!(
        read_guest_u64(&mach_reader, RAM_BASE.raw() + MAPPED_SENTINEL_OFF),
        MAPPED_SENTINEL_VAL
    );
    assert_eq!(
        read_guest_u64(&mach_mapped, RAM_BASE.raw() + MAPPED_SENTINEL_OFF),
        MAPPED_SENTINEL_VAL
    );
    assert_eq!(mach_reader.stop(), MachineExit::Stopped);
    assert_eq!(mach_mapped.stop(), MachineExit::Stopped);

    eprintln!(
        "arm64 mapped_restore sibling isolation + reader parity completed in {:?}",
        t0.elapsed()
    );
}

#[test]
fn mapped_restore_over_sparse_image_reads_holes_as_zero_and_keeps_writes_private() {
    if !kvm_available() {
        return;
    }

    // arm64 `ram_regions` always returns a single contiguous region `(RAM_BASE, ram_bytes)` up to
    // `IPA_LIMIT` (1 TiB), so multi-region splitting cannot be triggered on arm64. This test
    // covers a sparse file hole, an uncovered gap between pieces, and private writes in one region.
    const IMAGE_SIZE: u64 = 0x2_0000;
    const TRIGGER_OFF: u64 = 0x1_0000;
    const HOLE_OFF: u64 = 0x100_0000; // 16 MiB: inside piece 0's sparse hole
    const PIECE0_LEN: u64 = 0x180_0000; // 24 MiB
    const UNCOVERED_OFF: u64 = 0x200_0000; // 32 MiB: uncovered gap between pieces
    const PIECE1_OFF: u64 = 0x300_0000; // 48 MiB
    const HIGH_MARKER_OFF: u64 = MIN_RAM_BYTES - 0x1_0000; // last 64 KiB page
    const WRITE_PATTERN: u64 = 0x7766_5544_3322_1100;

    let base = RAM_BASE.raw();
    let trigger_addr = base + TRIGGER_OFF;
    let hole_addr = base + HOLE_OFF;
    let uncovered_addr = base + UNCOVERED_OFF;
    let high_marker_addr = base + HIGH_MARKER_OFF;

    let mut code = Asm64::new();
    code.mov_u64(10, UART_ADDR.raw());
    code.emit_uart_str(10, 2, b"R");

    code.mov_u64(1, trigger_addr);
    let wait_trigger = code.pos();
    code.ldarb(2, 1);
    code.cbz_w_back(2, wait_trigger);

    // Check sparse file hole reads as zero -> emit 'Z' (or 'X' if non-zero).
    code.mov_u64(1, hole_addr);
    code.ldr_x(2, 1, 0);
    let hole_zero = code.cbz_x_placeholder(2);
    code.emit_uart_str(10, 3, b"X");
    let after_hole = code.b_placeholder();
    let hole_zero_lbl = code.pos();
    code.patch_cbz_x(hole_zero, 2, hole_zero_lbl);
    code.emit_uart_str(10, 3, b"Z");
    let after_hole_lbl = code.pos();
    code.patch_b(after_hole, after_hole_lbl);

    // Check uncovered inter-piece gap reads as zero -> emit 'U' (or 'X' if non-zero).
    code.mov_u64(1, uncovered_addr);
    code.ldr_x(2, 1, 0);
    let uncov_zero = code.cbz_x_placeholder(2);
    code.emit_uart_str(10, 3, b"X");
    let after_uncov = code.b_placeholder();
    let uncov_zero_lbl = code.pos();
    code.patch_cbz_x(uncov_zero, 2, uncov_zero_lbl);
    code.emit_uart_str(10, 3, b"U");
    let after_uncov_lbl = code.pos();
    code.patch_b(after_uncov, after_uncov_lbl);

    // Read marker byte from piece 1 near the top of RAM and emit it.
    code.mov_u64(1, high_marker_addr);
    code.ldrb(2, 1, 0);
    code.strb(2, 10, 0);

    // Write into both the sparse hole page and the mapped high page; neither may touch the file.
    code.mov_u64(3, WRITE_PATTERN);
    code.mov_u64(1, hole_addr + 8);
    code.stlr_x(3, 1);
    code.mov_u64(1, high_marker_addr + 8);
    code.stlr_x(3, 1);

    code.emit_uart_str(10, 2, b"!");
    code.emit(Asm64::b_rel(0));

    let image = build_arm64_image(0, IMAGE_SIZE, 0, code.words(), &[]);
    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: 4096,
        agent_channel: None,
        extra: Default::default(),
    };

    let t0 = Instant::now();
    let tmp = TempDir::new("mapped-sparse");
    let img_path = tmp.path().join("sparse.img");

    let mut orig =
        Arm64Machine::start(make_cfg(), &mut Cursor::new(&image)).expect("start sparse guest");
    assert!(
        orig.wait_serial(b"R", Instant::now() + TINY_DEADLINE),
        "sparse guest did not reach ready marker"
    );
    orig.pause().expect("pause sparse guest");
    let state = orig.save_state().expect("save_state sparse");

    let mut low_head = vec![0u8; IMAGE_SIZE as usize];
    orig.read_guest_memory(RAM_BASE, &mut low_head)
        .expect("read low head");
    low_head[TRIGGER_OFF as usize] = 1;
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(orig);

    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&img_path)
            .expect("create sparse.img");
        f.set_len(MIN_RAM_BYTES).expect("set_len sparse.img");
        f.seek(SeekFrom::Start(0)).expect("seek 0");
        f.write_all(&low_head).expect("write low head");
        f.seek(SeekFrom::Start(HIGH_MARKER_OFF))
            .expect("seek high marker");
        f.write_all(b"H").expect("write high marker");
        f.flush().expect("flush sparse.img");
    }

    let img_fd = File::open(&img_path).expect("open sparse.img ro");
    let pieces = [
        RamPiece {
            image_offset: 0,
            file: img_fd.as_fd(),
            file_offset: 0,
            len: PIECE0_LEN,
        },
        RamPiece {
            image_offset: PIECE1_OFF,
            file: img_fd.as_fd(),
            file_offset: PIECE1_OFF,
            len: MIN_RAM_BYTES - PIECE1_OFF,
        },
    ];
    let mut restored = Arm64Machine::restore_mapped(make_cfg(), &state, &pieces)
        .expect("restore_mapped sparse")
        .start()
        .expect("start sparse restored");
    assert!(
        restored.wait_serial(b"ZUH!", Instant::now() + TINY_DEADLINE),
        "sparse restored guest did not emit expected ZUH! (serial={:?})",
        String::from_utf8_lossy(&restored.serial_output().snapshot())
    );
    restored.pause().expect("pause sparse restored");
    assert_eq!(read_guest_u64(&restored, hole_addr + 8), WRITE_PATTERN);
    assert_eq!(
        read_guest_u64(&restored, high_marker_addr + 8),
        WRITE_PATTERN
    );
    assert_eq!(restored.stop(), MachineExit::Stopped);
    drop(restored);

    // Confirm the sparse file stayed zero at both written offsets.
    let mut verify = File::open(&img_path).expect("re-open sparse.img");
    for off in [HOLE_OFF + 8, HIGH_MARKER_OFF + 8] {
        verify.seek(SeekFrom::Start(off)).expect("seek verify");
        let mut disk_bytes = [0xffu8; 8];
        verify.read_exact(&mut disk_bytes).expect("read disk bytes");
        assert_eq!(
            disk_bytes, [0u8; 8],
            "sparse file at offset {off:#x} was modified"
        );
    }

    eprintln!(
        "arm64 mapped_restore sparse image + uncovered gap completed in {:?}",
        t0.elapsed()
    );
}

#[test]
fn mapped_restore_refuses_invalid_pieces_before_mapping() {
    if !kvm_available() {
        return;
    }

    let t0 = Instant::now();
    let ps = dirty_page_bytes();
    let tmp = TempDir::new("mapped-refusals");
    let small_path = tmp.path().join("small.img");
    {
        let f = File::create(&small_path).expect("create small.img");
        f.set_len(4 * ps).expect("set_len small.img");
    }
    let small_fd = File::open(&small_path).expect("open small.img");
    let dir_fd = File::open(tmp.path()).expect("open dir");

    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: 4096,
        agent_channel: None,
        extra: Default::default(),
    };

    let mut spin = Asm64::new();
    spin.emit(Asm64::b_rel(0));
    let spin_img = build_arm64_image(0, 0x1000, 0, spin.words(), &[]);
    let mut orig = Arm64Machine::start(make_cfg(), &mut Cursor::new(&spin_img))
        .expect("start spin guest for state");
    orig.pause().expect("pause");
    let state = orig.save_state().expect("save_state");
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(orig);

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: small_fd.as_fd(),
                file_offset: 0,
                len: 0,
            }],
        )
        .err(),
        Some(Error::RamPieceEmpty)
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 1,
                file: small_fd.as_fd(),
                file_offset: 0,
                len: ps,
            }],
        )
        .err(),
        Some(Error::RamPieceNotAligned {
            field: "image_offset",
            value: 1,
            align: ps,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: small_fd.as_fd(),
                file_offset: 1,
                len: ps,
            }],
        )
        .err(),
        Some(Error::RamPieceNotAligned {
            field: "file_offset",
            value: 1,
            align: ps,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: small_fd.as_fd(),
                file_offset: 0,
                len: ps + 1,
            }],
        )
        .err(),
        Some(Error::RamPieceNotAligned {
            field: "len",
            value: ps + 1,
            align: ps,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: MIN_RAM_BYTES - ps,
                file: small_fd.as_fd(),
                file_offset: 0,
                len: 2 * ps,
            }],
        )
        .err(),
        Some(Error::RamPieceOutOfBounds {
            image_offset: MIN_RAM_BYTES - ps,
            len: 2 * ps,
            ram_bytes: MIN_RAM_BYTES,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[
                RamPiece {
                    image_offset: 0,
                    file: small_fd.as_fd(),
                    file_offset: 0,
                    len: 2 * ps,
                },
                RamPiece {
                    image_offset: ps,
                    file: small_fd.as_fd(),
                    file_offset: 0,
                    len: 2 * ps,
                },
            ],
        )
        .err(),
        Some(Error::RamPieceOverlap)
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: small_fd.as_fd(),
                file_offset: 3 * ps,
                len: 2 * ps,
            }],
        )
        .err(),
        Some(Error::RamPieceFileTooShort {
            file_offset: 3 * ps,
            len: 2 * ps,
            file_len: 4 * ps,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: dir_fd.as_fd(),
                file_offset: 0,
                len: ps,
            }],
        )
        .err(),
        Some(Error::RamPieceNotRegularFile)
    );

    eprintln!(
        "arm64 mapped_restore refusal checks completed in {:?}",
        t0.elapsed()
    );
}

// ---------------------------------------------------------------------------
// Partial restore: RAM that is missing until a resolver supplies it
// ---------------------------------------------------------------------------

// Offsets into the RAM image, which starts at `RAM_BASE`.
const PARTIAL_UNIT: u64 = 256 * 1024;
const PARTIAL_TRIGGER_OFF: u64 = 0x0f00;
const PARTIAL_DONE_OFF: u64 = 0x0f08;
const PARTIAL_LUT_OFF: usize = 0x0f10;
const PARTIAL_READ_OFF: u64 = 0x20_0000;
const PARTIAL_READ_PAGES: u64 = 256; // four units
const PARTIAL_WRITE_OFF: u64 = 0x30_0000;
const PARTIAL_WRITE_PAGES: u64 = 128; // two units
const PARTIAL_FAIL_OFF: u64 = 0x40_0000;
const PARTIAL_SEED: u64 = 0x1122_3344_5566_7789;
const PARTIAL_STEP: u64 = 0x9e37_79b9_7f4a_7c15;
const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// A guest in two phases. The first writes a distinct value at the start of each of
/// `PARTIAL_READ_PAGES` 4 KiB pages from `PARTIAL_READ_OFF`, prints `R` and waits for the byte
/// at `PARTIAL_TRIGGER_OFF`. The second hashes those values (64-bit FNV-1a), writes values
/// derived from the hash across `PARTIAL_WRITE_PAGES` pages from `PARTIAL_WRITE_OFF`, prints
/// the hash as 16 hex digits and `!`, and waits for the byte at `PARTIAL_DONE_OFF`.
fn build_partial_pattern_guest_image() -> Vec<u8> {
    let base = RAM_BASE.raw();
    let mut code = Asm64::new();
    code.mov_u64(10, UART_ADDR.raw());
    code.mov_u64(9, 0x1000);

    code.mov_u64(1, base + PARTIAL_READ_OFF);
    code.mov_u64(2, PARTIAL_READ_PAGES);
    code.mov_u64(0, PARTIAL_SEED);
    code.mov_u64(3, PARTIAL_STEP);
    let fill = code.pos();
    code.add_x_reg(0, 0, 3);
    code.str_x(0, 1, 0);
    code.add_x_reg(1, 1, 9);
    code.sub_x_imm(2, 2, 1);
    code.cbnz_x_back(2, fill);

    code.emit_uart_str(10, 2, b"R");
    code.mov_u64(4, base + PARTIAL_TRIGGER_OFF);
    let wait = code.pos();
    code.ldrb(5, 4, 0);
    code.cbz_w_back(5, wait);

    code.mov_u64(0, FNV_BASIS);
    code.mov_u64(7, FNV_PRIME);
    code.mov_u64(1, base + PARTIAL_READ_OFF);
    code.mov_u64(2, PARTIAL_READ_PAGES);
    let hash = code.pos();
    code.ldr_x(6, 1, 0);
    code.eor_x_reg(0, 0, 6);
    code.mul_x(0, 0, 7);
    code.add_x_reg(1, 1, 9);
    code.sub_x_imm(2, 2, 1);
    code.cbnz_x_back(2, hash);
    code.mov_x(8, 0);

    code.mov_u64(1, base + PARTIAL_WRITE_OFF);
    code.mov_u64(2, PARTIAL_WRITE_PAGES);
    let derive = code.pos();
    code.eor_x_reg(0, 0, 2);
    code.str_x(0, 1, 0);
    code.add_x_reg(1, 1, 9);
    code.sub_x_imm(2, 2, 1);
    code.cbnz_x_back(2, derive);

    code.mov_u64(11, 0xf);
    code.mov_u64(12, base + PARTIAL_LUT_OFF as u64);
    for nibble in (0..16u16).rev() {
        code.movz_x(3, nibble * 4, 0);
        code.lsr_x_reg(2, 8, 3);
        code.and_x_reg(2, 2, 11);
        code.ldrb_reg(2, 12, 2);
        code.strb(2, 10, 0);
    }
    code.emit_uart_str(10, 2, b"!");

    code.mov_u64(4, base + PARTIAL_DONE_OFF);
    let done = code.pos();
    code.ldrb(5, 4, 0);
    code.cbz_w_back(5, done);
    code.emit(Asm64::b_rel(0));

    assert!(IMAGE_HEADER_SIZE + code.pos() * 4 <= PARTIAL_TRIGGER_OFF as usize);
    build_arm64_image(
        0,
        0x2_0000,
        0,
        code.words(),
        &[(PARTIAL_LUT_OFF, b"0123456789abcdef")],
    )
}

fn expected_partial_reply() -> String {
    let (mut val, mut hash) = (PARTIAL_SEED, FNV_BASIS);
    for _ in 0..PARTIAL_READ_PAGES {
        val = val.wrapping_add(PARTIAL_STEP);
        hash = (hash ^ val).wrapping_mul(FNV_PRIME);
    }
    format!("{hash:016x}!")
}

/// A guest that prints `R`, waits for the byte at `PARTIAL_TRIGGER_OFF`, reads the page at
/// `PARTIAL_FAIL_OFF` and prints `!`.
fn build_partial_fail_touch_guest_image() -> Vec<u8> {
    let base = RAM_BASE.raw();
    let mut code = Asm64::new();
    code.mov_u64(10, UART_ADDR.raw());
    code.emit_uart_str(10, 2, b"R");
    code.mov_u64(4, base + PARTIAL_TRIGGER_OFF);
    let wait = code.pos();
    code.ldrb(5, 4, 0);
    code.cbz_w_back(5, wait);
    code.mov_u64(1, base + PARTIAL_FAIL_OFF);
    code.ldr_x(0, 1, 0);
    code.emit_uart_str(10, 2, b"!");
    code.emit(Asm64::b_rel(0));
    build_arm64_image(0, 0x2_0000, 0, code.words(), &[])
}

fn partial_cfg() -> MachineConfig {
    MachineConfig {
        output_capacity: 4096,
        ..tiny_config(1)
    }
}

/// Boots `image`, waits for `R`, and saves the machine: the state is returned and the RAM
/// image is written to `ram_path` with the trigger byte set, so that a machine restored from
/// it goes straight on to the second phase.
fn partial_boot_and_save(image: &[u8], ram_path: &Path) -> Vec<u8> {
    let mut orig = Arm64Machine::start(partial_cfg(), &mut Cursor::new(image))
        .expect("Arm64Machine::start (partial restore setup)");
    assert!(
        orig.wait_serial(b"R", Instant::now() + TINY_DEADLINE),
        "the setup guest did not print R"
    );
    orig.pause().expect("pause the setup guest");
    let state = orig.save_state().expect("save_state");
    let mut ram = Vec::new();
    orig.save_ram(&mut ram).expect("save_ram");
    assert_eq!(orig.stop(), MachineExit::Stopped);
    assert_eq!(ram.len() as u64, MIN_RAM_BYTES);
    ram[PARTIAL_TRIGGER_OFF as usize] = 1;
    fs::write(ram_path, &ram).expect("write ram.img");
    state
}

fn restore_partial_or_skip<P, R>(
    config: MachineConfig,
    state: &[u8],
    missing: &[(u64, u64)],
    prepare: P,
) -> Option<PreparedMachine>
where
    P: FnOnce(RamImage) -> io::Result<R>,
    R: FnMut(u64, u64) -> io::Result<()> + Send + 'static,
{
    if !missing_watch_available() {
        return None;
    }
    Some(Arm64Machine::restore_partial(config, state, missing, prepare).expect("restore_partial"))
}

fn in_ranges(offset: u64, ranges: &[(u64, u64)]) -> bool {
    ranges
        .iter()
        .any(|&(start, len)| offset >= start && offset < start + len)
}

// What the two pattern-guest tests leave missing: two of the four units the guest reads, and
// everything from the second unit it writes to the end of RAM.
const PARTIAL_MISSING: [(u64, u64); 2] = [
    (0x28_0000, 2 * PARTIAL_UNIT),
    (0x34_0000, MIN_RAM_BYTES - 0x34_0000),
];
const PARTIAL_MISSING_UNITS: u64 = 2 + (MIN_RAM_BYTES - 0x34_0000) / PARTIAL_UNIT;

/// A machine restored with part of its RAM missing answers as an eagerly restored twin does.
/// Part of the image is mapped and part copied before the start; the rest is supplied in
/// 256 KiB units, by a copy or by mapping the file, where the guest first touches it.
#[test]
fn restore_partial_mixed_image_matches_eager_restore() {
    if !kvm_available() {
        return;
    }

    let tmp = TempDir::new("partial-mixed");
    let img_path = tmp.path().join("ram.img");
    let state = partial_boot_and_save(&build_partial_pattern_guest_image(), &img_path);

    let eager_reply = {
        let mut ram = File::open(&img_path).expect("open ram.img");
        let mut eager = Arm64Machine::restore(partial_cfg(), &state, &mut ram)
            .expect("restore the eager twin")
            .start()
            .expect("start the eager twin");
        assert!(
            eager.wait_serial(b"!", Instant::now() + TINY_DEADLINE),
            "the eager twin did not reply"
        );
        let reply = String::from_utf8(eager.serial_output().snapshot()).expect("utf8 reply");
        assert_eq!(eager.stop(), MachineExit::Stopped);
        reply
    };
    assert_eq!(eager_reply, expected_partial_reply());

    // [0, 0x24_0000): mapped before the start (the code and the first unit the guest reads).
    // [0x24_0000, 0x28_0000): copied before the start, in two calls split at an odd byte.
    // [0x28_0000, 0x30_0000): missing; the first unit is supplied by a copy, the second mapped.
    // [0x30_0000, 0x34_0000): mapped before the start (the first unit the guest writes).
    // [0x34_0000, end): missing; the first unit is supplied by a copy, the rest mapped.
    let calls = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let calls_cb = Arc::clone(&calls);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));
    let Some(prepared) =
        restore_partial_or_skip(partial_cfg(), &state, &PARTIAL_MISSING, move |handle| {
            handle
                .map_piece(0, img.as_fd(), 0, 0x24_0000)
                .map_err(io::Error::other)?;
            let mut unit = vec![0u8; PARTIAL_UNIT as usize];
            img.read_exact_at(&mut unit, 0x24_0000)?;
            handle
                .fill(0x24_0000, &unit[..12345])
                .map_err(io::Error::other)?;
            handle
                .fill(0x24_0000 + 12345, &unit[12345..])
                .map_err(io::Error::other)?;
            handle
                .map_piece(0x30_0000, img.as_fd(), 0x30_0000, PARTIAL_UNIT)
                .map_err(io::Error::other)?;

            Ok(move |image_offset: u64, len: u64| {
                calls_cb.lock().expect("calls").push((image_offset, len));
                let start = image_offset - image_offset % PARTIAL_UNIT;
                if start == 0x28_0000 || start == 0x34_0000 {
                    let mut buf = vec![0u8; PARTIAL_UNIT as usize];
                    img.read_exact_at(&mut buf, start)?;
                    handle.fill(start, &buf).map_err(io::Error::other)
                } else {
                    handle
                        .map_piece(start, img.as_fd(), start, PARTIAL_UNIT)
                        .map_err(io::Error::other)
                }
            })
        })
    else {
        return;
    };

    let mut partial = prepared.start().expect("start the partial twin");
    assert!(
        partial.wait_serial(b"!", Instant::now() + TINY_DEADLINE),
        "the partial twin did not reply"
    );
    let partial_reply = String::from_utf8(partial.serial_output().snapshot()).expect("utf8 reply");
    assert_eq!(partial_reply, eager_reply);
    assert_eq!(partial.stop(), MachineExit::Stopped);
    drop(partial);

    let calls = calls.lock().expect("calls");
    assert!(
        (calls.len() as u64) <= PARTIAL_MISSING_UNITS,
        "the resolver was called {} times for {PARTIAL_MISSING_UNITS} missing units",
        calls.len()
    );
    for &(offset, len) in calls.iter() {
        assert_eq!(len, dirty_page_bytes());
        assert!(
            in_ranges(offset, &PARTIAL_MISSING),
            "the resolver was called for {offset:#x}, which was not missing"
        );
    }
    let asked_in = |unit: u64| calls.iter().any(|&(o, _)| o - o % PARTIAL_UNIT == unit);
    assert!(asked_in(0x28_0000), "the guest's read of a copied unit");
    assert!(asked_in(0x2c_0000), "the guest's read of a mapped unit");
    assert!(asked_in(0x34_0000), "the guest's write to a copied unit");
}

/// A save of the RAM after a partial restore supplies every unit still missing, once, and is
/// byte for byte the save of an eagerly restored twin taken through the same steps.
#[test]
fn restore_partial_save_ram_matches_eager_twin_byte_for_byte() {
    if !kvm_available() {
        return;
    }

    let tmp = TempDir::new("partial-save");
    let img_path = tmp.path().join("ram.img");
    let state = partial_boot_and_save(&build_partial_pattern_guest_image(), &img_path);

    let eager_saved = {
        let mut ram = File::open(&img_path).expect("open ram.img");
        let mut eager = Arm64Machine::restore(partial_cfg(), &state, &mut ram)
            .expect("restore the eager twin")
            .start()
            .expect("start the eager twin");
        assert!(
            eager.wait_serial(b"!", Instant::now() + TINY_DEADLINE),
            "the eager twin did not reply"
        );
        eager.pause().expect("pause the eager twin");
        let mut saved = Vec::with_capacity(MIN_RAM_BYTES as usize);
        eager.save_ram(&mut saved).expect("save_ram (eager)");
        assert_eq!(eager.stop(), MachineExit::Stopped);
        saved
    };

    let calls = Arc::new(Mutex::new(Vec::<u64>::new()));
    let calls_cb = Arc::clone(&calls);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));
    let Some(prepared) =
        restore_partial_or_skip(partial_cfg(), &state, &PARTIAL_MISSING, move |handle| {
            handle
                .map_piece(0, img.as_fd(), 0, 0x24_0000)
                .map_err(io::Error::other)?;
            let mut unit = vec![0u8; PARTIAL_UNIT as usize];
            img.read_exact_at(&mut unit, 0x24_0000)?;
            handle.fill(0x24_0000, &unit).map_err(io::Error::other)?;
            handle
                .map_piece(0x30_0000, img.as_fd(), 0x30_0000, PARTIAL_UNIT)
                .map_err(io::Error::other)?;

            Ok(move |image_offset: u64, _len: u64| {
                calls_cb.lock().expect("calls").push(image_offset);
                let start = image_offset - image_offset % PARTIAL_UNIT;
                if (start / PARTIAL_UNIT).is_multiple_of(2) {
                    let mut buf = vec![0u8; PARTIAL_UNIT as usize];
                    img.read_exact_at(&mut buf, start)?;
                    handle.fill(start, &buf).map_err(io::Error::other)
                } else {
                    handle
                        .map_piece(start, img.as_fd(), start, PARTIAL_UNIT)
                        .map_err(io::Error::other)
                }
            })
        })
    else {
        return;
    };

    let mut partial = prepared.start().expect("start the partial twin");
    assert!(
        partial.wait_serial(b"!", Instant::now() + TINY_DEADLINE),
        "the partial twin did not reply"
    );
    partial.pause().expect("pause the partial twin");
    let before_calls = calls.lock().expect("calls").clone();
    let before_count = before_calls.len();
    let before_units: BTreeSet<u64> = before_calls.iter().map(|&o| o - o % PARTIAL_UNIT).collect();
    for unit in [0x28_0000u64, 0x2c_0000, 0x34_0000] {
        assert!(
            before_units.contains(&unit),
            "the guest should have fetched touched missing unit {unit:#x} before save_ram \
             (got {before_units:#x?})"
        );
    }
    assert!(
        (before_units.len() as u64) < PARTIAL_MISSING_UNITS,
        "at least one missing unit must remain unfetched when save_ram begins \
         (got {} of {PARTIAL_MISSING_UNITS}: {before_units:#x?})",
        before_units.len()
    );
    let mut partial_saved = Vec::with_capacity(MIN_RAM_BYTES as usize);
    partial
        .save_ram(&mut partial_saved)
        .expect("save_ram (partial)");
    assert_eq!(partial.stop(), MachineExit::Stopped);
    drop(partial);

    assert_eq!(partial_saved.len(), eager_saved.len());
    assert!(
        partial_saved == eager_saved,
        "the two saves differ, first at {:#x}",
        partial_saved
            .iter()
            .zip(&eager_saved)
            .position(|(a, b)| a != b)
            .unwrap_or(0)
    );

    let calls = calls.lock().expect("calls");
    assert_eq!(
        calls.len() as u64,
        PARTIAL_MISSING_UNITS,
        "the save supplies every unit still missing, once"
    );
    for &offset in calls.iter() {
        assert!(
            in_ranges(offset, &PARTIAL_MISSING),
            "the resolver was called for {offset:#x}, which was not missing"
        );
    }
    let after_units: BTreeSet<u64> = calls[before_count..]
        .iter()
        .map(|&o| o - o % PARTIAL_UNIT)
        .collect();
    assert!(
        !after_units.is_empty(),
        "save_ram should have fetched at least one remaining missing unit"
    );
    assert!(
        before_units.is_disjoint(&after_units),
        "save_ram re-fetched units already supplied before save_ram: \
         before={before_units:#x?}, after={after_units:#x?}"
    );
    let expected_units: BTreeSet<u64> = PARTIAL_MISSING
        .iter()
        .flat_map(|&(start, len)| (start..start + len).step_by(PARTIAL_UNIT as usize))
        .collect();
    let all_units: BTreeSet<u64> = before_units.union(&after_units).copied().collect();
    assert_eq!(
        all_units, expected_units,
        "before_units union after_units should cover every missing unit"
    );
}

/// A resolver that fails for a page the guest touches ends the machine with a platform error,
/// the guest does not go on, and stopping the machine does not hang.
#[test]
fn restore_partial_failing_resolver_ends_machine_without_hanging() {
    if !kvm_available() {
        return;
    }

    let page = dirty_page_bytes();
    let tmp = TempDir::new("partial-fails");
    let img_path = tmp.path().join("ram.img");
    let state = partial_boot_and_save(&build_partial_fail_touch_guest_image(), &img_path);

    let asked = Arc::new(Mutex::new(Vec::<u64>::new()));
    let asked_cb = Arc::clone(&asked);
    let img = File::open(&img_path).expect("open ram.img");
    let missing = [(PARTIAL_FAIL_OFF, page)];
    let Some(prepared) = restore_partial_or_skip(partial_cfg(), &state, &missing, move |handle| {
        let after = PARTIAL_FAIL_OFF + page;
        handle
            .map_piece(0, img.as_fd(), 0, PARTIAL_FAIL_OFF)
            .map_err(io::Error::other)?;
        handle
            .map_piece(after, img.as_fd(), after, MIN_RAM_BYTES - after)
            .map_err(io::Error::other)?;
        Ok(move |image_offset: u64, _len: u64| {
            asked_cb.lock().expect("asked").push(image_offset);
            Err(io::Error::other("the fetch of a missing page failed"))
        })
    }) else {
        return;
    };

    let mut machine = prepared.start().expect("start the guest");
    let exit = machine
        .wait_exit(Instant::now() + TINY_DEADLINE)
        .expect("the machine ends when the resolver fails");
    assert!(
        matches!(
            exit,
            MachineExit::Error {
                vcpu: 0,
                exit: FatalExit::Platform(_),
            }
        ),
        "{exit:?}"
    );
    assert!(
        !machine.serial_output().snapshot().contains(&b'!'),
        "the guest went on past the page that was refused"
    );
    assert_eq!(*asked.lock().expect("asked"), vec![PARTIAL_FAIL_OFF]);

    let t0 = Instant::now();
    assert_eq!(machine.stop(), exit);
    drop(machine);
    assert!(t0.elapsed() < TINY_DEADLINE, "stopping took too long");
}

/// A Linux guest restored with all of its RAM missing runs a command and still has the file it
/// wrote before the save; its memory arrives in 256 KiB units as it is touched.
#[test]
fn restore_partial_whole_image_missing_linux_guest() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "partial-linux");
    let root_path = tmp.path().join("rootfs.ext4");
    let ram_path = tmp.path().join("ram.img");

    let mut kernel = File::open(&image_path).expect("open Image");
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(
        linux_config(rootfs_file, None, ExtraDevices::default()),
        &mut kernel,
    )
    .expect("Arm64Machine::start (partial restore, Linux)");
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"echo vivid-partial-secret-4291 > /tmp/before_save.txt\n\
          echo \"WR\"\"OTE:OK:END\"\n",
        deadline,
    );
    let wrote = wait_console_line_containing(&mut machine, "WROTE:", ":END", deadline, "WROTE");
    wait_prompt_after(&mut machine, wrote.as_bytes(), deadline, "WROTE");

    machine.pause().expect("pause");
    let state = machine.save_state().expect("save_state");
    {
        let mut ram = BufWriter::new(File::create(&ram_path).expect("create ram.img"));
        machine.save_ram(&mut ram).expect("save_ram");
        ram.flush().expect("flush ram.img");
    }
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let ram = File::open(&ram_path).expect("open ram.img");
    let supplied = Arc::new(AtomicUsize::new(0));
    let supplied_cb = Arc::clone(&supplied);
    let missing = [(0, GUEST_RAM_BYTES)];
    let config = linux_config(open_disk(&root_path, true), None, ExtraDevices::default());
    let Some(prepared) = restore_partial_or_skip(config, &state, &missing, move |handle| {
        Ok(move |image_offset: u64, _len: u64| {
            supplied_cb.fetch_add(1, Ordering::Relaxed);
            let start = image_offset - image_offset % PARTIAL_UNIT;
            handle
                .map_piece(start, ram.as_fd(), start, PARTIAL_UNIT)
                .map_err(io::Error::other)
        })
    }) else {
        return;
    };

    let mut machine = prepared.start().expect("start the restored guest");
    let deadline = Instant::now() + LINUX_BOOT_DEADLINE;
    write_all_console_input(&machine, b"echo \"CM\"\"D1:$(uname -s):END\"\n", deadline);
    let cmd1 = wait_console_line_containing(&mut machine, "CMD1:", ":END", deadline, "CMD1");
    assert_eq!(cmd1, "CMD1:Linux:END");
    wait_prompt_after(&mut machine, cmd1.as_bytes(), deadline, "CMD1");
    write_all_console_input(
        &machine,
        b"echo \"CM\"\"D2:$(cat /tmp/before_save.txt):END\"\n",
        deadline,
    );
    let cmd2 = wait_console_line_containing(&mut machine, "CMD2:", ":END", deadline, "CMD2");
    assert_eq!(cmd2, "CMD2:vivid-partial-secret-4291:END");
    wait_prompt_after(&mut machine, cmd2.as_bytes(), deadline, "CMD2");
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let supplied = supplied.load(Ordering::Relaxed) as u64;
    assert!(supplied > 0, "the resolver was never called");
    assert!(
        supplied <= GUEST_RAM_BYTES / PARTIAL_UNIT,
        "the resolver was called {supplied} times"
    );
}

// ---------------------------------------------------------------------------
// Agent channel: a second virtio console in a Linux guest
// ---------------------------------------------------------------------------

#[test]
fn linux_agent_channel_is_a_second_console_carrying_bytes_both_ways() {
    if !kvm_available() {
        return;
    }
    let Some((image_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "agent-channel");
    let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
    let mut kernel = File::open(&image_path).expect("open Image");

    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(block),
            output_capacity: 0,
            agent_channel: Some(AgentChannelConfig::default()),
            extra: Default::default(),
        },
        &mut kernel,
    )
    .expect("Arm64Machine::start (agent channel)");
    let mut sock = machine.take_agent_channel().expect("agent channel socket");
    assert!(machine.take_agent_channel().is_none());
    wait_prompt_after(
        &mut machine,
        b"VIVID-FIXTURE-READY",
        t0 + LINUX_BOOT_DEADLINE,
        "boot",
    );

    // The typed commands spell each marker with a break, so only their output matches.
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(
        &machine,
        b"[ \"$(cat /sys/bus/virtio/devices/virtio2/device)\" = 0x0003 ] && \
          exec 3<>/dev/hvc1 && stty raw -echo <&3 && echo \"HVC1\"\"_OPEN\"\n",
        deadline,
    );
    wait_prompt_after(&mut machine, b"HVC1_OPEN", deadline, "opening /dev/hvc1");

    write_all_console_input(&machine, b"echo from-guest-$((6*7)) >&3\n", deadline);
    sock.set_read_timeout(Some(LINUX_CMD_DEADLINE))
        .expect("set_read_timeout");
    let mut got = [0u8; 14];
    if let Err(err) = sock.read_exact(&mut got) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!("guest to host read failed: {err} (exit={exit:?})\n--- hvc0 ---\n{hvc}");
    }
    assert_eq!(&got, b"from-guest-42\n");

    write_all_console_input(&machine, b"echo \"GOT\"\"=$(head -c 12 <&3)\"\n", deadline);
    sock.write_all(b"from-host-77")
        .expect("host to guest write");
    wait_prompt_after(&mut machine, b"GOT=from-host-77", deadline, "host to guest");

    assert_eq!(machine.stop(), MachineExit::Stopped);
    eprintln!("arm64 vivid agent channel completed in {:?}", t0.elapsed());
}
