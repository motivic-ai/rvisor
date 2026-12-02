//! Benchmark comparing eager reader restore against private file-mapped restore
//! (with and without `MADV_POPULATE_READ` prefaulting) on x86-64 Linux KVM.
//!
//! Run in an optimised build with:
//! `cargo bench -p rvisor-vivid --bench restore_ram`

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
    use std::io::{Cursor, Read, Seek, SeekFrom, Write};
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::{Kvm, dirty_page_bytes};
    use rvisor_vivid::console;
    use rvisor_vivid::loader::EM_X86_64;
    use rvisor_vivid::ram_image::RamPiece;
    use rvisor_vivid::x86_64::layout::{MIN_RAM_BYTES, RAM_ALIGN};
    use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};

    const DEFAULT_TRIALS: usize = 30;
    const DEFAULT_RAM_MIB: u64 = 256;
    const DEFAULT_READ_PAGES: u64 = 32;
    const DEFAULT_WRITE_PAGES: u64 = 32;
    const PAGE_BYTES: u64 = 4096;
    const IDENTITY_LIMIT: u64 = 1024 * 1024 * 1024;
    const SEG_BASE: u64 = 0x10_0000;
    const TRIGGER_OFF: usize = 0x0f00;
    const FILL_BASE: u64 = 0x20_0000;
    const DEADLINE: Duration = Duration::from_secs(15);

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
                "--fill-mib" => fill_mib = Some(parse_u64(&val, "--fill-mib")),
                "--read-pages" => read_pages = parse_u64(&val, "--read-pages"),
                "--write-pages" => write_pages = parse_u64(&val, "--write-pages"),
                other => panic!(
                    "unrecognized argument: {other} (supported: --trials, --ram-mib, --fill-mib, --read-pages, --write-pages)"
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
            fill_bytes,
            read_pages,
            write_pages,
        }
    }

    fn make_cfg(ram_bytes: u64) -> MachineConfig {
        MachineConfig {
            ram_bytes,
            vcpus: 1,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 4096,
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
        {
            let mut f = File::open(&img_path).expect("open ram.img to warm");
            let mut buf = vec![0u8; 256 * 1024];
            let mut total = 0u64;
            loop {
                let n = f.read(&mut buf).expect("warm read");
                if n == 0 {
                    break;
                }
                total += n as u64;
            }
            assert_eq!(total, params.ram_bytes);
        }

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
            let r_us: Vec<f64> = samples[idx].iter().map(|s| s.restore_us).collect();
            let p_us: Vec<f64> = samples[idx].iter().map(|s| s.reply_us).collect();
            let rss: Vec<u64> = samples[idx].iter().map(|s| s.rss_kib).collect();
            let (r_min, r_max) = min_max_f64(&r_us);
            let (p_min, p_max) = min_max_f64(&p_us);
            let (rss_min, rss_max) = min_max_u64(&rss);
            println!(
                "arm={:<16} | restore_us: median={:8.1} min={:8.1} max={:8.1} | \
                 reply_us: median={:8.1} min={:8.1} max={:8.1} | \
                 rss_kib: median={:7} min={:7} max={:7}",
                arm.name(),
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
    }
}
