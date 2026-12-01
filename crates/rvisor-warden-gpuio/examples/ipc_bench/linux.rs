//! Cross-process IPC transport benchmark for `rvisor-warden-gpuio`.
//!
//! Compares competing broker IPC transports across payload sizes (64 B, 4 KiB,
//! 64 KiB, 1 MiB) and concurrency levels (1, 4, 8, 16 client threads) between
//! two real Linux processes (`fork`):
//!
//! 1. `uds_arena`: Framed fixed-layout control headers over `AF_UNIX` `SOCK_STREAM`
//!    + fixed-address `memfd` shared parameter arena (zero-copy payload).
//! 2. `shm_futex`: Lock-free shared-memory ring + cross-process Linux `futex`
//!    wait/wake (measured both pure-futex and short adaptive-spin) + shared
//!    `memfd` parameter arena.
//! 3. `uds_copy`: Baseline copying full ioctl request + response payloads over
//!    `AF_UNIX` `SOCK_STREAM` without a shared arena.
//!
//! Run with:
//! `cargo run --release -p rvisor-warden-gpuio --example ipc_bench`

use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::hint::black_box;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_warden_gpuio::ring::{DEFAULT_SPIN_BUDGET_NS, SPIN_CLOCK_STRIDE};
use rvisor_warden_gpuio::{
    BrokerClient, BrokerConfig, BrokerFd, BrokerServer, FnExecutor, IoctlJobRequest, IoctlResult,
    IoctlRing,
};

const PAYLOAD_SIZES: &[usize] = &[64, 4 * 1024, 64 * 1024, 1024 * 1024];
const CONCURRENCY_LEVELS: &[usize] = &[1, 4, 8, 16];
const ARENA_SIZE: usize = 32 * 1024 * 1024; // 32 MiB (supports 16 * 1 MiB concurrent slots)
const ARENA_SLOT_STRIDE: usize = 2 * 1024 * 1024; // 2 MiB per client slot
const RING_CAPACITY: usize = 64; // power of 2
const RING_MASK: usize = RING_CAPACITY - 1;
const CONTROL_HDR_LEN: usize = 32;
const TRANSFORM_XOR: u64 = 0x5A5A_A5A5_1234_5678;

#[derive(Clone, Copy)]
struct BenchResult {
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    ops_per_sec: f64,
    mib_per_sec: f64,
}

fn ops_for_config(payload_size: usize, concurrency: usize) -> usize {
    let base = match payload_size {
        0..=4096 => 16_000,
        4097..=65536 => 8_000,
        _ => 1_600,
    };
    (base / concurrency).max(100)
}

fn warmup_for_config(payload_size: usize) -> usize {
    if payload_size >= 1024 * 1024 { 20 } else { 200 }
}

fn compute_stats(mut samples_ns: Vec<u64>, elapsed_secs: f64, payload_size: usize) -> BenchResult {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let pct = |p: f64| -> f64 {
        let idx = ((n as f64 * p) as usize).min(n.saturating_sub(1));
        samples_ns[idx] as f64 / 1000.0
    };
    let ops_per_sec = n as f64 / elapsed_secs;
    // Bidirectional payload (in + out, matching _IOWR ioctl semantics).
    let mib_per_sec = (ops_per_sec * (payload_size as f64 * 2.0)) / (1024.0 * 1024.0);
    BenchResult {
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        ops_per_sec,
        mib_per_sec,
    }
}

/// Shared memory region backed by `memfd_create` + `MAP_SHARED`.
struct ShmRegion {
    ptr: *mut u8,
    len: usize,
    _fd: OwnedFd,
}

// SAFETY: `ShmRegion` exposes raw access only via synchronized slot ownership.
unsafe impl Send for ShmRegion {}
// SAFETY: Concurrent access is partitioned into disjoint cache-line-aligned slots or atomics.
unsafe impl Sync for ShmRegion {}

impl ShmRegion {
    fn new(name: &str, len: usize) -> io::Result<Self> {
        let cname = CString::new(name).expect("valid C string");
        // SAFETY: `memfd_create` is safe with a valid NUL-terminated name.
        let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a newly created valid file descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: `ftruncate` sizes the new memfd to `len` bytes.
        let rc = unsafe { libc::ftruncate(owned.as_raw_fd(), len as libc::off_t) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Mapping `owned` for `len` bytes with `MAP_SHARED` yields a valid region.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                owned.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // Pre-fault pages so benchmark measures IPC, not first-touch page faults.
        let page_size = 4096usize;
        for off in (0..len).step_by(page_size) {
            // SAFETY: `off < len` is within the mapped region.
            unsafe { ptr.cast::<u8>().add(off).write_volatile(0) };
        }
        Ok(Self {
            ptr: ptr.cast::<u8>(),
            len,
            _fd: owned,
        })
    }

    fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }
}

impl Drop for ShmRegion {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was mapped with `mmap` of size `self.len`.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

/// Touch first and last 8 bytes of a payload buffer to verify cross-process visibility.
#[inline]
unsafe fn write_tags(buf: *mut u8, len: usize, tag: u64) {
    let bytes = tag.to_le_bytes();
    // SAFETY: Caller ensures `buf` points to at least `len >= 8` writable bytes.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), buf, 8);
        if len >= 16 {
            ptr::copy_nonoverlapping(bytes.as_ptr(), buf.add(len - 8), 8);
        }
    }
}

#[inline]
unsafe fn read_first_tag(buf: *const u8) -> u64 {
    let mut bytes = [0u8; 8];
    // SAFETY: Caller ensures `buf` points to at least 8 readable bytes.
    unsafe {
        ptr::copy_nonoverlapping(buf, bytes.as_mut_ptr(), 8);
    }
    u64::from_le_bytes(bytes)
}

#[inline]
unsafe fn read_last_tag(buf: *const u8, len: usize) -> u64 {
    let mut bytes = [0u8; 8];
    let off = if len >= 16 { len - 8 } else { 0 };
    // SAFETY: Caller ensures `buf` points to at least `len >= 8` readable bytes.
    unsafe {
        ptr::copy_nonoverlapping(buf.add(off), bytes.as_mut_ptr(), 8);
    }
    u64::from_le_bytes(bytes)
}

#[inline]
fn futex_wait(addr: &AtomicU32, expected: u32) {
    // SAFETY: `addr` is a valid aligned `AtomicU32` in shared memory; every variadic integer
    // argument is widened to `libc::c_long` for x86-64/AArch64/musl ABI portability.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            addr as *const AtomicU32 as *const u32,
            libc::FUTEX_WAIT as libc::c_long,
            expected as libc::c_long,
            ptr::null::<libc::timespec>(),
            ptr::null::<u32>(),
            0 as libc::c_long,
        );
    }
}

#[inline]
fn futex_wake(addr: &AtomicU32, count: i32) {
    // SAFETY: `addr` is a valid aligned `AtomicU32` in shared memory; every variadic integer
    // argument is widened to `libc::c_long` for x86-64/AArch64/musl ABI portability.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            addr as *const AtomicU32 as *const u32,
            libc::FUTEX_WAKE as libc::c_long,
            count as libc::c_long,
            ptr::null::<libc::timespec>(),
            ptr::null::<u32>(),
            0 as libc::c_long,
        );
    }
}

/// Fork helper: passes `state` to `child_fn` in the child process (exiting 0)
/// and to `parent_fn` in the parent process, reaping the child before returning.
fn run_forked<S, FChild, FParent, R>(state: S, child_fn: FChild, parent_fn: FParent) -> R
where
    FChild: FnOnce(S),
    FParent: FnOnce(S) -> R,
{
    // SAFETY: Called from the single-threaded benchmark orchestrator before spawning threads.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed: {}", io::Error::last_os_error());
    if pid == 0 {
        child_fn(state);
        // SAFETY: Terminate child immediately without running parent destructors.
        unsafe { libc::_exit(0) };
    }
    let result = parent_fn(state);
    let mut status: libc::c_int = 0;
    // SAFETY: Reaping the exact child PID we just forked.
    let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
    assert_eq!(waited, pid, "waitpid failed");
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "child process exited abnormally: status={status}"
    );
    result
}

// ============================================================================
// Transport 1: Framed UDS + Shared Arena (zero-copy payload)
// ============================================================================

fn encode_hdr(corr_id: u64, offset: u64, len: u32, status: i32) -> [u8; CONTROL_HDR_LEN] {
    let mut buf = [0u8; CONTROL_HDR_LEN];
    buf[0..4].copy_from_slice(b"RVGI");
    buf[4..8].copy_from_slice(&1u32.to_le_bytes());
    buf[8..16].copy_from_slice(&corr_id.to_le_bytes());
    buf[16..24].copy_from_slice(&offset.to_le_bytes());
    buf[24..28].copy_from_slice(&len.to_le_bytes());
    buf[28..32].copy_from_slice(&status.to_le_bytes());
    buf
}

fn decode_hdr(buf: &[u8; CONTROL_HDR_LEN]) -> (u64, u64, u32, i32) {
    let corr_id = u64::from_le_bytes(buf[8..16].try_into().unwrap());
    let offset = u64::from_le_bytes(buf[16..24].try_into().unwrap());
    let len = u32::from_le_bytes(buf[24..28].try_into().unwrap());
    let status = i32::from_le_bytes(buf[28..32].try_into().unwrap());
    (corr_id, offset, len, status)
}

/// Leader-follower multiplexed UDS client state (zero extra thread wakeup when C == 1).
struct UdsClientMux {
    writer: Mutex<UnixStream>,
    reader_fd: RawFd,
    state: Mutex<MuxState>,
    cv: Condvar,
    next_corr: AtomicU64,
}

struct MuxState {
    reader_active: bool,
    completed: HashMap<u64, i32>,
}

impl UdsClientMux {
    fn new(stream: UnixStream) -> io::Result<Self> {
        let reader_fd = stream.as_raw_fd();
        Ok(Self {
            writer: Mutex::new(stream),
            reader_fd,
            state: Mutex::new(MuxState {
                reader_active: false,
                completed: HashMap::new(),
            }),
            cv: Condvar::new(),
            next_corr: AtomicU64::new(1),
        })
    }

    fn call_arena(&self, offset: u64, len: u32) -> i32 {
        let corr = self.next_corr.fetch_add(1, Ordering::Relaxed);
        let hdr = encode_hdr(corr, offset, len, 0);
        {
            let mut w = self.writer.lock().unwrap();
            w.write_all(&hdr).unwrap();
        }
        self.wait_reply_hdr(corr)
    }

    fn wait_reply_hdr(&self, corr: u64) -> i32 {
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(status) = st.completed.remove(&corr) {
                return status;
            }
            if !st.reader_active {
                st.reader_active = true;
                drop(st);
                let mut buf = [0u8; CONTROL_HDR_LEN];
                read_exact_fd(self.reader_fd, &mut buf).unwrap();
                let (got_corr, _, _, status) = decode_hdr(&buf);
                st = self.state.lock().unwrap();
                st.reader_active = false;
                if got_corr == corr {
                    self.cv.notify_all();
                    return status;
                }
                st.completed.insert(got_corr, status);
                self.cv.notify_all();
            } else {
                st = self.cv.wait(st).unwrap();
            }
        }
    }
}

fn read_exact_fd(fd: RawFd, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        // SAFETY: `fd` is a valid open socket and `buf` is a valid mutable slice.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
        }
        buf = &mut buf[n as usize..];
    }
    Ok(())
}

fn write_all_fd(fd: RawFd, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        // SAFETY: `fd` is a valid open socket and `buf` is a valid slice.
        let n = unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), libc::MSG_NOSIGNAL) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        buf = &buf[n as usize..];
    }
    Ok(())
}

fn bench_uds_arena(
    arena: &Arc<ShmRegion>,
    payload_size: usize,
    concurrency: usize,
    use_worker_pool: bool,
) -> BenchResult {
    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    let arena_for_child = Arc::clone(arena);

    run_forked(
        (client_sock, server_sock),
        move |(client_sock, server_sock)| {
            drop(client_sock);
            let sfd = server_sock.as_raw_fd();
            if !use_worker_pool {
                let mut buf = [0u8; CONTROL_HDR_LEN];
                while read_exact_fd(sfd, &mut buf).is_ok() {
                    let (corr, off, len, _) = decode_hdr(&buf);
                    let p = unsafe { arena_for_child.as_ptr().add(off as usize) };
                    let tag = unsafe { read_first_tag(p) };
                    unsafe { write_tags(p, len as usize, tag ^ TRANSFORM_XOR) };
                    let reply = encode_hdr(corr, off, len, 0);
                    write_all_fd(sfd, &reply).unwrap();
                }
            } else {
                // Realistic broker: reader thread dispatches to bounded worker pool.
                let workers = concurrency.max(8);
                let queue = Arc::new((Mutex::new(Vec::<(u64, u64, u32)>::new()), Condvar::new()));
                let done = Arc::new(AtomicBool::new(false));
                let write_lock = Arc::new(Mutex::new(()));
                let mut handles = Vec::with_capacity(workers);
                for _ in 0..workers {
                    let q = Arc::clone(&queue);
                    let d = Arc::clone(&done);
                    let wl = Arc::clone(&write_lock);
                    let a = Arc::clone(&arena_for_child);
                    handles.push(thread::spawn(move || {
                        loop {
                            let item = {
                                let (lock, cv) = &*q;
                                let mut g = lock.lock().unwrap();
                                while g.is_empty() && !d.load(Ordering::Acquire) {
                                    g = cv.wait(g).unwrap();
                                }
                                if let Some(it) = g.pop() {
                                    it
                                } else {
                                    break;
                                }
                            };
                            let (corr, off, len) = item;
                            let p = unsafe { a.as_ptr().add(off as usize) };
                            let tag = unsafe { read_first_tag(p) };
                            unsafe { write_tags(p, len as usize, tag ^ TRANSFORM_XOR) };
                            let reply = encode_hdr(corr, off, len, 0);
                            let _wg = wl.lock().unwrap();
                            write_all_fd(sfd, &reply).unwrap();
                        }
                    }));
                }

                let mut buf = [0u8; CONTROL_HDR_LEN];
                while read_exact_fd(sfd, &mut buf).is_ok() {
                    let (corr, off, len, _) = decode_hdr(&buf);
                    let (lock, cv) = &*queue;
                    let mut g = lock.lock().unwrap();
                    g.push((corr, off, len));
                    cv.notify_one();
                }
                done.store(true, Ordering::Release);
                queue.1.notify_all();
                for h in handles {
                    h.join().unwrap();
                }
            }
        },
        move |(client_sock, server_sock)| {
            drop(server_sock);
            let mux = Arc::new(UdsClientMux::new(client_sock).unwrap());
            let ops = ops_for_config(payload_size, concurrency);
            let warmup = warmup_for_config(payload_size);
            let barrier = Arc::new(std::sync::Barrier::new(concurrency + 1));

            let mut handles = Vec::with_capacity(concurrency);
            for tid in 0..concurrency {
                let m = Arc::clone(&mux);
                let a = Arc::clone(arena);
                let b = Arc::clone(&barrier);
                handles.push(thread::spawn(move || {
                    let slot_off = (tid * ARENA_SLOT_STRIDE) as u64;
                    let ptr = unsafe { a.as_ptr().add(slot_off as usize) };
                    for i in 0..warmup {
                        let tag = ((tid as u64) << 32) | i as u64;
                        unsafe { write_tags(ptr, payload_size, tag) };
                        let st = m.call_arena(slot_off, payload_size as u32);
                        assert_eq!(st, 0);
                        assert_eq!(
                            unsafe { read_last_tag(ptr, payload_size) },
                            tag ^ TRANSFORM_XOR
                        );
                    }
                    b.wait();
                    let mut lats = Vec::with_capacity(ops);
                    for i in 0..ops {
                        let tag = ((tid as u64) << 32) | (i as u64 + 100_000);
                        let t0 = Instant::now();
                        unsafe { write_tags(ptr, payload_size, tag) };
                        let st = m.call_arena(slot_off, payload_size as u32);
                        let dt = t0.elapsed().as_nanos() as u64;
                        assert_eq!(st, 0);
                        assert_eq!(
                            unsafe { read_last_tag(ptr, payload_size) },
                            tag ^ TRANSFORM_XOR
                        );
                        lats.push(dt);
                    }
                    lats
                }));
            }

            barrier.wait();
            let t_start = Instant::now();
            let mut all_lats = Vec::with_capacity(ops * concurrency);
            for h in handles {
                all_lats.extend(h.join().unwrap());
            }
            let elapsed = t_start.elapsed().as_secs_f64();
            drop(mux);
            compute_stats(all_lats, elapsed, payload_size)
        },
    )
}

// ============================================================================
// Transport 2: Decoupled-Slot Lock-Free Vyukov SHM Ring + Linux Futex + Arena
// ============================================================================

const SLOT_IDLE: u32 = 0;
const SLOT_SUBMITTED: u32 = 1;
const SLOT_DONE: u32 = 2;

const WAIT_NONE: u32 = 0;
const WAIT_SLEEPING: u32 = 1;
const WAIT_DONE: u32 = 2;

#[repr(C, align(64))]
struct QueueCell {
    seq: AtomicU64,
    slot_idx: AtomicU32,
    _pad: [u32; 13],
}

#[repr(C, align(64))]
struct RingSlot {
    state: AtomicU32,
    done_futex: AtomicU32,
    len: AtomicU32,
    status: AtomicU32,
    offset: AtomicU64,
    _pad: [u32; 10],
}

#[repr(C, align(64))]
struct ShmRingHeader {
    shutdown: AtomicU32,
    submit_seq: AtomicU32,
    server_sleepers: AtomicU32,
    _pad0: [u32; 13],
    free_bitmap: AtomicU64,
    _pad_bm: [u64; 7],
    prod_tail: AtomicU64,
    _pad1: [u64; 7],
    cons_head: AtomicU64,
    _pad2: [u64; 7],
    queue: [QueueCell; RING_CAPACITY],
    slots: [RingSlot; RING_CAPACITY],
}

fn init_ring(hdr: &ShmRingHeader) {
    hdr.free_bitmap.store(u64::MAX, Ordering::Relaxed);
    for (i, cell) in hdr.queue.iter().enumerate() {
        cell.seq.store(i as u64, Ordering::Relaxed);
        cell.slot_idx.store(0, Ordering::Relaxed);
    }
    for slot in &hdr.slots {
        slot.state.store(SLOT_IDLE, Ordering::Relaxed);
        slot.done_futex.store(WAIT_NONE, Ordering::Relaxed);
    }
    std::sync::atomic::fence(Ordering::Release);
}

fn has_queued_work(hdr: &ShmRingHeader) -> bool {
    for _ in 0..8 {
        let pos = hdr.cons_head.load(Ordering::SeqCst);
        let cell = &hdr.queue[(pos as usize) & RING_MASK];
        let seq = cell.seq.load(Ordering::SeqCst);
        let diff = (seq as i64).wrapping_sub(pos.wrapping_add(1) as i64);
        if diff == 0 {
            return true;
        }
        if diff < 0 {
            return false;
        }
    }
    false
}

#[derive(Clone, Copy)]
enum SpinMode {
    Iters(u32),
    Time(Duration),
}

#[inline]
fn spin_until(mode: SpinMode, mut stop: impl FnMut() -> bool) -> bool {
    match mode {
        SpinMode::Iters(n) => {
            for _ in 0..n {
                if stop() {
                    return true;
                }
                std::hint::spin_loop();
            }
            false
        }
        SpinMode::Time(budget) => {
            if budget.is_zero() {
                return false;
            }
            if stop() {
                return true;
            }
            let start = Instant::now();
            let mut iter = 0u32;
            loop {
                std::hint::spin_loop();
                if stop() {
                    return true;
                }
                iter = iter.wrapping_add(1);
                if iter & (SPIN_CLOCK_STRIDE - 1) == 0 && start.elapsed() >= budget {
                    return false;
                }
            }
        }
    }
}

fn bench_shm_futex(
    arena: &Arc<ShmRegion>,
    payload_size: usize,
    concurrency: usize,
    spin: SpinMode,
) -> BenchResult {
    let ring_size = std::mem::size_of::<ShmRingHeader>();
    let ring_shm = Arc::new(ShmRegion::new("gpuio_bench_ring", ring_size).unwrap());
    // SAFETY: `ring_shm` is zeroed, page-aligned, and sized for `ShmRingHeader`.
    init_ring(unsafe { &*(ring_shm.as_ptr() as *const ShmRingHeader) });
    let ring_for_child = Arc::clone(&ring_shm);
    let arena_for_child = Arc::clone(arena);

    run_forked(
        (),
        move |()| {
            let workers = concurrency.max(8);
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                let r = Arc::clone(&ring_for_child);
                let a = Arc::clone(&arena_for_child);
                handles.push(thread::spawn(move || {
                    let hdr = unsafe { &*(r.as_ptr() as *const ShmRingHeader) };
                    loop {
                        let pos = hdr.cons_head.load(Ordering::Relaxed);
                        let cell = &hdr.queue[(pos as usize) & RING_MASK];
                        let seq = cell.seq.load(Ordering::Acquire);
                        let diff = (seq as i64).wrapping_sub(pos.wrapping_add(1) as i64);
                        if diff == 0 {
                            if hdr
                                .cons_head
                                .compare_exchange_weak(
                                    pos,
                                    pos.wrapping_add(1),
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                )
                                .is_ok()
                            {
                                let slot_idx = cell.slot_idx.load(Ordering::Relaxed) as usize;
                                // Immediately release submission cell before running work.
                                cell.seq.store(
                                    pos.wrapping_add(RING_CAPACITY as u64),
                                    Ordering::Release,
                                );
                                let slot = &hdr.slots[slot_idx];
                                let off = slot.offset.load(Ordering::Relaxed);
                                let len = slot.len.load(Ordering::Relaxed);
                                let p = unsafe { a.as_ptr().add(off as usize) };
                                let tag = unsafe { read_first_tag(p) };
                                unsafe { write_tags(p, len as usize, tag ^ TRANSFORM_XOR) };
                                slot.status.store(0, Ordering::Relaxed);
                                slot.state.store(SLOT_DONE, Ordering::SeqCst);
                                let prev = slot.done_futex.swap(WAIT_DONE, Ordering::SeqCst);
                                if prev == WAIT_SLEEPING {
                                    futex_wake(&slot.done_futex, 1);
                                }
                                continue;
                            }
                            continue;
                        }
                        if diff > 0 {
                            std::hint::spin_loop();
                            continue;
                        }
                        if hdr.shutdown.load(Ordering::SeqCst) != 0 {
                            break;
                        }
                        if spin_until(spin, || {
                            has_queued_work(hdr) || hdr.shutdown.load(Ordering::SeqCst) != 0
                        }) {
                            continue;
                        }
                        let seq_word = hdr.submit_seq.load(Ordering::SeqCst);
                        if has_queued_work(hdr) || hdr.shutdown.load(Ordering::SeqCst) != 0 {
                            continue;
                        }
                        hdr.server_sleepers.fetch_add(1, Ordering::SeqCst);
                        if !has_queued_work(hdr)
                            && hdr.shutdown.load(Ordering::SeqCst) == 0
                            && hdr.submit_seq.load(Ordering::SeqCst) == seq_word
                        {
                            futex_wait(&hdr.submit_seq, seq_word);
                        }
                        hdr.server_sleepers.fetch_sub(1, Ordering::SeqCst);
                    }
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
        },
        move |()| {
            let hdr_ptr = ring_shm.as_ptr() as *const ShmRingHeader;
            let ops = ops_for_config(payload_size, concurrency);
            let warmup = warmup_for_config(payload_size);
            let barrier = Arc::new(std::sync::Barrier::new(concurrency + 1));

            let mut handles = Vec::with_capacity(concurrency);
            for tid in 0..concurrency {
                let r = Arc::clone(&ring_shm);
                let a = Arc::clone(arena);
                let b = Arc::clone(&barrier);
                handles.push(thread::spawn(move || {
                    let hdr = unsafe { &*(r.as_ptr() as *const ShmRingHeader) };
                    let slot_off = (tid * ARENA_SLOT_STRIDE) as u64;
                    let ptr = unsafe { a.as_ptr().add(slot_off as usize) };

                    let submit_and_wait = |off: u64, len: u32| -> u32 {
                        let slot_idx = loop {
                            let bm = hdr.free_bitmap.load(Ordering::Acquire);
                            if bm == 0 {
                                thread::yield_now();
                                continue;
                            }
                            let idx = bm.trailing_zeros() as usize;
                            let mask = 1u64 << idx;
                            if hdr
                                .free_bitmap
                                .compare_exchange_weak(
                                    bm,
                                    bm & !mask,
                                    Ordering::AcqRel,
                                    Ordering::Relaxed,
                                )
                                .is_ok()
                            {
                                break idx;
                            }
                        };
                        let slot = &hdr.slots[slot_idx];
                        let slot_mask = 1u64 << slot_idx;
                        slot.offset.store(off, Ordering::Relaxed);
                        slot.len.store(len, Ordering::Relaxed);
                        slot.done_futex.store(WAIT_NONE, Ordering::Relaxed);
                        slot.state.store(SLOT_SUBMITTED, Ordering::Release);

                        loop {
                            let pos = hdr.prod_tail.load(Ordering::Relaxed);
                            let cell = &hdr.queue[(pos as usize) & RING_MASK];
                            let seq = cell.seq.load(Ordering::Acquire);
                            let diff = (seq as i64).wrapping_sub(pos as i64);
                            if diff == 0 {
                                if hdr
                                    .prod_tail
                                    .compare_exchange_weak(
                                        pos,
                                        pos.wrapping_add(1),
                                        Ordering::Relaxed,
                                        Ordering::Relaxed,
                                    )
                                    .is_ok()
                                {
                                    cell.slot_idx.store(slot_idx as u32, Ordering::Relaxed);
                                    cell.seq.store(pos.wrapping_add(1), Ordering::Release);
                                    break;
                                }
                            } else if diff < 0 {
                                thread::yield_now();
                            }
                        }

                        hdr.submit_seq.fetch_add(1, Ordering::SeqCst);
                        if hdr.server_sleepers.load(Ordering::SeqCst) > 0 {
                            futex_wake(&hdr.submit_seq, 1);
                        }

                        if spin_until(spin, || slot.state.load(Ordering::Acquire) == SLOT_DONE) {
                            let st = slot.status.load(Ordering::Relaxed);
                            slot.state.store(SLOT_IDLE, Ordering::Release);
                            hdr.free_bitmap.fetch_or(slot_mask, Ordering::Release);
                            return st;
                        }
                        loop {
                            if slot.state.load(Ordering::Acquire) == SLOT_DONE {
                                let st = slot.status.load(Ordering::Relaxed);
                                slot.state.store(SLOT_IDLE, Ordering::Release);
                                hdr.free_bitmap.fetch_or(slot_mask, Ordering::Release);
                                return st;
                            }
                            if slot.done_futex.load(Ordering::SeqCst) == WAIT_NONE {
                                let _ = slot.done_futex.compare_exchange(
                                    WAIT_NONE,
                                    WAIT_SLEEPING,
                                    Ordering::SeqCst,
                                    Ordering::SeqCst,
                                );
                            }
                            if slot.state.load(Ordering::SeqCst) != SLOT_DONE
                                && slot.done_futex.load(Ordering::SeqCst) == WAIT_SLEEPING
                            {
                                futex_wait(&slot.done_futex, WAIT_SLEEPING);
                            }
                        }
                    };

                    for i in 0..warmup {
                        let tag = ((tid as u64) << 32) | i as u64;
                        unsafe { write_tags(ptr, payload_size, tag) };
                        let st = submit_and_wait(slot_off, payload_size as u32);
                        assert_eq!(st, 0);
                        assert_eq!(
                            unsafe { read_last_tag(ptr, payload_size) },
                            tag ^ TRANSFORM_XOR
                        );
                    }
                    b.wait();
                    let mut lats = Vec::with_capacity(ops);
                    for i in 0..ops {
                        let tag = ((tid as u64) << 32) | (i as u64 + 100_000);
                        let t0 = Instant::now();
                        unsafe { write_tags(ptr, payload_size, tag) };
                        let st = submit_and_wait(slot_off, payload_size as u32);
                        let dt = t0.elapsed().as_nanos() as u64;
                        assert_eq!(st, 0);
                        assert_eq!(
                            unsafe { read_last_tag(ptr, payload_size) },
                            tag ^ TRANSFORM_XOR
                        );
                        lats.push(dt);
                    }
                    lats
                }));
            }

            barrier.wait();
            let t_start = Instant::now();
            let mut all_lats = Vec::with_capacity(ops * concurrency);
            for h in handles {
                all_lats.extend(h.join().unwrap());
            }
            let elapsed = t_start.elapsed().as_secs_f64();

            // Signal server shutdown and wake all workers.
            let hdr = unsafe { &*hdr_ptr };
            hdr.shutdown.store(1, Ordering::SeqCst);
            hdr.submit_seq.fetch_add(1, Ordering::SeqCst);
            futex_wake(&hdr.submit_seq, i32::MAX);

            compute_stats(all_lats, elapsed, payload_size)
        },
    )
}

// ============================================================================
// Transport 3: Baseline copying full ioctl payload over UDS (no shared arena)
// ============================================================================

struct UdsCopyMux {
    writer: Mutex<UnixStream>,
    reader_fd: RawFd,
    state: Mutex<CopyMuxState>,
    cv: Condvar,
    next_corr: AtomicU64,
}

struct CopyMuxState {
    reader_active: bool,
    completed: HashMap<u64, Vec<u8>>,
}

impl UdsCopyMux {
    fn new(stream: UnixStream) -> Self {
        let reader_fd = stream.as_raw_fd();
        Self {
            writer: Mutex::new(stream),
            reader_fd,
            state: Mutex::new(CopyMuxState {
                reader_active: false,
                completed: HashMap::new(),
            }),
            cv: Condvar::new(),
            next_corr: AtomicU64::new(1),
        }
    }

    fn call_copy(&self, payload: &[u8]) -> Vec<u8> {
        let corr = self.next_corr.fetch_add(1, Ordering::Relaxed);
        let hdr = encode_hdr(corr, 0, payload.len() as u32, 0);
        {
            let mut w = self.writer.lock().unwrap();
            w.write_all(&hdr).unwrap();
            w.write_all(payload).unwrap();
        }
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(reply) = st.completed.remove(&corr) {
                return reply;
            }
            if !st.reader_active {
                st.reader_active = true;
                drop(st);
                let mut hbuf = [0u8; CONTROL_HDR_LEN];
                read_exact_fd(self.reader_fd, &mut hbuf).unwrap();
                let (got_corr, _, len, _) = decode_hdr(&hbuf);
                let mut pbuf = vec![0u8; len as usize];
                read_exact_fd(self.reader_fd, &mut pbuf).unwrap();
                st = self.state.lock().unwrap();
                st.reader_active = false;
                if got_corr == corr {
                    self.cv.notify_all();
                    return pbuf;
                }
                st.completed.insert(got_corr, pbuf);
                self.cv.notify_all();
            } else {
                st = self.cv.wait(st).unwrap();
            }
        }
    }
}

fn bench_uds_copy(payload_size: usize, concurrency: usize) -> BenchResult {
    let (client_sock, server_sock) = UnixStream::pair().unwrap();

    run_forked(
        (client_sock, server_sock),
        move |(client_sock, mut server_sock)| {
            drop(client_sock);
            let mut hbuf = [0u8; CONTROL_HDR_LEN];
            let mut pbuf = vec![0u8; payload_size];
            while server_sock.read_exact(&mut hbuf).is_ok() {
                let (corr, _, len, _) = decode_hdr(&hbuf);
                pbuf.resize(len as usize, 0);
                server_sock.read_exact(&mut pbuf).unwrap();
                let tag = u64::from_le_bytes(pbuf[0..8].try_into().unwrap());
                let out = (tag ^ TRANSFORM_XOR).to_le_bytes();
                pbuf[0..8].copy_from_slice(&out);
                if pbuf.len() >= 16 {
                    let tail = pbuf.len() - 8;
                    pbuf[tail..].copy_from_slice(&out);
                }
                let reply = encode_hdr(corr, 0, len, 0);
                server_sock.write_all(&reply).unwrap();
                server_sock.write_all(&pbuf).unwrap();
            }
        },
        move |(client_sock, server_sock)| {
            drop(server_sock);
            let mux = Arc::new(UdsCopyMux::new(client_sock));
            let ops = ops_for_config(payload_size, concurrency);
            let warmup = warmup_for_config(payload_size);
            let barrier = Arc::new(std::sync::Barrier::new(concurrency + 1));

            let mut handles = Vec::with_capacity(concurrency);
            for tid in 0..concurrency {
                let m = Arc::clone(&mux);
                let b = Arc::clone(&barrier);
                handles.push(thread::spawn(move || {
                    let mut buf = vec![0u8; payload_size];
                    for i in 0..warmup {
                        let tag = ((tid as u64) << 32) | i as u64;
                        buf[0..8].copy_from_slice(&tag.to_le_bytes());
                        if payload_size >= 16 {
                            buf[payload_size - 8..].copy_from_slice(&tag.to_le_bytes());
                        }
                        let resp = m.call_copy(&buf);
                        let got = u64::from_le_bytes(
                            resp[resp.len().saturating_sub(8)..].try_into().unwrap(),
                        );
                        assert_eq!(got, tag ^ TRANSFORM_XOR);
                    }
                    b.wait();
                    let mut lats = Vec::with_capacity(ops);
                    for i in 0..ops {
                        let tag = ((tid as u64) << 32) | (i as u64 + 100_000);
                        let t0 = Instant::now();
                        buf[0..8].copy_from_slice(&tag.to_le_bytes());
                        if payload_size >= 16 {
                            buf[payload_size - 8..].copy_from_slice(&tag.to_le_bytes());
                        }
                        let resp = m.call_copy(&buf);
                        let dt = t0.elapsed().as_nanos() as u64;
                        let got = u64::from_le_bytes(
                            resp[resp.len().saturating_sub(8)..].try_into().unwrap(),
                        );
                        assert_eq!(got, tag ^ TRANSFORM_XOR);
                        lats.push(dt);
                    }
                    lats
                }));
            }

            barrier.wait();
            let t_start = Instant::now();
            let mut all_lats = Vec::with_capacity(ops * concurrency);
            for h in handles {
                all_lats.extend(h.join().unwrap());
            }
            let elapsed = t_start.elapsed().as_secs_f64();
            drop(mux);
            compute_stats(all_lats, elapsed, payload_size)
        },
    )
}

fn fmt_size(sz: usize) -> String {
    if sz >= 1024 * 1024 {
        format!("{} MiB", sz / (1024 * 1024))
    } else if sz >= 1024 {
        format!("{} KiB", sz / 1024)
    } else {
        format!("{sz} B")
    }
}

const DEFAULT_BUDGETS_US: &[u64] = &[2, 5, 10, 20, 50, 100, 200];

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> io::Result<Self> {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-ipc-bench-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn parse_schedstat_ns(path: &Path, text: &str) -> io::Result<u64> {
    text.split_whitespace()
        .next()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("empty {}", path.display()),
            )
        })?
        .parse::<u64>()
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("parse {}: {e}", path.display()),
            )
        })
}

fn read_schedstat_ns(path: &Path) -> io::Result<u64> {
    let text = fs::read_to_string(path)?;
    parse_schedstat_ns(path, &text)
}

fn thread_cpu_ns() -> u64 {
    let path = Path::new("/proc/thread-self/schedstat");
    read_schedstat_ns(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn process_cpu_ns(pid: u32) -> io::Result<u64> {
    let dir = format!("/proc/{pid}/task");
    let mut sum = 0u64;
    let mut read_any = false;
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path().join("schedstat");
        match read_schedstat_ns(&path) {
            Ok(ns) => {
                sum = sum.saturating_add(ns);
                read_any = true;
            }
            Err(e)
                if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            }
            Err(e) => return Err(e),
        }
    }
    if !read_any {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no live threads in {dir}"),
        ));
    }
    Ok(sum)
}

fn parse_u64_list(raw: &str) -> Vec<u64> {
    raw.split(',')
        .map(|s| s.trim().parse::<u64>().expect("valid u64 budget"))
        .collect()
}

fn run_clock_cost() {
    const ITERS: u64 = 1_000_000;
    const ROUNDS: usize = 5;
    let atom = AtomicU32::new(0);

    println!("clock_cost iters={ITERS} rounds={ROUNDS}");
    for r in 1..=ROUNDS {
        let t0 = Instant::now();
        for _ in 0..ITERS {
            black_box(Instant::now());
        }
        let clock_ns = t0.elapsed().as_nanos() as f64 / ITERS as f64;

        let t1 = Instant::now();
        for _ in 0..ITERS {
            let _ = black_box(atom.load(Ordering::Acquire));
            std::hint::spin_loop();
        }
        let spin_ns = t1.elapsed().as_nanos() as f64 / ITERS as f64;

        println!("round={r} instant_now_ns={clock_ns:.2} spin_iter_ns={spin_ns:.2}");
    }

    println!("\nstride_sweep iters={ITERS}");
    println!("{:<8} {:>12} {:>14}", "stride", "ns/iter", "ns/stride");
    let huge = Duration::from_secs(3600);
    for &stride in &[1u32, 4, 8, 16, 32, 64, 128] {
        let mask = stride - 1;
        let t0 = Instant::now();
        let mut iter = 0u32;
        for _ in 0..ITERS {
            std::hint::spin_loop();
            if black_box(atom.load(Ordering::Acquire)) != 0 {
                break;
            }
            iter = iter.wrapping_add(1);
            if (iter & mask) == 0 && t0.elapsed() >= huge {
                break;
            }
        }
        let ns_per_iter = t0.elapsed().as_nanos() as f64 / ITERS as f64;
        println!(
            "{:<8} {:>12.2} {:>14.1}",
            stride,
            ns_per_iter,
            ns_per_iter * f64::from(stride)
        );
    }
}

fn spawn_ready_child(args: &[&str]) -> ChildGuard {
    let exe = std::env::current_exe().expect("current_exe");
    let child = Command::new(exe)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {:?}: {e}", args.first().copied().unwrap_or("")));
    let mut guard = ChildGuard(Some(child));
    let stdout = guard.0.as_mut().unwrap().stdout.take().unwrap();
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read READY");
    assert!(
        line.starts_with("READY"),
        "child {:?} failed to start: {line:?}",
        args.first().copied().unwrap_or("")
    );
    guard
}

fn for_each_spin_case(
    budgets_us: &[u64],
    mut build_args: impl FnMut(&str, Option<u64>) -> Vec<String>,
) {
    let exe = std::env::current_exe().expect("current_exe");
    let cases = std::iter::once(("iters=256".to_string(), None)).chain(
        budgets_us
            .iter()
            .map(|&us| (format!("{us}us"), Some(us * 1000))),
    );
    for (label, ns) in cases {
        let args = build_args(&label, ns);
        let mut cmd = Command::new(&exe);
        cmd.args(&args)
            .env_remove("RVISOR_GPUIO_SPIN")
            .env_remove("RVISOR_GPUIO_SPIN_NS");
        match ns {
            None => cmd.env("RVISOR_GPUIO_SPIN", "256"),
            Some(v) => cmd.env("RVISOR_GPUIO_SPIN_NS", v.to_string()),
        };
        let status = cmd.status().expect("run spin child");
        assert!(
            status.success(),
            "{} failed for {label}",
            args.first().map(String::as_str).unwrap_or("child")
        );
    }
}

fn run_fn_broker_child(socket: &str, workers: usize) {
    let mut cfg = BrokerConfig::new(socket);
    cfg.workers = workers;
    cfg.arena_base = 0x0000_3950_0000_0000;
    cfg.arena_size = 4 * 1024 * 1024;
    let server = BrokerServer::bind_with_executor(
        cfg,
        Arc::new(FnExecutor(|_fd: i32, req: u64, _block: &mut [u8]| {
            if req > 0 {
                let t0 = Instant::now();
                let wait = Duration::from_nanos(req);
                while t0.elapsed() < wait {
                    std::hint::spin_loop();
                }
            }
            Ok(0)
        })),
    )
    .expect("bind fn broker");
    println!("READY");
    let _ = io::stdout().flush();
    let _ = server.run();
}

fn run_ring_bench_child(label: &str) {
    let dir = TempDir::new("ring-bench").expect("tempdir");
    let socket = dir.0.join("broker.sock");
    let socket_str = socket.to_string_lossy();
    let _broker = spawn_ready_child(&["--fn-broker-child", &socket_str, "8"]);
    let client = BrokerClient::connect(&socket).expect("connect broker");
    let (r, _w) = io::pipe().expect("pipe");
    let r = OwnedFd::from(r);
    let bfd = client.import_fd(r.as_fd()).expect("import fd");

    for &(delay_us, iters) in &[(0u64, 4_000usize), (8u64, 2_000usize), (25u64, 1_000usize)] {
        let delay_ns = delay_us * 1000;
        for _ in 0..200 {
            client.ioctl(bfd, delay_ns, 0, 0).expect("warmup ioctl");
        }
        let mut lats = Vec::with_capacity(iters);
        let t_all = Instant::now();
        for _ in 0..iters {
            let t0 = Instant::now();
            client.ioctl(bfd, delay_ns, 0, 0).expect("timed ioctl");
            lats.push(t0.elapsed().as_nanos() as u64);
        }
        let stats = compute_stats(lats, t_all.elapsed().as_secs_f64(), 64);
        println!(
            "{:<12} {:>7} {:>10.2} {:>10.2} {:>10.2} {:>10.0}",
            label,
            format!("{delay_us}us"),
            stats.p50_us,
            stats.p95_us,
            stats.p99_us,
            stats.ops_per_sec
        );
    }
}

fn run_spin_sweep(budgets_us: &[u64]) {
    let arena = Arc::new(ShmRegion::new("gpuio_bench_arena", ARENA_SIZE).unwrap());
    println!("spin_sweep_shm_futex payload=64B stride={SPIN_CLOCK_STRIDE}");
    println!(
        "{:<12} {:>5} {:>10} {:>10} {:>10} {:>12}",
        "budget", "conc", "p50_us", "p95_us", "p99_us", "ops/s"
    );
    let mut modes: Vec<(String, SpinMode)> = vec![("iters=256".into(), SpinMode::Iters(256))];
    for &us in budgets_us {
        modes.push((format!("{us}us"), SpinMode::Time(Duration::from_micros(us))));
    }
    for &conc in &[1usize, 4usize] {
        for (label, mode) in &modes {
            let r = bench_shm_futex(&arena, 64, conc, *mode);
            println!(
                "{:<12} {:>5} {:>10.2} {:>10.2} {:>10.2} {:>12.0}",
                label, conc, r.p50_us, r.p95_us, r.p99_us, r.ops_per_sec
            );
        }
    }

    println!("\nspin_sweep_ioctl_ring two_process_broker stride={SPIN_CLOCK_STRIDE}");
    println!(
        "{:<12} {:>7} {:>10} {:>10} {:>10} {:>10}",
        "budget", "work", "p50_us", "p95_us", "p99_us", "ops/s"
    );
    for_each_spin_case(budgets_us, |label, _| {
        vec!["--ring-bench-child".to_string(), label.to_string()]
    });
}

fn run_broker_idle_child(socket: &str) {
    let args = [
        "--socket".to_string(),
        socket.to_string(),
        "--workers".to_string(),
        "8".to_string(),
        "--allow-prefix".to_string(),
        "/dev".to_string(),
        "--arena-base".to_string(),
        format!("{:#x}", 0x0000_3960_0000_0000u64),
        "--arena-size".to_string(),
        (4 * 1024 * 1024).to_string(),
    ];
    let rc = rvisor_warden_gpuio::run_broker_cli(args);
    std::process::exit(rc);
}

fn run_idle_cost_child(label: &str, budget_ns: u64, waits: usize, idle_ms: u64) {
    let gap =
        Duration::from_nanos(budget_ns).max(Duration::from_micros(500)) + Duration::from_millis(1);
    let warmup = 4usize;

    // 1. Worker CPU time per full-budget wait (spin + futex sleep + wake).
    let ring = Arc::new(IoctlRing::create().expect("create ring"));
    let wr = Arc::clone(&ring);
    let worker = thread::spawn(move || {
        let mut c0 = 0u64;
        for i in 0..(warmup + waits) {
            if i == warmup {
                c0 = thread_cpu_ns();
            }
            loop {
                if let Some(job) = wr.try_claim() {
                    job.complete(Ok(IoctlResult { ret: 0 }));
                    break;
                }
                wr.wait_for_work(|| false);
            }
        }
        thread_cpu_ns().saturating_sub(c0)
    });
    for i in 0..(warmup + waits) {
        if i >= warmup {
            thread::sleep(gap);
        }
        ring.submit_and_wait(IoctlJobRequest::plain(BrokerFd(1), i as u64, 0, 0))
            .expect("worker idle job");
    }
    let worker_cpu_us = worker.join().expect("worker join") as f64 / waits as f64 / 1000.0;

    // 2. Client CPU time per full-budget wait (slow ioctl outlasts spin budget).
    let ring2 = Arc::new(IoctlRing::create().expect("create ring2"));
    let wr2 = Arc::clone(&ring2);
    let slow_worker = thread::spawn(move || {
        for i in 0..(warmup + waits) {
            loop {
                if let Some(job) = wr2.try_claim() {
                    if i >= warmup {
                        thread::sleep(gap);
                    }
                    job.complete(Ok(IoctlResult { ret: 0 }));
                    break;
                }
                wr2.wait_for_work(|| false);
            }
        }
    });
    for i in 0..warmup {
        ring2
            .submit_and_wait(IoctlJobRequest::plain(BrokerFd(1), i as u64, 0, 0))
            .expect("client warmup");
    }
    let c0 = thread_cpu_ns();
    for i in 0..waits {
        ring2
            .submit_and_wait(IoctlJobRequest::plain(
                BrokerFd(1),
                (i + warmup) as u64,
                0,
                0,
            ))
            .expect("client idle job");
    }
    let c1 = thread_cpu_ns();
    slow_worker.join().expect("slow worker join");
    let client_cpu_us = c1.saturating_sub(c0) as f64 / waits as f64 / 1000.0;

    // 3. Idle 8-worker broker process CPU time over `idle_ms` after warmup and settle.
    let dir = TempDir::new("idle-broker").expect("tempdir");
    let socket = dir.0.join("broker.sock");
    let socket_str = socket.to_string_lossy();
    let mut guard = spawn_ready_child(&["--broker-idle-child", &socket_str]);
    let broker_pid = guard.0.as_ref().unwrap().id();

    let client = BrokerClient::connect(&socket).expect("connect idle broker");
    let (r, mut w) = io::pipe().expect("pipe");
    w.write_all(b"x").expect("write pipe");
    let r = OwnedFd::from(r);
    let bfd = client.import_fd(r.as_fd()).expect("import pipe");
    let lease = client.arena().alloc(4).expect("alloc lease");
    const FIONREAD: u64 = 0x541b;
    for _ in 0..16 {
        client
            .ioctl_with_lease(bfd, FIONREAD, &lease)
            .expect("warmup fionread");
    }
    thread::sleep(Duration::from_millis(50));
    let b0 = process_cpu_ns(broker_pid).expect("read broker cpu before idle");
    thread::sleep(Duration::from_millis(idle_ms));
    if let Some(status) = guard
        .0
        .as_mut()
        .unwrap()
        .try_wait()
        .expect("try_wait idle broker")
    {
        panic!("idle broker exited during idle interval: {status}");
    }
    let b1 = process_cpu_ns(broker_pid).expect("read broker cpu after idle");
    drop(lease);
    drop(client);
    drop(guard);

    let idle_cpu_us = b1.saturating_sub(b0) as f64 / 1000.0;
    let idle_pct = idle_cpu_us / (idle_ms as f64 * 10.0);
    println!(
        "{:<12} {:>16.2} {:>16.2} {:>15.1} {:>9.4}%",
        label, worker_cpu_us, client_cpu_us, idle_cpu_us, idle_pct
    );
}

fn run_idle_cost(budgets_us: &[u64], waits: usize, idle_ms: u64) {
    println!("idle_cost waits={waits} idle_ms={idle_ms} workers=8 stride={SPIN_CLOCK_STRIDE}");
    println!(
        "{:<12} {:>16} {:>16} {:>15} {:>10}",
        "budget", "worker_cpu_us", "client_cpu_us", "idle_cpu_us", "idle_cpu%"
    );
    for_each_spin_case(budgets_us, |label, ns| {
        vec![
            "--idle-cost-child".to_string(),
            label.to_string(),
            ns.unwrap_or(0).to_string(),
            waits.to_string(),
            idle_ms.to_string(),
        ]
    });
}

pub(crate) fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "--fn-broker-child" => {
                run_fn_broker_child(&args[1], args[2].parse().expect("workers"));
                return;
            }
            "--ring-bench-child" => {
                run_ring_bench_child(&args[1]);
                return;
            }
            "--broker-idle-child" => {
                run_broker_idle_child(&args[1]);
                return;
            }
            "--idle-cost-child" => {
                run_idle_cost_child(
                    &args[1],
                    args[2].parse().expect("budget_ns"),
                    args[3].parse().expect("waits"),
                    args[4].parse().expect("idle_ms"),
                );
                return;
            }
            "--clock-cost" => {
                run_clock_cost();
                return;
            }
            "--spin-sweep" => {
                let mut budgets = DEFAULT_BUDGETS_US.to_vec();
                let mut i = 1;
                while i < args.len() {
                    if args[i] == "--budgets-us" {
                        budgets = parse_u64_list(&args[i + 1]);
                        i += 2;
                    } else {
                        panic!("unknown argument: {}", args[i]);
                    }
                }
                run_spin_sweep(&budgets);
                return;
            }
            "--idle-cost" => {
                let mut budgets = DEFAULT_BUDGETS_US.to_vec();
                let mut waits = 200usize;
                let mut idle_ms = 1000u64;
                let mut i = 1;
                while i < args.len() {
                    match args[i].as_str() {
                        "--budgets-us" => {
                            budgets = parse_u64_list(&args[i + 1]);
                            i += 2;
                        }
                        "--waits" => {
                            waits = args[i + 1].parse().expect("waits");
                            i += 2;
                        }
                        "--idle-ms" => {
                            idle_ms = args[i + 1].parse().expect("idle_ms");
                            i += 2;
                        }
                        other => panic!("unknown argument: {other}"),
                    }
                }
                run_idle_cost(&budgets, waits, idle_ms);
                return;
            }
            _ => {}
        }
    }

    let time_budget_ns = std::env::var("RVISOR_GPUIO_SPIN_NS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_SPIN_BUDGET_NS);
    let arena = Arc::new(ShmRegion::new("gpuio_bench_arena", ARENA_SIZE).unwrap());

    println!(
        "{:<18} {:>8} {:>5} {:>10} {:>10} {:>10} {:>12} {:>12}",
        "transport", "payload", "conc", "p50_us", "p95_us", "p99_us", "ops/s", "MiB/s"
    );
    println!("{}", "-".repeat(93));

    for &payload in PAYLOAD_SIZES {
        for &conc in CONCURRENCY_LEVELS {
            let r_uds_direct = bench_uds_arena(&arena, payload, conc, false);
            println!(
                "{:<18} {:>8} {:>5} {:>10.2} {:>10.2} {:>10.2} {:>12.0} {:>12.1}",
                "uds_arena_direct",
                fmt_size(payload),
                conc,
                r_uds_direct.p50_us,
                r_uds_direct.p95_us,
                r_uds_direct.p99_us,
                r_uds_direct.ops_per_sec,
                r_uds_direct.mib_per_sec
            );

            let r_uds_pool = bench_uds_arena(&arena, payload, conc, true);
            println!(
                "{:<18} {:>8} {:>5} {:>10.2} {:>10.2} {:>10.2} {:>12.0} {:>12.1}",
                "uds_arena_pool",
                fmt_size(payload),
                conc,
                r_uds_pool.p50_us,
                r_uds_pool.p95_us,
                r_uds_pool.p99_us,
                r_uds_pool.ops_per_sec,
                r_uds_pool.mib_per_sec
            );

            let r_futex_pure = bench_shm_futex(&arena, payload, conc, SpinMode::Iters(0));
            println!(
                "{:<18} {:>8} {:>5} {:>10.2} {:>10.2} {:>10.2} {:>12.0} {:>12.1}",
                "shm_futex_pure",
                fmt_size(payload),
                conc,
                r_futex_pure.p50_us,
                r_futex_pure.p95_us,
                r_futex_pure.p99_us,
                r_futex_pure.ops_per_sec,
                r_futex_pure.mib_per_sec
            );

            let r_futex_spin = bench_shm_futex(&arena, payload, conc, SpinMode::Iters(256));
            println!(
                "{:<18} {:>8} {:>5} {:>10.2} {:>10.2} {:>10.2} {:>12.0} {:>12.1}",
                "shm_futex_spin",
                fmt_size(payload),
                conc,
                r_futex_spin.p50_us,
                r_futex_spin.p95_us,
                r_futex_spin.p99_us,
                r_futex_spin.ops_per_sec,
                r_futex_spin.mib_per_sec
            );

            let r_futex_time = bench_shm_futex(
                &arena,
                payload,
                conc,
                SpinMode::Time(Duration::from_nanos(time_budget_ns)),
            );
            println!(
                "{:<18} {:>8} {:>5} {:>10.2} {:>10.2} {:>10.2} {:>12.0} {:>12.1}",
                "shm_futex_time",
                fmt_size(payload),
                conc,
                r_futex_time.p50_us,
                r_futex_time.p95_us,
                r_futex_time.p99_us,
                r_futex_time.ops_per_sec,
                r_futex_time.mib_per_sec
            );

            let r_copy = bench_uds_copy(payload, conc);
            println!(
                "{:<18} {:>8} {:>5} {:>10.2} {:>10.2} {:>10.2} {:>12.0} {:>12.1}",
                "uds_copy_baseline",
                fmt_size(payload),
                conc,
                r_copy.p50_us,
                r_copy.p95_us,
                r_copy.p99_us,
                r_copy.ops_per_sec,
                r_copy.mib_per_sec
            );
            println!();
        }
    }
}
