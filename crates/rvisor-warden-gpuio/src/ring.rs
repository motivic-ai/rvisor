//! Per-epoch lock-free Vyukov SHM ioctl ring with cross-process Linux `futex`.
//!
//! Selected by the transport benchmarks in `BENCHMARKS.md`: broker worker threads
//! pull ioctl jobs directly from this ring and wake the submitting warden thread's
//! per-slot completion futex directly, avoiding UDS serialization and extra thread
//! wakeups on the hot path while consuming 0% CPU when idle.
//!
//! Upgrade isolation: each `Active` epoch gets its own ring `memfd` delivered over
//! `SCM_RIGHTS` in `AttachActive` / `CommitActive`. A `Standby` warden receives no
//! ring until `CommitActive`. When `CommitActive` promotes a standby, the old
//! epoch's ring is atomically revoked so any subsequent submission from the demoted
//! warden is rejected with [`BrokerError::NotActive`], while already-running host
//! ioctls finish cleanly and deliver their completion to the caller.

use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering, fence};
use std::thread;

use crate::error::{BrokerError, BrokerErrorCode, Result};
use crate::protocol::{BrokerFd, IoctlResult};
use crate::sys;

/// Number of cache-line-aligned slots in each ioctl ring (must be power of two).
pub const IOCTL_RING_CAPACITY: usize = 64;
const RING_MASK: usize = IOCTL_RING_CAPACITY - 1;

/// Magic number stored in the ring header (`"RVGI"` little-endian).
const RING_MAGIC: u32 = u32::from_le_bytes(*b"RVGI");
const RING_VERSION: u32 = 1;

/// Bounded adaptive spin iterations before entering cross-process `FUTEX_WAIT`
/// (0% idle CPU when quiescent; eliminates kernel wakeup latency under bursts).
const SPIN_ITERS: u32 = 256;

const WAIT_NONE: u32 = 0;
const WAIT_SLEEPING: u32 = 1;
const WAIT_DONE: u32 = 2;
const WAIT_REVOKED: u32 = 3;

const CLAIM_UNCLAIMED: u32 = 0;
const CLAIM_WORKER: u32 = 1;
const CLAIM_CANCELLED: u32 = 2;

/// One cache-line-aligned Vyukov submission/completion slot in shared memory.
#[repr(C, align(64))]
struct IoctlSlot {
    /// Monotonic Vyukov turn counter per slot (initialized to `idx * 3`):
    /// - `ticket * 3`: free for producer `ticket`
    /// - `ticket * 3 + 1`: ready for consumer `head == ticket`
    /// - `ticket * 3 + 2`: completed for producer `ticket`
    turn: AtomicU64,
    /// Per-slot cross-process completion futex word.
    done_futex: AtomicU32,
    /// Mutual-exclusion claim word resolving worker execution vs revoke cancellation.
    claimed: AtomicU32,
    fd: AtomicU32,
    arena_len: AtomicU32,
    request: AtomicU64,
    arena_offset: AtomicU64,
    flags: AtomicU32,
    error_code: AtomicU32,
    errno: AtomicI32,
    ret: AtomicI32,
    _pad: [u32; 2],
}

const _: () = assert!(mem::size_of::<IoctlSlot>() == 64);

#[repr(C, align(64))]
struct IoctlRingHeader {
    magic: AtomicU32,
    version: AtomicU32,
    revoked: AtomicU32,
    submit_seq: AtomicU32,
    server_sleepers: AtomicU32,
    _pad0: [u32; 11],
    prod_tail: AtomicU64,
    _pad1: [u64; 7],
    cons_head: AtomicU64,
    _pad2: [u64; 7],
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
}

/// Shared-memory lock-free ioctl ring mapped in both broker and active warden.
pub struct IoctlRing {
    fd: OwnedFd,
    ptr: *mut u8,
    map_len: usize,
}

// SAFETY: All cross-thread and cross-process access goes through atomic fields in `IoctlRingHeader`.
unsafe impl Send for IoctlRing {}
// SAFETY: Concurrent submission and consumption are synchronized via Vyukov turn counters and atomics.
unsafe impl Sync for IoctlRing {}

impl IoctlRing {
    fn map_size() -> usize {
        let raw = mem::size_of::<IoctlRingHeader>();
        let page = sys::page_size();
        raw.div_ceil(page) * page
    }

    /// Creates and initializes a fresh per-epoch `IoctlRing` backed by `memfd_create`.
    pub fn create() -> Result<Self> {
        let map_len = Self::map_size();
        let fd = sys::create_memfd("rvisor-gpuio-ring", map_len)?;
        let ptr = sys::mmap_shared(
            fd.as_raw_fd(),
            0,
            map_len,
            libc::PROT_READ | libc::PROT_WRITE,
        )?;
        let ring = Self { fd, ptr, map_len };
        let hdr = ring.header();
        hdr.magic.store(RING_MAGIC, Ordering::Relaxed);
        hdr.version.store(RING_VERSION, Ordering::Relaxed);
        hdr.revoked.store(0, Ordering::Relaxed);
        hdr.submit_seq.store(0, Ordering::Relaxed);
        hdr.server_sleepers.store(0, Ordering::Relaxed);
        hdr.prod_tail.store(0, Ordering::Relaxed);
        hdr.cons_head.store(0, Ordering::Relaxed);
        for (i, slot) in hdr.slots.iter().enumerate() {
            slot.turn.store((i as u64) * 3, Ordering::Relaxed);
            slot.done_futex.store(WAIT_NONE, Ordering::Relaxed);
            slot.claimed.store(CLAIM_UNCLAIMED, Ordering::Relaxed);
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
        let ring = Self { fd, ptr, map_len };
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

    /// Borrows the underlying `memfd` for `SCM_RIGHTS` passing.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    #[inline]
    fn header(&self) -> &IoctlRingHeader {
        // SAFETY: `self.ptr` is page-aligned (`>= 64`-byte aligned) and mapped for at least
        // `size_of::<IoctlRingHeader>()` bytes for the full lifetime of `self`.
        unsafe { &*(self.ptr as *const IoctlRingHeader) }
    }

    /// Returns `true` if this ring has been revoked (epoch superseded or broker shutting down).
    #[inline]
    pub fn is_revoked(&self) -> bool {
        self.header().revoked.load(Ordering::Acquire) != 0
    }

    /// Atomically revokes this ring (called on `CommitActive`, active crash, or broker teardown).
    ///
    /// Wakes all sleeping broker workers AND wakes/cancels any unclaimed sleeping client slots
    /// so no thread can hang waiting on a retired epoch.
    pub fn revoke(&self) {
        let hdr = self.header();
        hdr.revoked.store(1, Ordering::SeqCst);

        // Wake every broker worker waiting for new submissions.
        hdr.submit_seq.fetch_add(1, Ordering::SeqCst);
        sys::futex_wake(&hdr.submit_seq, i32::MAX);

        // Cancel any unclaimed slots and wake sleeping producers so they observe revocation.
        for slot in &hdr.slots {
            let cancelled = slot
                .claimed
                .compare_exchange(
                    CLAIM_UNCLAIMED,
                    CLAIM_CANCELLED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
                || slot.claimed.load(Ordering::SeqCst) == CLAIM_CANCELLED;
            if cancelled {
                slot.done_futex.store(WAIT_REVOKED, Ordering::SeqCst);
                sys::futex_wake(&slot.done_futex, i32::MAX);
            }
        }
    }

    /// Wakes one sleeping broker worker (used when a UDS fallback job arrives while workers
    /// are parked on this ring).
    pub fn wake_one_worker(&self) {
        let hdr = self.header();
        hdr.submit_seq.fetch_add(1, Ordering::AcqRel);
        if hdr.server_sleepers.load(Ordering::Acquire) > 0 {
            sys::futex_wake(&hdr.submit_seq, 1);
        }
    }

    /// Submits an ioctl request from a warden thread and waits for its completion.
    pub fn submit_and_wait(&self, req: IoctlJobRequest) -> Result<IoctlResult> {
        let hdr = self.header();

        // Reserve a monotonic ticket if the ring is live and has capacity.
        let ticket = loop {
            if hdr.revoked.load(Ordering::Acquire) != 0 {
                return Err(BrokerError::NotActive);
            }
            let tail = hdr.prod_tail.load(Ordering::Acquire);
            let head = hdr.cons_head.load(Ordering::Acquire);
            if tail.saturating_sub(head) >= IOCTL_RING_CAPACITY as u64 {
                return Err(BrokerError::Busy);
            }
            if hdr
                .prod_tail
                .compare_exchange_weak(tail, tail + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                break tail;
            }
        };

        let slot = &hdr.slots[(ticket as usize) & RING_MASK];
        let free_turn = ticket * 3;
        let mut free_spins = 0u32;
        while slot.turn.load(Ordering::Acquire) != free_turn {
            if hdr.revoked.load(Ordering::Acquire) != 0 {
                return Err(BrokerError::NotActive);
            }
            if free_spins < 64 {
                std::hint::spin_loop();
                free_spins += 1;
            } else {
                thread::yield_now();
            }
        }

        // Write request parameters before publishing `ready_turn`.
        slot.fd.store(req.fd.0, Ordering::Relaxed);
        slot.request.store(req.request, Ordering::Relaxed);
        slot.arena_offset.store(req.arena_offset, Ordering::Relaxed);
        slot.arena_len.store(req.arena_len, Ordering::Relaxed);
        slot.flags.store(req.flags, Ordering::Relaxed);
        slot.done_futex.store(WAIT_NONE, Ordering::Relaxed);
        slot.claimed.store(CLAIM_UNCLAIMED, Ordering::Relaxed);
        slot.turn.store(ticket * 3 + 1, Ordering::Release);

        // Notify broker workers.
        hdr.submit_seq.fetch_add(1, Ordering::AcqRel);
        if hdr.server_sleepers.load(Ordering::Acquire) > 0 {
            sys::futex_wake(&hdr.submit_seq, 1);
        }

        let done_turn = ticket * 3 + 2;

        // Short adaptive spin before entering `FUTEX_WAIT`.
        for _ in 0..SPIN_ITERS {
            if slot.turn.load(Ordering::Acquire) == done_turn {
                return Self::consume_completion(slot, ticket);
            }
            if hdr.revoked.load(Ordering::Acquire) != 0 {
                break;
            }
            std::hint::spin_loop();
        }

        loop {
            if slot.turn.load(Ordering::Acquire) == done_turn {
                return Self::consume_completion(slot, ticket);
            }

            if hdr.revoked.load(Ordering::SeqCst) != 0 {
                match slot.claimed.compare_exchange(
                    CLAIM_UNCLAIMED,
                    CLAIM_CANCELLED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) | Err(CLAIM_CANCELLED) => return Err(BrokerError::NotActive),
                    Err(_) => {
                        // A broker worker already claimed this slot and is executing the host
                        // ioctl right now; continue waiting for its completion.
                    }
                }
            }

            if slot.done_futex.load(Ordering::Acquire) == WAIT_NONE {
                let _ = slot.done_futex.compare_exchange(
                    WAIT_NONE,
                    WAIT_SLEEPING,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
            }

            if slot.turn.load(Ordering::Acquire) == done_turn {
                return Self::consume_completion(slot, ticket);
            }
            if hdr.revoked.load(Ordering::SeqCst) != 0
                && slot.claimed.load(Ordering::SeqCst) != CLAIM_WORKER
            {
                continue;
            }
            if slot.done_futex.load(Ordering::SeqCst) == WAIT_SLEEPING {
                sys::futex_wait(&slot.done_futex, WAIT_SLEEPING);
            }
        }
    }

    fn consume_completion(slot: &IoctlSlot, ticket: u64) -> Result<IoctlResult> {
        let code_raw = slot.error_code.load(Ordering::Relaxed);
        let errno = slot.errno.load(Ordering::Relaxed);
        let ret = slot.ret.load(Ordering::Relaxed);
        // Release slot for `ticket + IOCTL_RING_CAPACITY`.
        slot.turn
            .store((ticket + IOCTL_RING_CAPACITY as u64) * 3, Ordering::Release);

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

    /// Attempts to claim the next submitted slot for execution by a broker worker thread.
    pub fn try_claim(&self) -> Option<ClaimedRingJob<'_>> {
        let hdr = self.header();
        loop {
            if hdr.revoked.load(Ordering::Acquire) != 0 {
                return None;
            }
            let head = hdr.cons_head.load(Ordering::Acquire);
            let tail = hdr.prod_tail.load(Ordering::Acquire);
            if head >= tail {
                return None;
            }
            if hdr
                .cons_head
                .compare_exchange_weak(head, head + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
            {
                continue;
            }

            let slot = &hdr.slots[(head as usize) & RING_MASK];
            let ready_turn = head * 3 + 1;
            let mut spins = 0u32;
            while slot.turn.load(Ordering::Acquire) != ready_turn {
                if hdr.revoked.load(Ordering::Acquire) != 0 {
                    return None;
                }
                if spins < 64 {
                    std::hint::spin_loop();
                    spins += 1;
                } else {
                    thread::yield_now();
                }
            }

            if hdr.revoked.load(Ordering::SeqCst) != 0 {
                let _ = slot.claimed.compare_exchange(
                    CLAIM_UNCLAIMED,
                    CLAIM_CANCELLED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                Self::write_completion(slot, head, Err(BrokerError::NotActive));
                return None;
            }

            if slot
                .claimed
                .compare_exchange(
                    CLAIM_UNCLAIMED,
                    CLAIM_WORKER,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_err()
            {
                // Cancelled by producer after revocation.
                continue;
            }

            let req = IoctlJobRequest {
                fd: BrokerFd(slot.fd.load(Ordering::Relaxed)),
                request: slot.request.load(Ordering::Relaxed),
                arena_offset: slot.arena_offset.load(Ordering::Relaxed),
                arena_len: slot.arena_len.load(Ordering::Relaxed),
                flags: slot.flags.load(Ordering::Relaxed),
            };
            return Some(ClaimedRingJob { slot, head, req });
        }
    }

    /// Parks a broker worker thread using brief adaptive spin then `FUTEX_WAIT` until new
    /// work arrives, this ring is revoked, or `should_wake()` returns `true`.
    pub fn wait_for_work<F>(&self, should_wake: F)
    where
        F: Fn() -> bool,
    {
        let hdr = self.header();
        for _ in 0..SPIN_ITERS {
            if hdr.cons_head.load(Ordering::Relaxed) < hdr.prod_tail.load(Ordering::Acquire)
                || hdr.revoked.load(Ordering::Acquire) != 0
                || should_wake()
            {
                return;
            }
            std::hint::spin_loop();
        }

        let seq = hdr.submit_seq.load(Ordering::Acquire);
        if hdr.cons_head.load(Ordering::Acquire) < hdr.prod_tail.load(Ordering::Acquire)
            || hdr.revoked.load(Ordering::Acquire) != 0
            || should_wake()
        {
            return;
        }
        hdr.server_sleepers.fetch_add(1, Ordering::AcqRel);
        if hdr.cons_head.load(Ordering::Acquire) == hdr.prod_tail.load(Ordering::Acquire)
            && hdr.revoked.load(Ordering::Acquire) == 0
            && !should_wake()
            && hdr.submit_seq.load(Ordering::Acquire) == seq
        {
            sys::futex_wait(&hdr.submit_seq, seq);
        }
        hdr.server_sleepers.fetch_sub(1, Ordering::AcqRel);
    }

    fn write_completion(slot: &IoctlSlot, head: u64, res: Result<IoctlResult>) {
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
        slot.turn.store(head * 3 + 2, Ordering::Release);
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

/// Exclusive handle to a claimed ioctl ring slot held by a broker worker thread.
pub struct ClaimedRingJob<'a> {
    slot: &'a IoctlSlot,
    head: u64,
    req: IoctlJobRequest,
}

impl ClaimedRingJob<'_> {
    /// Returns the decoded ioctl job parameters.
    pub const fn request(&self) -> IoctlJobRequest {
        self.req
    }

    /// Publishes the execution result into shared memory and wakes the submitting warden thread.
    pub fn complete(self, res: Result<IoctlResult>) {
        IoctlRing::write_completion(self.slot, self.head, res);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn ring_roundtrip_and_revocation_unblocks_submitter() {
        let server_ring = Arc::new(IoctlRing::create().unwrap());
        let dup = sys::dup_cloexec(server_ring.fd().as_raw_fd()).unwrap();
        let client_ring = Arc::new(IoctlRing::from_fd(dup).unwrap());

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

        for i in 1..=8u64 {
            let res = client_ring
                .submit_and_wait(IoctlJobRequest {
                    fd: BrokerFd(5),
                    request: i,
                    arena_offset: 0,
                    arena_len: 64,
                    flags: 0,
                })
                .unwrap();
            assert_eq!(res.ret, i as i32 * 10);
        }
        worker.join().unwrap();

        // Revoke while no worker is running; a subsequent submit must immediately return NotActive.
        server_ring.revoke();
        let err = client_ring
            .submit_and_wait(IoctlJobRequest {
                fd: BrokerFd(5),
                request: 99,
                arena_offset: 0,
                arena_len: 64,
                flags: 0,
            })
            .unwrap_err();
        assert_eq!(err, BrokerError::NotActive);
    }
}
