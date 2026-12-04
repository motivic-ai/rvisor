//! Benchmark comparing eager reader restore against private file-mapped restore
//! (with and without `MADV_POPULATE_READ` prefaulting) on x86-64 Linux KVM.
//!
//! Run in an optimised build with:
//! `cargo bench -p rvisor-vivid --bench restore_ram`
//!
//! Set `RVISOR_VIVID_FIXTURE=<dir>` (containing `vmlinux` and `rootfs.ext4`) to also run the
//! Linux-guest rows after the hand-assembled rows.

#![forbid(unsafe_code)]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("restore_ram: requires x86-64 Linux");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::fs::{self, File, OpenOptions};
    use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom, Write};
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::{Kvm, dirty_page_bytes};
    use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
    use rvisor_vivid::console;
    use rvisor_vivid::loader::EM_X86_64;
    use rvisor_vivid::ram_image::RamPiece;
    use rvisor_vivid::x86_64::layout::{MIN_RAM_BYTES, RAM_ALIGN};
    use rvisor_vivid::x86_64::{
        ConsoleConfig, MAX_VCPUS, MachineConfig, MachineExit, X86_64Machine,
    };

    const DEFAULT_TRIALS: usize = 30;
    const DEFAULT_RAM_MIB: u64 = 256;
    const DEFAULT_VCPUS: u8 = 1;
    const DEFAULT_READ_PAGES: u64 = 32;
    const DEFAULT_WRITE_PAGES: u64 = 32;
    const PAGE_BYTES: u64 = 4096;
    const IDENTITY_LIMIT: u64 = 1024 * 1024 * 1024;
    const SEG_BASE: u64 = 0x10_0000;
    const TRIGGER_OFF: usize = 0x0f00;
    const FILL_BASE: u64 = 0x20_0000;
    const DEADLINE: Duration = Duration::from_secs(15);
    const LINUX_BOOT_DEADLINE: Duration = Duration::from_secs(30);
    const LINUX_EXTRA_CMDLINE: &str = "init=/sbin/vivid-init";
    const LINUX_CONSOLE_OUT_CAP: usize = 64 * 1024;
    const LINUX_CONSOLE_IN_CAP: usize = 4096;
    const LINUX_BLOCK_QUEUE_SIZE: u16 = 256;
    const TAIL_MAX_BYTES: usize = 4096;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-vivid-restore-ram-{tag}-{}-{id}",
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

    #[derive(Clone, Copy)]
    struct Params {
        trials: usize,
        ram_bytes: u64,
        vcpus: u8,
        fill_bytes: u64,
        read_pages: u64,
        write_pages: u64,
    }

    #[derive(Clone, Copy)]
    enum Arm {
        Eager,
        Mapped,
        MappedPopAll,
        MappedPopTouch,
    }

    impl Arm {
        const ALL: [Self; 4] = [
            Self::Eager,
            Self::Mapped,
            Self::MappedPopAll,
            Self::MappedPopTouch,
        ];

        const fn name(self) -> &'static str {
            match self {
                Self::Eager => "eager",
                Self::Mapped => "mapped",
                Self::MappedPopAll => "mapped_pop_all",
                Self::MappedPopTouch => "mapped_pop_touch",
            }
        }
    }

    #[derive(Clone, Copy)]
    enum LinuxArm {
        Eager,
        Mapped,
        MappedPopAll,
    }

    impl LinuxArm {
        const ALL: [Self; 3] = [Self::Eager, Self::Mapped, Self::MappedPopAll];

        const fn name(self) -> &'static str {
            match self {
                Self::Eager => "eager",
                Self::Mapped => "mapped",
                Self::MappedPopAll => "mapped_pop_all",
            }
        }
    }

    enum FixtureState {
        Found { vmlinux: PathBuf, rootfs: PathBuf },
        Skipped(&'static str),
    }

    #[derive(Clone, Copy)]
    struct Sample {
        restore_us: f64,
        reply_us: f64,
        rss_kib: u64,
    }

    fn parse_u64(raw: &str, name: &str) -> u64 {
        raw.trim()
            .parse::<u64>()
            .unwrap_or_else(|err| panic!("invalid {name} value {raw:?}: {err}"))
    }

    fn parse_params() -> Params {
        let mut trials = DEFAULT_TRIALS;
        let mut ram_mib = DEFAULT_RAM_MIB;
        let mut vcpus = DEFAULT_VCPUS;
        let mut fill_mib: Option<u64> = None;
        let mut read_pages = DEFAULT_READ_PAGES;
        let mut write_pages = DEFAULT_WRITE_PAGES;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--bench" {
                continue;
            }
            let (flag, val) = if let Some((k, v)) = arg.split_once('=') {
                (k.to_owned(), v.to_owned())
            } else {
                let v = args
                    .next()
                    .unwrap_or_else(|| panic!("{arg} requires a value"));
                (arg, v)
            };
            match flag.as_str() {
                "--trials" => {
                    trials = usize::try_from(parse_u64(&val, "--trials"))
                        .expect("--trials fits in usize");
                    assert!(trials >= 1, "--trials must be at least 1");
                }
                "--ram-mib" => ram_mib = parse_u64(&val, "--ram-mib"),
                "--vcpus" => {
                    let raw = parse_u64(&val, "--vcpus");
                    vcpus = u8::try_from(raw)
                        .ok()
                        .filter(|&n| (1..=MAX_VCPUS).contains(&n))
                        .unwrap_or_else(|| panic!("--vcpus must be in 1..={MAX_VCPUS}, got {raw}"));
                }
                "--fill-mib" => fill_mib = Some(parse_u64(&val, "--fill-mib")),
                "--read-pages" => read_pages = parse_u64(&val, "--read-pages"),
                "--write-pages" => write_pages = parse_u64(&val, "--write-pages"),
                other => panic!(
                    "unrecognized argument: {other} (supported: --trials, --ram-mib, --vcpus, --fill-mib, --read-pages, --write-pages)"
                ),
            }
        }

        let ram_bytes = ram_mib
            .checked_mul(1024 * 1024)
            .expect("--ram-mib overflow");
        assert!(
            ram_bytes >= MIN_RAM_BYTES && ram_bytes.is_multiple_of(RAM_ALIGN),
            "--ram-mib must be at least {} MiB and a multiple of {} MiB",
            MIN_RAM_BYTES / (1024 * 1024),
            RAM_ALIGN / (1024 * 1024)
        );
        let fill_bytes = fill_mib
            .map(|m| m.checked_mul(1024 * 1024).expect("--fill-mib overflow"))
            .unwrap_or(ram_bytes / 4);
        let mapped_limit = ram_bytes.min(IDENTITY_LIMIT);
        assert!(
            FILL_BASE + fill_bytes <= mapped_limit,
            "fill region ({fill_bytes} B at {FILL_BASE:#x}) exceeds mapped low RAM ({mapped_limit:#x})"
        );
        let touch_bytes = read_pages
            .checked_add(write_pages)
            .and_then(|p| p.checked_mul(PAGE_BYTES))
            .expect("touch range overflow");
        assert!(
            FILL_BASE + touch_bytes <= mapped_limit,
            "read+write range ({touch_bytes} B at {FILL_BASE:#x}) exceeds mapped low RAM ({mapped_limit:#x})"
        );

        Params {
            trials,
            ram_bytes,
            vcpus,
            fill_bytes,
            read_pages,
            write_pages,
        }
    }

    fn locate_fixture() -> FixtureState {
        let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") else {
            return FixtureState::Skipped("RVISOR_VIVID_FIXTURE is not set");
        };
        if dir.is_empty() {
            return FixtureState::Skipped("RVISOR_VIVID_FIXTURE is empty");
        }
        let base = PathBuf::from(dir);
        let vmlinux = base.join("vmlinux");
        let rootfs = base.join("rootfs.ext4");
        if vmlinux.is_file() && rootfs.is_file() {
            FixtureState::Found { vmlinux, rootfs }
        } else {
            FixtureState::Skipped("RVISOR_VIVID_FIXTURE does not contain vmlinux and rootfs.ext4")
        }
    }

    fn make_linux_cfg(params: Params, disk_file: File) -> MachineConfig {
        let backend = FileBlockBackend::new(disk_file).expect("FileBlockBackend::new");
        let block = Block::new(
            Box::new(backend) as Box<dyn BlockBackend>,
            false,
            LINUX_BLOCK_QUEUE_SIZE,
        )
        .expect("Block::new");
        MachineConfig {
            ram_bytes: params.ram_bytes,
            vcpus: params.vcpus,
            initrd: None,
            extra_cmdline: String::from(LINUX_EXTRA_CMDLINE),
            console: ConsoleConfig {
                output_capacity: LINUX_CONSOLE_OUT_CAP,
                input_capacity: LINUX_CONSOLE_IN_CAP,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(block),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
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

    fn build_bench_guest_elf(params: Params) -> Vec<u8> {
        const EHDR: usize = 64;
        const PHDR: usize = 56;
        const PAYLOAD_OFF: usize = 0x1000;

        let read_base = FILL_BASE;
        let write_base = FILL_BASE + params.read_pages * PAGE_BYTES;
        let fill_qwords = params.fill_bytes / 8;

        let mut code = Vec::new();
        // Phase 1: fill `fill_bytes` at FILL_BASE with non-zero bytes, emit 'R', wait on trigger.
        if fill_qwords > 0 {
            emit_mov_r64_imm64(&mut code, 0xbf, FILL_BASE); // mov rdi, FILL_BASE
            emit_mov_r64_imm64(&mut code, 0xb9, fill_qwords); // mov rcx, fill_qwords
            emit_mov_r64_imm64(&mut code, 0xb8, 0x5a5a_5a5a_5a5a_5a5a); // mov rax, pattern
            code.push(0xfc); // cld
            code.extend_from_slice(&[0xf3, 0x48, 0xab]); // rep stosq
        }
        emit_serial_imm(&mut code, b'R');

        emit_mov_r64_imm64(&mut code, 0xbb, SEG_BASE + TRIGGER_OFF as u64);
        code.extend_from_slice(&[0x8a, 0x03]); // mov al, [rbx]
        code.extend_from_slice(&[0x84, 0xc0]); // test al, al
        code.extend_from_slice(&[0x74, 0xfa]); // jz -6

        // Phase 2 (after restore): touch `read_pages` for read, `write_pages` for write, reply.
        code.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax
        emit_mov_r64_imm64(&mut code, 0xbe, read_base);
        emit_mov_r64_imm64(&mut code, 0xb9, params.read_pages);
        code.extend_from_slice(&[0x48, 0x85, 0xc9]); // test rcx, rcx
        code.extend_from_slice(&[0x74, 0x0e]); // jz +14
        code.extend_from_slice(&[0x32, 0x06]); // xor al, [rsi]
        code.extend_from_slice(&[0x48, 0x81, 0xc6, 0x00, 0x10, 0x00, 0x00]); // add rsi, 0x1000
        code.extend_from_slice(&[0x48, 0xff, 0xc9]); // dec rcx
        code.extend_from_slice(&[0x75, 0xf2]); // jnz -14

        emit_mov_r64_imm64(&mut code, 0xbf, write_base);
        emit_mov_r64_imm64(&mut code, 0xb9, params.write_pages);
        code.extend_from_slice(&[0x48, 0x85, 0xc9]); // test rcx, rcx
        code.extend_from_slice(&[0x74, 0x0e]); // jz +14
        code.extend_from_slice(&[0x88, 0x07]); // mov [rdi], al
        code.extend_from_slice(&[0x48, 0x81, 0xc7, 0x00, 0x10, 0x00, 0x00]); // add rdi, 0x1000
        code.extend_from_slice(&[0x48, 0xff, 0xc9]); // dec rcx
        code.extend_from_slice(&[0x75, 0xf2]); // jnz -14

        emit_serial_imm(&mut code, b'!');
        code.extend_from_slice(&[0xb0, 0xfe, 0xe6, 0x64]); // out 0x64, 0xfe (reset)
        code.extend_from_slice(&[0xeb, 0xfe]); // jmp -2

        let mut seg = vec![0u8; 0x1000];
        seg[..code.len()].copy_from_slice(&code);

        let mut img = vec![0u8; PAYLOAD_OFF + seg.len()];
        img[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        img[4] = 2;
        img[5] = 1;
        img[6] = 1;
        img[16..18].copy_from_slice(&2u16.to_le_bytes());
        img[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        img[20..24].copy_from_slice(&1u32.to_le_bytes());
        img[24..32].copy_from_slice(&SEG_BASE.to_le_bytes());
        img[32..40].copy_from_slice(&(EHDR as u64).to_le_bytes());
        img[52..54].copy_from_slice(&(EHDR as u16).to_le_bytes());
        img[54..56].copy_from_slice(&(PHDR as u16).to_le_bytes());
        img[56..58].copy_from_slice(&1u16.to_le_bytes());

        img[EHDR..EHDR + 4].copy_from_slice(&1u32.to_le_bytes());
        img[EHDR + 8..EHDR + 16].copy_from_slice(&(PAYLOAD_OFF as u64).to_le_bytes());
        img[EHDR + 16..EHDR + 24].copy_from_slice(&SEG_BASE.to_le_bytes());
        img[EHDR + 24..EHDR + 32].copy_from_slice(&SEG_BASE.to_le_bytes());
        img[EHDR + 32..EHDR + 40].copy_from_slice(&(seg.len() as u64).to_le_bytes());
        img[EHDR + 40..EHDR + 48].copy_from_slice(&(seg.len() as u64).to_le_bytes());
        img[PAYLOAD_OFF..PAYLOAD_OFF + seg.len()].copy_from_slice(&seg);
        img
    }

    fn read_rss_kib(page_size: u64) -> u64 {
        let Ok(raw) = fs::read_to_string("/proc/self/statm") else {
            return 0;
        };
        let Some(resident_pages) = raw
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u64>().ok())
        else {
            return 0;
        };
        resident_pages.saturating_mul(page_size) / 1024
    }

    fn detect_fs_type(dir: &Path) -> String {
        let Ok(canon) = fs::canonicalize(dir) else {
            return String::from("unknown");
        };
        let target = canon.to_string_lossy();
        let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
            return String::from("unknown");
        };
        let mut best_len = 0usize;
        let mut best_fs = String::from("unknown");
        for line in mountinfo.lines() {
            let Some((left, right)) = line.split_once(" - ") else {
                continue;
            };
            let Some(mount_point) = left.split_whitespace().nth(4) else {
                continue;
            };
            let Some(fs_type) = right.split_whitespace().next() else {
                continue;
            };
            let matches = if mount_point == "/" {
                target.starts_with('/')
            } else {
                target.as_ref() == mount_point
                    || target
                        .strip_prefix(mount_point)
                        .is_some_and(|rest| rest.starts_with('/'))
            };
            if matches && mount_point.len() >= best_len {
                best_len = mount_point.len();
                best_fs = fs_type.to_owned();
            }
        }
        best_fs
    }

    fn touch_ranges(params: Params) -> Vec<(u64, u64)> {
        let mut ranges = vec![
            (0x0000, PAGE_BYTES),     // GDT (0x0500)
            (0x8000, 4 * PAGE_BYTES), // initial stack + PML4/PDPT/PD
            (SEG_BASE, PAGE_BYTES),   // guest code + trigger byte
        ];
        let rw_bytes = (params.read_pages + params.write_pages) * PAGE_BYTES;
        if rw_bytes > 0 {
            ranges.push((FILL_BASE, rw_bytes));
        }
        ranges
    }

    fn run_one_trial(
        arm: Arm,
        params: Params,
        state: &[u8],
        img_path: &Path,
        touch: &[(u64, u64)],
        page_size: u64,
    ) -> Sample {
        let mut img_file = File::open(img_path).expect("open image file");
        let piece = [RamPiece {
            image_offset: 0,
            file: img_file.as_fd(),
            file_offset: 0,
            len: params.ram_bytes,
        }];
        let cfg = make_cfg(params.ram_bytes);

        let t0 = Instant::now();
        let prepared = match arm {
            Arm::Eager => X86_64Machine::restore(cfg, state, &mut img_file).expect("eager restore"),
            Arm::Mapped => {
                X86_64Machine::restore_mapped(cfg, state, &piece).expect("mapped restore")
            }
            Arm::MappedPopAll => {
                let p = X86_64Machine::restore_mapped(cfg, state, &piece).expect("mapped_pop_all");
                p.populate_ram(0, params.ram_bytes)
                    .expect("populate_ram all");
                p
            }
            Arm::MappedPopTouch => {
                let p =
                    X86_64Machine::restore_mapped(cfg, state, &piece).expect("mapped_pop_touch");
                for &(off, len) in touch {
                    p.populate_ram(off, len).expect("populate_ram touch");
                }
                p
            }
        };
        let restore_dur = t0.elapsed();

        let mut guard = StopOnDrop(prepared.start().expect("start restored machine"));
        assert!(
            guard.0.wait_serial(b"!", t0 + DEADLINE),
            "arm {} did not emit reply byte before deadline",
            arm.name()
        );
        let reply_dur = t0.elapsed();
        let rss_kib = read_rss_kib(page_size);
        let exit = guard
            .0
            .wait_exit(Instant::now() + DEADLINE)
            .unwrap_or_else(|| guard.0.stop());
        assert!(
            matches!(exit, MachineExit::Reset | MachineExit::Stopped),
            "unexpected guest exit on arm {}: {exit:?}",
            arm.name()
        );
        drop(guard);

        Sample {
            restore_us: restore_dur.as_secs_f64() * 1e6,
            reply_us: reply_dur.as_secs_f64() * 1e6,
            rss_kib,
        }
    }

    fn median_f64(values: &[f64]) -> f64 {
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        if !n.is_multiple_of(2) {
            sorted[n / 2]
        } else {
            0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
        }
    }

    fn min_max_f64(values: &[f64]) -> (f64, f64) {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for &v in values {
            lo = lo.min(v);
            hi = hi.max(v);
        }
        (lo, hi)
    }

    fn median_u64(values: &[u64]) -> u64 {
        let mut sorted = values.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        if !n.is_multiple_of(2) {
            sorted[n / 2]
        } else {
            sorted[n / 2 - 1].midpoint(sorted[n / 2])
        }
    }

    fn min_max_u64(values: &[u64]) -> (u64, u64) {
        let mut lo = u64::MAX;
        let mut hi = 0u64;
        for &v in values {
            lo = lo.min(v);
            hi = hi.max(v);
        }
        (lo, hi)
    }

    fn warm_page_cache(img_path: &Path, expected_len: u64) {
        let mut f = File::open(img_path).expect("open ram.img to warm");
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        loop {
            let n = f.read(&mut buf).expect("warm read");
            if n == 0 {
                break;
            }
            total += n as u64;
        }
        assert_eq!(total, expected_len);
    }

    fn output_tail(bytes: &[u8]) -> String {
        let start = bytes.len().saturating_sub(TAIL_MAX_BYTES);
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }

    fn wait_console_line_containing(
        machine: &mut X86_64Machine,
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
                    let rest = &line[start + prefix.len()..];
                    if let Some(end) = rest.find(suffix) {
                        return rest[..end].to_owned();
                    }
                }
            }
            if Instant::now() >= deadline {
                let hvc = output_tail(&snap);
                let ser = output_tail(&machine.serial_output().snapshot());
                let exit = machine.stop();
                panic!(
                    "timed out waiting for {context} (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
                );
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_console_after(
        machine: &X86_64Machine,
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

    fn write_console_with_tail(
        machine: &mut X86_64Machine,
        bytes: &[u8],
        deadline: Instant,
        context: &str,
    ) {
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
                        "timed out queuing console input for {context} after {sent}/{} bytes \
                         (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}",
                        bytes.len()
                    );
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn print_arm_row(name: &str, samples: &[Sample]) {
        let r_us: Vec<f64> = samples.iter().map(|s| s.restore_us).collect();
        let p_us: Vec<f64> = samples.iter().map(|s| s.reply_us).collect();
        let rss: Vec<u64> = samples.iter().map(|s| s.rss_kib).collect();
        let (r_min, r_max) = min_max_f64(&r_us);
        let (p_min, p_max) = min_max_f64(&p_us);
        let (rss_min, rss_max) = min_max_u64(&rss);
        println!(
            "arm={name:<16} | restore_us: median={:8.1} min={:8.1} max={:8.1} | \
             reply_us: median={:8.1} min={:8.1} max={:8.1} | \
             rss_kib: median={:7} min={:7} max={:7}",
            median_f64(&r_us),
            r_min,
            r_max,
            median_f64(&p_us),
            p_min,
            p_max,
            median_u64(&rss),
            rss_min,
            rss_max,
        );
    }

    fn run_hand_assembled(params: Params, page_size: u64) {
        let tmp = TempDir::new("bench");
        let fs_type = detect_fs_type(tmp.path());
        let img_path = tmp.path().join("ram.img");

        // Boot the hand-assembled guest once, let it fill `fill_bytes`, pause, and save state + RAM.
        let elf = build_bench_guest_elf(params);
        let mut orig = StopOnDrop(
            X86_64Machine::start(make_cfg(params.ram_bytes), &mut Cursor::new(&elf))
                .expect("start setup guest"),
        );
        assert!(
            orig.0.wait_serial(b"R", Instant::now() + DEADLINE),
            "setup guest did not emit ready marker"
        );
        orig.0.pause().expect("pause setup guest");
        let state = orig.0.save_state().expect("save_state");
        {
            let mut f = File::create(&img_path).expect("create ram.img");
            orig.0.save_ram(&mut f).expect("save_ram");
            f.flush().expect("flush ram.img");
        }
        assert_eq!(orig.0.stop(), MachineExit::Stopped);
        drop(orig);

        // Set the trigger byte in the saved image so restored guests run immediately on start().
        {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&img_path)
                .expect("open ram.img rw");
            f.seek(SeekFrom::Start(SEG_BASE + TRIGGER_OFF as u64))
                .expect("seek trigger");
            f.write_all(&[1u8]).expect("write trigger");
            f.flush().expect("flush trigger");
        }

        // Warm the page cache by reading the whole image once sequentially.
        warm_page_cache(&img_path, params.ram_bytes);

        let touch = touch_ranges(params);
        let mut samples: [Vec<Sample>; 4] =
            core::array::from_fn(|_| Vec::with_capacity(params.trials));

        for trial in 0..params.trials {
            // Swap arm order on alternating trials so no arm always runs first or last.
            let order: [usize; 4] = if trial.is_multiple_of(2) {
                [0, 1, 2, 3]
            } else {
                [3, 2, 1, 0]
            };
            for idx in order {
                let arm = Arm::ALL[idx];
                samples[idx].push(run_one_trial(
                    arm, params, &state, &img_path, &touch, page_size,
                ));
            }
        }

        println!(
            "restore_ram: trials={} ram_mib={} vcpus=1 fill_mib={} read_pages={} write_pages={} \
             fs_type={} page_cache=warm (eviction omitted: posix_fadvise unavailable under forbid(unsafe_code))",
            params.trials,
            params.ram_bytes / (1024 * 1024),
            params.fill_bytes / (1024 * 1024),
            params.read_pages,
            params.write_pages,
            fs_type
        );
        for (idx, arm) in Arm::ALL.iter().enumerate() {
            print_arm_row(arm.name(), &samples[idx]);
        }
    }

    struct LinuxTrialCtx<'a> {
        params: Params,
        state: &'a [u8],
        img_path: &'a Path,
        saved_disk_path: &'a Path,
        trial_disk_path: &'a Path,
        page_size: u64,
    }

    fn prepare_trial_disk(saved_disk_path: &Path, trial_disk_path: &Path) -> File {
        match fs::remove_file(trial_disk_path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => panic!("remove prior trial rootfs: {err}"),
        }
        fs::copy(saved_disk_path, trial_disk_path).expect("copy saved rootfs for trial");
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(trial_disk_path)
            .expect("open trial rootfs rw")
    }

    fn probe_linux_kernel_release(ctx: &LinuxTrialCtx<'_>) -> String {
        let disk_file = prepare_trial_disk(ctx.saved_disk_path, ctx.trial_disk_path);
        let cfg = make_linux_cfg(ctx.params, disk_file);
        let img_file = File::open(ctx.img_path).expect("open linux ram image for kernel probe");
        let piece = [RamPiece {
            image_offset: 0,
            file: img_file.as_fd(),
            file_offset: 0,
            len: ctx.params.ram_bytes,
        }];
        let prepared = X86_64Machine::restore_mapped(cfg, ctx.state, &piece)
            .expect("linux kernel probe restore");
        let mut guard = StopOnDrop(prepared.start().expect("start linux kernel probe"));
        let deadline = Instant::now() + DEADLINE;
        write_console_with_tail(
            &mut guard.0,
            b"echo \"KV\"\"ER:$(uname -r):END\"\n",
            deadline,
            "linux kernel release probe",
        );
        let release = wait_console_line_containing(
            &mut guard.0,
            "KVER:",
            ":END",
            deadline,
            "linux kernel release marker",
        );
        assert_eq!(guard.0.stop(), MachineExit::Stopped);
        drop(guard);
        let _ = fs::remove_file(ctx.trial_disk_path);
        release
    }

    fn run_one_linux_trial(
        arm: LinuxArm,
        trial: usize,
        seq: u64,
        ctx: &LinuxTrialCtx<'_>,
    ) -> Sample {
        // Give every trial a fresh private copy of the root disk as it was at the save.
        let disk_file = prepare_trial_disk(ctx.saved_disk_path, ctx.trial_disk_path);
        let cfg = make_linux_cfg(ctx.params, disk_file);

        let mut img_file = File::open(ctx.img_path).expect("open linux ram image");
        let piece = [RamPiece {
            image_offset: 0,
            file: img_file.as_fd(),
            file_offset: 0,
            len: ctx.params.ram_bytes,
        }];
        let cmd = format!("echo r-$((100000+{seq}))-ok\n");
        let expected = format!("r-{}-ok", 100_000 + seq);

        let t0 = Instant::now();
        let prepared =
            match arm {
                LinuxArm::Eager => X86_64Machine::restore(cfg, ctx.state, &mut img_file)
                    .expect("linux eager restore"),
                LinuxArm::Mapped => X86_64Machine::restore_mapped(cfg, ctx.state, &piece)
                    .expect("linux mapped restore"),
                LinuxArm::MappedPopAll => {
                    let p = X86_64Machine::restore_mapped(cfg, ctx.state, &piece)
                        .expect("linux mapped_pop_all restore");
                    p.populate_ram(0, ctx.params.ram_bytes)
                        .expect("linux populate_ram all");
                    p
                }
            };
        let restore_dur = t0.elapsed();

        let mut guard = StopOnDrop(prepared.start().expect("start restored linux machine"));
        let deadline = Instant::now() + DEADLINE;
        write_console_with_tail(
            &mut guard.0,
            cmd.as_bytes(),
            deadline,
            &format!("linux arm {} trial {trial}", arm.name()),
        );
        if !guard.0.wait_console(expected.as_bytes(), deadline) {
            let hvc = output_tail(&guard.0.console_output().snapshot());
            let ser = output_tail(&guard.0.serial_output().snapshot());
            let exit = guard.0.stop();
            panic!(
                "linux arm {} trial {trial} did not emit {expected:?} before deadline \
                 (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}",
                arm.name()
            );
        }
        let reply_dur = t0.elapsed();
        let rss_kib = read_rss_kib(ctx.page_size);
        let exit = guard.0.stop();
        assert_eq!(
            exit,
            MachineExit::Stopped,
            "unexpected guest exit on linux arm {} trial {trial}: {exit:?}",
            arm.name()
        );
        drop(guard);
        let _ = fs::remove_file(ctx.trial_disk_path);

        Sample {
            restore_us: restore_dur.as_secs_f64() * 1e6,
            reply_us: reply_dur.as_secs_f64() * 1e6,
            rss_kib,
        }
    }

    fn run_linux(params: Params, page_size: u64, vmlinux_path: &Path, rootfs_path: &Path) {
        let tmp = TempDir::new("linux");
        let fs_type = detect_fs_type(tmp.path());
        let saved_disk_path = tmp.path().join("saved-rootfs.ext4");
        let trial_disk_path = tmp.path().join("trial-rootfs.ext4");
        let img_path = tmp.path().join("linux-ram.img");

        fs::copy(rootfs_path, &saved_disk_path).expect("copy fixture rootfs.ext4 into temp dir");
        let setup_disk = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&saved_disk_path)
            .expect("open setup rootfs copy rw");
        let mut kernel = File::open(vmlinux_path).expect("open vmlinux");

        let boot_t0 = Instant::now();
        let mut orig = StopOnDrop(
            X86_64Machine::start(make_linux_cfg(params, setup_disk), &mut kernel)
                .expect("start linux setup guest"),
        );
        let ready_deadline = boot_t0 + LINUX_BOOT_DEADLINE;
        if !orig.0.wait_console(b"VIVID-FIXTURE-READY", ready_deadline) {
            let hvc = output_tail(&orig.0.console_output().snapshot());
            let ser = output_tail(&orig.0.serial_output().snapshot());
            let exit = orig.0.stop();
            panic!(
                "linux setup guest did not print VIVID-FIXTURE-READY within \
                 {LINUX_BOOT_DEADLINE:?} (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
            );
        }
        let prompt_deadline = Instant::now() + LINUX_BOOT_DEADLINE;
        if !wait_console_after(&orig.0, b"VIVID-FIXTURE-READY", b"# ", prompt_deadline) {
            let hvc = output_tail(&orig.0.console_output().snapshot());
            let ser = output_tail(&orig.0.serial_output().snapshot());
            let exit = orig.0.stop();
            panic!(
                "linux setup guest shell prompt did not appear after VIVID-FIXTURE-READY \
                 (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
            );
        }

        orig.0.pause().expect("pause linux setup guest");
        let state = orig.0.save_state().expect("save_state linux");
        {
            let mut f = File::create(&img_path).expect("create linux-ram.img");
            orig.0.save_ram(&mut f).expect("save_ram linux");
            f.flush().expect("flush linux-ram.img");
            assert_eq!(
                f.metadata().expect("linux-ram.img metadata").len(),
                params.ram_bytes,
                "saved linux RAM image size mismatch"
            );
        }
        assert_eq!(orig.0.stop(), MachineExit::Stopped);
        drop(orig);

        warm_page_cache(&img_path, params.ram_bytes);

        let ctx = LinuxTrialCtx {
            params,
            state: &state,
            img_path: &img_path,
            saved_disk_path: &saved_disk_path,
            trial_disk_path: &trial_disk_path,
            page_size,
        };
        let kernel_ver = probe_linux_kernel_release(&ctx);
        let mut samples: [Vec<Sample>; 3] =
            core::array::from_fn(|_| Vec::with_capacity(params.trials));
        let mut seq: u64 = 0;

        for trial in 0..params.trials {
            let order: [usize; 3] = if trial.is_multiple_of(2) {
                [0, 1, 2]
            } else {
                [2, 1, 0]
            };
            for idx in order {
                seq += 1;
                let arm = LinuxArm::ALL[idx];
                samples[idx].push(run_one_linux_trial(arm, trial, seq, &ctx));
            }
        }

        println!(
            "restore_ram: guest=linux kernel={} trials={} ram_mib={} vcpus={} fs_type={} \
             page_cache=warm (no mapped_pop_touch: pages touched by a Linux guest are not known to the benchmark)",
            kernel_ver,
            params.trials,
            params.ram_bytes / (1024 * 1024),
            params.vcpus,
            fs_type
        );
        for (idx, arm) in LinuxArm::ALL.iter().enumerate() {
            print_arm_row(arm.name(), &samples[idx]);
        }
    }

    pub fn run() {
        match Kvm::open() {
            Ok(_) => {}
            Err(PlatformError::Unsupported) => {
                println!("restore_ram: /dev/kvm is not available");
                return;
            }
            Err(err) => panic!("Kvm::open failed: {err:?}"),
        }

        let params = parse_params();
        let page_size = dirty_page_bytes();
        run_hand_assembled(params, page_size);

        match locate_fixture() {
            FixtureState::Found { vmlinux, rootfs } => {
                run_linux(params, page_size, &vmlinux, &rootfs);
            }
            FixtureState::Skipped(reason) => {
                println!("restore_ram: linux rows skipped ({reason})");
            }
        }
    }
}
