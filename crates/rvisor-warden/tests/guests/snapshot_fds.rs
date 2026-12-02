//! Memory-only snapshot probe for live and retired descriptor tables.

use core::arch::global_asm;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::ptr;

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const CLONE: super::c_long = 56;
    pub const EXIT: super::c_long = 60;
    pub const TGKILL: super::c_long = 234;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const CLONE: super::c_long = 220;
    pub const EXIT: super::c_long = 93;
    pub const TGKILL: super::c_long = 131;
}

const CLONE_VM: c_long = 0x100;
const CLONE_SIGHAND: c_long = 0x800;
const CLONE_THREAD: c_long = 0x10000;
const SIGCHLD: c_long = 17;
const SIGUSR1: c_int = 10;
const SIG_BLOCK: c_int = 0;
const F_GETFD: c_int = 1;
const ESRCH: c_int = 3;
const EBADF: c_int = 9;

// Both musl targets use a 128-byte sigset_t aligned to unsigned long.
type SigSet = [u64; 16];

unsafe extern "C" {
    fn start_thread(flags: c_long, stack_top: *mut Stack) -> c_long;
    fn syscall(number: c_long, ...) -> c_long;
    fn __errno_location() -> *mut c_int;
    fn sched_yield() -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn dup2(old: c_int, new: c_int) -> c_int;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn write(fd: c_int, buf: *const c_void, len: usize) -> isize;
    fn sigemptyset(set: *mut SigSet) -> c_int;
    fn sigaddset(set: *mut SigSet, sig: c_int) -> c_int;
    fn sigprocmask(how: c_int, set: *const SigSet, old: *mut SigSet) -> c_int;
    fn sigwait(set: *const SigSet, sig: *mut c_int) -> c_int;
    fn pause() -> c_int;
    fn _exit(status: c_int) -> !;
}

#[repr(C, align(16))]
struct Stack([u8; 65536]);
static mut STACK: Stack = Stack([0; 65536]);

// The child returns on the fresh stack. On x86-64 call pushes the return address.
#[cfg(target_arch = "x86_64")]
global_asm!(
    ".text", ".global start_thread", "start_thread:",
    "mov eax, {clone}", "syscall", "test rax, rax", "jnz 2f",
    "call {survivor}", "2: ret",
    clone = const nr::CLONE, survivor = sym survivor,
);

#[cfg(target_arch = "aarch64")]
global_asm!(
    ".text", ".global start_thread", "start_thread:",
    "mov x8, #{clone}", "svc #0", "cbz x0, {survivor}", "ret",
    clone = const nr::CLONE, survivor = sym survivor,
);

fn check(ok: bool, status: c_int) {
    if !ok {
        let mut line = *b"check 00\n";
        line[6] += (status / 10) as u8;
        line[7] += (status % 10) as u8;
        unsafe {
            write(2, line.as_ptr().cast(), line.len());
            _exit(status)
        }
    }
}

fn wait_for_leader_exit() {
    while unsafe { syscall(nr::TGKILL, 1usize, 1usize, 0usize) } == 0 {
        unsafe { sched_yield() };
    }
    check(unsafe { *__errno_location() } == ESRCH, 10);
}

fn check_baseline(status: c_int) {
    check(
        unsafe { fcntl(77, F_GETFD, 0) == -1 && *__errno_location() == EBADF },
        status,
    );
}

fn emit(line: &[u8], status: c_int) {
    check(
        unsafe { write(1, line.as_ptr().cast(), line.len()) } == line.len() as isize,
        status,
    );
}

// No Rust runtime in this thread: clone inherited the leader's thread pointer.
extern "C" fn survivor() -> ! {
    wait_for_leader_exit();
    check_baseline(11);
    let mut set = [0; 16];
    check(unsafe { sigemptyset(&mut set) } == 0, 12);
    check(unsafe { sigaddset(&mut set, SIGUSR1) } == 0, 13);
    check(
        unsafe { sigprocmask(SIG_BLOCK, &set, ptr::null_mut()) } == 0,
        14,
    );
    emit(b"baseline\n", 15);
    let mut sig = 0;
    check(
        unsafe { sigwait(&set, &mut sig) } == 0 && sig == SIGUSR1,
        16,
    );
    check_baseline(17);
    emit(b"restored\n", 18);
    unsafe { _exit(0) }
}

fn exit_leader() -> ! {
    unsafe { syscall(nr::EXIT, 0usize) };
    unsafe { _exit(19) }
}

fn main() {
    let mode = std::env::args().nth(1);
    let mode = mode.as_deref();
    if matches!(mode, Some("inherited" | "retired")) {
        let stack_top = (&raw mut STACK).wrapping_add(1);
        check(
            unsafe { start_thread(CLONE_VM | CLONE_SIGHAND | CLONE_THREAD, stack_top) } > 0,
            20,
        );
        check(unsafe { dup2(1, 77) } == 77, 21);
        if mode == Some("retired") {
            exit_leader();
        }
    }
    let pid = unsafe { syscall(nr::CLONE, SIGCHLD, 0usize, 0usize, 0usize, 0usize) };
    check(pid >= 0, 22);
    if pid == 0 {
        match mode {
            Some("inherited") => {
                wait_for_leader_exit();
                check(unsafe { fcntl(77, F_GETFD, 0) } == 0, 23);
            }
            Some("opened") => check(unsafe { open(c"/dev/null".as_ptr(), 0) } >= 0, 24),
            Some("guestfs") => check(unsafe { open(c"/run/rvisor".as_ptr(), 0) } >= 0, 27),
            Some("baseline") => {}
            _ => unsafe { _exit(25) },
        }
        emit(b"child ready\n", 26);
    } else if mode == Some("inherited") {
        exit_leader();
    }
    loop {
        unsafe { pause() };
    }
}
