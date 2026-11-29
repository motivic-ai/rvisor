use std::io;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

/// Lets the waiter get back to sleep before the next signal.
const SETTLE: Duration = Duration::from_micros(300);

#[derive(Copy, Clone)]
enum Signal {
    Pipe,
    Eventfd,
    Futex,
}

impl Signal {
    const ALL: [Self; 3] = [Self::Pipe, Self::Eventfd, Self::Futex];

    fn name(self) -> &'static str {
        match self {
            Self::Pipe => "pipe",
            Self::Eventfd => "eventfd",
            Self::Futex => "futex",
        }
    }
}

/// Shared between both processes (`MAP_SHARED` before `fork`).
#[repr(C)]
struct Shared {
    signalled_at: AtomicU64,
    woken: AtomicU64,
    futex: AtomicU32,
}

/// Forked waiter, killed and reaped on drop unless [`Self::wait`] reaped it.
struct ChildGuard(libc::pid_t);

impl ChildGuard {
    fn wait(mut self) {
        let mut status = 0;
        // SAFETY: Reaping our own forked child.
        assert_eq!(unsafe { libc::waitpid(self.0, &mut status, 0) }, self.0);
        self.0 = 0;
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0 > 0 {
            // SAFETY: Killing and reaping our own forked child.
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
                libc::waitpid(self.0, ptr::null_mut(), 0);
            }
        }
    }
}

fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid `timespec` out-parameter.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn futex(word: &AtomicU32, op: libc::c_int, val: u32) {
    // SAFETY: `word` is a valid aligned `u32` in shared memory; trailing arguments are unused.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            op as libc::c_long,
            val as libc::c_long,
            ptr::null::<libc::timespec>(),
            ptr::null::<u32>(),
            0 as libc::c_long,
        );
    }
}

fn map_shared(len: usize) -> *mut u8 {
    // SAFETY: Anonymous shared mapping with no address hint.
    let p = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED, "mmap: {}", io::Error::last_os_error());
    p.cast()
}

/// `(read, write)` fds for the pipe or eventfd (the same fd twice), `-1` for the futex.
fn signal_fds(signal: Signal) -> (libc::c_int, libc::c_int) {
    match signal {
        Signal::Pipe => {
            let mut fds = [0; 2];
            // SAFETY: `fds` is a valid 2-element array.
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            (fds[0], fds[1])
        }
        Signal::Eventfd => {
            // SAFETY: No pointer arguments.
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
            assert!(fd >= 0);
            (fd, fd)
        }
        Signal::Futex => (-1, -1),
    }
}

/// One round: the forked child waits `iters` times and records each latency.
fn round(signal: Signal, iters: usize) -> Vec<u64> {
    let len = size_of::<Shared>() + iters * 8;
    let base = map_shared(len);
    // SAFETY: `base` is a fresh zeroed page-aligned mapping of `len` bytes; atomics are
    // valid for any bit pattern and both processes only access them atomically.
    let shared = unsafe { &*base.cast::<Shared>() };
    // SAFETY: Same mapping, `iters` `AtomicU64`s after the 8-aligned `Shared` header.
    let samples = unsafe {
        std::slice::from_raw_parts(base.add(size_of::<Shared>()).cast::<AtomicU64>(), iters)
    };
    let (rfd, wfd) = signal_fds(signal);

    // SAFETY: The benchmark is single-threaded at this point.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", io::Error::last_os_error());
    if pid == 0 {
        let mut buf = [0u8; 8];
        for (i, slot) in samples.iter().enumerate() {
            match signal {
                // SAFETY: `buf` is a valid 8-byte buffer.
                Signal::Pipe | Signal::Eventfd => unsafe {
                    libc::read(rfd, buf.as_mut_ptr().cast(), 8);
                },
                Signal::Futex => {
                    while shared.futex.load(Ordering::SeqCst) == i as u32 {
                        futex(&shared.futex, libc::FUTEX_WAIT, i as u32);
                    }
                }
            }
            let woke = now_ns();
            slot.store(
                woke - shared.signalled_at.load(Ordering::SeqCst),
                Ordering::Relaxed,
            );
            shared.woken.store(i as u64 + 1, Ordering::SeqCst);
        }
        // SAFETY: Leave the child without running the parent's destructors.
        unsafe { libc::_exit(0) };
    }
    let child = ChildGuard(pid);

    for i in 0..iters as u64 {
        while shared.woken.load(Ordering::SeqCst) < i {
            thread::yield_now();
        }
        thread::sleep(SETTLE);
        shared.signalled_at.store(now_ns(), Ordering::SeqCst);
        match signal {
            // SAFETY: An 8-byte value is a valid pipe or eventfd write.
            Signal::Pipe | Signal::Eventfd => unsafe {
                libc::write(wfd, 1u64.to_ne_bytes().as_ptr().cast(), 8);
            },
            Signal::Futex => {
                shared.futex.store(i as u32 + 1, Ordering::SeqCst);
                futex(&shared.futex, libc::FUTEX_WAKE, 1);
            }
        }
    }
    child.wait();

    let out = samples.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    // SAFETY: Closing the fds and unmapping the region created in this round.
    unsafe {
        if rfd >= 0 {
            libc::close(rfd);
        }
        if wfd != rfd {
            libc::close(wfd);
        }
        libc::munmap(base.cast(), len);
    }
    out
}

pub(crate) fn run() {
    let arg = |i: usize, default: usize| {
        std::env::args()
            .nth(i)
            .and_then(|s| s.parse().ok())
            .unwrap_or(default)
    };
    let (iters, rounds) = (arg(1, 2000), arg(2, 3));
    println!("wake_bench iters={iters} rounds={rounds} settle={SETTLE:?} (us)");
    println!("| signal | round | p50 | p95 | p99 | mean |");
    println!("|---|---:|---:|---:|---:|---:|");
    for r in 1..=rounds {
        for signal in Signal::ALL {
            let mut s = round(signal, iters);
            s.sort_unstable();
            let pct = |p: usize| s[(iters * p / 100).min(iters - 1)] as f64 / 1000.0;
            let mean = s.iter().sum::<u64>() as f64 / iters as f64 / 1000.0;
            println!(
                "| `{}` | {r} | {:.2} | {:.2} | {:.2} | {mean:.2} |",
                signal.name(),
                pct(50),
                pct(95),
                pct(99)
            );
        }
    }
}
