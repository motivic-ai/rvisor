//! `SeccompTrapPlatform` live stub descriptor handover benchmark (Linux aarch64 & x86-64).
//!
//! Measures three aspects of M8/M10 live stub handover on Linux:
//!
//! 1. **Part 1 — Transferable lifeline spawn/teardown cost:** strictly interleaved A/B
//!    of `new_address_space` + `destroy_address_space` with `lifeline_ns = 0`
//!    (`PR_SET_PDEATHSIG(SIGKILL)`) vs `lifeline_ns = 100 ms` (MM thread periodic futex
//!    timeout + `recvfrom(MSG_PEEK | MSG_DONTWAIT)` on `STUB_SOCK_FD`, zero extra threads).
//! 2. **Part 2 — Transferable lifeline idle CPU & wakeup overhead at scale:** holds `S`
//!    idle spaces alive for `T` ms under `lifeline_ns = 0`, `50 ms`, `100 ms`, `250 ms`
//!    and measures total stub CPU time from `/proc/<pid>/task/*/schedstat` (nanosecond
//!    precision, with `/proc/<pid>/stat` fallback), voluntary context switches from
//!    `/proc/<pid>/task/*/status`, and median stub PSS from `/proc/<pid>/smaps_rollup`.
//! 3. **Part 3 — Live stub handover cutover & rollback latency:** bounces a live space
//!    between two `SeccompTrapPlatform` instances over `UnixStream::pair` (`SCM_RIGHTS`)
//!    with 1 and 4 active vCPU slots, reporting per-stage latencies (`export`, `scm_rights`,
//!    `import`, `commit`, `activate_and_run`, `total_stw`) plus `abort_rollback`.
//!
//! Environment overrides:
//! - `LIVE_HANDOVER_SPAWN_ITERS` (default 50)
//! - `LIVE_HANDOVER_IDLE_SPACES` (default 32)
//! - `LIVE_HANDOVER_IDLE_MS` (default 2000)
//! - `LIVE_HANDOVER_ITERS` (default 50)

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
)))]
fn main() {
    eprintln!("live_handover benchmark requires Linux aarch64 or x86_64");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
fn main() {
    bench::run();
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod bench {
    use core::ffi::{c_int, c_void};
    use std::env;
    use std::fs;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, RegionId, SpaceId,
        VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{
        BackingRegistry, LIVE_STUB_FD_COUNT, LinuxHost, LiveStubExportV1, SeccompTrapConfig,
        SeccompTrapPlatform,
    };

    const PAGE: u64 = 4096;
    const CODE_VA: u64 = 0x0040_0000;
    const DATA_VA: u64 = 0x0050_0000;
    const RW: Prot = Prot::READ.union(Prot::WRITE);
    const RX: Prot = Prot::READ.union(Prot::EXEC);

    const SOL_SOCKET: c_int = 1;
    const SCM_RIGHTS: c_int = 1;
    const MSG_NOSIGNAL: usize = 0x4000;
    const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;
    const MSG_CTRUNC: c_int = 0x8;
    const MAX_SCM_FDS: usize = 16;

    #[cfg(target_arch = "aarch64")]
    mod arch {
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::Arm64;
        use rvisor_kernel_platform::{guest_pac_keys_disabled, host_cpu_features};

        pub type Regs = <Arm64 as Arch>::Regs;

        pub const SYS_SENDMSG: usize = 211;
        pub const SYS_RECVMSG: usize = 212;

        // Infinite SYS_getpid loop:
        //   0: mov x8, #172     (0xD280_1588)
        //   4: svc #0           (0xD400_0001)
        //   8: b -8             (0x17FF_FFFE -> branches back to PC+0)
        const GETPID_LOOP: [u32; 3] = [0xD280_1588, 0xD400_0001, 0x17FF_FFFE];

        pub fn raw_syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
            let ret: isize;
            // SAFETY: Raw Linux aarch64 syscall with validated arguments.
            unsafe {
                core::arch::asm!(
                    "svc #0",
                    inlateout("x8") nr => _,
                    inlateout("x0") a0 as isize => ret,
                    in("x1") a1,
                    in("x2") a2,
                    options(nostack),
                );
            }
            ret
        }

        pub fn write_code_loop(base: usize) {
            // SAFETY: `base` points to a mapped writable page from `alloc_backing`.
            unsafe {
                let dst = base as *mut u32;
                for (i, &insn) in GETPID_LOOP.iter().enumerate() {
                    dst.add(i).write(insn);
                }
            }
        }

        pub fn initial_regs(pc: u64, sp: u64) -> Regs {
            Arm64::init_user_regs(pc, sp)
        }

        pub fn assert_getpid_exit(regs: &Regs) {
            assert_eq!(regs.pt.x[8], 172, "expected SYS_getpid (172)");
        }

        pub fn print_banner() {
            let feat = host_cpu_features();
            println!(
                "live_handover (arm64 SeccompTrapPlatform) | pac_disabled={} | dczid={:#x} | ctr={:#x}",
                guest_pac_keys_disabled(),
                feat.dczid_el0,
                feat.ctr_el0
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    mod arch {
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::X86_64;
        use rvisor_kernel_platform::{LIVE_STUB_FD_COUNT, x86_64_host_info};

        pub type Regs = <X86_64 as Arch>::Regs;

        pub const SYS_SENDMSG: usize = 46;
        pub const SYS_RECVMSG: usize = 47;

        // Infinite SYS_getpid loop (7-byte patchable `mov eax, 39; syscall` site):
        //   0: mov eax, 39      (b8 27 00 00 00)
        //   5: syscall          (0f 05)
        //   7: jmp -9           (eb f7 -> branches back to offset 0)
        const GETPID_LOOP: [u8; 9] = [
            0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39 (SYS_getpid)
            0x0f, 0x05, // syscall
            0xeb, 0xf7, // jmp -9
        ];

        pub fn raw_syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> isize {
            let ret: isize;
            // SAFETY: Raw Linux x86-64 syscall with validated arguments.
            unsafe {
                core::arch::asm!(
                    "syscall",
                    inlateout("rax") nr as isize => ret,
                    in("rdi") a0,
                    in("rsi") a1,
                    in("rdx") a2,
                    lateout("rcx") _,
                    lateout("r11") _,
                    options(nostack),
                );
            }
            ret
        }

        pub fn write_code_loop(base: usize) {
            // SAFETY: `base` points to a mapped writable page from `alloc_backing`.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    GETPID_LOOP.as_ptr(),
                    base as *mut u8,
                    GETPID_LOOP.len(),
                );
            }
        }

        pub fn initial_regs(pc: u64, sp: u64) -> Regs {
            X86_64::init_user_regs(pc, sp)
        }

        pub fn assert_getpid_exit(regs: &Regs) {
            assert_eq!(regs.orig_rax, 39, "expected SYS_getpid (39)");
        }

        pub fn print_banner() {
            let info = x86_64_host_info();
            println!(
                "live_handover (x86_64 SeccompTrapPlatform) | fsgsbase={} | xcr0={:#x} | fd_count={}",
                info.has_fsgsbase, info.xcr0_mask, LIVE_STUB_FD_COUNT
            );
        }
    }

    #[repr(C)]
    struct IoVec {
        iov_base: *mut c_void,
        iov_len: usize,
    }

    #[repr(C)]
    struct MsgHdr {
        msg_name: *mut c_void,
        msg_namelen: u32,
        _pad0: u32,
        msg_iov: *mut IoVec,
        msg_iovlen: usize,
        msg_control: *mut c_void,
        msg_controllen: usize,
        msg_flags: c_int,
        _pad1: c_int,
    }

    #[repr(C, align(8))]
    struct CmsgHeader {
        cmsg_len: usize,
        cmsg_level: c_int,
        cmsg_type: c_int,
    }

    fn cmsg_align(len: usize) -> usize {
        (len + 7) & !7
    }

    fn send_msg_with_fds(sock: &UnixStream, payload: &[u8], fds: &[RawFd]) {
        assert!(!payload.is_empty() && fds.len() <= MAX_SCM_FDS);
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        framed.extend_from_slice(payload);

        let hdr_len = core::mem::size_of::<CmsgHeader>();
        let cmsg_len = hdr_len + core::mem::size_of_val(fds);
        let cmsg_space = cmsg_align(cmsg_len);
        let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(8)];

        let mut iov = IoVec {
            iov_base: framed.as_mut_ptr().cast::<c_void>(),
            iov_len: framed.len(),
        };
        let ptr = cmsg_buf.as_mut_ptr().cast::<u8>();
        // SAFETY: `cmsg_buf` is 8-byte aligned and sized for `CmsgHeader + fds`.
        unsafe {
            ptr.cast::<CmsgHeader>().write(CmsgHeader {
                cmsg_len,
                cmsg_level: SOL_SOCKET,
                cmsg_type: SCM_RIGHTS,
            });
            let fds_dst = ptr.add(hdr_len).cast::<c_int>();
            for (i, &fd) in fds.iter().enumerate() {
                fds_dst.add(i).write(fd);
            }
        }
        let msg = MsgHdr {
            msg_name: core::ptr::null_mut(),
            msg_namelen: 0,
            _pad0: 0,
            msg_iov: &raw mut iov,
            msg_iovlen: 1,
            msg_control: ptr.cast::<c_void>(),
            msg_controllen: cmsg_space,
            msg_flags: 0,
            _pad1: 0,
        };
        loop {
            let rc = arch::raw_syscall3(
                arch::SYS_SENDMSG,
                sock.as_raw_fd() as isize as usize,
                (&raw const msg) as usize,
                MSG_NOSIGNAL,
            );
            if rc == -(Errno::EINTR.raw() as isize) {
                continue;
            }
            assert_eq!(rc, framed.len() as isize, "sendmsg failed: rc={rc}");
            return;
        }
    }

    fn recv_msg_with_fds(sock: &UnixStream, expected_fds: usize) -> (Vec<u8>, Vec<OwnedFd>) {
        assert!(expected_fds <= MAX_SCM_FDS);
        let mut buf = vec![0u8; 64 * 1024];
        let hdr_len = core::mem::size_of::<CmsgHeader>();
        let cmsg_space = cmsg_align(hdr_len + MAX_SCM_FDS * core::mem::size_of::<c_int>());
        let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(8)];

        let mut iov = IoVec {
            iov_base: buf.as_mut_ptr().cast::<c_void>(),
            iov_len: buf.len(),
        };
        let mut msg = MsgHdr {
            msg_name: core::ptr::null_mut(),
            msg_namelen: 0,
            _pad0: 0,
            msg_iov: &raw mut iov,
            msg_iovlen: 1,
            msg_control: cmsg_buf.as_mut_ptr().cast::<c_void>(),
            msg_controllen: cmsg_space,
            msg_flags: 0,
            _pad1: 0,
        };

        let n = loop {
            let rc = arch::raw_syscall3(
                arch::SYS_RECVMSG,
                sock.as_raw_fd() as isize as usize,
                (&raw mut msg) as usize,
                MSG_CMSG_CLOEXEC,
            );
            if rc == -(Errno::EINTR.raw() as isize) {
                continue;
            }
            assert!(rc >= 4, "recvmsg failed: rc={rc}");
            break rc as usize;
        };

        let payload_len = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
        assert_eq!(n, 4 + payload_len, "payload length mismatch");
        assert_eq!(msg.msg_flags & MSG_CTRUNC, 0, "MSG_CTRUNC set");

        let mut received_fds = Vec::with_capacity(expected_fds);
        if msg.msg_controllen >= hdr_len {
            let ptr = cmsg_buf.as_ptr().cast::<u8>();
            // SAFETY: Kernel populated `cmsg_buf` up to `msg.msg_controllen`.
            let hdr = unsafe { ptr.cast::<CmsgHeader>().read() };
            if hdr.cmsg_level == SOL_SOCKET
                && hdr.cmsg_type == SCM_RIGHTS
                && hdr.cmsg_len >= hdr_len
            {
                let count = (hdr.cmsg_len - hdr_len) / core::mem::size_of::<c_int>();
                let fds_src = unsafe { ptr.add(hdr_len).cast::<c_int>() };
                for i in 0..count {
                    let raw = unsafe { fds_src.add(i).read() };
                    // SAFETY: Newly installed CLOEXEC descriptor from `SCM_RIGHTS`.
                    received_fds.push(unsafe { OwnedFd::from_raw_fd(raw) });
                }
            }
        }
        assert_eq!(received_fds.len(), expected_fds, "fd count mismatch");
        (buf[4..4 + payload_len].to_vec(), received_fds)
    }

    fn env_usize(key: &str, default: usize) -> usize {
        env::var(key)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&v| v > 0)
            .unwrap_or(default)
    }

    #[derive(Clone, Copy)]
    struct Stats {
        p50: f64,
        p95: f64,
        min: f64,
        max: f64,
    }

    fn stats_us(mut ns: Vec<u64>) -> Stats {
        ns.sort_unstable();
        let n = ns.len();
        assert!(n > 0);
        let pct = |num: usize, den: usize| -> f64 {
            let idx = (n.saturating_sub(1) * num) / den;
            ns[idx] as f64 / 1_000.0
        };
        Stats {
            p50: pct(50, 100),
            p95: pct(95, 100),
            min: ns[0] as f64 / 1_000.0,
            max: ns[n - 1] as f64 / 1_000.0,
        }
    }

    fn print_row(label: &str, s: Stats) {
        println!(
            "  {label:<32} p50={:7.1} us  p95={:7.1} us  min={:7.1}  max={:7.1}",
            s.p50, s.p95, s.min, s.max
        );
    }

    fn map_page(plat: &SeccompTrapPlatform, space: SpaceId, va: u64, region: RegionId, prot: Prot) {
        let range = GuestRange::new(va, PAGE);
        let run = ExtentRun {
            region,
            offset: 0,
            len: PAGE,
        };
        plat.map(space, range, MapSource::Extents(run), prot)
            .expect("Platform::map");
    }

    /// Snapshot of a stub process's CPU execution time and context switches across all threads.
    #[derive(Clone, Copy, Default)]
    struct ProcSample {
        /// Sum of `schedstat` field 0 (nanoseconds on CPU) across all tasks, if available.
        schedstat_ns: Option<u64>,
        /// Sum of `utime + stime` ticks from `/proc/<pid>/stat` (10 ms granularity fallback).
        stat_ticks: u64,
        /// Sum of `voluntary_ctxt_switches` across all `/proc/<pid>/task/*/status`.
        voluntary_ctxt: u64,
        /// Sum of `nonvoluntary_ctxt_switches` across all `/proc/<pid>/task/*/status`.
        nonvoluntary_ctxt: u64,
    }

    fn read_clk_tck() -> u64 {
        if let Ok(bytes) = fs::read("/proc/self/auxv") {
            for chunk in bytes.as_chunks::<16>().0 {
                let key = u64::from_ne_bytes(chunk[0..8].try_into().unwrap());
                let val = u64::from_ne_bytes(chunk[8..16].try_into().unwrap());
                if key == 17 && val > 0 {
                    return val;
                }
            }
        }
        100
    }

    fn sample_proc(pid: i32) -> ProcSample {
        let mut out = ProcSample::default();
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(rparen) = stat.rfind(')')
        {
            let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
            if fields.len() >= 13 {
                let utime: u64 = fields[11].parse().unwrap_or(0);
                let stime: u64 = fields[12].parse().unwrap_or(0);
                out.stat_ticks = utime.saturating_add(stime);
            }
        }

        let task_dir = format!("/proc/{pid}/task");
        let mut sched_sum: u64 = 0;
        let mut sched_any = false;
        if let Ok(entries) = fs::read_dir(&task_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Ok(ss) = fs::read_to_string(path.join("schedstat"))
                    && let Some(first) = ss.split_whitespace().next()
                    && let Ok(ns) = first.parse::<u64>()
                {
                    sched_sum = sched_sum.saturating_add(ns);
                    sched_any = true;
                }
                if let Ok(status) = fs::read_to_string(path.join("status")) {
                    for line in status.lines() {
                        if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:")
                            && let Ok(v) = rest.trim().parse::<u64>()
                        {
                            out.voluntary_ctxt = out.voluntary_ctxt.saturating_add(v);
                        } else if let Some(rest) = line.strip_prefix("nonvoluntary_ctxt_switches:")
                            && let Ok(v) = rest.trim().parse::<u64>()
                        {
                            out.nonvoluntary_ctxt = out.nonvoluntary_ctxt.saturating_add(v);
                        }
                    }
                }
            }
        }
        if sched_any {
            out.schedstat_ns = Some(sched_sum);
        }
        out
    }

    fn read_pss_kib(pid: i32) -> Option<u64> {
        if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("Pss:")
                    && let Some(tok) = rest.split_whitespace().next()
                    && let Ok(v) = tok.parse::<u64>()
                {
                    return Some(v);
                }
            }
        }
        if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/status")) {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:")
                    && let Some(tok) = rest.split_whitespace().next()
                    && let Ok(v) = tok.parse::<u64>()
                {
                    return Some(v);
                }
            }
        }
        None
    }

    fn bench_part1_spawn(iters: usize) {
        println!("\n=== Part 1: Transferable lifeline spawn/teardown (interleaved, N={iters}) ===");
        let reg_off = Arc::new(BackingRegistry::new());
        let plat_off = SeccompTrapPlatform::with_registry_and_config(
            reg_off,
            SeccompTrapConfig::default().with_handover_lifeline_ns(0),
        )
        .expect("plat_off");

        let reg_on = Arc::new(BackingRegistry::new());
        let plat_on = SeccompTrapPlatform::with_registry_and_config(
            reg_on,
            SeccompTrapConfig::default().with_handover_lifeline_ns(100_000_000),
        )
        .expect("plat_on");

        // Warmup.
        for _ in 0..5 {
            let s0 = plat_off.new_address_space().expect("warmup off");
            plat_off.destroy_address_space(s0).expect("destroy off");
            let s1 = plat_on.new_address_space().expect("warmup on");
            plat_on.destroy_address_space(s1).expect("destroy on");
        }

        let mut spawn_off = Vec::with_capacity(iters);
        let mut spawn_on = Vec::with_capacity(iters);
        let mut cycle_off = Vec::with_capacity(iters);
        let mut cycle_on = Vec::with_capacity(iters);

        for i in 0..iters {
            let run_one =
                |plat: &SeccompTrapPlatform, spawn_out: &mut Vec<u64>, cycle_out: &mut Vec<u64>| {
                    let t0 = Instant::now();
                    let s = plat.new_address_space().expect("new_address_space");
                    let t1 = Instant::now();
                    plat.destroy_address_space(s)
                        .expect("destroy_address_space");
                    let t2 = Instant::now();
                    spawn_out.push((t1 - t0).as_nanos() as u64);
                    cycle_out.push((t2 - t0).as_nanos() as u64);
                };
            if i % 2 == 0 {
                run_one(&plat_off, &mut spawn_off, &mut cycle_off);
                run_one(&plat_on, &mut spawn_on, &mut cycle_on);
            } else {
                run_one(&plat_on, &mut spawn_on, &mut cycle_on);
                run_one(&plat_off, &mut spawn_off, &mut cycle_off);
            }
        }

        print_row("new_address_space (lifeline=0)", stats_us(spawn_off));
        print_row("new_address_space (lifeline=100ms)", stats_us(spawn_on));
        print_row("spawn+destroy (lifeline=0)", stats_us(cycle_off));
        print_row("spawn+destroy (lifeline=100ms)", stats_us(cycle_on));
    }

    fn bench_part2_idle_cpu(spaces_count: usize, idle_ms: usize) {
        println!(
            "\n=== Part 2: Idle CPU & wakeups ({spaces_count} simultaneous idle spaces, window={idle_ms} ms) ==="
        );
        let clk_tck = read_clk_tck();
        let configs: [(&str, u64); 5] = [
            ("lifeline=0 (PDEATHSIG)", 0),
            ("lifeline=50ms", 50_000_000),
            ("lifeline=100ms", 100_000_000),
            ("lifeline=250ms", 250_000_000),
            ("lifeline=1000ms", 1_000_000_000),
        ];

        for (label, lifeline_ns) in configs {
            let reg = Arc::new(BackingRegistry::new());
            let plat = SeccompTrapPlatform::with_registry_and_config(
                reg,
                SeccompTrapConfig::default().with_handover_lifeline_ns(lifeline_ns),
            )
            .expect("create platform");

            let mut spaces = Vec::with_capacity(spaces_count);
            let mut pids = Vec::with_capacity(spaces_count);
            for _ in 0..spaces_count {
                let s = plat.new_address_space().expect("new_address_space");
                let pid = plat.stub_pid(s).expect("stub_pid");
                spaces.push(s);
                pids.push(pid);
            }

            // Let spawn/bootstrap settle so we only measure idle steady state.
            thread::sleep(Duration::from_millis(100));

            let before: Vec<ProcSample> = pids.iter().map(|&p| sample_proc(p)).collect();
            let t0 = Instant::now();
            thread::sleep(Duration::from_millis(idle_ms as u64));
            let elapsed_s = t0.elapsed().as_secs_f64();
            let after: Vec<ProcSample> = pids.iter().map(|&p| sample_proc(p)).collect();

            let mut pss_samples: Vec<u64> = pids.iter().filter_map(|&p| read_pss_kib(p)).collect();
            pss_samples.sort_unstable();
            let med_pss = pss_samples.get(pss_samples.len() / 2).copied().unwrap_or(0);

            let mut total_sched_ns: u64 = 0;
            let mut has_sched = true;
            let mut total_ticks: u64 = 0;
            let mut total_vol_ctxt: u64 = 0;
            let mut total_nonvol_ctxt: u64 = 0;
            for (b, a) in before.iter().zip(after.iter()) {
                match (b.schedstat_ns, a.schedstat_ns) {
                    (Some(bn), Some(an)) => {
                        total_sched_ns = total_sched_ns.saturating_add(an.saturating_sub(bn));
                    }
                    _ => has_sched = false,
                }
                total_ticks = total_ticks.saturating_add(a.stat_ticks.saturating_sub(b.stat_ticks));
                total_vol_ctxt = total_vol_ctxt
                    .saturating_add(a.voluntary_ctxt.saturating_sub(b.voluntary_ctxt));
                total_nonvol_ctxt = total_nonvol_ctxt
                    .saturating_add(a.nonvoluntary_ctxt.saturating_sub(b.nonvoluntary_ctxt));
            }

            let cpu_ms = if has_sched {
                total_sched_ns as f64 / 1_000_000.0
            } else {
                (total_ticks as f64 / clk_tck as f64) * 1_000.0
            };
            let cpu_src = if has_sched { "schedstat" } else { "stat_ticks" };
            let pct_core_per_100 =
                (cpu_ms / (elapsed_s * 1_000.0)) * (100.0 / spaces_count as f64) * 100.0;
            let wakeups_per_space_sec = total_vol_ctxt as f64 / (spaces_count as f64 * elapsed_s);

            println!(
                "  {label:<24} cpu={cpu_ms:6.3} ms ({cpu_src})  per100={pct_core_per_100:5.3}% core  vol_ctxt={total_vol_ctxt:5} ({wakeups_per_space_sec:5.1}/sp/s)  nonvol={total_nonvol_ctxt:3}  med_pss={med_pss} KiB"
            );

            for s in spaces {
                plat.destroy_address_space(s)
                    .expect("destroy_address_space");
            }
        }
    }

    fn bench_part3_handover(iters: usize, num_vcpus: usize) {
        println!(
            "\n=== Part 3: Live stub handover cutover ({num_vcpus} vCPU slot(s), N={iters}) ==="
        );
        let reg = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&reg));
        let cfg = SeccompTrapConfig::default().with_handover_lifeline_ns(100_000_000);
        let plat_a =
            SeccompTrapPlatform::with_registry_and_config(Arc::clone(&reg), cfg).expect("plat_a");
        let plat_b =
            SeccompTrapPlatform::with_registry_and_config(Arc::clone(&reg), cfg).expect("plat_b");

        let code_region = host.alloc_backing(PAGE as usize).expect("code_region");
        let data_region = host.alloc_backing(PAGE as usize).expect("data_region");
        arch::write_code_loop(code_region.base);

        let mut cur_space = plat_a.new_address_space().expect("new_address_space");
        map_page(&plat_a, cur_space, CODE_VA, code_region.id, RX);
        map_page(&plat_a, cur_space, DATA_VA, data_region.id, RW);

        let mut vcpus_a = Vec::with_capacity(num_vcpus);
        let mut vcpus_b = Vec::with_capacity(num_vcpus);
        let mut regs_vec = Vec::with_capacity(num_vcpus);
        for i in 0..num_vcpus {
            let va = plat_a
                .new_vcpu(&VcpuConfig {
                    id: VcpuId((i + 1) as u32),
                    cpu_features: Default::default(),
                })
                .expect("new_vcpu a");
            let vb = plat_b
                .new_vcpu(&VcpuConfig {
                    id: VcpuId((i + 1) as u32),
                    cpu_features: Default::default(),
                })
                .expect("new_vcpu b");
            let mut r = arch::initial_regs(CODE_VA, DATA_VA + PAGE);
            assert_eq!(plat_a.run(va, cur_space, &mut r), Ok(Exit::Syscall));
            arch::assert_getpid_exit(&r);
            vcpus_a.push(va);
            vcpus_b.push(vb);
            regs_vec.push(r);
        }

        let (sock_a, sock_b) = UnixStream::pair().expect("UnixStream::pair");
        let mut export_ns = Vec::with_capacity(iters);
        let mut scm_ns = Vec::with_capacity(iters);
        let mut import_ns = Vec::with_capacity(iters);
        let mut commit_ns = Vec::with_capacity(iters);
        let mut activate_run_ns = Vec::with_capacity(iters);
        let mut total_ns = Vec::with_capacity(iters);

        let warmup = 5usize;
        let mut on_a = true;
        for iter in 0..(warmup + iters) {
            let (src, dst, tx, rx, dst_vcpus) = if on_a {
                (&plat_a, &plat_b, &sock_a, &sock_b, &vcpus_b)
            } else {
                (&plat_b, &plat_a, &sock_b, &sock_a, &vcpus_a)
            };

            let t0 = Instant::now();
            let (export, export_fds) = src.export_space_live(cur_space).expect("export_space_live");
            let t1 = Instant::now();

            let bytes = export.to_bytes();
            let raw_fds: Vec<RawFd> = export_fds.iter().map(AsRawFd::as_raw_fd).collect();
            send_msg_with_fds(tx, &bytes, &raw_fds);
            drop(export_fds);
            let (recv_bytes, recv_fds) = recv_msg_with_fds(rx, LIVE_STUB_FD_COUNT);
            let decoded = LiveStubExportV1::from_bytes(&recv_bytes).expect("from_bytes");
            let t2 = Instant::now();

            let staged = dst
                .import_space_live(&decoded, recv_fds)
                .expect("import_space_live");
            let t3 = Instant::now();

            src.commit_space_handoff(cur_space)
                .expect("commit_space_handoff");
            let t4 = Instant::now();

            let next_space = staged.activate(dst).expect("activate");
            // Run vCPU 0 to verify live resumption on destination.
            assert_eq!(
                dst.run(dst_vcpus[0], next_space, &mut regs_vec[0]),
                Ok(Exit::Syscall)
            );
            let t5 = Instant::now();
            arch::assert_getpid_exit(&regs_vec[0]);

            if iter >= warmup {
                export_ns.push((t1 - t0).as_nanos() as u64);
                scm_ns.push((t2 - t1).as_nanos() as u64);
                import_ns.push((t3 - t2).as_nanos() as u64);
                commit_ns.push((t4 - t3).as_nanos() as u64);
                activate_run_ns.push((t5 - t4).as_nanos() as u64);
                total_ns.push((t5 - t0).as_nanos() as u64);
            }

            cur_space = next_space;
            on_a = !on_a;
        }

        print_row("1. export_space_live", stats_us(export_ns));
        print_row("2. encode + SCM_RIGHTS + decode", stats_us(scm_ns));
        print_row("3. import_space_live (passive)", stats_us(import_ns));
        print_row("4. commit_space_handoff", stats_us(commit_ns));
        print_row("5. activate + first SYS_getpid", stats_us(activate_run_ns));
        print_row("TOTAL live handover cutover", stats_us(total_ns));

        // Measure pre-commit abort/rollback on the active platform (only for 1-vCPU run).
        if num_vcpus == 1 {
            let (src, dst, tx, rx, src_vcpu) = if on_a {
                (&plat_a, &plat_b, &sock_a, &sock_b, vcpus_a[0])
            } else {
                (&plat_b, &plat_a, &sock_b, &sock_a, vcpus_b[0])
            };
            let mut abort_ns = Vec::with_capacity(iters);
            for iter in 0..(warmup + iters) {
                let t0 = Instant::now();
                let (export, export_fds) =
                    src.export_space_live(cur_space).expect("export for abort");
                let bytes = export.to_bytes();
                let raw_fds: Vec<RawFd> = export_fds.iter().map(AsRawFd::as_raw_fd).collect();
                send_msg_with_fds(tx, &bytes, &raw_fds);
                drop(export_fds);
                let (recv_bytes, recv_fds) = recv_msg_with_fds(rx, LIVE_STUB_FD_COUNT);
                let decoded = LiveStubExportV1::from_bytes(&recv_bytes).expect("from_bytes");
                let staged = dst
                    .import_space_live(&decoded, recv_fds)
                    .expect("import for abort");
                drop(staged);
                src.abort_space_handoff(cur_space)
                    .expect("abort_space_handoff");
                assert_eq!(
                    src.run(src_vcpu, cur_space, &mut regs_vec[0]),
                    Ok(Exit::Syscall)
                );
                let t1 = Instant::now();
                arch::assert_getpid_exit(&regs_vec[0]);
                if iter >= warmup {
                    abort_ns.push((t1 - t0).as_nanos() as u64);
                }
            }
            print_row("pre-commit abort + Blue resume", stats_us(abort_ns));
        }

        if on_a {
            plat_a.destroy_address_space(cur_space).expect("destroy a");
        } else {
            plat_b.destroy_address_space(cur_space).expect("destroy b");
        }
        host.release_region(code_region.id).expect("release code");
        host.release_region(data_region.id).expect("release data");
    }

    pub fn run() {
        arch::print_banner();

        let spawn_iters = env_usize("LIVE_HANDOVER_SPAWN_ITERS", 50);
        let idle_spaces = env_usize("LIVE_HANDOVER_IDLE_SPACES", 32);
        let idle_ms = env_usize("LIVE_HANDOVER_IDLE_MS", 2000);
        let handover_iters = env_usize("LIVE_HANDOVER_ITERS", 50);

        bench_part1_spawn(spawn_iters);
        bench_part2_idle_cpu(idle_spaces, idle_ms);
        bench_part3_handover(handover_iters, 1);
        bench_part3_handover(handover_iters, 4);
    }
}
