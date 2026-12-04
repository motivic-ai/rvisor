//! musl-static guest for `ptrace_signal_substitution.rs` (Issue #2544):
//!
//! 1. Reproduces the exact 4-row table from #2544 (+ blocked SIGCONT row) for
//!    BOTH `PTRACE_CONT` and `PTRACE_DETACH`.
//! 2. Tests mixed masks in a two-thread group where the trapped thread (via
//!    thread-directed `raise(SIGSTOP)`) either blocks or unblocks ignored
//!    `SIGTSTP` while its sibling has the opposite mask.
//! 3. Tests a caught, unblocked `SIGCONT` supplied on `PTRACE_CONT` followed
//!    immediately by `SIGTSTP`, verifying the handler is delivered directly
//!    and never discarded.

use std::ffi::{c_int, c_long, c_void};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

#[repr(C)]
#[derive(Copy, Clone)]
struct SigSet {
    bits: [u64; 16],
}

impl SigSet {
    fn empty() -> Self {
        Self { bits: [0; 16] }
    }
    fn add(&mut self, sig: c_int) {
        let idx = (sig - 1) as usize;
        self.bits[idx / 64] |= 1u64 << (idx % 64);
    }
    fn has(&self, sig: c_int) -> bool {
        let idx = (sig - 1) as usize;
        (self.bits[idx / 64] & (1u64 << (idx % 64))) != 0
    }
}

unsafe extern "C" {
    fn fork() -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn raise(sig: c_int) -> c_int;
    fn syscall(num: c_long, ...) -> c_long;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn ptrace(request: c_int, pid: c_int, addr: *mut c_void, data: *mut c_void) -> c_long;
    fn sigprocmask(how: c_int, set: *const SigSet, oldset: *mut SigSet) -> c_int;
    fn sigpending(set: *mut SigSet) -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn execv(path: *const u8, argv: *const *const u8) -> c_int;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: c_long,
    ) -> *mut c_void;
    fn _exit(code: c_int) -> !;
}

const PTRACE_TRACEME: c_int = 0;
const PTRACE_CONT: c_int = 7;
const PTRACE_DETACH: c_int = 17;

const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;
const SIG_SETMASK: c_int = 2;

const SIGCONT: c_int = 18;
const SIGSTOP: c_int = 19;
const SIGTSTP: c_int = 20;

const WUNTRACED: c_int = 2;
const WCONTINUED: c_int = 8;

fn wifstopped(st: c_int) -> bool {
    (st & 0xff) == 0x7f
}

fn wifcontinued(st: c_int) -> bool {
    st == 0xffff
}

fn wifexited(st: c_int) -> bool {
    (st & 0x7f) == 0
}

fn wexitstatus(st: c_int) -> c_int {
    (st >> 8) & 0xff
}

fn fail(code: i32, msg: &str) -> ! {
    println!("FAIL: {msg}");
    std::process::exit(code);
}

fn set_handler(sig: c_int, handler: usize) {
    if unsafe { signal(sig, handler) } == usize::MAX {
        fail(10, &format!("signal({sig}) failed"));
    }
}

fn set_mask(block_cont: bool, block_tstp: bool) {
    let mut set = SigSet::empty();
    if block_cont {
        set.add(SIGCONT);
    }
    if block_tstp {
        set.add(SIGTSTP);
    }
    if unsafe { sigprocmask(SIG_SETMASK, &set, std::ptr::null_mut()) } != 0 {
        fail(11, "sigprocmask failed");
    }
}

#[cfg(target_arch = "x86_64")]
const SYS_GETTID: c_long = 186;
#[cfg(target_arch = "x86_64")]
const SYS_TKILL: c_long = 200;

#[cfg(target_arch = "aarch64")]
const SYS_GETTID: c_long = 178;
#[cfg(target_arch = "aarch64")]
const SYS_TKILL: c_long = 130;

/// Send `sig` directly to the calling thread without musl's `raise()` wrapper
/// temporarily blocking all application signals around `tkill`.
fn raw_raise_self(sig: c_int) {
    let tid = unsafe { syscall(SYS_GETTID) };
    if unsafe { syscall(SYS_TKILL, tid, sig as c_long) } != 0 {
        fail(13, &format!("tkill({tid}, {sig}) failed"));
    }
}

fn current_pending() -> SigSet {
    let mut set = SigSet::empty();
    if unsafe { sigpending(&mut set) } != 0 {
        fail(12, "sigpending failed");
    }
    set
}

fn run_table_case(
    name: &str,
    detach: bool,
    tstp_ign: bool,
    block_tstp: bool,
    block_cont: bool,
    pre_pending_sig: c_int,
    supply_sig: c_int,
    expect_cont: bool,
    expect_tstp: bool,
) {
    let mut sync_pipe = [-1 as c_int; 2];
    if pre_pending_sig == SIGCONT && unsafe { pipe(sync_pipe.as_mut_ptr()) } != 0 {
        fail(19, "pipe failed");
    }
    let pid = unsafe { fork() };
    if pid < 0 {
        fail(20, "fork failed");
    }
    if pid == 0 {
        set_handler(SIGTSTP, if tstp_ign { SIG_IGN } else { SIG_DFL });
        set_mask(block_cont, block_tstp);
        if pre_pending_sig == SIGCONT {
            unsafe { close(sync_pipe[1]) };
            unsafe { raise(SIGSTOP) };
            let mut b = 0u8;
            let _ = unsafe { read(sync_pipe[0], &mut b as *mut u8 as *mut c_void, 1) };
            unsafe { close(sync_pipe[0]) };
        } else if pre_pending_sig == SIGTSTP {
            unsafe { raise(SIGTSTP) };
        }
        if unsafe { ptrace(PTRACE_TRACEME, 0, std::ptr::null_mut(), std::ptr::null_mut()) } < 0 {
            unsafe { _exit(91) };
        }
        let mut path = std::env::args()
            .next()
            .unwrap_or_else(|| "/bin/ptrace_sub".to_string())
            .into_bytes();
        path.push(0);
        let arg1 = b"after_exec\0";
        let argv = [path.as_ptr(), arg1.as_ptr(), std::ptr::null()];
        unsafe { execv(path.as_ptr(), argv.as_ptr()) };
        unsafe { _exit(92) };
    }

    let mut st: c_int = 0;
    if pre_pending_sig == SIGCONT {
        unsafe { close(sync_pipe[0]) };
        if unsafe { waitpid(pid, &mut st, WUNTRACED) } != pid || !wifstopped(st) {
            fail(21, &format!("{name}: expected initial SIGSTOP, got {st:#x}"));
        }
        unsafe { kill(pid, SIGCONT) };
        if unsafe { waitpid(pid, &mut st, WCONTINUED) } != pid || !wifcontinued(st) {
            fail(22, &format!("{name}: expected initial WCONTINUED, got {st:#x}"));
        }
        let b = 1u8;
        let _ = unsafe { write(sync_pipe[1], &b as *const u8 as *const c_void, 1) };
        unsafe { close(sync_pipe[1]) };
    }

    if unsafe { waitpid(pid, &mut st, 0) } != pid || !wifstopped(st) {
        fail(23, &format!("{name}: expected exec trap, got {st:#x}"));
    }

    let req = if detach { PTRACE_DETACH } else { PTRACE_CONT };
    if unsafe {
        ptrace(
            req,
            pid,
            std::ptr::null_mut(),
            supply_sig as usize as *mut c_void,
        )
    } < 0
    {
        fail(24, &format!("{name}: ptrace resume failed"));
    }

    let mut extra_cont = 0;
    let exit_code;
    loop {
        let w = unsafe { waitpid(pid, &mut st, WCONTINUED) };
        if w < 0 {
            fail(25, &format!("{name}: waitpid failed"));
        }
        if wifcontinued(st) {
            extra_cont += 1;
            continue;
        }
        if wifexited(st) {
            exit_code = wexitstatus(st);
            break;
        }
        fail(26, &format!("{name}: unexpected wait status {st:#x}"));
    }

    // Child exits with bitmask: bit 0 = SIGCONT pending, bit 1 = SIGTSTP pending.
    let got_cont = (exit_code & 1) != 0;
    let got_tstp = (exit_code & 2) != 0;
    if got_cont != expect_cont || got_tstp != expect_tstp || extra_cont != 0 {
        fail(
            27,
            &format!(
                "{name} (detach={detach}): expected (cont={expect_cont}, tstp={expect_tstp}, extra_wcont=0), got (cont={got_cont}, tstp={got_tstp}, extra_wcont={extra_cont})"
            ),
        );
    }
    println!("OK table [{name}] detach={detach}");
}

#[repr(C)]
struct MixedShared {
    ready: AtomicU32,
    t1_done: AtomicU32,
    t2_done: AtomicU32,
    t1_bits: AtomicI32,
    t2_bits: AtomicI32,
}

fn run_mixed_masks_case(trapped_blocks_tstp: bool) {
    let mem = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 0x21, -1, 0) };
    if mem as isize == -1 {
        fail(30, "mmap failed");
    }
    let sh: &'static MixedShared = unsafe { &*(mem as *const MixedShared) };

    let pid = unsafe { fork() };
    if pid < 0 {
        fail(31, "fork failed");
    }
    if pid == 0 {
        set_handler(SIGTSTP, SIG_IGN);
        // Leader (t1) will be the trapped thread with `trapped_blocks_tstp`.
        set_mask(false, trapped_blocks_tstp);

        if unsafe { ptrace(PTRACE_TRACEME, 0, std::ptr::null_mut(), std::ptr::null_mut()) } < 0 {
            unsafe { _exit(93) };
        }

        // Sibling (t2) has the opposite SIGTSTP mask.
        let t2 = std::thread::spawn(move || {
            set_mask(false, !trapped_blocks_tstp);
            sh.ready.store(1, Ordering::Release);
            while sh.t1_done.load(Ordering::Acquire) == 0 {
                std::thread::yield_now();
            }
            let pend = current_pending();
            let bits = if pend.has(SIGTSTP) { 1 } else { 0 };
            sh.t2_bits.store(bits, Ordering::Release);
            sh.t2_done.store(1, Ordering::Release);
        });

        while sh.ready.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        // Thread-directed SIGSTOP makes leader t1 the trapped thread (works on
        // both native Linux per-thread ptrace and rvisor), without musl's
        // `raise()` temporarily blocking `SIGTSTP` around `tkill`.
        raw_raise_self(SIGSTOP);

        let pend = current_pending();
        let bits = if pend.has(SIGTSTP) { 1 } else { 0 };
        sh.t1_bits.store(bits, Ordering::Release);
        sh.t1_done.store(1, Ordering::Release);
        t2.join().unwrap();
        unsafe { _exit(0) };
    }

    let mut st: c_int = 0;
    // Wait for t1's thread-directed SIGSTOP (traced).
    if unsafe { waitpid(pid, &mut st, WUNTRACED) } != pid || !wifstopped(st) {
        fail(34, &format!("mixed_masks: expected t1 stop, got {st:#x}"));
    }

    // Resume with ignored SIGTSTP.
    if unsafe {
        ptrace(
            PTRACE_CONT,
            pid,
            std::ptr::null_mut(),
            SIGTSTP as usize as *mut c_void,
        )
    } < 0
    {
        fail(35, "mixed_masks: PTRACE_CONT(SIGTSTP) failed");
    }

    if unsafe { waitpid(pid, &mut st, 0) } != pid || !wifexited(st) || wexitstatus(st) != 0 {
        fail(36, &format!("mixed_masks: unexpected child exit {st:#x}"));
    }

    let t1_tstp = sh.t1_bits.load(Ordering::Acquire);
    let t2_tstp = sh.t2_bits.load(Ordering::Acquire);
    if trapped_blocks_tstp {
        // t1 blocked SIGTSTP -> requeued privately on t1 (not visible on t2).
        if t1_tstp != 1 || t2_tstp != 0 {
            fail(
                37,
                &format!(
                    "mixed_masks(blocked): expected t1_tstp=1 t2_tstp=0, got t1={t1_tstp} t2={t2_tstp}"
                ),
            );
        }
    } else {
        // t1 did NOT block ignored SIGTSTP -> ignored directly on t1 (not queued for t2).
        if t1_tstp != 0 || t2_tstp != 0 {
            fail(
                38,
                &format!(
                    "mixed_masks(unblocked): expected t1_tstp=0 t2_tstp=0, got t1={t1_tstp} t2={t2_tstp}"
                ),
            );
        }
    }
    println!("OK mixed_masks trapped_blocks_tstp={trapped_blocks_tstp}");
}

static CAUGHT_CONT_COUNT: AtomicU32 = AtomicU32::new(0);

extern "C" fn sigcont_handler(_sig: c_int) {
    CAUGHT_CONT_COUNT.fetch_add(1, Ordering::SeqCst);
}

fn run_caught_sigcont_case() {
    let mem = unsafe { mmap(std::ptr::null_mut(), 4096, 3, 0x21, -1, 0) };
    if mem as isize == -1 {
        fail(40, "mmap failed");
    }
    let count_out: &'static AtomicU32 = unsafe { &*(mem as *const AtomicU32) };

    const ITERS: u32 = 10;
    for i in 0..ITERS {
        count_out.store(0, Ordering::Release);
        let pid = unsafe { fork() };
        if pid < 0 {
            fail(41, "fork failed");
        }
        if pid == 0 {
            CAUGHT_CONT_COUNT.store(0, Ordering::SeqCst);
            set_handler(SIGTSTP, SIG_IGN);
            set_handler(SIGCONT, sigcont_handler as *const () as usize);
            set_mask(false, false);
            if unsafe { ptrace(PTRACE_TRACEME, 0, std::ptr::null_mut(), std::ptr::null_mut()) } < 0
            {
                unsafe { _exit(94) };
            }
            raw_raise_self(SIGSTOP);
            count_out.store(CAUGHT_CONT_COUNT.load(Ordering::SeqCst), Ordering::Release);
            unsafe { _exit(0) };
        }

        let mut st: c_int = 0;
        if unsafe { waitpid(pid, &mut st, WUNTRACED) } != pid || !wifstopped(st) {
            fail(42, &format!("caught_sigcont iter {i}: expected stop, got {st:#x}"));
        }
        if unsafe {
            ptrace(
                PTRACE_DETACH,
                pid,
                std::ptr::null_mut(),
                SIGCONT as usize as *mut c_void,
            )
        } < 0
        {
            fail(43, "caught_sigcont: PTRACE_DETACH(SIGCONT) failed");
        }
        // Immediately race an ignored SIGTSTP against the resumed tracee: on Linux,
        // the tracer's caught unblocked SIGCONT is delivered directly and cannot be
        // discarded by a subsequent stop signal.
        unsafe { kill(pid, SIGTSTP) };

        if unsafe { waitpid(pid, &mut st, 0) } != pid || !wifexited(st) || wexitstatus(st) != 0 {
            fail(
                44,
                &format!("caught_sigcont iter {i}: unexpected child exit {st:#x}"),
            );
        }
        let got = count_out.load(Ordering::Acquire);
        if got != 1 {
            fail(
                45,
                &format!("caught_sigcont iter {i}: expected 1 handler call, got {got}"),
            );
        }
    }
    println!("OK caught_sigcont ({ITERS}/{ITERS})");
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("after_exec") {
        let pend = current_pending();
        let bits =
            (if pend.has(SIGCONT) { 1 } else { 0 }) | (if pend.has(SIGTSTP) { 2 } else { 0 });
        unsafe { _exit(bits) };
    }

    for detach in [false, true] {
        run_table_case("1: none, SIGCONT blocked", detach, true, false, true, SIGCONT, 0, true, false);
        run_table_case("2: ign unblk SIGTSTP, SIGCONT pend", detach, true, false, true, SIGCONT, SIGTSTP, true, false);
        run_table_case("3: ign blk SIGTSTP, SIGCONT pend", detach, true, true, true, SIGCONT, SIGTSTP, false, true);
        run_table_case("4: unblk SIGCONT, blk SIGTSTP pend", detach, false, true, false, SIGTSTP, SIGCONT, false, true);
        run_table_case("5: blk SIGCONT, blk SIGTSTP pend", detach, false, true, true, SIGTSTP, SIGCONT, true, false);
    }

    run_mixed_masks_case(true);
    run_mixed_masks_case(false);
    run_caught_sigcont_case();

    println!("ALL PTRACE SIGNAL SUBSTITUTION CHECKS PASSED");
}
