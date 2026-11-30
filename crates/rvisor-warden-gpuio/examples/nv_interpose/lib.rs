//! `LD_PRELOAD` bring-up tool: a native process's calls on the NVIDIA device nodes go
//! through `NvidiaProxy` and a `rvisor-warden-gpuio` broker child instead of the driver.
//!
//!   cargo build --release -p rvisor-warden-gpuio --example nv_interpose --bin rvisor-warden-gpuio
//!   RVISOR_NV_BROKER=target/release/rvisor-warden-gpuio \
//!     LD_PRELOAD=target/release/examples/libnv_interpose.so nvidia-smi
//!
//! It stands in for the rvisor kernel, which cannot run the NVIDIA userspace yet: `open` of
//! `nvidiactl`, `nvidia<N>` or `nvidia-uvm` becomes a proxy open (the broker opens the host
//! node) and returns an `O_PATH` placeholder, `ioctl` goes to `NvidiaProxy::ioctl_with_fds`
//! with this process as guest memory, `mmap` maps the broker's exported descriptor with the
//! caller's arguments, `poll` reads the broker's latch. Every other call passes through.
//!
//! It measures and debugs; it isolates nothing. The process can reach the driver with a raw
//! syscall or a statically linked libc (an `ioctl` or `mmap` that slips past gets `EBADF`
//! from the placeholder, and `strace -y` shows it on the node's path). After `fork` the
//! child's inherited device descriptors are dead and its next open starts a broker of its
//! own; a `vfork` / `CLONE_VM` child shares memory with its parent and passes straight
//! through without touching the parent's table. OS-descriptor memory uses an in-place
//! `memfd` stand-in remap (`standin.rs`), which has a concurrent-write window between copy
//! and remap and shares private pages across `fork` (absent in rvisor, where guest memory is
//! region-backed). The broker is double-forked so it never appears to `wait(2)`, and at exit
//! the process ends its broker and waits for its teardown so teardown counts in wall time as
//! it does natively. The broker connection takes descriptor numbers the process would
//! otherwise get. Not async-signal-safe.
//!
//! Environment: `RVISOR_NV_BROKER` (broker binary, default `rvisor-warden-gpuio` on `PATH`),
//! `RVISOR_NV_DEV_ROOT` (root holding `dev/` and `proc/`, default `/`), `RVISOR_NV_GPUS`
//! (host minors to assign, comma separated, default all), `RVISOR_NV_STATS` (per-ioctl
//! timing written to `<value>.<pid>` at exit), `RVISOR_NV_LOG` (file that gets one line per
//! refused or failed call; with `RVISOR_NV_LOG_ALL=1` one per call), `RVISOR_NV_BROKER_CPU`
//! (pin the broker to that CPU), `RVISOR_NV_PASSTHROUGH=1` (no proxy: device calls go to
//! the driver through the same hooks and are timed, the floor of interposition alone).
#![cfg(target_os = "linux")]
#![allow(clippy::missing_safety_doc)]
// The variadic libc functions are defined with fixed arity: on Linux x86-64 and arm64 a
// variadic integer argument is passed exactly like a named one.
#![allow(invalid_runtime_symbol_definitions)]

mod standin;
mod state;
mod stats;

use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use libc::{mode_t, nfds_t, off_t, pollfd, size_t};
use rvisor_warden_gpu::passthrough::GuestFd;

use state::{Node, State};

const NFD: usize = 4096;
const GUEST_MASK: u32 = (1 << 28) - 1;
const ARMED: u32 = 1 << 30;
/// A device descriptor opened for real in pass-through mode (`RVISOR_NV_PASSTHROUGH`).
const PASS: u32 = 1 << 31;
const POLL_SLICE_MS: c_int = 1;

/// Per descriptor number: 0, or the proxy's `GuestFd` with the node in bits 28..30.
static FDS: [AtomicU32; NFD] = [const { AtomicU32::new(0) }; NFD];
/// File status flags of a device descriptor; the placeholder cannot hold them.
static FLAGS: [AtomicU32; NFD] = [const { AtomicU32::new(0) }; NFD];

fn entry(fd: c_int) -> u32 {
    usize::try_from(fd)
        .ok()
        .and_then(|i| FDS.get(i))
        .map_or(0, |e| e.load(Relaxed))
}

/// The entry of `fd` when the proxy serves it, else 0.
fn proxied(fd: c_int) -> u32 {
    Some(entry(fd)).filter(|e| e & PASS == 0).unwrap_or(0)
}

fn guest(entry: u32) -> GuestFd {
    GuestFd(entry & GUEST_MASK)
}

fn node(entry: u32) -> Node {
    Node::from_bits(entry >> 28 & 3)
}

fn set_errno(errno: c_int) {
    // SAFETY: glibc and musl return a valid thread-local pointer.
    unsafe { *libc::__errno_location() = errno };
}

fn fail(errno: c_int) -> c_int {
    set_errno(errno);
    -1
}

/// Calls libc's own `$name`, the next definition after this library.
macro_rules! real {
    ($name:ident($($arg:expr),*): $ty:ty, $missing:expr) => {{
        static P: AtomicUsize = AtomicUsize::new(0);
        let mut p = P.load(Relaxed);
        if p == 0 {
            let name = concat!(stringify!($name), "\0");
            // SAFETY: `name` is NUL-terminated.
            p = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr().cast()) } as usize;
            P.store(p, Relaxed);
        }
        // SAFETY: a non-null `p` is the libc function of this name and signature.
        match unsafe { std::mem::transmute::<usize, Option<$ty>>(p) } {
            // SAFETY: the caller's arguments are forwarded unchanged.
            Some(f) => unsafe { f($($arg),*) },
            None => {
                set_errno(libc::ENOSYS);
                $missing
            }
        }
    }};
}

type OpenAt = unsafe extern "C" fn(c_int, *const c_char, c_int, mode_t) -> c_int;

fn real_openat(dirfd: c_int, path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    real!(openat(dirfd, path, flags, mode): OpenAt, -1)
}

fn real_close(fd: c_int) -> c_int {
    real!(close(fd): unsafe extern "C" fn(c_int) -> c_int, -1)
}

fn real_poll(fds: *mut pollfd, n: nfds_t, timeout: c_int) -> c_int {
    real!(poll(fds, n, timeout): unsafe extern "C" fn(*mut pollfd, nfds_t, c_int) -> c_int, -1)
}

fn open_at(dirfd: c_int, path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    if !path.is_null() {
        // SAFETY: `open` takes a NUL-terminated path; libc would read it the same way.
        let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
        if let Some(node) = state::node_of(bytes)
            && !state::is_foreign_process()
        {
            return match state::open(node, dirfd, path, flags, mode) {
                Ok(fd) => fd,
                Err(errno) => {
                    let path = String::from_utf8_lossy(bytes);
                    state::log(format_args!("refused open {path}: errno {errno}"));
                    fail(errno)
                }
            };
        }
    }
    let fd = real_openat(dirfd, path, flags, mode);
    // A placeholder closed behind our back left its number in the table.
    if entry(fd) != 0 && !state::is_foreign_process() {
        state::release(fd);
    }
    fd
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    open_at(libc::AT_FDCWD, path, flags, mode)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn open64(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    open_at(libc::AT_FDCWD, path, flags, mode)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat(
    d: c_int,
    path: *const c_char,
    flags: c_int,
    mode: mode_t,
) -> c_int {
    open_at(d, path, flags, mode)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat64(
    d: c_int,
    path: *const c_char,
    flags: c_int,
    mode: mode_t,
) -> c_int {
    open_at(d, path, flags, mode)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __open_2(path: *const c_char, flags: c_int) -> c_int {
    open_at(libc::AT_FDCWD, path, flags, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __open64_2(path: *const c_char, flags: c_int) -> c_int {
    open_at(libc::AT_FDCWD, path, flags, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __openat_2(d: c_int, path: *const c_char, flags: c_int) -> c_int {
    open_at(d, path, flags, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __openat64_2(d: c_int, path: *const c_char, flags: c_int) -> c_int {
    open_at(d, path, flags, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn close(fd: c_int) -> c_int {
    if entry(fd) != 0 && !state::is_foreign_process() {
        state::release(fd);
    }
    real_close(fd)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn close_range(first: u32, last: u32, flags: c_int) -> c_int {
    if flags & libc::CLOSE_RANGE_CLOEXEC as c_int == 0 {
        let mut checked = false;
        for fd in first..=last.min(NFD as u32 - 1) {
            if entry(fd as c_int) != 0 {
                if !checked {
                    if state::is_foreign_process() {
                        break;
                    }
                    checked = true;
                }
                state::release(fd as c_int);
            }
        }
    }
    real!(close_range(first, last, flags): unsafe extern "C" fn(u32, u32, c_int) -> c_int, -1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dup(fd: c_int) -> c_int {
    let new = real!(dup(fd): unsafe extern "C" fn(c_int) -> c_int, -1);
    state::alias(fd, new);
    new
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dup2(fd: c_int, to: c_int) -> c_int {
    let new = real!(dup2(fd, to): unsafe extern "C" fn(c_int, c_int) -> c_int, -1);
    state::alias(fd, new);
    new
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dup3(fd: c_int, to: c_int, flags: c_int) -> c_int {
    let new = real!(dup3(fd, to, flags): unsafe extern "C" fn(c_int, c_int, c_int) -> c_int, -1);
    state::alias(fd, new);
    new
}

fn fcntl_any(fd: c_int, cmd: c_int, arg: c_ulong) -> c_int {
    if proxied(fd) != 0 && !state::is_foreign_process() {
        let flags = &FLAGS[fd as usize];
        match cmd {
            libc::F_GETFL => return flags.load(Relaxed) as c_int,
            libc::F_SETFL => {
                let keep = flags.load(Relaxed) & libc::O_ACCMODE as u32;
                flags.store(keep | arg as u32 & !(libc::O_ACCMODE as u32), Relaxed);
                return 0;
            }
            _ => {}
        }
    }
    let ret = real!(fcntl(fd, cmd, arg): unsafe extern "C" fn(c_int, c_int, c_ulong) -> c_int, -1);
    if matches!(cmd, libc::F_DUPFD | libc::F_DUPFD_CLOEXEC) {
        state::alias(fd, ret);
    }
    ret
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fcntl(fd: c_int, cmd: c_int, arg: c_ulong) -> c_int {
    fcntl_any(fd, cmd, arg)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fcntl64(fd: c_int, cmd: c_int, arg: c_ulong) -> c_int {
    fcntl_any(fd, cmd, arg)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ioctl(fd: c_int, request: c_ulong, arg: *mut c_void) -> c_int {
    type Ioctl = unsafe extern "C" fn(c_int, c_ulong, *mut c_void) -> c_int;
    let e = entry(fd);
    if e != 0 && state::is_foreign_process() {
        return real!(ioctl(fd, request, arg): Ioctl, -1);
    }
    if e & PASS != 0 {
        let t0 = Instant::now();
        let ret = real!(ioctl(fd, request, arg): Ioctl, -1);
        state::note_pass_ioctl(node(e), u64::from(request as u32), arg as u64, t0.elapsed());
        return ret;
    }
    let Some(st) = (e != 0).then(state::get).flatten() else {
        return real!(ioctl(fd, request, arg): Ioctl, -1);
    };
    match st.ioctl(node(e), guest(e), u64::from(request as u32), arg as u64) {
        Ok(ret) => ret,
        Err(errno) => fail(errno),
    }
}

/// Test hook: gives `[addr, addr + len)` region backing as an OS-descriptor allocation
/// would, before any handler asks for it. Returns 0 or an errno.
#[unsafe(no_mangle)]
pub extern "C" fn rvisor_nv_interpose_back(addr: u64, len: u64, write: c_int) -> c_int {
    match state::get().map(|st| st.back(addr, len, write != 0)) {
        Some(Ok(_)) => 0,
        Some(Err(errno)) => errno,
        None => libc::ENODEV,
    }
}

type Mmap = unsafe extern "C" fn(*mut c_void, size_t, c_int, c_int, c_int, off_t) -> *mut c_void;

fn map(
    addr: *mut c_void,
    len: size_t,
    prot: c_int,
    flags: c_int,
    fd: c_int,
    off: off_t,
) -> *mut c_void {
    let e = proxied(fd);
    let Some(st) = (e != 0 && !state::is_foreign_process())
        .then(state::get)
        .flatten()
    else {
        return real!(mmap(addr, len, prot, flags, fd, off): Mmap, libc::MAP_FAILED);
    };
    let t0 = Instant::now();
    let ret = match st.export(guest(e)) {
        Ok(host) => {
            use std::os::fd::AsRawFd;
            real!(mmap(addr, len, prot, flags, host.as_raw_fd(), off): Mmap, libc::MAP_FAILED)
        }
        Err(errno) => {
            set_errno(errno);
            libc::MAP_FAILED
        }
    };
    stats::note_mmap(t0.elapsed());
    ret
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mmap(
    addr: *mut c_void,
    len: size_t,
    prot: c_int,
    flags: c_int,
    fd: c_int,
    off: off_t,
) -> *mut c_void {
    map(addr, len, prot, flags, fd, off)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mmap64(
    addr: *mut c_void,
    len: size_t,
    prot: c_int,
    flags: c_int,
    fd: c_int,
    off: off_t,
) -> *mut c_void {
    map(addr, len, prot, flags, fd, off)
}

/// `poll` over a set that names device descriptors: their readiness is the broker's latch,
/// the rest is polled for real in slices of [`POLL_SLICE_MS`].
fn poll_mixed(st: &State, fds: &mut [pollfd], timeout: Option<Duration>) -> c_int {
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut rest: Vec<pollfd> = fds.to_vec();
    for p in &mut rest {
        if proxied(p.fd) != 0 {
            p.fd = -1;
        }
    }
    loop {
        let slice = match deadline.map(|d| d.saturating_duration_since(Instant::now())) {
            Some(left) if left.is_zero() => 0,
            _ => POLL_SLICE_MS,
        };
        let mut ready = 0;
        for p in fds.iter_mut() {
            let e = proxied(p.fd);
            p.revents = 0;
            if e != 0 {
                p.revents = st.poll(p.fd, e) & (p.events | libc::POLLERR | libc::POLLHUP);
                ready += c_int::from(p.revents != 0);
            }
        }
        let wait = if ready > 0 { 0 } else { slice };
        let n = real_poll(rest.as_mut_ptr(), rest.len() as nfds_t, wait);
        if n < 0 {
            return n;
        }
        for (p, r) in fds.iter_mut().zip(&rest) {
            if r.fd >= 0 {
                p.revents = r.revents;
            }
        }
        if ready + n > 0 || slice == 0 {
            return ready + n;
        }
    }
}

fn poll_any(fds: *mut pollfd, n: nfds_t, timeout: Option<Duration>) -> Option<c_int> {
    if fds.is_null() || n == 0 {
        return None;
    }
    // SAFETY: `poll` takes `n` entries at `fds`; libc would read and write them the same way.
    let set = unsafe { std::slice::from_raw_parts_mut(fds, n as usize) };
    if !set.iter().any(|p| proxied(p.fd) != 0) || state::is_foreign_process() {
        return None;
    }
    Some(poll_mixed(state::get()?, set, timeout))
}

fn millis(timeout: c_int) -> Option<Duration> {
    u64::try_from(timeout).ok().map(Duration::from_millis)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn poll(fds: *mut pollfd, n: nfds_t, timeout: c_int) -> c_int {
    poll_any(fds, n, millis(timeout)).unwrap_or_else(|| real_poll(fds, n, timeout))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __poll_chk(
    fds: *mut pollfd,
    n: nfds_t,
    timeout: c_int,
    _: size_t,
) -> c_int {
    poll_any(fds, n, millis(timeout)).unwrap_or_else(|| real_poll(fds, n, timeout))
}

type Ppoll = unsafe extern "C" fn(
    *mut pollfd,
    nfds_t,
    *const libc::timespec,
    *const libc::sigset_t,
) -> c_int;

/// The signal mask is not applied while a device descriptor is in the set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ppoll(
    fds: *mut pollfd,
    n: nfds_t,
    ts: *const libc::timespec,
    mask: *const libc::sigset_t,
) -> c_int {
    // SAFETY: a non-null `ts` points at the caller's timespec.
    let timeout = unsafe { ts.as_ref() }.map(|t| {
        Duration::new(
            t.tv_sec.max(0) as u64,
            t.tv_nsec.clamp(0, 999_999_999) as u32,
        )
    });
    poll_any(fds, n, timeout).unwrap_or_else(|| real!(ppoll(fds, n, ts, mask): Ppoll, -1))
}

type EpollCtl = unsafe extern "C" fn(c_int, c_int, c_int, *mut libc::epoll_event) -> c_int;

/// No wake-up path from the broker's latch to an epoll instance yet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn epoll_ctl(
    epfd: c_int,
    op: c_int,
    fd: c_int,
    event: *mut libc::epoll_event,
) -> c_int {
    if proxied(fd) != 0 && !state::is_foreign_process() {
        state::log(format_args!("refused epoll_ctl op={op} on device fd {fd}"));
        return fail(libc::EPERM);
    }
    real!(epoll_ctl(epfd, op, fd, event): EpollCtl, -1)
}
