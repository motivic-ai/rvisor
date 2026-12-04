use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::{Kvm, dirty_page_bytes};
use rvisor_vivid::console;
use rvisor_vivid::loader::EM_X86_64;
use rvisor_vivid::x86_64::layout::MIN_RAM_BYTES;
use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};
use rvisor_vivid::{Error, RamImage};

pub const UNIT_BYTES: u64 = 256 * 1024;
pub const SEG_BASE: u64 = 0x10_0000;
pub const TRIGGER_OFF: usize = 0x0f00;
pub const DONE_TRIGGER_OFF: usize = 0x0f08;
pub const READ_BASE: u64 = 0x20_0000;
pub const READ_PAGES: u64 = 256; // 1 MiB = four 256 KiB units (0x20_0000..0x30_0000)
pub const WRITE_BASE: u64 = 0x30_0000;
pub const WRITE_PAGES: u64 = 128; // 512 KiB = two 256 KiB units (0x30_0000..0x38_0000)
pub const FAIL_ADDR: u64 = 0x40_0000;
pub const GUEST_RAM_BYTES: u64 = 128 * 1024 * 1024;
pub const DEADLINE: Duration = Duration::from_secs(15);
pub const BOOT_DEADLINE: Duration = Duration::from_secs(60);

pub type NoResolver = fn(u64, u64) -> io::Result<()>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-restore-partial-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct StopOnDrop(pub X86_64Machine);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = self.0.stop();
    }
}

pub struct ChildGuard(pub Option<std::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub fn require_kvm() -> bool {
    match Kvm::open() {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping restore_partial test: /dev/kvm is not available");
            false
        }
        Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
    }
}

pub fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
    if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
        let base = PathBuf::from(dir);
        let vmlinux = base.join("vmlinux");
        let rootfs = base.join("rootfs.ext4");
        assert!(
            vmlinux.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            vmlinux.display()
        );
        assert!(
            rootfs.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            rootfs.display()
        );
        return Some((vmlinux, rootfs));
    }
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid");
    let vmlinux = base.join("vmlinux");
    let rootfs = base.join("rootfs.ext4");
    if vmlinux.is_file() && rootfs.is_file() {
        Some((vmlinux, rootfs))
    } else {
        eprintln!(
            "skipping restore_partial Linux test: RVISOR_VIVID_FIXTURE is unset and {} does not exist",
            base.display()
        );
        None
    }
}

pub fn make_cfg(ram_bytes: u64) -> MachineConfig {
    MachineConfig {
        ram_bytes,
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
    }
}

pub fn emit_mov_r64_imm64(code: &mut Vec<u8>, reg_op: u8, val: u64) {
    code.extend_from_slice(&[0x48, reg_op]);
    code.extend_from_slice(&val.to_le_bytes());
}

pub fn emit_serial_imm(code: &mut Vec<u8>, byte: u8) {
    code.extend_from_slice(&[0x66, 0xba, 0xf8, 0x03]); // mov dx, 0x3f8
    code.extend_from_slice(&[0xb0, byte]); // mov al, byte
    code.push(0xee); // out dx, al
}

pub fn emit_store32(code: &mut Vec<u8>, addr: u64, val: u32) {
    emit_mov_r64_imm64(code, 0xbb, addr); // mov rbx, addr
    code.extend_from_slice(&[0xc7, 0x03]); // mov dword [rbx], val
    code.extend_from_slice(&val.to_le_bytes());
}

pub fn wrap_single_segment_elf(code: &[u8]) -> Vec<u8> {
    const EHDR: usize = 64;
    const PHDR: usize = 56;
    const PAYLOAD_OFF: usize = 0x1000;

    let mut seg = vec![0u8; 0x1000];
    assert!(code.len() <= TRIGGER_OFF, "guest code exceeds trigger slot");
    seg[..code.len()].copy_from_slice(code);

    let mut img = vec![0u8; PAYLOAD_OFF + seg.len()];
    img[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    img[4] = 2; // ELFCLASS64
    img[5] = 1; // ELFDATA2LSB
    img[6] = 1; // EV_CURRENT
    img[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    img[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
    img[20..24].copy_from_slice(&1u32.to_le_bytes());
    img[24..32].copy_from_slice(&SEG_BASE.to_le_bytes());
    img[32..40].copy_from_slice(&(EHDR as u64).to_le_bytes());
    img[52..54].copy_from_slice(&(EHDR as u16).to_le_bytes());
    img[54..56].copy_from_slice(&(PHDR as u16).to_le_bytes());
    img[56..58].copy_from_slice(&1u16.to_le_bytes());

    img[EHDR..EHDR + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    img[EHDR + 8..EHDR + 16].copy_from_slice(&(PAYLOAD_OFF as u64).to_le_bytes());
    img[EHDR + 16..EHDR + 24].copy_from_slice(&SEG_BASE.to_le_bytes());
    img[EHDR + 24..EHDR + 32].copy_from_slice(&SEG_BASE.to_le_bytes());
    img[EHDR + 32..EHDR + 40].copy_from_slice(&(seg.len() as u64).to_le_bytes());
    img[EHDR + 40..EHDR + 48].copy_from_slice(&(seg.len() as u64).to_le_bytes());
    img[PAYLOAD_OFF..PAYLOAD_OFF + seg.len()].copy_from_slice(&seg);
    img
}

/// Hand-assembled guest:
/// - Phase 1: fills the first qword of each of `READ_PAGES` pages at `READ_BASE` with a distinct
///   non-zero sequence, emits `R`, and waits on `[SEG_BASE + TRIGGER_OFF]`.
/// - Phase 2: hashes those qwords with 64-bit FNV-1a, writes derived qwords across `WRITE_PAGES`
///   pages at `WRITE_BASE`, emits the 16-char lowercase hex hash followed by `!`, and spins on
///   `[SEG_BASE + DONE_TRIGGER_OFF]` so callers can pause cleanly for `save_ram`.
pub fn build_pattern_guest_elf() -> Vec<u8> {
    let mut code = Vec::new();

    // Phase 1: fill READ_BASE..READ_BASE + READ_PAGES * 4096.
    emit_mov_r64_imm64(&mut code, 0xbf, READ_BASE); // mov rdi, READ_BASE
    emit_mov_r64_imm64(&mut code, 0xb9, READ_PAGES); // mov rcx, READ_PAGES
    emit_mov_r64_imm64(&mut code, 0xb8, 0x1122_3344_5566_7789); // mov rax, seed
    emit_mov_r64_imm64(&mut code, 0xba, 0x9e37_79b9_7f4a_7c15); // mov rdx, step
    code.extend_from_slice(&[0x48, 0x01, 0xd0]); // add rax, rdx
    code.extend_from_slice(&[0x48, 0x89, 0x07]); // mov [rdi], rax
    code.extend_from_slice(&[0x48, 0x81, 0xc7, 0x00, 0x10, 0x00, 0x00]); // add rdi, 0x1000
    code.extend_from_slice(&[0x48, 0xff, 0xc9]); // dec rcx
    code.extend_from_slice(&[0x75, 0xee]); // jnz -18

    emit_serial_imm(&mut code, b'R');

    emit_mov_r64_imm64(&mut code, 0xbb, SEG_BASE + TRIGGER_OFF as u64); // mov rbx, trigger
    code.extend_from_slice(&[0x8a, 0x03]); // mov al, [rbx]
    code.extend_from_slice(&[0x84, 0xc0]); // test al, al
    code.extend_from_slice(&[0x74, 0xfa]); // jz -6

    // Phase 2: FNV-1a over READ_PAGES qwords.
    emit_mov_r64_imm64(&mut code, 0xb8, 0xcbf2_9ce4_8422_2325); // mov rax, basis
    emit_mov_r64_imm64(&mut code, 0xba, 0x0000_0100_0000_01b3); // mov rdx, prime
    emit_mov_r64_imm64(&mut code, 0xbe, READ_BASE); // mov rsi, READ_BASE
    emit_mov_r64_imm64(&mut code, 0xb9, READ_PAGES); // mov rcx, READ_PAGES
    code.extend_from_slice(&[0x48, 0x33, 0x06]); // xor rax, [rsi]
    code.extend_from_slice(&[0x48, 0x0f, 0xaf, 0xc2]); // imul rax, rdx
    code.extend_from_slice(&[0x48, 0x81, 0xc6, 0x00, 0x10, 0x00, 0x00]); // add rsi, 0x1000
    code.extend_from_slice(&[0x48, 0xff, 0xc9]); // dec rcx
    code.extend_from_slice(&[0x75, 0xed]); // jnz -19
    code.extend_from_slice(&[0x49, 0x89, 0xc0]); // mov r8, rax

    // Write derived values across WRITE_PAGES pages at WRITE_BASE.
    emit_mov_r64_imm64(&mut code, 0xbf, WRITE_BASE); // mov rdi, WRITE_BASE
    emit_mov_r64_imm64(&mut code, 0xb9, WRITE_PAGES); // mov rcx, WRITE_PAGES
    code.extend_from_slice(&[0x48, 0x31, 0xc8]); // xor rax, rcx
    code.extend_from_slice(&[0x48, 0x89, 0x07]); // mov [rdi], rax
    code.extend_from_slice(&[0x48, 0x81, 0xc7, 0x00, 0x10, 0x00, 0x00]); // add rdi, 0x1000
    code.extend_from_slice(&[0x48, 0xff, 0xc9]); // dec rcx
    code.extend_from_slice(&[0x75, 0xee]); // jnz -18

    // Emit 16 lowercase hex digits of r8 followed by '!'.
    code.extend_from_slice(&[0x4c, 0x89, 0xc3]); // mov rbx, r8
    emit_mov_r64_imm64(&mut code, 0xb9, 16); // mov rcx, 16
    code.extend_from_slice(&[0x66, 0xba, 0xf8, 0x03]); // mov dx, 0x3f8
    code.extend_from_slice(&[0x48, 0xc1, 0xc3, 0x04]); // rol rbx, 4
    code.extend_from_slice(&[0x88, 0xd8]); // mov al, bl
    code.extend_from_slice(&[0x24, 0x0f]); // and al, 0x0f
    code.extend_from_slice(&[0x3c, 0x0a]); // cmp al, 10
    code.extend_from_slice(&[0x72, 0x02]); // jb +2
    code.extend_from_slice(&[0x04, 0x27]); // add al, 0x27
    code.extend_from_slice(&[0x04, 0x30]); // add al, 0x30
    code.push(0xee); // out dx, al
    code.extend_from_slice(&[0x48, 0xff, 0xc9]); // dec rcx
    code.extend_from_slice(&[0x75, 0xea]); // jnz -22

    code.extend_from_slice(&[0xb0, b'!', 0xee]); // mov al, '!'; out dx, al

    // Spin on DONE_TRIGGER_OFF so pause + save_ram lands in a deterministic state.
    emit_mov_r64_imm64(&mut code, 0xbb, SEG_BASE + DONE_TRIGGER_OFF as u64);
    code.extend_from_slice(&[0x8a, 0x03]); // mov al, [rbx]
    code.extend_from_slice(&[0x84, 0xc0]); // test al, al
    code.extend_from_slice(&[0x74, 0xfa]); // jz -6

    code.extend_from_slice(&[0xb0, 0xfe, 0xe6, 0x64]); // out 0x64, 0xfe
    code.extend_from_slice(&[0xeb, 0xfe]); // jmp -2

    wrap_single_segment_elf(&code)
}

pub fn expected_pattern_reply() -> String {
    let mut val = 0x1122_3344_5566_7789u64;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for _ in 0..READ_PAGES {
        val = val.wrapping_add(0x9e37_79b9_7f4a_7c15);
        hash ^= val;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}!")
}

pub fn build_fail_touch_guest_elf(target_addr: u64) -> Vec<u8> {
    let mut code = Vec::new();
    emit_serial_imm(&mut code, b'R');
    emit_mov_r64_imm64(&mut code, 0xbb, SEG_BASE + TRIGGER_OFF as u64);
    code.extend_from_slice(&[0x8a, 0x03]); // mov al, [rbx]
    code.extend_from_slice(&[0x84, 0xc0]); // test al, al
    code.extend_from_slice(&[0x74, 0xfa]); // jz -6

    emit_mov_r64_imm64(&mut code, 0xbe, target_addr); // mov rsi, target_addr
    code.extend_from_slice(&[0x48, 0x8b, 0x06]); // mov rax, [rsi]
    emit_serial_imm(&mut code, b'!');
    code.extend_from_slice(&[0xb0, 0xfe, 0xe6, 0x64]); // out 0x64, 0xfe
    code.extend_from_slice(&[0xeb, 0xfe]); // jmp -2

    wrap_single_segment_elf(&code)
}

pub fn boot_and_save_guest(elf: &[u8], ram_path: &Path) -> Vec<u8> {
    boot_and_save_guest_on(make_cfg(MIN_RAM_BYTES), elf, ram_path)
}

pub fn boot_and_save_guest_on(config: MachineConfig, elf: &[u8], ram_path: &Path) -> Vec<u8> {
    let mut orig =
        StopOnDrop(X86_64Machine::start(config, &mut Cursor::new(elf)).expect("start setup guest"));
    assert!(
        orig.0.wait_serial(b"R", Instant::now() + DEADLINE),
        "setup guest did not emit ready marker"
    );
    orig.0.pause().expect("pause setup guest");
    let state = orig.0.save_state().expect("save_state");
    {
        let mut f = File::create(ram_path).expect("create ram.img");
        orig.0.save_ram(&mut f).expect("save_ram");
        f.flush().expect("flush ram.img");
    }
    assert_eq!(orig.0.stop(), MachineExit::Stopped);
    drop(orig);

    // Flip the trigger byte in the saved image so restored twins immediately run phase 2.
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(ram_path)
        .expect("open ram.img rw");
    f.seek(SeekFrom::Start(SEG_BASE + TRIGGER_OFF as u64))
        .expect("seek trigger");
    f.write_all(&[1u8]).expect("write trigger");
    f.flush().expect("flush trigger");

    state
}

pub fn in_ranges(offset: u64, ranges: &[(u64, u64)]) -> bool {
    ranges
        .iter()
        .any(|&(start, len)| offset >= start && offset < start + len)
}

pub fn restore_partial_or_skip<P, R>(
    config: MachineConfig,
    state: &[u8],
    missing: &[(u64, u64)],
    prepare: P,
) -> Option<rvisor_vivid::x86_64::PreparedMachine>
where
    P: FnOnce(RamImage) -> io::Result<R>,
    R: FnMut(u64, u64) -> io::Result<()> + Send + 'static,
{
    match X86_64Machine::restore_partial(config, state, missing, prepare) {
        Ok(p) => Some(p),
        Err(Error::Platform(PlatformError::Unsupported)) => {
            eprintln!("skipping restore_partial test: kernel-mode userfaultfd unavailable");
            None
        }
        Err(err) => panic!("unexpected restore_partial error: {err:?}"),
    }
}

/// A closed handle refuses every call, whatever its arguments.
pub fn assert_closed(handle: &RamImage, file: &File, what: &str) {
    let ps = dirty_page_bytes();
    let page = vec![0xa5u8; ps as usize];
    for off in [0, READ_BASE, FAIL_ADDR] {
        assert_eq!(
            handle.fill(off, &page),
            Err(Error::RamImageClosed),
            "{what}: fill at {off:#x}"
        );
        assert_eq!(
            handle.map_piece(off, file.as_fd(), off, ps),
            Err(Error::RamImageClosed),
            "{what}: map_piece at {off:#x}"
        );
    }
    assert_eq!(
        handle.fill(1, &[1]),
        Err(Error::RamImageClosed),
        "{what}: unaligned fill"
    );
}
