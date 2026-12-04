//! Per-epoch decoupled-slot lock-free Vyukov SHM ioctl ring with cross-process Linux `futex`.
//!
//! Architecture:
//! - **Decoupled submission queue and completion slots:** Clients allocate a free slot index
//!   (`0..64`) from an atomic 64-bit `free_bitmap` (returning [`BrokerError::Busy`] if all 64
//!   slots are simultaneously occupied) and enqueue only `slot_idx` through a 64-entry Vyukov
//!   bounded MPMC submission ring (`QueueCell`). Broker workers release the submission cell
//!   immediately upon popping `slot_idx` — **before** executing the potentially blocking host
//!   `ioctl` — eliminating head-of-line blocking even when multiple slow ioctls remain in flight
//!   while thousands of fast ioctls stream through the remaining slots.
//! - **Authoritative broker-local revocation:** `local_revoked: AtomicBool` lives in broker-private
//!   RAM (outside client-writable SHM). Even if a hostile demoted warden clears `hdr.revoked` in
//!   SHM after `CommitActive`, the broker refuses all further work on the retired ring.
//! - **ARM64-safe Dekker `SeqCst` futex wake/wait:** Both `submit_seq`/`server_sleepers` and
//!   `done_futex`/`slot.state` use `Ordering::SeqCst` fences to prevent lost wakeups on weakly
//!   ordered architectures.
//! - **A dead broker fails its waiters:** a client asleep on a slot wakes every
//!   `PEER_CHECK_INTERVAL` (or on a signal) and asks its caller whether the broker connection
//!   still stands; once it does not, that waiter and every later call fail with
//!   [`BrokerError::Closed`].
//! - **Sealed `memfd` backing:** Created via `sys::create_memfd` with
//!   `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` so no peer can shrink the ring to induce `SIGBUS`.

use std::cell::Cell;
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering, fence};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{BrokerError, BrokerErrorCode, Result};
use crate::protocol::{BrokerFd, IOCTL_FLAG_PATCHED, IoctlPatch, IoctlResult, MAX_IOCTL_PATCHES};
use crate::sys;

/// Number of decoupled completion slots and submission queue cells (must be power of two `<= 64`).
pub const IOCTL_RING_CAPACITY: usize = 64;
const RING_MASK: usize = IOCTL_RING_CAPACITY - 1;

/// Magic number stored in the ring header (`"RVGR"` little-endian).
const RING_MAGIC: u32 = u32::from_le_bytes(rvisor_protocol::magic::GPUIO_RING_MAGIC);
/// Ring ABI version 2 (decoupled submission queue + 64-bit completion slot bitmap).
const RING_VERSION: u32 = 2;

/// How long a waiter spins before entering cross-process `FUTEX_WAIT`, in nanoseconds
/// (an idle broker sleeps; a call shorter than this never pays a kernel wakeup).
pub const DEFAULT_SPIN_BUDGET_NS: u64 = 20_000;
/// Iterations between `Instant::now()` checks during time-bounded spin (power of two).
pub const SPIN_CLOCK_STRIDE: u32 = 16;

const _: () = assert!(SPIN_CLOCK_STRIDE.is_power_of_two());

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SpinPolicy {
    Iters(u32),
    Time(Duration),
}

/// Parses an optional numeric environment variable value, trimming surrounding
/// ASCII whitespace and treating empty or whitespace-only strings as unset.
///
/// Invokes `on_invalid(raw)` once when a non-empty value fails to parse.
fn parse_env_number<T: std::str::FromStr>(
    raw: Option<&str>,
    on_invalid: impl FnOnce(&str),
) -> Option<T> {
    let val = raw?;
    let trimmed = val.trim_ascii();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<T>() {
        Ok(parsed) => Some(parsed),
        Err(_) => {
            on_invalid(val);
            None
        }
    }
}

/// Measurement knobs read once per process (not a tuning interface):
/// `RVISOR_GPUIO_SPIN_NS` selects a time budget in nanoseconds (default
/// [`DEFAULT_SPIN_BUDGET_NS`]); `RVISOR_GPUIO_SPIN` selects an iteration count instead
/// (`u32::MAX` busy-spins). When both are set, `RVISOR_GPUIO_SPIN_NS` wins.
fn parse_spin_policy_with_warn(
    spin_ns: Option<&str>,
    spin_iters: Option<&str>,
    mut warn: impl FnMut(&str, &str),
) -> SpinPolicy {
    let ns = parse_env_number::<u64>(spin_ns, |v| warn("RVISOR_GPUIO_SPIN_NS", v));
    let iters = parse_env_number::<u32>(spin_iters, |v| warn("RVISOR_GPUIO_SPIN", v));
    if let Some(ns) = ns {
        return SpinPolicy::Time(Duration::from_nanos(ns));
    }
    match iters {
        Some(iters) => SpinPolicy::Iters(iters),
        None => SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS)),
    }
}

fn spin_policy() -> SpinPolicy {
    static POLICY: OnceLock<SpinPolicy> = OnceLock::new();
    *POLICY.get_or_init(|| {
        let spin_ns = std::env::var("RVISOR_GPUIO_SPIN_NS").ok();
        let spin_iters = std::env::var("RVISOR_GPUIO_SPIN").ok();
        parse_spin_policy_with_warn(spin_ns.as_deref(), spin_iters.as_deref(), |name, val| {
            eprintln!("rvisor-warden-gpuio: ignoring invalid {name}={val:?}");
        })
    })
}

#[inline]
fn spin_until(policy: SpinPolicy, mut stop: impl FnMut() -> bool) -> bool {
    match policy {
        SpinPolicy::Iters(n) => {
            for _ in 0..n {
                if stop() {
                    return true;
                }
                std::hint::spin_loop();
            }
            false
        }
        SpinPolicy::Time(budget) => {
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

thread_local! {
    static RING_TIMING: Cell<bool> = const { Cell::new(false) };
    static RING_NS: Cell<u64> = const { Cell::new(0) };
}

/// Enables or disables per-thread ring submission timing on the current thread.
///
/// Off by default so the normal warden/broker hot path pays only one TLS load and no
/// clock reads.
pub fn set_thread_ring_timing(enabled: bool) {
    RING_TIMING.with(|on| on.set(enabled));
}

/// Nanoseconds this thread spent in ring submissions (submit to completion) since the last
/// call, for callers that opt in with [`set_thread_ring_timing`].
pub fn take_thread_ring_ns() -> u64 {
    RING_NS.with(|ns| ns.replace(0))
}

/// How long a client sleeps on a slot before asking whether the broker connection ended.
const PEER_CHECK_INTERVAL: Duration = Duration::from_millis(100);

const SLOT_IDLE: u32 = 0;
const SLOT_SUBMITTED: u32 = 1;
const SLOT_WORKER_CLAIMED: u32 = 2;
const SLOT_DONE: u32 = 3;
const SLOT_CANCELLED: u32 = 4;

const WAIT_NONE: u32 = 0;
const WAIT_SLEEPING: u32 = 1;
const WAIT_DONE: u32 = 2;
const WAIT_REVOKED: u32 = 3;

/// One cache-line-aligned Vyukov MPMC submission queue cell holding only a slot index.
///
/// Freed back to producers immediately when a broker worker pops `slot_idx`.
#[repr(C, align(64))]
struct QueueCell {
    seq: AtomicU64,
    slot_idx: AtomicU32,
    _pad: [u32; 13],
}

const _: () = assert!(mem::size_of::<QueueCell>() == 64);

/// One cache-line-aligned per-request parameter and completion slot (`0..64`).
#[repr(C, align(64))]
struct IoctlSlot {
    state: AtomicU32,
    done_futex: AtomicU32,
    fd: AtomicU32,
    arena_len: AtomicU32,
    request: AtomicU64,
    arena_offset: AtomicU64,
    flags: AtomicU32,
    error_code: AtomicU32,
    errno: AtomicI32,
    ret: AtomicI32,
    /// [`IoctlPatch`] words, read by the broker only when `flags` has `IOCTL_FLAG_PATCHED`.
    patch: [AtomicU32; 2 * MAX_IOCTL_PATCHES],
}

const _: () = assert!(mem::size_of::<IoctlSlot>() == 64);

#[repr(C, align(64))]
struct IoctlRingHeader {
    magic: AtomicU32,
    version: AtomicU32,
    /// Advisory SHM revocation word written by broker to unblock sleeping clients.
    /// Broker workers ALWAYS consult their process-private `local_revoked` instead.
    revoked: AtomicU32,
    submit_seq: AtomicU32,
    server_sleepers: AtomicU32,
    _pad0: [u32; 11],
    /// Client-side atomic 64-bit free-slot bitmap (`1` = free, `0` = allocated).
    free_bitmap: AtomicU64,
    _pad_bm: [u64; 7],
    prod_tail: AtomicU64,
    _pad1: [u64; 7],
    cons_head: AtomicU64,
    _pad2: [u64; 7],
    queue: [QueueCell; IOCTL_RING_CAPACITY],
    slots: [IoctlSlot; IOCTL_RING_CAPACITY],
}

/// Raw ioctl arguments submitted through the SHM ring or UDS fallback.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IoctlJobRequest {
    pub fd: BrokerFd,
    pub request: u64,
    pub arena_offset: u64,
    pub arena_len: u32,
    pub flags: u32,
    pub patches: [IoctlPatch; MAX_IOCTL_PATCHES],
}

impl IoctlJobRequest {
    /// Request with no patches.
    pub const fn plain(fd: BrokerFd, request: u64, arena_offset: u64, arena_len: u32) -> Self {
        Self {
            fd,
            request,
            arena_offset,
            arena_len,
            flags: 0,
            patches: [IoctlPatch::NONE; MAX_IOCTL_PATCHES],
        }
    }
}

/// Shared-memory lock-free ioctl ring mapped in both broker and active warden.
pub struct IoctlRing {
    fd: OwnedFd,
    ptr: *mut u8,
    map_len: usize,
    /// Authoritative process-private revocation flag (never writable by peer processes).
    local_revoked: AtomicBool,
    /// Client side: the connection ended or the client abandoned outstanding slots.
    peer_closed: AtomicBool,
}

// SAFETY: Cross-thread and cross-process access goes strictly through atomic fields.
unsafe impl Send for IoctlRing {}
// SAFETY: Concurrent submission and consumption are synchronized via Vyukov sequences and atomics.
unsafe impl Sync for IoctlRing {}

impl IoctlRing {
    fn map_size() -> usize {
        let raw = mem::size_of::<IoctlRingHeader>();
        let page = sys::page_size();
        raw.div_ceil(page) * page
    }

    /// Creates and initializes a fresh sealed per-epoch `IoctlRing` backed by `memfd_create`.
    pub fn create() -> Result<Self> {
        let map_len = Self::map_size();
        let fd = sys::create_memfd("rvisor-gpuio-ring", map_len)?;
        let ptr = sys::mmap_shared(
            fd.as_raw_fd(),
            0,
            map_len,
            libc::PROT_READ | libc::PROT_WRITE,
        )?;
        let ring = Self {
            fd,
            ptr,
            map_len,
            local_revoked: AtomicBool::new(false),
            peer_closed: AtomicBool::new(false),
        };
        let hdr = ring.header();
        hdr.magic.store(RING_MAGIC, Ordering::Relaxed);
        hdr.version.store(RING_VERSION, Ordering::Relaxed);
        hdr.revoked.store(0, Ordering::Relaxed);
        hdr.submit_seq.store(0, Ordering::Relaxed);
        hdr.server_sleepers.store(0, Ordering::Relaxed);
        hdr.free_bitmap.store(u64::MAX, Ordering::Relaxed);
        hdr.prod_tail.store(0, Ordering::Relaxed);
        hdr.cons_head.store(0, Ordering::Relaxed);
        for (i, cell) in hdr.queue.iter().enumerate() {
            cell.seq.store(i as u64, Ordering::Relaxed);
            cell.slot_idx.store(0, Ordering::Relaxed);
        }
        for slot in &hdr.slots {
            slot.state.store(SLOT_IDLE, Ordering::Relaxed);
            slot.done_futex.store(WAIT_NONE, Ordering::Relaxed);
        }
        fence(Ordering::Release);
        Ok(ring)
    }

    /// Maps an existing broker-created `IoctlRing` received over `SCM_RIGHTS`.
    pub fn from_fd(fd: OwnedFd) -> Result<Self> {
        let map_len = Self::map_size();
        let (_, _, actual_size) = sys::fstat_identity(fd.as_raw_fd())?;
        if (actual_size as usize) < map_len {
            return Err(BrokerError::Protocol(format!(
                "ioctl ring memfd too small: {actual_size} < {map_len}"
            )));
        }
        let ptr = sys::mmap_shared(
            fd.as_raw_fd(),
            0,
            map_len,
            libc::PROT_READ | libc::PROT_WRITE,
        )?;
        let ring = Self {
            fd,
            ptr,
            map_len,
            local_revoked: AtomicBool::new(false),
            peer_closed: AtomicBool::new(false),
        };
        let hdr = ring.header();
        let magic = hdr.magic.load(Ordering::Acquire);
        let ver = hdr.version.load(Ordering::Acquire);
        if magic != RING_MAGIC || ver != RING_VERSION {
            return Err(BrokerError::Protocol(format!(
                "invalid ioctl ring header: magic={magic:#x} version={ver}"
            )));
        }
        Ok(ring)
    }

    /// Borrows the underlying sealed `memfd` for `SCM_RIGHTS` passing.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    #[inline]
    fn header(&self) -> &IoctlRingHeader {
        // SAFETY: `self.ptr` is page-aligned (`>= 64`-byte aligned) and mapped for at least
        // `size_of::<IoctlRingHeader>()` bytes over a size-sealed `memfd`.
        unsafe { &*(self.ptr as *const IoctlRingHeader) }
    }

    /// Authoritative broker-side revocation check (reads process-private `local_revoked` only).
    #[inline]
    pub fn is_revoked(&self) -> bool {
        self.local_revoked.load(Ordering::SeqCst)
    }

    /// Client-side revocation check (observes either local flag or broker's SHM notification).
    #[inline]
    fn is_revoked_client(&self) -> bool {
        self.local_revoked.load(Ordering::SeqCst)
            || self.header().revoked.load(Ordering::SeqCst) != 0
    }

    /// Atomically revokes this ring (called on `CommitActive`, active crash, or broker teardown).
    ///
    /// Sets process-private `local_revoked` first (so broker workers never process another job
    /// on this ring even if a hostile client overwrites SHM), then writes advisory `hdr.revoked`,
    /// wakes all workers, and cancels/wakes any unclaimed client slots.
    pub fn revoke(&self) {
        self.local_revoked.store(true, Ordering::SeqCst);
        let hdr = self.header();
        hdr.revoked.store(1, Ordering::SeqCst);

        // Wake every broker worker waiting for new submissions.
        hdr.submit_seq.fetch_add(1, Ordering::SeqCst);
        sys::futex_wake(&hdr.submit_seq, i32::MAX);

        // Cancel any unclaimed slots and wake sleeping producers so they observe revocation.
        for slot in &hdr.slots {
            let cancelled = slot
                .state
                .compare_exchange(
                    SLOT_SUBMITTED,
                    SLOT_CANCELLED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
                || slot.state.load(Ordering::SeqCst) == SLOT_CANCELLED;
            if cancelled {
                slot.done_futex.store(WAIT_REVOKED, Ordering::SeqCst);
                sys::futex_wake(&slot.done_futex, i32::MAX);
            }
        }
    }

    /// Wakes one sleeping broker worker (used when a UDS fallback job arrives while workers
    /// are parked on this ring). Uses `SeqCst` Dekker ordering for ARM64 safety.
    pub fn wake_one_worker(&self) {
        let hdr = self.header();
        hdr.submit_seq.fetch_add(1, Ordering::SeqCst);
        if hdr.server_sleepers.load(Ordering::SeqCst) > 0 {
            sys::futex_wake(&hdr.submit_seq, 1);
        }
    }

    pub(crate) fn close_client(&self) {
        self.peer_closed.store(true, Ordering::Release);
        self.local_revoked.store(true, Ordering::SeqCst);
    }

    /// Error for a client call on a ring that takes no more work.
    #[cold]
    fn retired_error(&self) -> BrokerError {
        if self.peer_closed.load(Ordering::Acquire) {
            BrokerError::Closed
        } else {
            BrokerError::NotActive
        }
    }

    /// Submits an ioctl request from a warden thread and waits for its completion.
    pub fn submit_and_wait(&self, req: IoctlJobRequest) -> Result<IoctlResult> {
        self.submit_and_wait_while(req, || true)
    }

    /// [`Self::submit_and_wait`] that fails with [`BrokerError::Closed`] once `peer_alive`
    /// returns `false`. It is asked after each sleep on the slot that times out (100 ms) or is
    /// interrupted. `Closed` leaves the outcome unknown: the ioctl may have run.
    pub fn submit_and_wait_while(
        &self,
        req: IoctlJobRequest,
        peer_alive: impl Fn() -> bool,
    ) -> Result<IoctlResult> {
        let t0 = RING_TIMING.with(Cell::get).then(Instant::now);
        let res = self.submit_and_wait_inner(req, peer_alive);
        if let Some(t0) = t0 {
            let ns = t0.elapsed().as_nanos() as u64;
            RING_NS.with(|total| total.set(total.get() + ns));
        }
        res
    }

    fn submit_and_wait_inner(
        &self,
        req: IoctlJobRequest,
        peer_alive: impl Fn() -> bool,
    ) -> Result<IoctlResult> {
        self.submit_and_wait_with_policy(req, peer_alive, spin_policy())
    }

    fn submit_and_wait_with_policy(
        &self,
        req: IoctlJobRequest,
        peer_alive: impl Fn() -> bool,
        policy: SpinPolicy,
    ) -> Result<IoctlResult> {
        let hdr = self.header();

        // 1. Allocate a free completion slot (`0..64`) from the atomic bitmap.
        let slot_idx = loop {
            if self.is_revoked_client() {
                return Err(self.retired_error());
            }
            let bm = hdr.free_bitmap.load(Ordering::Acquire);
            if bm == 0 {
                return Err(BrokerError::Busy);
            }
            let idx = bm.trailing_zeros() as usize;
            let mask = 1u64 << idx;
            if hdr
                .free_bitmap
                .compare_exchange_weak(bm, bm & !mask, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                break idx;
            }
        };

        let slot = &hdr.slots[slot_idx];
        let slot_mask = 1u64 << slot_idx;

        // 2. Populate request fields before enqueueing `slot_idx`.
        slot.fd.store(req.fd.0, Ordering::Relaxed);
        slot.request.store(req.request, Ordering::Relaxed);
        slot.arena_offset.store(req.arena_offset, Ordering::Relaxed);
        slot.arena_len.store(req.arena_len, Ordering::Relaxed);
        slot.flags.store(req.flags, Ordering::Relaxed);
        if req.flags & IOCTL_FLAG_PATCHED != 0 {
            for (i, p) in req.patches.iter().enumerate() {
                slot.patch[2 * i].store(p.word0, Ordering::Relaxed);
                slot.patch[2 * i + 1].store(p.word1, Ordering::Relaxed);
            }
        }
        slot.done_futex.store(WAIT_NONE, Ordering::Relaxed);
        slot.state.store(SLOT_SUBMITTED, Ordering::Release);

        // 3. Push `slot_idx` into the decoupled Vyukov MPMC submission queue.
        let mut enq_spins = 0u32;
        loop {
            if self.is_revoked_client() {
                slot.state.store(SLOT_IDLE, Ordering::Release);
                hdr.free_bitmap.fetch_or(slot_mask, Ordering::Release);
                return Err(self.retired_error());
            }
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
                if enq_spins < 64 {
                    std::hint::spin_loop();
                    enq_spins += 1;
                } else {
                    thread::yield_now();
                }
            } else {
                std::hint::spin_loop();
            }
        }

        // 4. Notify broker workers (Dekker `SeqCst` pair with `wait_for_work`).
        hdr.submit_seq.fetch_add(1, Ordering::SeqCst);
        if hdr.server_sleepers.load(Ordering::SeqCst) > 0 {
            sys::futex_wake(&hdr.submit_seq, 1);
        }

        // 5. Short adaptive spin before entering `FUTEX_WAIT`.
        let mut done = false;
        spin_until(policy, || match slot.state.load(Ordering::Acquire) {
            SLOT_DONE => {
                done = true;
                true
            }
            SLOT_CANCELLED => true,
            _ => self.is_revoked_client(),
        });
        if done {
            return Self::consume_completion(hdr, slot, slot_mask);
        }

        // 6. Slow path: Dekker `SeqCst` per-slot futex wait + safe revocation cancellation.
        loop {
            match slot.state.load(Ordering::Acquire) {
                SLOT_DONE => return Self::consume_completion(hdr, slot, slot_mask),
                // Cancelled by a broker worker that saw the ring revoked before `hdr.revoked`.
                SLOT_CANCELLED => return Err(self.retired_error()),
                _ => {}
            }
            // The slot stays allocated: this client will never reuse the ring.
            if self.peer_closed.load(Ordering::Acquire) {
                return Err(BrokerError::Closed);
            }

            if self.is_revoked_client() {
                match slot.state.compare_exchange(
                    SLOT_SUBMITTED,
                    SLOT_CANCELLED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) | Err(SLOT_CANCELLED) => {
                        return Err(self.retired_error());
                    }
                    Err(SLOT_DONE) => {
                        return Self::consume_completion(hdr, slot, slot_mask);
                    }
                    Err(_) => {
                        // A broker worker already claimed this slot (`SLOT_WORKER_CLAIMED`) and
                        // is executing the host ioctl; wait for it to publish `SLOT_DONE`.
                    }
                }
            }

            if slot.done_futex.load(Ordering::SeqCst) == WAIT_NONE {
                let _ = slot.done_futex.compare_exchange(
                    WAIT_NONE,
                    WAIT_SLEEPING,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
            }

            let cur_state = slot.state.load(Ordering::SeqCst);
            if cur_state == SLOT_DONE {
                return Self::consume_completion(hdr, slot, slot_mask);
            }
            if self.is_revoked_client() && cur_state != SLOT_WORKER_CLAIMED {
                continue;
            }
            if slot.done_futex.load(Ordering::SeqCst) == WAIT_SLEEPING
                && !sys::futex_wait_timeout(&slot.done_futex, WAIT_SLEEPING, PEER_CHECK_INTERVAL)
                && !peer_alive()
            {
                self.close_client();
            }
        }
    }

    fn consume_completion(
        hdr: &IoctlRingHeader,
        slot: &IoctlSlot,
        slot_mask: u64,
    ) -> Result<IoctlResult> {
        let code_raw = slot.error_code.load(Ordering::Relaxed);
        let errno = slot.errno.load(Ordering::Relaxed);
        let ret = slot.ret.load(Ordering::Relaxed);
        // Reset slot state and return slot index to the free bitmap.
        slot.state.store(SLOT_IDLE, Ordering::Release);
        hdr.free_bitmap.fetch_or(slot_mask, Ordering::Release);

        let code = BrokerErrorCode::from_u32(code_raw).unwrap_or(BrokerErrorCode::Internal);
        if code == BrokerErrorCode::Ok {
            Ok(IoctlResult { ret })
        } else {
            let detail = if code == BrokerErrorCode::OsError {
                std::io::Error::from_raw_os_error(errno).to_string()
            } else {
                format!("{code:?}")
            };
            Err(BrokerError::from_wire(code, errno, detail))
        }
    }

    /// Attempts to dequeue the next submitted slot index for execution by a broker worker.
    ///
    /// Immediately releases the Vyukov submission cell back to producers before returning
    /// [`ClaimedRingJob`], preventing any head-of-line blocking when ioctls block.
    /// Hardened against hostile SHM mutations (wrapping arithmetic, bounds checks, bounded retries).
    pub fn try_claim(&self) -> Option<ClaimedRingJob<'_>> {
        let hdr = self.header();
        let mut retries = 0u32;
        loop {
            if self.local_revoked.load(Ordering::SeqCst) {
                return None;
            }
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
                    let raw_idx = cell.slot_idx.load(Ordering::Relaxed) as usize;
                    // Immediately free this submission queue cell so other fast ioctls
                    // can proceed even if this job blocks for a long time.
                    cell.seq.store(
                        pos.wrapping_add(IOCTL_RING_CAPACITY as u64),
                        Ordering::Release,
                    );

                    if raw_idx >= IOCTL_RING_CAPACITY {
                        // Ignore corrupted slot index from hostile SHM peer.
                        continue;
                    }
                    let slot = &hdr.slots[raw_idx];
                    if self.local_revoked.load(Ordering::SeqCst) {
                        let _ = slot.state.compare_exchange(
                            SLOT_SUBMITTED,
                            SLOT_CANCELLED,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        );
                        slot.done_futex.store(WAIT_REVOKED, Ordering::SeqCst);
                        sys::futex_wake(&slot.done_futex, i32::MAX);
                        return None;
                    }
                    if slot
                        .state
                        .compare_exchange(
                            SLOT_SUBMITTED,
                            SLOT_WORKER_CLAIMED,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        )
                        .is_err()
                    {
                        // Slot was cancelled during revocation or duplicated by a hostile peer.
                        continue;
                    }

                    let mut req = IoctlJobRequest {
                        flags: slot.flags.load(Ordering::Relaxed),
                        ..IoctlJobRequest::plain(
                            BrokerFd(slot.fd.load(Ordering::Relaxed)),
                            slot.request.load(Ordering::Relaxed),
                            slot.arena_offset.load(Ordering::Relaxed),
                            slot.arena_len.load(Ordering::Relaxed),
                        )
                    };
                    if req.flags & IOCTL_FLAG_PATCHED != 0 {
                        for (i, p) in req.patches.iter_mut().enumerate() {
                            p.word0 = slot.patch[2 * i].load(Ordering::Relaxed);
                            p.word1 = slot.patch[2 * i + 1].load(Ordering::Relaxed);
                        }
                    }
                    return Some(ClaimedRingJob { slot, req });
                }
            } else if diff < 0 {
                return None;
            } else {
                retries += 1;
                if retries >= 1024 {
                    // Bound retries so hostile SHM corruption cannot livelock a broker worker.
                    return None;
                }
                std::hint::spin_loop();
            }
        }
    }

    fn has_queued_work(hdr: &IoctlRingHeader) -> bool {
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

    /// Parks a broker worker thread using brief adaptive spin then `FUTEX_WAIT` until new
    /// work arrives, `local_revoked` is set, or `should_wake()` returns `true`.
    ///
    /// Uses full `SeqCst` Dekker synchronization on `server_sleepers` vs `submit_seq`
    /// so wakeups are never lost on weakly ordered ARM64.
    pub fn wait_for_work<F>(&self, should_wake: F)
    where
        F: Fn() -> bool,
    {
        self.wait_for_work_with_policy(should_wake, spin_policy());
    }

    fn wait_for_work_with_policy<F>(&self, should_wake: F, policy: SpinPolicy)
    where
        F: Fn() -> bool,
    {
        let hdr = self.header();
        if spin_until(policy, || {
            Self::has_queued_work(hdr) || self.local_revoked.load(Ordering::SeqCst) || should_wake()
        }) {
            return;
        }

        let seq = hdr.submit_seq.load(Ordering::SeqCst);
        if Self::has_queued_work(hdr) || self.local_revoked.load(Ordering::SeqCst) || should_wake()
        {
            return;
        }
        hdr.server_sleepers.fetch_add(1, Ordering::SeqCst);
        if !Self::has_queued_work(hdr)
            && !self.local_revoked.load(Ordering::SeqCst)
            && !should_wake()
            && hdr.submit_seq.load(Ordering::SeqCst) == seq
        {
            sys::futex_wait(&hdr.submit_seq, seq);
        }
        hdr.server_sleepers.fetch_sub(1, Ordering::SeqCst);
    }

    fn write_completion(slot: &IoctlSlot, res: Result<IoctlResult>) {
        match res {
            Ok(IoctlResult { ret }) => {
                slot.error_code
                    .store(BrokerErrorCode::Ok as u32, Ordering::Relaxed);
                slot.errno.store(0, Ordering::Relaxed);
                slot.ret.store(ret, Ordering::Relaxed);
            }
            Err(err) => {
                let (code, errno, _) = err.to_wire();
                slot.error_code.store(code as u32, Ordering::Relaxed);
                slot.errno.store(errno, Ordering::Relaxed);
                slot.ret.store(-1, Ordering::Relaxed);
            }
        }
        slot.state.store(SLOT_DONE, Ordering::SeqCst);
        let prev = slot.done_futex.swap(WAIT_DONE, Ordering::SeqCst);
        if prev == WAIT_SLEEPING {
            sys::futex_wake(&slot.done_futex, 1);
        }
    }
}

impl Drop for IoctlRing {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was mapped with `mmap_shared` of size `self.map_len`.
        let _ = unsafe { sys::munmap_region(self.ptr, self.map_len) };
    }
}

/// Exclusive handle to a claimed ioctl completion slot held by a broker worker thread.
pub struct ClaimedRingJob<'a> {
    slot: &'a IoctlSlot,
    req: IoctlJobRequest,
}

impl ClaimedRingJob<'_> {
    /// Returns the decoded ioctl job parameters.
    pub const fn request(&self) -> IoctlJobRequest {
        self.req
    }

    /// Publishes the execution result into shared memory and wakes the submitting warden thread.
    pub fn complete(self, res: Result<IoctlResult>) {
        IoctlRing::write_completion(self.slot, res);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Condvar, Mutex};

    #[test]
    fn ring_roundtrip_and_hostile_revoked_clear_cannot_revive_broker() {
        let server_ring = Arc::new(IoctlRing::create().unwrap());
        let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
        let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());

        // Sealed memfd must reject truncation with EPERM.
        // SAFETY: Testing host kernel seal enforcement on valid open memfd.
        let trunc_rc = unsafe { libc::ftruncate(client_ring.fd().as_raw_fd(), 0) };
        assert_eq!(trunc_rc, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        );

        let sr = Arc::clone(&server_ring);
        let worker = thread::spawn(move || {
            for expected_req in 1..=8u64 {
                loop {
                    if let Some(job) = sr.try_claim() {
                        assert_eq!(job.request().request, expected_req);
                        job.complete(Ok(IoctlResult {
                            ret: expected_req as i32 * 10,
                        }));
                        break;
                    }
                    sr.wait_for_work(|| false);
                }
            }
        });

        // Timing is off by default so the hot path pays no clock reads.
        set_thread_ring_timing(false);
        take_thread_ring_ns();
        for i in 1..=4u64 {
            let res = client_ring
                .submit_and_wait(IoctlJobRequest::plain(BrokerFd(5), i, 0, 64))
                .unwrap();
            assert_eq!(res.ret, i as i32 * 10);
        }
        assert_eq!(take_thread_ring_ns(), 0, "default hot path does not time");

        set_thread_ring_timing(true);
        for i in 5..=8u64 {
            let res = client_ring
                .submit_and_wait(IoctlJobRequest::plain(BrokerFd(5), i, 0, 64))
                .unwrap();
            assert_eq!(res.ret, i as i32 * 10);
        }
        set_thread_ring_timing(false);
        worker.join().unwrap();
        assert!(take_thread_ring_ns() > 0, "opt-in submissions were timed");
        assert_eq!(take_thread_ring_ns(), 0, "and taking resets");

        // Broker revokes ring; even if hostile client overwrites `hdr.revoked` back to 0 in SHM,
        // broker's process-private `local_revoked` remains true and `try_claim` refuses work.
        server_ring.revoke();
        assert!(server_ring.is_revoked());
        client_ring.header().revoked.store(0, Ordering::SeqCst);
        assert!(server_ring.is_revoked());
        assert!(server_ring.try_claim().is_none());
    }

    /// A broker worker that saw `local_revoked` cancels the slot before `revoke` stores
    /// `hdr.revoked`; if the broker dies there the waiter must still return.
    #[test]
    fn waiter_returns_on_a_slot_cancelled_before_hdr_revoked() {
        let server_ring = IoctlRing::create().unwrap();
        let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
        let client_ring = IoctlRing::from_fd(dup).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ =
                tx.send(client_ring.submit_and_wait(IoctlJobRequest::plain(BrokerFd(5), 1, 0, 0)));
        });
        let slot = &server_ring.header().slots[0];
        while slot.state.load(Ordering::SeqCst) != SLOT_SUBMITTED {
            thread::yield_now();
        }
        slot.state.store(SLOT_CANCELLED, Ordering::SeqCst);
        slot.done_futex.store(WAIT_REVOKED, Ordering::SeqCst);
        sys::futex_wake(&slot.done_futex, i32::MAX);
        let res = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("waiter still spinning on a cancelled slot");
        assert_eq!(res.unwrap_err(), BrokerError::NotActive);
    }

    #[test]
    fn decoupled_slots_prevent_head_of_line_blocking_across_192_fast_ioctls() {
        let server_ring = Arc::new(IoctlRing::create().unwrap());
        let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
        let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let slow_entered = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let mut workers = Vec::new();
        for _ in 0..2 {
            let sr = Arc::clone(&server_ring);
            let g = Arc::clone(&gate);
            let se = Arc::clone(&slow_entered);
            let st = Arc::clone(&stop);
            workers.push(thread::spawn(move || {
                while !st.load(Ordering::Acquire) {
                    if let Some(job) = sr.try_claim() {
                        if job.request().request == 9999 {
                            se.store(true, Ordering::Release);
                            let (lock, cv) = &*g;
                            let mut released = lock.lock().unwrap();
                            while !*released {
                                released = cv.wait(released).unwrap();
                            }
                            job.complete(Ok(IoctlResult { ret: 9999 }));
                        } else {
                            let ret = job.request().request as i32;
                            job.complete(Ok(IoctlResult { ret }));
                        }
                        continue;
                    }
                    sr.wait_for_work(|| st.load(Ordering::Acquire));
                }
            }));
        }

        // Launch 1 slow blocking request (occupying slot 0).
        let cr_slow = Arc::clone(&client_ring);
        let slow_thread = thread::spawn(move || {
            cr_slow
                .submit_and_wait(IoctlJobRequest::plain(BrokerFd(1), 9999, 0, 0))
                .unwrap()
                .ret
        });

        while !slow_entered.load(Ordering::Acquire) {
            thread::yield_now();
        }

        // Stream 192 fast ioctls (3x ring capacity!) while slot 0 remains blocked!
        for i in 1..=192u64 {
            let res = client_ring
                .submit_and_wait(IoctlJobRequest::plain(BrokerFd(1), i, 0, 0))
                .unwrap();
            assert_eq!(res.ret, i as i32);
        }

        // Release slow request and verify clean completion.
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        assert_eq!(slow_thread.join().unwrap(), 9999);

        stop.store(true, Ordering::Release);
        server_ring.revoke();
        for w in workers {
            w.join().unwrap();
        }
    }

    fn wait_until(limit: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while !pred() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::yield_now();
        }
        true
    }

    #[test]
    fn parse_spin_policy_precedence_and_defaults() {
        let parse = |ns, iters| parse_spin_policy_with_warn(ns, iters, |_, _| {});
        assert_eq!(
            parse(None, None),
            SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
        );
        assert_eq!(parse(None, Some("1024")), SpinPolicy::Iters(1024));
        assert_eq!(
            parse(Some("20000"), None),
            SpinPolicy::Time(Duration::from_nanos(20_000))
        );
        assert_eq!(parse(Some("0"), None), SpinPolicy::Time(Duration::ZERO));
        assert_eq!(
            parse(Some("15000"), Some("1024")),
            SpinPolicy::Time(Duration::from_nanos(15_000))
        );
        assert_eq!(
            parse(Some("not-a-number"), Some("512")),
            SpinPolicy::Iters(512)
        );
        assert_eq!(
            parse(None, Some("not-a-number")),
            SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
        );
        assert_eq!(
            parse(Some("50us"), Some("bad")),
            SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
        );
    }

    #[test]
    fn parse_env_number_trims_whitespace_and_warns_only_on_malformed() {
        let mut warnings = Vec::new();
        assert_eq!(
            parse_spin_policy_with_warn(Some("  12345 \n"), Some("\t64 "), |k, v| {
                warnings.push((k.to_owned(), v.to_owned()));
            }),
            SpinPolicy::Time(Duration::from_nanos(12_345))
        );
        assert!(warnings.is_empty());

        assert_eq!(
            parse_spin_policy_with_warn(Some("   \t\n"), Some("  256 "), |k, v| {
                warnings.push((k.to_owned(), v.to_owned()));
            }),
            SpinPolicy::Iters(256)
        );
        assert!(warnings.is_empty());

        assert_eq!(
            parse_spin_policy_with_warn(Some(""), Some("  "), |k, v| {
                warnings.push((k.to_owned(), v.to_owned()));
            }),
            SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
        );
        assert!(warnings.is_empty());

        assert_eq!(
            parse_spin_policy_with_warn(Some(" 50us "), Some(" nope "), |k, v| {
                warnings.push((k.to_owned(), v.to_owned()));
            }),
            SpinPolicy::Time(Duration::from_nanos(DEFAULT_SPIN_BUDGET_NS))
        );
        assert_eq!(
            warnings,
            vec![
                ("RVISOR_GPUIO_SPIN_NS".to_owned(), " 50us ".to_owned()),
                ("RVISOR_GPUIO_SPIN".to_owned(), " nope ".to_owned()),
            ]
        );
    }

    #[test]
    fn time_spin_returns_immediately_on_completion() {
        let server_ring = Arc::new(IoctlRing::create().unwrap());
        let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
        let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
        let long_budget = SpinPolicy::Time(Duration::from_secs(5));

        let sr = Arc::clone(&server_ring);
        let worker = thread::spawn(move || {
            sr.wait_for_work_with_policy(|| false, long_budget);
            let job = sr.try_claim().expect("job queued");
            job.complete(Ok(IoctlResult { ret: 42 }));
        });

        let t0 = Instant::now();
        let res = client_ring
            .submit_and_wait_with_policy(
                IoctlJobRequest::plain(BrokerFd(1), 7, 0, 0),
                || true,
                long_budget,
            )
            .unwrap();
        let elapsed = t0.elapsed();
        worker.join().unwrap();

        assert_eq!(res.ret, 42);
        assert!(
            elapsed < Duration::from_secs(1),
            "spin waited {elapsed:?} instead of returning on completion"
        );
    }

    #[test]
    fn time_spin_honours_deadline_before_futex_wait() {
        let budget = Duration::from_millis(20);
        let limit = Duration::from_secs(2);
        let policy = SpinPolicy::Time(budget);

        let server_ring = Arc::new(IoctlRing::create().unwrap());
        let wake = Arc::new(AtomicBool::new(false));
        let sr = Arc::clone(&server_ring);
        let w = Arc::clone(&wake);
        let t0 = Instant::now();
        let sleeper = thread::spawn(move || {
            sr.wait_for_work_with_policy(|| w.load(Ordering::SeqCst), policy);
        });
        let entered = wait_until(limit, || {
            server_ring.header().server_sleepers.load(Ordering::SeqCst) != 0
        });
        let worker_spun = t0.elapsed();
        wake.store(true, Ordering::SeqCst);
        server_ring.wake_one_worker();
        sleeper.join().unwrap();
        assert!(
            entered,
            "worker did not enter futex wait within {limit:?} for budget {budget:?}"
        );
        assert!(
            worker_spun >= budget && worker_spun < limit,
            "worker entered futex after {worker_spun:?} for budget {budget:?}"
        );

        let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
        let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
        let cr = Arc::clone(&client_ring);
        let t1 = Instant::now();
        let submitter = thread::spawn(move || {
            cr.submit_and_wait_with_policy(
                IoctlJobRequest::plain(BrokerFd(1), 11, 0, 0),
                || true,
                policy,
            )
        });
        let slot = &server_ring.header().slots[0];
        let entered = wait_until(limit, || {
            slot.done_futex.load(Ordering::SeqCst) == WAIT_SLEEPING
        });
        let client_spun = t1.elapsed();
        if !entered {
            server_ring.revoke();
            let _ = submitter.join();
            panic!("client did not enter futex wait within {limit:?} for budget {budget:?}");
        }
        let job = server_ring.try_claim().expect("job waiting");
        job.complete(Ok(IoctlResult { ret: 99 }));
        assert_eq!(submitter.join().unwrap().unwrap().ret, 99);
        assert!(
            client_spun >= budget && client_spun < limit,
            "client entered futex after {client_spun:?} for budget {budget:?}"
        );
    }

    #[test]
    fn zero_time_budget_skips_spin_and_enters_futex_wait() {
        let mut polls = 0u32;
        assert!(!spin_until(SpinPolicy::Time(Duration::ZERO), || {
            polls += 1;
            false
        }));
        assert_eq!(polls, 0);

        let server_ring = Arc::new(IoctlRing::create().unwrap());
        let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
        let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
        let zero = SpinPolicy::Time(Duration::ZERO);

        let sr = Arc::clone(&server_ring);
        let wake = Arc::new(AtomicBool::new(false));
        let w = Arc::clone(&wake);
        let worker_polls = Arc::new(AtomicU32::new(0));
        let wp = Arc::clone(&worker_polls);
        let waiter = thread::spawn(move || {
            sr.wait_for_work_with_policy(
                || {
                    wp.fetch_add(1, Ordering::Relaxed);
                    w.load(Ordering::SeqCst)
                },
                zero,
            );
        });
        while server_ring.header().server_sleepers.load(Ordering::SeqCst) == 0 {
            thread::yield_now();
        }
        assert!(
            worker_polls.load(Ordering::Relaxed) <= 2,
            "zero budget polled should_wake {} times before futex wait",
            worker_polls.load(Ordering::Relaxed)
        );
        wake.store(true, Ordering::SeqCst);
        server_ring.wake_one_worker();
        waiter.join().unwrap();

        let cr = Arc::clone(&client_ring);
        let submitter = thread::spawn(move || {
            cr.submit_and_wait_with_policy(
                IoctlJobRequest::plain(BrokerFd(1), 13, 0, 0),
                || true,
                zero,
            )
        });
        let slot = &server_ring.header().slots[0];
        while slot.done_futex.load(Ordering::SeqCst) != WAIT_SLEEPING {
            thread::yield_now();
        }
        let job = server_ring.try_claim().expect("job waiting");
        job.complete(Ok(IoctlResult { ret: 13 }));
        assert_eq!(submitter.join().unwrap().unwrap().ret, 13);
    }

    #[test]
    fn revoke_during_time_spin_cancels_immediately() {
        let server_ring = Arc::new(IoctlRing::create().unwrap());
        let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
        let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
        let long_budget = SpinPolicy::Time(Duration::from_secs(5));

        let sr = Arc::clone(&server_ring);
        let worker = thread::spawn(move || {
            sr.wait_for_work_with_policy(|| false, long_budget);
        });
        let cr = Arc::clone(&client_ring);
        let submitter = thread::spawn(move || {
            cr.submit_and_wait_with_policy(
                IoctlJobRequest::plain(BrokerFd(1), 19, 0, 0),
                || true,
                long_budget,
            )
        });

        let slot = &server_ring.header().slots[0];
        while slot.state.load(Ordering::SeqCst) != SLOT_SUBMITTED {
            thread::yield_now();
        }
        let t0 = Instant::now();
        server_ring.revoke();
        let res = submitter.join().unwrap();
        worker.join().unwrap();
        let elapsed = t0.elapsed();

        assert_eq!(res.unwrap_err(), BrokerError::NotActive);
        assert!(
            elapsed < Duration::from_secs(1),
            "revoke waited {elapsed:?} instead of cancelling during spin"
        );
    }

    #[test]
    fn slot_cancelled_during_time_spin_returns_immediately() {
        let server_ring = Arc::new(IoctlRing::create().unwrap());
        let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
        let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());
        let long_budget = SpinPolicy::Time(Duration::from_secs(5));

        let cr = Arc::clone(&client_ring);
        let submitter = thread::spawn(move || {
            cr.submit_and_wait_with_policy(
                IoctlJobRequest::plain(BrokerFd(5), 1, 0, 0),
                || true,
                long_budget,
            )
        });

        let limit = Duration::from_secs(2);
        let submitted = wait_until(limit, || {
            server_ring.header().submit_seq.load(Ordering::SeqCst) != 0
        });
        if !submitted {
            server_ring.revoke();
            let _ = submitter.join();
            panic!("submitter did not publish submission within {limit:?}");
        }

        let slot = &server_ring.header().slots[0];
        let t0 = Instant::now();
        slot.state.store(SLOT_CANCELLED, Ordering::SeqCst);
        slot.done_futex.store(WAIT_REVOKED, Ordering::SeqCst);
        sys::futex_wake(&slot.done_futex, i32::MAX);
        let res = submitter.join().unwrap();
        let elapsed = t0.elapsed();

        assert_eq!(res.unwrap_err(), BrokerError::NotActive);
        assert!(
            elapsed < limit,
            "cancelled slot waited {elapsed:?} instead of returning during spin"
        );
    }

    #[test]
    fn worker_revoke_during_time_spin_returns_immediately() {
        let server_ring = Arc::new(IoctlRing::create().unwrap());
        let long_budget = SpinPolicy::Time(Duration::from_secs(5));
        let entered = Arc::new(AtomicBool::new(false));

        let sr = Arc::clone(&server_ring);
        let e = Arc::clone(&entered);
        let worker = thread::spawn(move || {
            sr.wait_for_work_with_policy(
                || {
                    e.store(true, Ordering::Release);
                    false
                },
                long_budget,
            );
        });

        let limit = Duration::from_secs(2);
        let started = wait_until(limit, || entered.load(Ordering::Acquire));
        if !started {
            server_ring.revoke();
            let _ = worker.join();
            panic!("worker did not enter spin within {limit:?}");
        }

        let t0 = Instant::now();
        server_ring.revoke();
        worker.join().unwrap();
        let elapsed = t0.elapsed();

        assert!(
            elapsed < limit,
            "worker revoke waited {elapsed:?} instead of returning during spin"
        );
    }
}
