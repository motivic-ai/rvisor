//! Position-independent AArch64 stub machine code, stub code-page mapping, and
//! address-space clearing helpers.

use core::arch::{asm, global_asm};
use std::sync::OnceLock;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED_NOREPLACE, MAP_PRIVATE, PROT_EXEC, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, UserPtRegs};
use rvisor_kernel_core::PlatformError;

use crate::sys;

use super::ctrl::inject_syscall;
use super::errno_to_platform;

// Position-independent AArch64 stub machine code copied into a single RX page
// inside `ARM64_LAYOUT.stub_reserved`. Uses zero stack memory so the stub can
// unmap everything outside its own code page.
global_asm!(
    ".pushsection .text.rvisor_ptrace_stub, \"ax\", @progbits",
    ".balign 16",
    ".globl __rvisor_ptrace_stub_start",
    ".hidden __rvisor_ptrace_stub_start",
    ".globl __rvisor_ptrace_stub_syscall",
    ".hidden __rvisor_ptrace_stub_syscall",
    ".globl __rvisor_ptrace_stub_end",
    ".hidden __rvisor_ptrace_stub_end",
    "__rvisor_ptrace_stub_start:",
    // x7 = expected parent TGID (ppid) passed from `clone_to_stub`.
    // 1. prctl(PR_SET_PDEATHSIG = 1, SIGKILL = 9, 0, 0, 0)
    "mov x0, #1",
    "mov x1, #9",
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167",
    "svc #0",
    "cmn x0, #4095",
    "b.hs 2f",
    // 1b. prctl(PR_PAC_SET_ENABLED_KEYS = 60, APIA|APIB|APDA|APDB, 0, 0, 0): guest pointer
    //     signatures must not depend on this process's keys (ignore error: no PAC on host).
    "mov x0, #60",
    "mov x1, #15",
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167",
    "svc #0",
    // 2. Verify parent did not exit before PR_SET_PDEATHSIG took effect.
    "mov x8, #173", // SYS_GETPPID
    "svc #0",
    "cmp x0, x7",
    "b.ne 3f",
    // 3. Detach from parent session/process group (ignore error).
    "mov x8, #157", // SYS_SETSID
    "svc #0",
    // 4. Unmask all signals: rt_sigprocmask(SIG_SETMASK = 2, &zero_mask, NULL, 8)
    "mov x0, #2",
    "adr x1, 4f",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #135", // SYS_RT_SIGPROCMASK
    "svc #0",
    "cmn x0, #4095",
    "b.hs 2f",
    // 5. getpid() -> x0
    "mov x8, #172", // SYS_GETPID
    "svc #0",
    "cmp x0, #0",
    "b.lt 2f",
    // 6. kill(pid, SIGSTOP = 19) to wait for tracer PTRACE_ATTACH.
    //    This `svc #0` + `brk #0` pair is also reused for tracer-injected syscalls.
    "mov x1, #19",
    "mov x8, #129", // SYS_KILL
    "__rvisor_ptrace_stub_syscall:",
    "svc #0",
    "1:",
    "brk #0",
    "b 1b",
    "2:",
    // Exit with -errno on setup failure.
    "neg x0, x0",
    "mov x8, #94", // SYS_EXIT_GROUP
    "svc #0",
    "brk #1",
    "3:",
    // Parent died before PR_SET_PDEATHSIG.
    "mov x0, #1",
    "mov x8, #94", // SYS_EXIT_GROUP
    "svc #0",
    "brk #1",
    ".balign 8",
    "4:",
    ".quad 0",
    "__rvisor_ptrace_stub_end:",
    ".popsection",
);

unsafe extern "C" {
    static __rvisor_ptrace_stub_start: u8;
    static __rvisor_ptrace_stub_syscall: u8;
    static __rvisor_ptrace_stub_end: u8;
}

#[derive(Copy, Clone, Debug)]
pub(super) struct StubPage {
    pub(super) start: usize,
    pub(super) len: usize,
    pub(super) syscall_pc: usize,
}

impl StubPage {
    #[inline]
    pub(super) const fn end(self) -> usize {
        self.start + self.len
    }
}

/// Ensure the stub code page is mapped read+exec strictly inside
/// `ARM64_LAYOUT.stub_reserved`, once per process.
pub(super) fn ensure_stub_page() -> Result<StubPage, PlatformError> {
    static STUB_PAGE: OnceLock<Result<StubPage, i32>> = OnceLock::new();
    let res = STUB_PAGE.get_or_init(init_stub_page);
    (*res).map_err(errno_to_platform)
}

fn init_stub_page() -> Result<StubPage, i32> {
    let page_size = sys::host_page_size().max(ARM64_LAYOUT.page_size as usize);
    let start_sym = (&raw const __rvisor_ptrace_stub_start) as usize;
    let syscall_sym = (&raw const __rvisor_ptrace_stub_syscall) as usize;
    let end_sym = (&raw const __rvisor_ptrace_stub_end) as usize;
    let stub_len = end_sym - start_sym;
    let syscall_off = syscall_sym - start_sym;
    assert!(
        stub_len > 0 && stub_len <= page_size && syscall_off < stub_len,
        "ptrace stub code ({stub_len} bytes) must fit inside one page"
    );

    let map_len = stub_len.next_multiple_of(page_size);
    let probe_start = ARM64_LAYOUT.stub_reserved.start as usize;
    // Stay in the lower 1 TiB of `stub_reserved` (`[0x7f00_0000_0000, 0x8000_0000_0000)`)
    // first so it stays clear of PIE binaries (`0xaaaa_...`) and libs (`0xffff_...`)
    // and fits even 47-bit VA ceilings.
    let probe_limit = (probe_start + 4096 * page_size).min(ARM64_LAYOUT.stub_reserved.end as usize);

    let mut cand = probe_start;
    let mut mapped: Option<usize> = None;
    let mut last_errno = Errno::ENOMEM.raw();

    while cand.checked_add(map_len).is_some_and(|e| e <= probe_limit) {
        // SAFETY: `MAP_FIXED_NOREPLACE` fails with `EEXIST` rather than overwriting
        // any existing mapping, so probing cannot corrupt warden memory.
        match unsafe {
            sys::mmap(
                cand,
                map_len,
                (PROT_READ | PROT_WRITE) as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE) as usize,
                -1,
                0,
            )
        } {
            Ok(addr) if addr == cand => {
                mapped = Some(addr);
                break;
            }
            Ok(other) => {
                // Kernel ignored hint (older kernel without MAP_FIXED_NOREPLACE): unmap and fail.
                let _ = unsafe { sys::munmap(other, map_len) };
                last_errno = Errno::EEXIST.raw();
            }
            Err(e) => {
                last_errno = e;
            }
        }
        cand += page_size;
    }

    let stub_addr = mapped.ok_or(last_errno)?;
    assert!(
        ARM64_LAYOUT
            .stub_reserved
            .contains_range(stub_addr as u64, map_len as u64),
        "stub page must live strictly inside ARM64_LAYOUT.stub_reserved"
    );

    // SAFETY: `stub_addr` is a freshly mapped RW anonymous page of `map_len >= stub_len` bytes,
    // and `start_sym..end_sym` is our static stub machine code in `.text`.
    unsafe {
        core::ptr::copy_nonoverlapping(start_sym as *const u8, stub_addr as *mut u8, stub_len);
        flush_icache_range(stub_addr, stub_len);
        if let Err(e) = sys::mprotect(stub_addr, map_len, (PROT_READ | PROT_EXEC) as usize) {
            let _ = sys::munmap(stub_addr, map_len);
            return Err(e);
        }
    }

    Ok(StubPage {
        start: stub_addr,
        len: map_len,
        syscall_pc: stub_addr + syscall_off,
    })
}

/// Clean D-cache to PoU and invalidate I-cache for `[start, start + len)` on AArch64.
///
/// # Safety
/// `[start, start + len)` must be mapped readable in the current address space.
unsafe fn flush_icache_range(start: usize, len: usize) {
    let ctr: u64;
    unsafe {
        asm!("mrs {ctr}, ctr_el0", ctr = out(reg) ctr, options(nomem, nostack, preserves_flags));
    }
    let dline = 4usize << ((ctr >> 16) & 0xf);
    let iline = 4usize << (ctr & 0xf);
    let end = start + len;

    let mut addr = start & !(dline - 1);
    while addr < end {
        unsafe {
            asm!("dc cvau, {a}", a = in(reg) addr, options(nostack, preserves_flags));
        }
        addr += dline;
    }
    unsafe {
        asm!("dsb ish", options(nostack, preserves_flags));
    }

    let mut addr = start & !(iline - 1);
    while addr < end {
        unsafe {
            asm!("ic ivau, {a}", a = in(reg) addr, options(nostack, preserves_flags));
        }
        addr += iline;
    }
    unsafe {
        asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
}

/// Raw `clone(2)` that jumps directly to `stub_addr` in the child without
/// touching the stack, libc, or any Rust lock.
///
/// # Safety
/// `stub_addr` must point to our executable stub entry code mapped inside
/// `ARM64_LAYOUT.stub_reserved`.
#[inline(never)]
pub(super) unsafe fn clone_to_stub(flags: usize, stub_addr: usize, expected_ppid: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            "cbnz x0, 2f",
            // Child executes zero stack/memory instructions and branches directly into stub.
            "mov x7, x10",
            "br x9",
            "2:",
            inlateout("x8") sys::SYS_CLONE => _,
            inlateout("x0") flags as isize => ret,
            in("x1") 0usize,
            in("x2") 0usize,
            in("x3") 0usize,
            in("x4") 0usize,
            in("x9") stub_addr,
            in("x10") expected_ppid,
            options(nostack),
        );
    }
    ret
}

/// Unmap all non-stub mappings in `stub_pid` so `[0, ARM64_LAYOUT.guest_max_addr)`
/// is 100% empty and only `[stub.start, stub.end())` remains mapped.
pub(super) fn clear_stub_address_space(
    stub_pid: i32,
    init_regs: &UserPtRegs,
    stub: StubPage,
) -> Result<(), i32> {
    // 1. Clear everything below `stub.start` (covers the entire guest VA space `[0, 0x7f00_0000_0000)`).
    if stub.start > 0 {
        inject_syscall(
            stub_pid,
            init_regs,
            sys::SYS_MUNMAP,
            [0, stub.start as u64, 0, 0, 0, 0],
        )?;
    }

    // 2. Clear everything above `stub.end()` up to 48-bit `TASK_SIZE` (`ARM64_LAYOUT.stub_reserved.end`).
    let upper_start = stub.end() as u64;
    let upper_len = ARM64_LAYOUT.stub_reserved.end.saturating_sub(upper_start);
    if upper_len > 0
        && let Err(e) = inject_syscall(
            stub_pid,
            init_regs,
            sys::SYS_MUNMAP,
            [upper_start, upper_len, 0, 0, 0, 0],
        )
    {
        // Fallback for kernels whose `TASK_SIZE` is smaller than `stub_reserved.end`:
        // read `/proc/<stub_pid>/maps` and unmap every remaining non-stub VMA individually.
        if e == Errno::EINVAL.raw() {
            unmap_remaining_proc_maps(stub_pid, init_regs, stub)?;
        } else {
            return Err(e);
        }
    }
    Ok(())
}

/// Stack-only streaming fallback reader for `/proc/<stub_pid>/maps` (used only on
/// kernels whose `TASK_SIZE` is smaller than `ARM64_LAYOUT.stub_reserved.end`).
/// Uses zero heap allocations and zero TLS so it is safe inside the raw control
/// thread, looping across passes until only the stub mapping remains (never
/// silently truncating at a fixed byte or VMA limit).
fn unmap_remaining_proc_maps(
    stub_pid: i32,
    init_regs: &UserPtRegs,
    stub: StubPage,
) -> Result<(), i32> {
    let mut path_buf = [0u8; 32];
    let path_len = format_proc_maps_path(stub_pid, &mut path_buf);

    for _pass in 0..64 {
        let fd = sys::openat(
            sys::AT_FDCWD,
            &path_buf[..path_len],
            sys::O_RDONLY | sys::O_CLOEXEC,
            0,
        )?;

        let mut ranges = [(0u64, 0u64); 128];
        let mut count = 0usize;
        let mut overflowed = false;

        let mut line_buf = [0u8; 4096];
        let mut carry = 0usize;
        let mut discarding_long_line = false;

        let read_res = (|| -> Result<(), i32> {
            loop {
                let n = sys::read(fd, &mut line_buf[carry..])?;
                if n == 0 {
                    if carry > 0 && !discarding_long_line {
                        record_non_stub_vma(
                            &line_buf[..carry],
                            stub,
                            &mut ranges,
                            &mut count,
                            &mut overflowed,
                        );
                    }
                    break;
                }
                let total = carry + n;
                let mut start = 0usize;
                while let Some(rel_nl) = line_buf[start..total].iter().position(|&b| b == b'\n') {
                    let end = start + rel_nl;
                    if !discarding_long_line {
                        record_non_stub_vma(
                            &line_buf[start..end],
                            stub,
                            &mut ranges,
                            &mut count,
                            &mut overflowed,
                        );
                    }
                    discarding_long_line = false;
                    start = end + 1;
                }

                let rem = total - start;
                if rem == line_buf.len() {
                    // Single line exceeded 4 KiB (only possible with an ultra-long pathname);
                    // the address prefix is already at the start of `line_buf`, so parse it
                    // once and discard the tail until the next newline.
                    if !discarding_long_line {
                        record_non_stub_vma(
                            &line_buf[..],
                            stub,
                            &mut ranges,
                            &mut count,
                            &mut overflowed,
                        );
                        discarding_long_line = true;
                    }
                    carry = 0;
                } else {
                    if start > 0 && rem > 0 {
                        line_buf.copy_within(start..total, 0);
                    }
                    carry = rem;
                }
            }
            Ok(())
        })();

        let _ = sys::close(fd);
        read_res?;

        if count == 0 {
            return Ok(());
        }
        for &(lo, len) in &ranges[..count] {
            inject_syscall(stub_pid, init_regs, sys::SYS_MUNMAP, [lo, len, 0, 0, 0, 0])?;
        }
        if !overflowed {
            return Ok(());
        }
    }

    Err(Errno::EIO.raw())
}

fn record_non_stub_vma(
    line: &[u8],
    stub: StubPage,
    ranges: &mut [(u64, u64); 128],
    count: &mut usize,
    overflowed: &mut bool,
) {
    let Some(dash) = line.iter().position(|&b| b == b'-') else {
        return;
    };
    let space = line[dash + 1..]
        .iter()
        .position(|&b| b == b' ')
        .map(|p| dash + 1 + p)
        .unwrap_or(line.len());
    let (Some(lo), Some(hi)) = (
        parse_hex_u64(&line[..dash]),
        parse_hex_u64(&line[dash + 1..space]),
    ) else {
        return;
    };
    if lo == stub.start as u64 && hi == stub.end() as u64 {
        return;
    }
    if hi > lo {
        if *count < ranges.len() {
            ranges[*count] = (lo, hi - lo);
            *count += 1;
        } else {
            *overflowed = true;
        }
    }
}

fn format_proc_maps_path(pid: i32, out: &mut [u8; 32]) -> usize {
    let prefix = b"/proc/";
    let suffix = b"/maps\0";
    out[..prefix.len()].copy_from_slice(prefix);
    let mut pos = prefix.len();
    let mut digits = [0u8; 12];
    let mut n = pid.max(0) as u32;
    let mut dlen = 0usize;
    if n == 0 {
        digits[0] = b'0';
        dlen = 1;
    } else {
        while n > 0 {
            digits[dlen] = b'0' + (n % 10) as u8;
            n /= 10;
            dlen += 1;
        }
    }
    for i in (0..dlen).rev() {
        out[pos] = digits[i];
        pos += 1;
    }
    out[pos..pos + suffix.len()].copy_from_slice(suffix);
    pos + suffix.len()
}

fn parse_hex_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut val = 0u64;
    for &b in bytes {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u64,
            b'a'..=b'f' => (b - b'a' + 10) as u64,
            b'A'..=b'F' => (b - b'A' + 10) as u64,
            _ => return None,
        };
        val = val.checked_mul(16)?.checked_add(d)?;
    }
    Some(val)
}
