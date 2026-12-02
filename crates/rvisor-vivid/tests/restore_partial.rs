//! Integration tests for `Machine::restore_partial` (x86-64) and `RamImage`.
//!
//! Compiled only on `x86_64-unknown-linux-*`. Tests requiring `/dev/kvm`, kernel-mode
//! `userfaultfd`, or the Vivid Linux guest fixture print their skip reason and pass when the
//! host feature or fixture is absent.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::{Kvm, dirty_page_bytes};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use rvisor_vivid::loader::EM_X86_64;
use rvisor_vivid::x86_64::layout::MIN_RAM_BYTES;
use rvisor_vivid::x86_64::{ConsoleConfig, FatalExit, MachineConfig, MachineExit, X86_64Machine};
use rvisor_vivid::{Error, GuestAddress, RamImage, RamPiece};

const UNIT_BYTES: u64 = 256 * 1024;
const SEG_BASE: u64 = 0x10_0000;
const TRIGGER_OFF: usize = 0x0f00;
const DONE_TRIGGER_OFF: usize = 0x0f08;
const READ_BASE: u64 = 0x20_0000;
const READ_PAGES: u64 = 256; // 1 MiB = four 256 KiB units (0x20_0000..0x30_0000)
const WRITE_BASE: u64 = 0x30_0000;
const WRITE_PAGES: u64 = 128; // 512 KiB = two 256 KiB units (0x30_0000..0x38_0000)
const FAIL_ADDR: u64 = 0x40_0000;
const GUEST_RAM_BYTES: u64 = 128 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(15);
const BOOT_DEADLINE: Duration = Duration::from_secs(60);

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-restore-partial-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct StopOnDrop(X86_64Machine);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = self.0.stop();
    }
}

struct ChildGuard(Option<std::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn require_kvm() -> bool {
    match Kvm::open() {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping restore_partial test: /dev/kvm is not available");
            false
        }
        Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
    }
}

fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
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

fn make_cfg(ram_bytes: u64) -> MachineConfig {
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

fn emit_mov_r64_imm64(code: &mut Vec<u8>, reg_op: u8, val: u64) {
    code.extend_from_slice(&[0x48, reg_op]);
    code.extend_from_slice(&val.to_le_bytes());
}

fn emit_serial_imm(code: &mut Vec<u8>, byte: u8) {
    code.extend_from_slice(&[0x66, 0xba, 0xf8, 0x03]); // mov dx, 0x3f8
    code.extend_from_slice(&[0xb0, byte]); // mov al, byte
    code.push(0xee); // out dx, al
}

fn wrap_single_segment_elf(code: &[u8]) -> Vec<u8> {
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
fn build_pattern_guest_elf() -> Vec<u8> {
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

fn expected_pattern_reply() -> String {
    let mut val = 0x1122_3344_5566_7789u64;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for _ in 0..READ_PAGES {
        val = val.wrapping_add(0x9e37_79b9_7f4a_7c15);
        hash ^= val;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}!")
}

fn build_fail_touch_guest_elf(target_addr: u64) -> Vec<u8> {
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

fn boot_and_save_guest(elf: &[u8], ram_path: &Path) -> Vec<u8> {
    boot_and_save_guest_on(make_cfg(MIN_RAM_BYTES), elf, ram_path)
}

fn boot_and_save_guest_on(config: MachineConfig, elf: &[u8], ram_path: &Path) -> Vec<u8> {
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

fn in_ranges(offset: u64, ranges: &[(u64, u64)]) -> bool {
    ranges
        .iter()
        .any(|&(start, len)| offset >= start && offset < start + len)
}

fn restore_partial_or_skip<P, R>(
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

/// Restores a mixed guest image (part `map_piece`, part `fill` in `prepare`, rest missing and
/// resolved in 256 KiB units by both `fill` and `map_piece`) and checks the reply matches eager
/// `restore`, all resolver calls stay within missing ranges, and missing guest pages faulted.
#[test]
fn restore_partial_mixed_image_matches_eager_restore() {
    if !require_kvm() {
        return;
    }

    let tmp = TempDir::new("mixed");
    let img_path = tmp.path().join("ram.img");
    let elf = build_pattern_guest_elf();
    let state = boot_and_save_guest(&elf, &img_path);

    // Reference run via eager `restore`.
    let eager_reply = {
        let mut f = File::open(&img_path).expect("open ram.img for eager");
        let mut eager = StopOnDrop(
            X86_64Machine::restore(make_cfg(MIN_RAM_BYTES), &state, &mut f)
                .expect("eager restore")
                .start()
                .expect("start eager"),
        );
        assert!(
            eager.0.wait_serial(b"!", Instant::now() + DEADLINE),
            "eager twin did not reply"
        );
        let reply = String::from_utf8(eager.0.serial_output().snapshot()).expect("utf8 reply");
        assert_eq!(eager.0.stop(), MachineExit::Stopped);
        reply
    };
    assert_eq!(eager_reply, expected_pattern_reply());

    // Layout:
    // - [0x00_0000, 0x24_0000): placed in `prepare` by `map_piece` (boot + code + Unit 0)
    // - [0x24_0000, 0x28_0000): placed in `prepare` by `fill` (Unit 1, split at unaligned byte)
    // - [0x28_0000, 0x30_0000): MISSING (Unit 2 resolved by `fill`, Unit 3 by `map_piece`)
    // - [0x30_0000, 0x34_0000): placed in `prepare` by `map_piece` (Unit 4)
    // - [0x34_0000, MIN_RAM_BYTES): MISSING (Unit 5 resolved by `fill`, rest by `map_piece`)
    let missing = [
        (0x28_0000u64, 2 * UNIT_BYTES),
        (0x34_0000u64, MIN_RAM_BYTES - 0x34_0000),
    ];
    let total_missing_units = (missing[0].1 + missing[1].1) / UNIT_BYTES;

    let calls = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let img_file = Arc::new(File::open(&img_path).expect("open ram.img for partial"));
    let img_for_prepare = Arc::clone(&img_file);
    let calls_for_resolver = Arc::clone(&calls);

    let Some(prepared) =
        restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_for_prepare.as_fd(), 0, 0x24_0000)
                .map_err(io::Error::other)?;
            // Place Unit 1 with two unaligned `fill` calls inside `prepare`.
            let mut unit1 = vec![0u8; UNIT_BYTES as usize];
            img_for_prepare.read_exact_at(&mut unit1, 0x24_0000)?;
            handle
                .fill(0x24_0000, &unit1[..12345])
                .map_err(io::Error::other)?;
            handle
                .fill(0x24_0000 + 12345, &unit1[12345..])
                .map_err(io::Error::other)?;
            handle
                .map_piece(0x30_0000, img_for_prepare.as_fd(), 0x30_0000, UNIT_BYTES)
                .map_err(io::Error::other)?;

            let img_cb = Arc::clone(&img_for_prepare);
            let calls_cb = Arc::clone(&calls_for_resolver);
            Ok(move |image_offset: u64, len: u64| {
                calls_cb
                    .lock()
                    .expect("calls lock")
                    .push((image_offset, len));
                let unit_start = (image_offset / UNIT_BYTES) * UNIT_BYTES;
                let unit_len = UNIT_BYTES.min(MIN_RAM_BYTES - unit_start);
                if unit_start == 0x28_0000 || unit_start == 0x34_0000 {
                    let mut buf = vec![0u8; unit_len as usize];
                    img_cb.read_exact_at(&mut buf, unit_start)?;
                    handle.fill(unit_start, &buf).map_err(io::Error::other)
                } else {
                    handle
                        .map_piece(unit_start, img_cb.as_fd(), unit_start, unit_len)
                        .map_err(io::Error::other)
                }
            })
        })
    else {
        return;
    };

    let mut partial = StopOnDrop(prepared.start().expect("start partial"));
    assert!(
        partial.0.wait_serial(b"!", Instant::now() + DEADLINE),
        "partial twin did not reply"
    );
    let partial_reply =
        String::from_utf8(partial.0.serial_output().snapshot()).expect("utf8 partial reply");
    assert_eq!(partial_reply, eager_reply);
    assert_eq!(partial.0.stop(), MachineExit::Stopped);
    drop(partial);

    let recorded = calls.lock().expect("calls lock");
    assert!(
        !recorded.is_empty(),
        "resolver was never called; missing pages must fault"
    );
    assert!(
        (recorded.len() as u64) <= total_missing_units,
        "resolver called {} times for {total_missing_units} missing units",
        recorded.len()
    );
    let mut hit_unit2 = false;
    let mut hit_unit3 = false;
    let mut hit_unit5 = false;
    for &(off, len) in recorded.iter() {
        assert_eq!(len, dirty_page_bytes());
        assert!(
            in_ranges(off, &missing),
            "resolver called for offset {off:#x} outside missing ranges"
        );
        if (0x28_0000..0x2c_0000).contains(&off) {
            hit_unit2 = true;
        } else if (0x2c_0000..0x30_0000).contains(&off) {
            hit_unit3 = true;
        } else if (0x34_0000..0x38_0000).contains(&off) {
            hit_unit5 = true;
        }
    }
    assert!(
        hit_unit2,
        "guest read of missing Unit 2 (fill) never faulted"
    );
    assert!(
        hit_unit3,
        "guest read of missing Unit 3 (map_piece) never faulted"
    );
    assert!(
        hit_unit5,
        "guest write of missing Unit 5 (fill) never faulted"
    );
}

/// Pausing and calling `save_ram` after a partial restore resolves every remaining missing range
/// and produces a RAM image byte-for-byte identical to an eager-restored twin driven through the
/// exact same steps.
#[test]
fn restore_partial_save_ram_matches_eager_twin_byte_for_byte() {
    if !require_kvm() {
        return;
    }

    let tmp = TempDir::new("save-after-partial");
    let img_path = tmp.path().join("ram.img");
    let elf = build_pattern_guest_elf();
    let state = boot_and_save_guest(&elf, &img_path);

    // Eager twin: restore, run to '!', pause, save RAM.
    let eager_saved = {
        let mut f = File::open(&img_path).expect("open ram.img");
        let mut eager = StopOnDrop(
            X86_64Machine::restore(make_cfg(MIN_RAM_BYTES), &state, &mut f)
                .expect("eager restore")
                .start()
                .expect("start eager"),
        );
        assert!(
            eager.0.wait_serial(b"!", Instant::now() + DEADLINE),
            "eager twin did not reply"
        );
        eager.0.pause().expect("pause eager");
        let mut buf = Vec::with_capacity(MIN_RAM_BYTES as usize);
        eager.0.save_ram(&mut buf).expect("save_ram eager");
        assert_eq!(eager.0.stop(), MachineExit::Stopped);
        buf
    };

    let missing = [
        (0x28_0000u64, 2 * UNIT_BYTES),
        (0x34_0000u64, MIN_RAM_BYTES - 0x34_0000),
    ];
    let total_missing_units = (missing[0].1 + missing[1].1) / UNIT_BYTES;
    let calls = Arc::new(Mutex::new(Vec::<u64>::new()));
    let img_file = Arc::new(File::open(&img_path).expect("open ram.img"));
    let img_p = Arc::clone(&img_file);
    let calls_p = Arc::clone(&calls);

    let Some(prepared) =
        restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, 0x24_0000)
                .map_err(io::Error::other)?;
            let mut unit1 = vec![0u8; UNIT_BYTES as usize];
            img_p.read_exact_at(&mut unit1, 0x24_0000)?;
            handle.fill(0x24_0000, &unit1).map_err(io::Error::other)?;
            handle
                .map_piece(0x30_0000, img_p.as_fd(), 0x30_0000, UNIT_BYTES)
                .map_err(io::Error::other)?;

            let img_cb = Arc::clone(&img_p);
            let calls_cb = Arc::clone(&calls_p);
            Ok(move |image_offset: u64, _len: u64| {
                calls_cb.lock().expect("calls lock").push(image_offset);
                let unit_start = (image_offset / UNIT_BYTES) * UNIT_BYTES;
                let unit_len = UNIT_BYTES.min(MIN_RAM_BYTES - unit_start);
                if (unit_start / UNIT_BYTES).is_multiple_of(2) {
                    let mut buf = vec![0u8; unit_len as usize];
                    img_cb.read_exact_at(&mut buf, unit_start)?;
                    handle.fill(unit_start, &buf).map_err(io::Error::other)
                } else {
                    handle
                        .map_piece(unit_start, img_cb.as_fd(), unit_start, unit_len)
                        .map_err(io::Error::other)
                }
            })
        })
    else {
        return;
    };

    let mut partial = StopOnDrop(prepared.start().expect("start partial"));
    assert!(
        partial.0.wait_serial(b"!", Instant::now() + DEADLINE),
        "partial twin did not reply"
    );
    partial.0.pause().expect("pause partial");
    let calls_before_save = calls.lock().expect("calls lock").len();
    assert!(
        calls_before_save >= 3,
        "guest should have faulted at least 3 units"
    );

    let mut partial_saved = Vec::with_capacity(MIN_RAM_BYTES as usize);
    partial
        .0
        .save_ram(&mut partial_saved)
        .expect("save_ram partial");
    assert_eq!(partial.0.stop(), MachineExit::Stopped);
    drop(partial);

    assert_eq!(partial_saved.len(), eager_saved.len());
    assert_eq!(partial_saved, eager_saved);

    let recorded = calls.lock().expect("calls lock");
    assert_eq!(
        recorded.len() as u64,
        total_missing_units,
        "save_ram should resolve every remaining missing unit once"
    );
    for &off in recorded.iter() {
        assert!(
            in_ranges(off, &missing),
            "resolver called for offset {off:#x} outside missing ranges"
        );
    }
}

fn output_tail(bytes: &[u8]) -> String {
    const MAX_TAIL: usize = 4096;
    let start = bytes.len().saturating_sub(MAX_TAIL);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn write_console_all(machine: &mut X86_64Machine, bytes: &[u8], deadline: Instant, ctx: &str) {
    let mut sent = 0usize;
    while sent < bytes.len() {
        let n = machine.write_console_input(&bytes[sent..]);
        if n > 0 {
            sent += n;
        } else {
            if Instant::now() >= deadline {
                let hvc = output_tail(&machine.console_output().snapshot());
                let ser = output_tail(&machine.serial_output().snapshot());
                let exit = machine.stop();
                panic!(
                    "timed out queuing console input ({ctx}) after {sent}/{} bytes \
                     (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}",
                    bytes.len()
                );
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn wait_console_after(
    machine: &mut X86_64Machine,
    marker: &[u8],
    needle: &[u8],
    deadline: Instant,
    ctx: &str,
) {
    let out = machine.console_output();
    loop {
        let snap = out.snapshot();
        if let Some(pos) = snap.windows(marker.len()).position(|w| w == marker) {
            let tail = &snap[pos + marker.len()..];
            if tail.windows(needle.len()).any(|w| w == needle) {
                return;
            }
        }
        if Instant::now() >= deadline {
            let hvc = output_tail(&snap);
            let ser = output_tail(&machine.serial_output().snapshot());
            let exit = machine.stop();
            panic!(
                "timed out waiting for prompt after {ctx} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_console_line(
    machine: &mut X86_64Machine,
    prefix: &str,
    suffix: &str,
    deadline: Instant,
    ctx: &str,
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
            let hvc = output_tail(&snap);
            let ser = output_tail(&machine.serial_output().snapshot());
            let exit = machine.stop();
            panic!(
                "timed out waiting for {ctx} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn linux_restore_config(disk_file: File, vcpus: u8, cmdline: &str) -> MachineConfig {
    let backend = FileBlockBackend::new(disk_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
    MachineConfig {
        ram_bytes: GUEST_RAM_BYTES,
        vcpus,
        initrd: None,
        extra_cmdline: cmdline.into(),
        console: ConsoleConfig {
            output_capacity: 64 * 1024,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(block),
        output_capacity: 0,
        agent_channel: None,
        extra: Default::default(),
    }
}

/// KVM's system-time setter maps the page at once at Linux 6.1 and 7.0 and defers it to the
/// vCPU's next run at 5.15; those are the tags read, so anything below 6.1 counts as deferring.
fn kvm_maps_system_time_at_restore() -> bool {
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let mut numbers = release
        .split(|c: char| !c.is_ascii_digit())
        .map(|n| n.parse::<u32>().unwrap_or(0));
    (numbers.next().unwrap_or(0), numbers.next().unwrap_or(0)) >= (6, 1)
}

fn check_restore_touched_ranges(vcpus: u8, no_kvmclock: bool) {
    if !require_kvm() {
        return;
    }
    let Some((kernel, rootfs)) = locate_fixture() else {
        return;
    };
    let tmp = TempDir::new("touched-ranges");
    let disk = tmp.path().join("rootfs.ext4");
    fs::copy(rootfs, &disk).unwrap();
    let config = || {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk)
            .unwrap();
        let mut cfg = linux_restore_config(
            file,
            vcpus,
            if no_kvmclock {
                "init=/sbin/vivid-init no-kvmclock"
            } else {
                "init=/sbin/vivid-init"
            },
        );
        cfg.agent_channel = Some(Default::default());
        cfg
    };
    let mut machine =
        StopOnDrop(X86_64Machine::start(config(), &mut File::open(kernel).unwrap()).unwrap());
    wait_console_after(
        &mut machine.0,
        b"VIVID-FIXTURE-READY",
        b"# ",
        Instant::now() + BOOT_DEADLINE,
        "boot",
    );
    machine.0.pause().unwrap();
    let state = machine.0.save_state().unwrap();
    let ram = tmp.path().join("ram");
    machine
        .0
        .save_ram(&mut File::create(&ram).unwrap())
        .unwrap();
    drop(machine);

    let ranges = X86_64Machine::restore_touched_ranges(&state).unwrap();
    if no_kvmclock {
        assert!(ranges.is_empty(), "{ranges:x?}");
    }
    for place in [false, true] {
        let resident = if place { &ranges[..] } else { &[] };
        let mut missing = Vec::new();
        let mut cursor = 0;
        for &(off, len) in resident {
            if cursor < off {
                missing.push((cursor, off - cursor));
            }
            cursor = off + len;
        }
        if cursor < GUEST_RAM_BYTES {
            missing.push((cursor, GUEST_RAM_BYTES - cursor));
        }
        let file = File::open(&ram).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let cb = Arc::clone(&calls);
        let Some(prepared) = restore_partial_or_skip(config(), &state, &missing, |handle| {
            for &(off, len) in resident {
                handle
                    .map_piece(off, file.as_fd(), off, len)
                    .map_err(io::Error::other)?;
            }
            Ok(move |off, len| {
                cb.lock().unwrap().push((off, len));
                handle
                    .map_piece(off, file.as_fd(), off, len)
                    .map_err(io::Error::other)
            })
        }) else {
            return;
        };
        if !place {
            // The resolver supplied only what it was asked for, so the calls are the pages touched.
            let mut touched = calls.lock().unwrap().clone();
            touched.sort_unstable();
            touched.dedup();
            let mut merged: Vec<(u64, u64)> = Vec::new();
            for (off, len) in touched {
                match merged.last_mut() {
                    Some((start, size)) if *start + *size == off => *size += len,
                    _ => merged.push((off, len)),
                }
            }
            if kvm_maps_system_time_at_restore() {
                assert_eq!(merged, ranges, "a restore with every page missing");
            } else {
                eprintln!("this kernel may defer the system-time page: touched {merged:x?}");
                for (off, len) in merged {
                    assert!(
                        ranges.iter().any(|&(o, l)| o <= off && off + len <= o + l),
                        "restore touched {off:#x}+{len:#x} outside {ranges:x?}"
                    );
                }
            }
            continue;
        }
        assert!(calls.lock().unwrap().is_empty(), "resident restore faulted");
        let mut restored = StopOnDrop(prepared.start().unwrap());
        let deadline = Instant::now() + BOOT_DEADLINE;
        write_console_all(
            &mut restored.0,
            b"echo 'RE''PLY:'$(uname -s)':END'\n",
            deadline,
            "restore reply",
        );
        assert_eq!(
            wait_console_line(&mut restored.0, "REPLY:", ":END", deadline, "restore reply"),
            "REPLY:Linux:END"
        );
    }
}

#[test]
fn restore_partial_touched_ranges_linux_one_vcpu() {
    check_restore_touched_ranges(1, false);
}

#[test]
fn restore_partial_touched_ranges_linux_two_vcpus() {
    check_restore_touched_ranges(2, false);
}

#[test]
fn restore_partial_touched_ranges_linux_without_kvmclock() {
    check_restore_touched_ranges(1, true);
    check_restore_touched_ranges(2, true);
}

/// Boots the Linux guest fixture, writes a file in guest memory, saves, restores with the entire
/// RAM image missing and resolved in 256 KiB units via `map_piece`, then runs two commands and
/// reads back the file written before the save.
#[test]
fn restore_partial_whole_image_missing_linux_guest() {
    if !require_kvm() {
        return;
    }
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    let tmp = TempDir::new("linux-whole-missing");
    let disk_path = tmp.path().join("rootfs.ext4");
    fs::copy(&rootfs_path, &disk_path).expect("copy rootfs.ext4");
    let ram_path = tmp.path().join("ram.img");

    let make_linux_cfg = |disk_file| linux_restore_config(disk_file, 1, "init=/sbin/vivid-init");

    let disk0 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disk_path)
        .expect("open rootfs copy");
    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let mut orig = StopOnDrop(
        X86_64Machine::start(make_linux_cfg(disk0), &mut kernel).expect("start Linux guest"),
    );

    let boot_deadline = Instant::now() + BOOT_DEADLINE;
    assert!(
        orig.0.wait_console(b"VIVID-FIXTURE-READY", boot_deadline),
        "Linux guest did not reach VIVID-FIXTURE-READY"
    );
    wait_console_after(
        &mut orig.0,
        b"VIVID-FIXTURE-READY",
        b"# ",
        boot_deadline,
        "boot",
    );

    let prep_deadline = Instant::now() + BOOT_DEADLINE;
    write_console_all(
        &mut orig.0,
        b"echo vivid-partial-secret-4291 > /tmp/before_save.txt\n\
          echo \"WR\"\"OTE:OK:END\"\n",
        prep_deadline,
        "write file before save",
    );
    let wrote_line = wait_console_line(&mut orig.0, "WROTE:", ":END", prep_deadline, "WROTE");
    wait_console_after(
        &mut orig.0,
        wrote_line.as_bytes(),
        b"# ",
        prep_deadline,
        "WROTE",
    );

    orig.0.pause().expect("pause Linux guest");
    let state = orig.0.save_state().expect("save_state Linux");
    {
        let mut f = File::create(&ram_path).expect("create ram.img");
        orig.0.save_ram(&mut f).expect("save_ram Linux");
        f.flush().expect("flush ram.img");
    }
    assert_eq!(orig.0.stop(), MachineExit::Stopped);
    drop(orig);

    let disk1 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disk_path)
        .expect("reopen rootfs copy");
    let ram_file = Arc::new(File::open(&ram_path).expect("open ram.img"));
    let ram_cb = Arc::clone(&ram_file);
    let fault_count = Arc::new(AtomicUsize::new(0));
    let fault_count_cb = Arc::clone(&fault_count);
    let missing = [(0u64, GUEST_RAM_BYTES)];

    let Some(prepared) =
        restore_partial_or_skip(make_linux_cfg(disk1), &state, &missing, move |handle| {
            Ok(move |image_offset: u64, _len: u64| {
                fault_count_cb.fetch_add(1, Ordering::Relaxed);
                let unit_start = (image_offset / UNIT_BYTES) * UNIT_BYTES;
                let unit_len = UNIT_BYTES.min(GUEST_RAM_BYTES - unit_start);
                handle
                    .map_piece(unit_start, ram_cb.as_fd(), unit_start, unit_len)
                    .map_err(io::Error::other)
            })
        })
    else {
        return;
    };

    let mut restored = StopOnDrop(prepared.start().expect("start restored Linux"));
    let cmd_deadline = Instant::now() + BOOT_DEADLINE;

    write_console_all(
        &mut restored.0,
        b"echo \"CM\"\"D1:$(uname -s):END\"\n",
        cmd_deadline,
        "first command after partial restore",
    );
    let cmd1 = wait_console_line(&mut restored.0, "CMD1:", ":END", cmd_deadline, "CMD1");
    assert_eq!(cmd1, "CMD1:Linux:END");
    wait_console_after(
        &mut restored.0,
        cmd1.as_bytes(),
        b"# ",
        cmd_deadline,
        "CMD1",
    );

    write_console_all(
        &mut restored.0,
        b"echo \"CM\"\"D2:$(cat /tmp/before_save.txt):END\"\n",
        cmd_deadline,
        "second command reading pre-save file",
    );
    let cmd2 = wait_console_line(&mut restored.0, "CMD2:", ":END", cmd_deadline, "CMD2");
    assert_eq!(cmd2, "CMD2:vivid-partial-secret-4291:END");
    wait_console_after(
        &mut restored.0,
        cmd2.as_bytes(),
        b"# ",
        cmd_deadline,
        "CMD2",
    );

    assert_eq!(restored.0.stop(), MachineExit::Stopped);
    drop(restored);

    let faults = fault_count.load(Ordering::Relaxed);
    assert!(
        faults > 0,
        "whole-missing Linux restore must resolve faults"
    );
    assert!(
        (faults as u64) <= GUEST_RAM_BYTES / UNIT_BYTES,
        "too many resolver calls: {faults}"
    );
}

/// When the resolver returns an error for a missing page touched by a vCPU, the machine ends with
/// `MachineExit::Error { exit: FatalExit::Platform(..) }` before the deadline and stopping and
/// dropping it does not hang.
#[test]
fn restore_partial_failing_resolver_ends_machine_without_hanging() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("failing-resolver");
    let img_path = tmp.path().join("ram.img");
    let elf = build_fail_touch_guest_elf(FAIL_ADDR);
    let state = boot_and_save_guest(&elf, &img_path);

    let img_file = Arc::new(File::open(&img_path).expect("open ram.img"));
    let img_p = Arc::clone(&img_file);
    let fault_offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
    let fault_offsets_cb = Arc::clone(&fault_offsets);
    let missing = [(FAIL_ADDR, ps)];

    let Some(prepared) =
        restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, FAIL_ADDR)
                .map_err(io::Error::other)?;
            handle
                .map_piece(
                    FAIL_ADDR + ps,
                    img_p.as_fd(),
                    FAIL_ADDR + ps,
                    MIN_RAM_BYTES - (FAIL_ADDR + ps),
                )
                .map_err(io::Error::other)?;
            Ok(move |image_offset: u64, _len: u64| {
                fault_offsets_cb
                    .lock()
                    .expect("offsets lock")
                    .push(image_offset);
                Err(io::Error::other("injected missing-page fetch failure"))
            })
        })
    else {
        return;
    };

    let mut machine = StopOnDrop(prepared.start().expect("start failing-resolver guest"));
    let exit = machine
        .0
        .wait_exit(Instant::now() + DEADLINE)
        .expect("machine must end within deadline when resolver fails");
    assert!(
        matches!(
            exit,
            MachineExit::Error {
                vcpu: 0,
                exit: FatalExit::Platform(_)
            }
        ),
        "expected FatalExit::Platform error exit, got {exit:?}"
    );
    assert!(
        !machine.0.serial_output().snapshot().contains(&b'!'),
        "guest must not continue past failed missing page"
    );
    assert_eq!(
        *fault_offsets.lock().expect("offsets lock"),
        vec![FAIL_ADDR]
    );

    let stop_t0 = Instant::now();
    let stopped_exit = machine.0.stop();
    assert_eq!(stopped_exit, exit);
    drop(machine);
    assert!(
        stop_t0.elapsed() < DEADLINE,
        "stop/drop took unexpectedly long"
    );
}

fn emit_store32(code: &mut Vec<u8>, addr: u64, val: u32) {
    emit_mov_r64_imm64(code, 0xbb, addr); // mov rbx, addr
    code.extend_from_slice(&[0xc7, 0x03]); // mov dword [rbx], val
    code.extend_from_slice(&val.to_le_bytes());
}

const TX_TEXT: &[u8; 4] = b"tx-1";

/// What the hand-assembled virtio guest drives: the device in virtio-mmio slot `slot`, with
/// `queues` queues, each three pages at [`queue_base`] (descriptors, available ring, used
/// ring). `stores` are the descriptors and buffers it writes before it waits; queue `notify`
/// is the one it then makes available, with descriptor 0 as the head, and notifies.
struct VirtioGuest<'a> {
    slot: u32,
    queues: u32,
    notify: u32,
    stores: &'a [(u64, u32)],
}

const fn queue_base(queue: u32) -> u64 {
    READ_BASE + queue as u64 * 0x3000
}

/// Hand-assembled guest that drives one virtio device as a driver would. It maps the device's
/// registers (the boot page tables stop at 1 GiB), readies the queues, writes `stores`, emits
/// `R` and waits on `[SEG_BASE + TRIGGER_OFF]`. Then it makes one chain available, notifies the
/// device and spins. After the wait it touches the available ring and the registers only.
fn build_virtio_guest_elf(guest: &VirtioGuest<'_>) -> Vec<u8> {
    use rvisor_vivid::mmio::{
        REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_LOW,
        REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL,
        REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
    };
    use rvisor_vivid::x86_64::layout::{PDPT_ADDR, virtio_mmio_addr};

    const PAGE_DIRECTORY: u64 = READ_BASE + 0x6000;
    assert!(guest.queues <= 2 && guest.notify < guest.queues);

    let regs = virtio_mmio_addr(guest.slot).expect("device slot").raw();
    let mut code = Vec::new();

    // One present, writable 2 MiB page for the registers, under a page directory of its own.
    emit_store32(
        &mut code,
        PAGE_DIRECTORY + ((regs >> 21) & 0x1ff) * 8,
        (regs & !0x1f_ffff) as u32 | 0x83,
    );
    emit_store32(
        &mut code,
        PDPT_ADDR.raw() + (regs >> 30) * 8,
        PAGE_DIRECTORY as u32 | 0x3,
    );

    let driver = STATUS_ACKNOWLEDGE | STATUS_DRIVER;
    let mut writes = vec![
        (REG_STATUS, STATUS_ACKNOWLEDGE),
        (REG_STATUS, driver),
        (REG_DRIVER_FEATURES_SEL, 1),
        (REG_DRIVER_FEATURES, 1),
        (REG_STATUS, driver | STATUS_FEATURES_OK),
    ];
    for queue in 0..guest.queues {
        let desc = queue_base(queue);
        writes.extend([
            (REG_QUEUE_SEL, queue),
            (REG_QUEUE_NUM, 8),
            (REG_QUEUE_DESC_LOW, desc as u32),
            (REG_QUEUE_DRIVER_LOW, (desc + 0x1000) as u32),
            (REG_QUEUE_DEVICE_LOW, (desc + 0x2000) as u32),
            (REG_QUEUE_READY, 1),
        ]);
    }
    writes.push((REG_STATUS, driver | STATUS_FEATURES_OK | STATUS_DRIVER_OK));
    for (offset, val) in writes {
        emit_store32(&mut code, regs + offset, val);
    }
    for &(addr, val) in guest.stores {
        emit_store32(&mut code, addr, val);
    }

    emit_serial_imm(&mut code, b'R');
    emit_mov_r64_imm64(&mut code, 0xbb, SEG_BASE + TRIGGER_OFF as u64);
    code.extend_from_slice(&[0x8a, 0x03]); // mov al, [rbx]
    code.extend_from_slice(&[0x84, 0xc0]); // test al, al
    code.extend_from_slice(&[0x74, 0xfa]); // jz -6

    // The available ring's index: its entries are all 0, so the chain is descriptor 0's.
    emit_mov_r64_imm64(&mut code, 0xbb, queue_base(guest.notify) + 0x1000 + 2);
    code.extend_from_slice(&[0x66, 0xc7, 0x03, 0x01, 0x00]); // mov word [rbx], 1
    emit_store32(&mut code, regs + REG_QUEUE_NOTIFY, guest.notify);
    code.extend_from_slice(&[0xeb, 0xfe]); // jmp -2

    wrap_single_segment_elf(&code)
}

/// Boots `guest` on a machine of `config`, saves it at its wait, and restores it twice with
/// the page at `FAIL_ADDR` missing. The guest hands the device a queue buffer in that page and
/// does not touch the page itself, so the device's thread is the one that reaches it.
///
/// With a resolver that supplies the page, `served` checks the device did its work. With one
/// that fails, the machine must end with `MachineExit::DeviceError` for the device's slot,
/// carrying the platform error, and `refused` checks the device did none. Both are given the
/// agent channel's host end, taken before the machine starts, when the machine has one.
fn device_thread_reaches_a_missing_page(
    tag: &str,
    config: &dyn Fn() -> MachineConfig,
    guest: &VirtioGuest<'_>,
    served: &dyn Fn(&mut X86_64Machine, Option<UnixStream>),
    refused: &dyn Fn(&mut X86_64Machine, Option<UnixStream>),
) {
    let ps = dirty_page_bytes();
    let tmp = TempDir::new(tag);
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest_on(config(), &build_virtio_guest_elf(guest), &img_path);
    let img_file = Arc::new(File::open(&img_path).expect("open ram.img"));

    for fail in [false, true] {
        let img_p = Arc::clone(&img_file);
        let asked = Arc::new(Mutex::new(Vec::<u64>::new()));
        let asked_cb = Arc::clone(&asked);
        let missing = [(FAIL_ADDR, ps)];
        let Some(prepared) = restore_partial_or_skip(config(), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, FAIL_ADDR)
                .map_err(io::Error::other)?;
            handle
                .map_piece(
                    FAIL_ADDR + ps,
                    img_p.as_fd(),
                    FAIL_ADDR + ps,
                    MIN_RAM_BYTES - (FAIL_ADDR + ps),
                )
                .map_err(io::Error::other)?;
            Ok(move |image_offset: u64, len: u64| {
                asked_cb.lock().expect("asked lock").push(image_offset);
                if fail {
                    return Err(io::Error::other("injected missing-page fetch failure"));
                }
                handle
                    .map_piece(image_offset, img_p.as_fd(), image_offset, len)
                    .map_err(io::Error::other)
            })
        }) else {
            return;
        };

        let host = prepared.take_agent_channel();
        let mut machine = StopOnDrop(prepared.start().expect("start the restored guest"));
        if !fail {
            served(&mut machine.0, host);
            assert_eq!(*asked.lock().expect("asked lock"), vec![FAIL_ADDR]);
            assert_eq!(machine.0.stop(), MachineExit::Stopped);
            continue;
        }

        let exit = machine
            .0
            .wait_exit(Instant::now() + DEADLINE)
            .expect("the machine must end when a device thread reaches the refused page");
        // 14 is EFAULT, the error `GuestRam` gives for a page its resolver refused.
        assert_eq!(
            exit,
            MachineExit::DeviceError {
                device: guest.slot,
                error: PlatformError::Backend(14),
            }
        );
        assert_eq!(*asked.lock().expect("asked lock"), vec![FAIL_ADDR]);
        refused(&mut machine.0, host);
        assert_eq!(machine.0.stop(), exit);
    }
}

/// The console's transmit buffer is in the missing page: supplied, the console sends the
/// bytes; refused, the machine ends at the console's thread and nothing was sent.
#[test]
fn restore_partial_failing_resolver_ends_machine_at_the_device_thread() {
    if !require_kvm() {
        return;
    }
    let tx = queue_base(console::TX_QUEUE as u32);
    let guest = VirtioGuest {
        slot: 0,
        queues: 2,
        notify: console::TX_QUEUE as u32,
        stores: &[
            (tx, FAIL_ADDR as u32),
            (tx + 8, TX_TEXT.len() as u32),
            (FAIL_ADDR, u32::from_le_bytes(*TX_TEXT)),
        ],
    };
    device_thread_reaches_a_missing_page(
        "device-thread-console",
        &|| make_cfg(MIN_RAM_BYTES),
        &guest,
        &|machine, _| {
            assert!(
                machine
                    .console_output()
                    .wait_for(TX_TEXT, Instant::now() + DEADLINE),
                "the console did not send the buffer"
            );
        },
        &|machine, _| assert!(machine.console_output().snapshot().is_empty()),
    );
}

/// The agent channel has a loop of its own. Its transmit buffer is in the missing page:
/// supplied, the bytes reach the host's end of the channel; refused, the machine ends at the
/// channel's thread and no byte reached the host's end.
#[test]
fn restore_partial_failing_resolver_ends_machine_at_the_agent_channels_thread() {
    use std::io::Read;

    if !require_kvm() {
        return;
    }
    let tx = queue_base(console::TX_QUEUE as u32);
    let guest = VirtioGuest {
        slot: 1,
        queues: 2,
        notify: console::TX_QUEUE as u32,
        stores: &[
            (tx, FAIL_ADDR as u32),
            (tx + 8, TX_TEXT.len() as u32),
            (FAIL_ADDR, u32::from_le_bytes(*TX_TEXT)),
        ],
    };
    device_thread_reaches_a_missing_page(
        "device-thread-agent",
        &|| MachineConfig {
            agent_channel: Some(Default::default()),
            ..make_cfg(MIN_RAM_BYTES)
        },
        &guest,
        &|_, host| {
            let mut host = host.expect("the channel's host end");
            host.set_read_timeout(Some(DEADLINE)).expect("read timeout");
            let mut got = [0u8; 4];
            host.read_exact(&mut got)
                .expect("the agent channel did not send the buffer");
            assert_eq!(&got, TX_TEXT);
        },
        // The machine has ended, so its threads have: whatever was sent is in the socket.
        &|_, host| {
            let mut host = host.expect("the channel's host end");
            host.set_nonblocking(true).expect("nonblocking");
            match host.read(&mut [0u8; 1]) {
                Ok(0) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                other => panic!("the agent channel sent for the refused buffer: {other:?}"),
            }
        },
    );
}

/// A block request's header is in the missing page: supplied, the device reads the first
/// sector into the guest's buffer; refused, the machine ends at the block device's thread with
/// the buffer and the status byte as the guest left them.
#[test]
fn restore_partial_failing_resolver_ends_machine_at_the_block_devices_thread() {
    const DATA: u64 = READ_BASE + 0x7000;
    const STATUS: u64 = DATA + 0x1000;
    const SECTOR: usize = 512;

    if !require_kvm() {
        return;
    }
    let tmp = TempDir::new("device-thread-block-disk");
    let disk_path = tmp.path().join("disk.img");
    let sector: Vec<u8> = (0..SECTOR).map(|i| (i % 251) as u8 + 1).collect();
    fs::write(&disk_path, [sector.as_slice(), &[0u8; 7 * SECTOR]].concat()).expect("write disk");

    // The header (a read of sector 0: sixteen bytes of zero), 512 bytes for the device to
    // write, and the status byte. Only the header is in the missing page.
    let desc = queue_base(0);
    let guest = VirtioGuest {
        slot: 1,
        queues: 1,
        notify: 0,
        stores: &[
            (desc, FAIL_ADDR as u32),
            (desc + 8, 16),
            (desc + 12, 0x0001_0001), // NEXT, next = 1
            (desc + 16, DATA as u32),
            (desc + 24, SECTOR as u32),
            (desc + 28, 0x0002_0003), // NEXT | WRITE, next = 2
            (desc + 32, STATUS as u32),
            (desc + 40, 1),
            (desc + 44, 0x0000_0002), // WRITE
            (STATUS, 0xff),
        ],
    };
    device_thread_reaches_a_missing_page(
        "device-thread-block",
        &|| {
            let file = File::open(&disk_path).expect("open disk");
            let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
            MachineConfig {
                root_disk: Some(
                    Block::new(Box::new(backend) as Box<dyn BlockBackend>, true, 16)
                        .expect("Block::new"),
                ),
                ..make_cfg(MIN_RAM_BYTES)
            }
        },
        &guest,
        &|machine, _| {
            let deadline = Instant::now() + DEADLINE;
            let mut status = [0xffu8];
            while status[0] == 0xff {
                assert!(Instant::now() < deadline, "the block device did not answer");
                thread::sleep(Duration::from_millis(2));
                machine
                    .read_guest_memory(GuestAddress(STATUS), &mut status)
                    .expect("read the status byte");
            }
            assert_eq!(status[0], 0, "the request's status");
            let mut data = vec![0u8; SECTOR];
            machine
                .read_guest_memory(GuestAddress(DATA), &mut data)
                .expect("read the data buffer");
            assert!(
                data == sector,
                "the first sector was not read into the buffer"
            );
        },
        &|machine, _| {
            let mut status = [0u8];
            machine
                .read_guest_memory(GuestAddress(STATUS), &mut status)
                .expect("read the status byte");
            assert_eq!(status[0], 0xff, "the request was answered");
            let mut data = vec![0xffu8; SECTOR];
            machine
                .read_guest_memory(GuestAddress(DATA), &mut data)
                .expect("read the data buffer");
            assert!(data == [0u8; SECTOR], "the data buffer was written");
        },
    );
}

/// Refuses empty, misaligned, out-of-image, and overlapping `missing` ranges before KVM is opened
/// or `prepare` runs, and after `prepare` returns refuses `fill` and `map_piece` outside `missing`
/// without altering RAM while allowing both anywhere inside `prepare`.
#[test]
fn restore_partial_refusals_before_kvm_and_after_prepare() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let ps_usize = ps as usize;
    let tmp = TempDir::new("refusals");
    let img_path = tmp.path().join("ram.img");
    let elf = build_pattern_guest_elf();
    let state = boot_and_save_guest(&elf, &img_path);

    let check_refused = |missing: &[(u64, u64)], expected: Error| {
        let called = Arc::new(AtomicBool::new(false));
        let called_c = Arc::clone(&called);
        let err =
            X86_64Machine::restore_partial(make_cfg(MIN_RAM_BYTES), &state, missing, move |_| {
                called_c.store(true, Ordering::SeqCst);
                Ok(|_, _| Ok(()))
            })
            .err();
        assert_eq!(err, Some(expected));
        assert!(
            !called.load(Ordering::SeqCst),
            "prepare must not run when missing validation fails"
        );
    };

    check_refused(&[(0, 0)], Error::RamPieceEmpty);
    check_refused(
        &[(1, ps)],
        Error::RamPieceNotAligned {
            field: "image_offset",
            value: 1,
            align: ps,
        },
    );
    check_refused(
        &[(0, ps + 1)],
        Error::RamPieceNotAligned {
            field: "len",
            value: ps + 1,
            align: ps,
        },
    );
    check_refused(
        &[(MIN_RAM_BYTES - ps, 2 * ps)],
        Error::RamPieceOutOfBounds {
            image_offset: MIN_RAM_BYTES - ps,
            len: 2 * ps,
            ram_bytes: MIN_RAM_BYTES,
        },
    );
    check_refused(
        &[(u64::MAX - ps + 1, ps)],
        Error::RamPieceOutOfBounds {
            image_offset: u64::MAX - ps + 1,
            len: ps,
            ram_bytes: MIN_RAM_BYTES,
        },
    );
    check_refused(
        &[(2 * ps, 2 * ps), (3 * ps, 2 * ps)],
        Error::RamPieceOverlap,
    );

    // Inside `prepare`: `fill` (even unaligned) and `map_piece` are allowed anywhere.
    // After `prepare`: both outside `missing` (and unaligned `fill` inside `missing`) are refused
    // and leave guest memory untouched.
    let img_file = Arc::new(File::open(&img_path).expect("open ram.img"));
    let img_p = Arc::clone(&img_file);
    let captured_handle: Arc<Mutex<Option<RamImage>>> = Arc::new(Mutex::new(None));
    let captured_p = Arc::clone(&captured_handle);
    let missing = [(FAIL_ADDR, 4 * ps)];
    let sentinel = b"prepare-unaligned-sentinel";
    let sentinel_off = 0x20_0000u64 + 7;
    let mapped_off = 0x21_0000u64;

    let Some(prepared) =
        restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, mapped_off)
                .map_err(io::Error::other)?;
            handle
                .map_piece(mapped_off, img_p.as_fd(), mapped_off, ps)
                .map_err(io::Error::other)?;
            handle
                .fill(sentinel_off, sentinel)
                .map_err(io::Error::other)?;
            *captured_p.lock().expect("handle lock") = Some(handle.clone());
            Ok(move |off: u64, len: u64| {
                handle
                    .fill(off, &vec![0u8; len as usize])
                    .map_err(io::Error::other)
            })
        })
    else {
        return;
    };

    let post_handle = captured_handle
        .lock()
        .expect("handle lock")
        .take()
        .expect("captured RamImage");

    assert_eq!(
        post_handle.fill(0x20_0000, &vec![0xeeu8; ps_usize]),
        Err(Error::RamPieceOutsideMissing {
            image_offset: 0x20_0000,
            len: ps,
        })
    );
    assert_eq!(
        post_handle.fill(FAIL_ADDR - ps, &vec![0xeeu8; 2 * ps_usize]),
        Err(Error::RamPieceOutsideMissing {
            image_offset: FAIL_ADDR - ps,
            len: 2 * ps,
        })
    );
    assert_eq!(
        post_handle.map_piece(mapped_off, img_file.as_fd(), 0, ps),
        Err(Error::RamPieceOutsideMissing {
            image_offset: mapped_off,
            len: ps,
        })
    );
    assert_eq!(
        post_handle.map_piece(FAIL_ADDR + 3 * ps, img_file.as_fd(), 0, 2 * ps),
        Err(Error::RamPieceOutsideMissing {
            image_offset: FAIL_ADDR + 3 * ps,
            len: 2 * ps,
        })
    );
    assert_eq!(
        post_handle.fill(FAIL_ADDR + 1, &vec![0xeeu8; ps_usize]),
        Err(Error::RamPieceNotAligned {
            field: "image_offset",
            value: FAIL_ADDR + 1,
            align: ps,
        })
    );
    assert_eq!(
        post_handle.fill(FAIL_ADDR, &[0xeeu8; 99]),
        Err(Error::RamPieceNotAligned {
            field: "len",
            value: 99,
            align: ps,
        })
    );

    // Verify none of the refused post-prepare calls changed guest RAM.
    let mut machine = StopOnDrop(prepared.start().expect("start refusal machine"));
    machine.0.pause().expect("pause refusal machine");
    let mut got_sentinel = vec![0u8; sentinel.len()];
    machine
        .0
        .read_guest_memory(GuestAddress(sentinel_off), &mut got_sentinel)
        .expect("read sentinel");
    assert_eq!(got_sentinel.as_slice(), sentinel);

    let mut expected_mapped = vec![0u8; ps_usize];
    img_file
        .read_exact_at(&mut expected_mapped, mapped_off)
        .expect("read expected mapped page");
    let mut got_mapped = vec![0u8; ps_usize];
    machine
        .0
        .read_guest_memory(GuestAddress(mapped_off), &mut got_mapped)
        .expect("read mapped page");
    assert_eq!(got_mapped, expected_mapped);
    assert_eq!(machine.0.stop(), MachineExit::Stopped);
}

fn count_proc_tasks() -> usize {
    fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .filter_map(Result::ok)
        .count()
}

fn has_uffd_watcher_thread() -> bool {
    fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .filter_map(Result::ok)
        .any(|entry| {
            fs::read_to_string(entry.path().join("comm"))
                .map(|s| s.trim() == "rvisor-uffd")
                .unwrap_or(false)
        })
}

fn wait_for_task_count(target: usize, timeout: Duration) -> usize {
    let deadline = Instant::now() + timeout;
    loop {
        let count = count_proc_tasks();
        if count == target || Instant::now() >= deadline {
            return count;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// With an empty `missing` list, `restore_partial` behaves as `restore_mapped` does (same guest
/// reply) and creates no `userfaultfd` watcher thread (verified by thread count in an isolated
/// child process).
#[test]
fn restore_partial_empty_missing_matches_mapped_and_spawns_no_watcher() {
    const ENV_KEY: &str = "RVISOR_RESTORE_PARTIAL_NO_WATCHER_CHILD";
    if std::env::var_os(ENV_KEY).is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(ENV_KEY, "1")
            .args([
                "--exact",
                "restore_partial_empty_missing_matches_mapped_and_spawns_no_watcher",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn isolated thread-count child");
        let mut guard = ChildGuard(Some(child));

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
            {
                Some(status) => {
                    guard.0 = None;
                    assert!(status.success(), "thread-count child failed: {status}");
                    return;
                }
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                None => panic!("thread-count child timed out"),
            }
        }
    }

    if !require_kvm() {
        return;
    }

    let tasks_before = count_proc_tasks();
    let tmp = TempDir::new("empty-missing");
    let img_path = tmp.path().join("ram.img");
    let elf = build_pattern_guest_elf();
    let state = boot_and_save_guest(&elf, &img_path);

    let img_file = File::open(&img_path).expect("open ram.img");
    let (mapped_reply, mapped_prepared_tasks, mapped_running_tasks) = {
        let piece = [RamPiece {
            image_offset: 0,
            file: img_file.as_fd(),
            file_offset: 0,
            len: MIN_RAM_BYTES,
        }];
        let prepared = X86_64Machine::restore_mapped(make_cfg(MIN_RAM_BYTES), &state, &piece)
            .expect("restore_mapped");
        let prepared_tasks = count_proc_tasks();
        let mut mapped = StopOnDrop(prepared.start().expect("start mapped"));
        assert!(
            mapped.0.wait_serial(b"!", Instant::now() + DEADLINE),
            "mapped twin did not reply"
        );
        let running_tasks = count_proc_tasks();
        let reply = String::from_utf8(mapped.0.serial_output().snapshot()).expect("utf8 reply");
        assert_eq!(mapped.0.stop(), MachineExit::Stopped);
        (reply, prepared_tasks, running_tasks)
    };

    // Wait for all previous machine threads to finish exiting /proc/self/task.
    assert_eq!(
        wait_for_task_count(tasks_before, Duration::from_secs(5)),
        tasks_before,
        "previous machine threads did not exit"
    );
    assert!(!has_uffd_watcher_thread());

    let img_arc = Arc::new(img_file);
    let img_p = Arc::clone(&img_arc);
    let prepared =
        X86_64Machine::restore_partial(make_cfg(MIN_RAM_BYTES), &state, &[], move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, MIN_RAM_BYTES)
                .map_err(io::Error::other)?;
            Ok(|_, _| Ok(()))
        })
        .expect("restore_partial with empty missing");

    assert_eq!(
        count_proc_tasks(),
        tasks_before,
        "restore_partial with empty missing must not spawn a watcher thread"
    );
    assert_eq!(count_proc_tasks(), mapped_prepared_tasks);
    assert!(!has_uffd_watcher_thread());

    let mut partial = StopOnDrop(prepared.start().expect("start empty-missing partial"));
    assert!(
        partial.0.wait_serial(b"!", Instant::now() + DEADLINE),
        "empty-missing partial did not reply"
    );
    assert_eq!(
        count_proc_tasks(),
        mapped_running_tasks,
        "running empty-missing machine must have the same thread count as restore_mapped"
    );
    assert!(!has_uffd_watcher_thread());
    let partial_reply =
        String::from_utf8(partial.0.serial_output().snapshot()).expect("utf8 reply");
    assert_eq!(partial_reply, mapped_reply);
    assert_eq!(partial.0.stop(), MachineExit::Stopped);
    drop(partial);

    assert_eq!(
        wait_for_task_count(tasks_before, Duration::from_secs(5)),
        tasks_before,
        "threads leaked after empty-missing partial machine drop"
    );
}

type NoResolver = fn(u64, u64) -> io::Result<()>;

struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A closed handle refuses every call, whatever its arguments.
fn assert_closed(handle: &RamImage, file: &File, what: &str) {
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

/// How many of this process's mappings are of `file`.
fn mappings_of(file: &Path) -> usize {
    let file = file.to_str().expect("path");
    fs::read_to_string("/proc/self/maps")
        .expect("read /proc/self/maps")
        .lines()
        .filter(|line| line.ends_with(file))
        .count()
}

/// Restores with one missing range: `prepare` maps the rest of the image, leaves a clone of the
/// handle in `kept`, and the resolver fills the faulting page from the image.
fn restore_all_but_one_range(
    state: &[u8],
    img: &Arc<File>,
    missing: (u64, u64),
    kept: &Arc<Mutex<Option<RamImage>>>,
) -> Option<rvisor_vivid::x86_64::PreparedMachine> {
    let img_p = Arc::clone(img);
    let kept_p = Arc::clone(kept);
    let (start, len) = missing;
    restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), state, &[missing], move |handle| {
        handle
            .map_piece(0, img_p.as_fd(), 0, start)
            .map_err(io::Error::other)?;
        let end = start + len;
        handle
            .map_piece(end, img_p.as_fd(), end, MIN_RAM_BYTES - end)
            .map_err(io::Error::other)?;
        *kept_p.lock().expect("kept lock") = Some(handle.clone());
        Ok(move |image_offset: u64, len: u64| {
            let mut buf = vec![0u8; len as usize];
            img_p.read_exact_at(&mut buf, image_offset)?;
            handle.fill(image_offset, &buf).map_err(io::Error::other)
        })
    })
}

/// A clone of the handle kept past the machine places nothing and keeps none of guest RAM
/// mapped: after a prepared machine is dropped, and after a started one has run, been stopped
/// and dropped.
#[test]
fn restore_partial_handle_kept_past_the_machine_is_closed() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("kept-handle");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_fail_touch_guest_elf(FAIL_ADDR), &img_path);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));

    for started in [false, true] {
        let kept = Arc::new(Mutex::new(None::<RamImage>));
        let Some(prepared) = restore_all_but_one_range(&state, &img, (FAIL_ADDR, ps), &kept) else {
            return;
        };
        let handle = kept
            .lock()
            .expect("kept lock")
            .take()
            .expect("prepare kept a clone");
        // While the machine lives the clone serves the missing range and nothing else.
        assert_eq!(
            handle.fill(0, &vec![0xa5u8; ps as usize]),
            Err(Error::RamPieceOutsideMissing {
                image_offset: 0,
                len: ps,
            })
        );
        assert!(mappings_of(&img_path) > 0, "the image is not mapped");

        if started {
            let mut machine = StopOnDrop(prepared.start().expect("start"));
            assert!(
                machine.0.wait_serial(b"!", Instant::now() + DEADLINE),
                "guest did not read the missing page"
            );
            let _ = machine.0.stop();
            drop(machine);
        } else {
            drop(prepared);
        }
        assert_closed(&handle, &img, if started { "stopped" } else { "prepared" });
        assert_eq!(
            mappings_of(&img_path),
            0,
            "a kept handle keeps guest RAM mapped"
        );
    }
}

/// When `prepare` returns an error, a clone it kept places nothing afterwards.
#[test]
fn restore_partial_failed_prepare_closes_the_handle() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("failed-prepare");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_fail_touch_guest_elf(FAIL_ADDR), &img_path);
    let img = File::open(&img_path).expect("open ram.img");

    let kept = Arc::new(Mutex::new(None::<RamImage>));
    let kept_p = Arc::clone(&kept);
    let err = X86_64Machine::restore_partial(
        make_cfg(MIN_RAM_BYTES),
        &state,
        &[(FAIL_ADDR, ps)],
        move |handle| -> io::Result<NoResolver> {
            handle.fill(1, &[1]).map_err(io::Error::other)?;
            *kept_p.lock().expect("kept lock") = Some(handle);
            Err(io::Error::new(io::ErrorKind::NotFound, "prepare fails"))
        },
    )
    .err()
    .expect("restore_partial must fail when prepare does");
    assert_eq!(err, Error::Io(io::ErrorKind::NotFound));

    let handle = kept
        .lock()
        .expect("kept lock")
        .take()
        .expect("prepare kept a clone");
    assert_closed(&handle, &img, "failed prepare");
}

/// When `prepare` panics, the panic reaches the caller and a clone it kept places nothing
/// afterwards.
#[test]
fn restore_partial_panicking_prepare_closes_the_handle() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("panicking-prepare");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_fail_touch_guest_elf(FAIL_ADDR), &img_path);
    let img = File::open(&img_path).expect("open ram.img");

    let kept = Arc::new(Mutex::new(None::<RamImage>));
    let kept_p = Arc::clone(&kept);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        X86_64Machine::restore_partial(
            make_cfg(MIN_RAM_BYTES),
            &state,
            &[(FAIL_ADDR, ps)],
            move |handle| -> io::Result<NoResolver> {
                *kept_p.lock().expect("kept lock") = Some(handle);
                panic!("prepare panics, as this test intends");
            },
        )
        .is_ok()
    }));
    assert!(
        unwound.is_err(),
        "the panic in prepare must reach the caller"
    );

    let handle = kept
        .lock()
        .expect("kept lock")
        .take()
        .expect("prepare kept a clone");
    assert_closed(&handle, &img, "panicking prepare");
}

/// A clone used from another thread while the machine is restored and runs: a call outside the
/// missing ranges that begins after `restore_partial` has returned never succeeds, and the
/// guest finds the memory it was restored with. The page the clone writes is one the guest
/// hashes; before the return it writes the page's own bytes, afterwards other bytes.
#[test]
fn restore_partial_clone_on_another_thread_places_nothing_once_restored() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("busy-clone");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_pattern_guest_elf(), &img_path);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));
    let mut true_page = vec![0u8; ps as usize];
    img.read_exact_at(&mut true_page, READ_BASE)
        .expect("read the page the clone writes");
    let junk_page = vec![0xeeu8; ps as usize];
    let missing = (0x28_0000u64, 2 * UNIT_BYTES);

    let stop = AtomicBool::new(false);
    let restored = AtomicBool::new(false);
    let early_ok = AtomicUsize::new(0);
    let late_ok = AtomicUsize::new(0);
    let late_refused = AtomicUsize::new(0);
    let unexpected = Mutex::new(Vec::<String>::new());
    let (handle_tx, handle_rx) = mpsc::channel::<RamImage>();

    thread::scope(|scope| {
        let _stop = SetOnDrop(&stop);
        let (stop, restored, unexpected) = (&stop, &restored, &unexpected);
        let (early_ok, late_ok, late_refused) = (&early_ok, &late_ok, &late_refused);
        let (junk_page, true_page) = (&junk_page, &true_page);
        scope.spawn(move || {
            let Ok(handle) = handle_rx.recv() else {
                return;
            };
            while !stop.load(Ordering::SeqCst) {
                let late = restored.load(Ordering::SeqCst);
                let bytes = if late { junk_page } else { true_page };
                match (late, handle.fill(READ_BASE, bytes)) {
                    (false, Ok(())) => early_ok.fetch_add(1, Ordering::SeqCst),
                    (true, Ok(())) => late_ok.fetch_add(1, Ordering::SeqCst),
                    (true, Err(Error::RamPieceOutsideMissing { .. } | Error::RamImageClosed)) => {
                        late_refused.fetch_add(1, Ordering::SeqCst)
                    }
                    (false, Err(Error::RamPieceOutsideMissing { .. } | Error::RamImageClosed)) => 0,
                    (_, Err(other)) => {
                        unexpected
                            .lock()
                            .expect("unexpected lock")
                            .push(format!("{other:?}"));
                        0
                    }
                };
            }
        });

        let img_p = Arc::clone(&img);
        let prepared = match X86_64Machine::restore_partial(
            make_cfg(MIN_RAM_BYTES),
            &state,
            &[missing],
            move |handle| {
                let (start, len) = missing;
                handle
                    .map_piece(0, img_p.as_fd(), 0, start)
                    .map_err(io::Error::other)?;
                let end = start + len;
                handle
                    .map_piece(end, img_p.as_fd(), end, MIN_RAM_BYTES - end)
                    .map_err(io::Error::other)?;
                handle_tx
                    .send(handle.clone())
                    .map_err(|_| io::Error::other("the other thread is gone"))?;
                let deadline = Instant::now() + DEADLINE;
                while early_ok.load(Ordering::SeqCst) == 0 {
                    if Instant::now() > deadline {
                        return Err(io::Error::other("the clone never placed inside prepare"));
                    }
                    thread::yield_now();
                }
                Ok(move |image_offset: u64, len: u64| {
                    let mut buf = vec![0u8; len as usize];
                    img_p.read_exact_at(&mut buf, image_offset)?;
                    handle.fill(image_offset, &buf).map_err(io::Error::other)
                })
            },
        ) {
            Ok(prepared) => prepared,
            Err(Error::Platform(PlatformError::Unsupported)) => {
                eprintln!("skipping restore_partial test: kernel-mode userfaultfd unavailable");
                return;
            }
            Err(err) => panic!("unexpected restore_partial error: {err:?}"),
        };
        restored.store(true, Ordering::SeqCst);

        let mut machine = StopOnDrop(prepared.start().expect("start"));
        assert!(
            machine.0.wait_serial(b"!", Instant::now() + DEADLINE),
            "guest did not reply"
        );
        let deadline = Instant::now() + DEADLINE;
        while late_refused.load(Ordering::SeqCst) < 1000 && Instant::now() < deadline {
            thread::yield_now();
        }
        let reply = String::from_utf8(machine.0.serial_output().snapshot()).expect("utf8 reply");
        assert_eq!(machine.0.stop(), MachineExit::Stopped);
        drop(machine);

        assert_eq!(
            reply,
            expected_pattern_reply(),
            "the guest's memory changed"
        );
        assert_eq!(
            late_ok.load(Ordering::SeqCst),
            0,
            "a call that began after restore_partial returned placed bytes"
        );
        assert!(
            late_refused.load(Ordering::SeqCst) >= 1000,
            "the clone was not exercised after the restore"
        );
    });
    assert_eq!(
        *unexpected.lock().expect("unexpected lock"),
        Vec::<String>::new()
    );
}

/// With nothing declared missing, the handle places nothing once `prepare` has returned.
#[test]
fn restore_partial_with_nothing_missing_places_nothing_after_prepare() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("nothing-missing");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_pattern_guest_elf(), &img_path);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));

    let kept = Arc::new(Mutex::new(None::<RamImage>));
    let kept_p = Arc::clone(&kept);
    let img_p = Arc::clone(&img);
    let prepared = X86_64Machine::restore_partial(
        make_cfg(MIN_RAM_BYTES),
        &state,
        &[],
        move |handle| -> io::Result<NoResolver> {
            handle
                .map_piece(0, img_p.as_fd(), 0, MIN_RAM_BYTES)
                .map_err(io::Error::other)?;
            *kept_p.lock().expect("kept lock") = Some(handle);
            Ok(|_, _| Err(io::Error::other("nothing is missing")))
        },
    )
    .expect("restore_partial with nothing missing");
    let handle = kept
        .lock()
        .expect("kept lock")
        .take()
        .expect("prepare kept a clone");

    let junk_page = vec![0xeeu8; ps as usize];
    let refused = Err(Error::RamPieceOutsideMissing {
        image_offset: READ_BASE,
        len: ps,
    });
    assert_eq!(handle.fill(READ_BASE, &junk_page), refused);
    assert_eq!(handle.map_piece(READ_BASE, img.as_fd(), 0, ps), refused);

    let mut machine = StopOnDrop(prepared.start().expect("start"));
    assert_eq!(handle.fill(READ_BASE, &junk_page), refused);
    assert!(
        machine.0.wait_serial(b"!", Instant::now() + DEADLINE),
        "guest did not reply"
    );
    let reply = String::from_utf8(machine.0.serial_output().snapshot()).expect("utf8 reply");
    assert_eq!(reply, expected_pattern_reply());
    assert_eq!(machine.0.stop(), MachineExit::Stopped);
    drop(machine);
    assert_closed(&handle, &img, "nothing missing");
}

/// Dropping a machine whose resolver is blocked in its own I/O, while another thread keeps
/// calling a clone of the handle, returns once the resolver does.
#[test]
fn restore_partial_drop_with_a_blocked_resolver_and_a_busy_clone_returns() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("blocked-resolver");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_fail_touch_guest_elf(FAIL_ADDR), &img_path);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let resolver_result = Arc::new(Mutex::new(None::<Result<(), Error>>));
    let kept = Arc::new(Mutex::new(None::<RamImage>));

    let img_p = Arc::clone(&img);
    let kept_p = Arc::clone(&kept);
    let result_p = Arc::clone(&resolver_result);
    let Some(prepared) = restore_partial_or_skip(
        make_cfg(MIN_RAM_BYTES),
        &state,
        &[(FAIL_ADDR, ps)],
        move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, FAIL_ADDR)
                .map_err(io::Error::other)?;
            let end = FAIL_ADDR + ps;
            handle
                .map_piece(end, img_p.as_fd(), end, MIN_RAM_BYTES - end)
                .map_err(io::Error::other)?;
            *kept_p.lock().expect("kept lock") = Some(handle.clone());
            Ok(move |image_offset: u64, len: u64| {
                let mut buf = vec![0u8; len as usize];
                img_p.read_exact_at(&mut buf, image_offset)?;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                let res = handle.fill(image_offset, &buf);
                *result_p.lock().expect("result lock") = Some(res);
                res.map_err(io::Error::other)
            })
        },
    ) else {
        return;
    };
    let handle = kept
        .lock()
        .expect("kept lock")
        .take()
        .expect("prepare kept a clone");

    let machine = StopOnDrop(prepared.start().expect("start"));
    entered_rx
        .recv_timeout(DEADLINE)
        .expect("the guest never touched the missing page");

    let stop = AtomicBool::new(false);
    let calls = AtomicUsize::new(0);
    let unexpected = Mutex::new(Vec::<String>::new());
    let page = vec![0xa5u8; ps as usize];
    thread::scope(|scope| {
        let _stop = SetOnDrop(&stop);
        scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                match handle.fill(0, &page) {
                    Err(Error::RamPieceOutsideMissing { .. } | Error::RamImageClosed) => {}
                    other => unexpected
                        .lock()
                        .expect("unexpected lock")
                        .push(format!("{other:?}")),
                }
                calls.fetch_add(1, Ordering::SeqCst);
            }
        });
        let (done_tx, done_rx) = mpsc::channel::<()>();
        scope.spawn(move || {
            drop(machine);
            let _ = done_tx.send(());
        });

        // Let the drop get as far as it can with the resolver still blocked.
        let early = done_rx.recv_timeout(Duration::from_millis(300)).is_ok();
        release_tx.send(()).expect("release the resolver");
        if !early {
            done_rx
                .recv_timeout(DEADLINE)
                .expect("the drop did not return after the resolver was released");
        }
        let before = calls.load(Ordering::SeqCst);
        let deadline = Instant::now() + DEADLINE;
        while calls.load(Ordering::SeqCst) < before + 100 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(
            calls.load(Ordering::SeqCst) >= before + 100,
            "the clone's thread is stuck after the drop"
        );
    });

    assert_eq!(
        *unexpected.lock().expect("unexpected lock"),
        Vec::<String>::new()
    );
    let res = resolver_result.lock().expect("result lock").take();
    assert!(
        matches!(res, Some(Ok(()) | Err(Error::RamImageClosed))),
        "the released resolver's fill returned {res:?}"
    );
    assert_closed(&handle, &img, "blocked resolver");
}
