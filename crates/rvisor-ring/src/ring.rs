//! Security-hardened, lock-free shared-memory framed SPSC ring buffer.
//!
//! # Shared-Memory Layout
//!
//! | Offset | Size | Field | Notes |
//! |---|---|---|---|
//! | `0` | 4 | `magic` | `*b"RVSR"` |
//! | `4` | 2 | `version` | Little-endian `u16` (`MIN_RING_VERSION..=RING_VERSION`) |
//! | `6` | 2 | `flags` | Little-endian `u16` (must be `0` in v1) |
//! | `8` | 4 | `capacity` | Little-endian `u32`, power-of-two bytes in `4 KiB..=64 MiB` |
//! | `12` | 4 | `max_msg_len` | Little-endian `u32`, `<= capacity - FRAME_HEADER_SIZE` |
//! | `16` | 4 | `data_offset` | Little-endian `u32`, fixed at `DATA_OFFSET` (4096) |
//! | `64` | 8 | `head` | `AtomicU64` (producer cache line, 64-byte aligned) |
//! | `72` | 4 | `prod_state` | `AtomicU32` (bit 0: closed, bit 1: waiting) |
//! | `128` | 8 | `tail` | `AtomicU64` (consumer cache line, 64-byte aligned) |
//! | `136` | 4 | `cons_state` | `AtomicU32` (bit 0: closed, bit 1: waiting) |
//! | `4096` | `capacity` | `data` | Page-aligned circular framed byte ring |
//!
//! # Untrusted-Peer Hardening
//!
//! Host daemons (`rvisor-worker-pager`, `rvisor-worker-switch`, volume relay) treat every warden
//! as potentially compromised:
//! - On Linux, ring memfds are sealed with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`, and
//!   `attach` verifies `F_SEAL_SHRINK` so a malicious peer cannot trigger `SIGBUS` via `ftruncate`.
//! - No Rust `&[u8]` or `&mut [u8]` slice is ever constructed over peer-writable shared memory.
//!   All header fields, frame metadata, and payload transfers use aligned atomic loads/stores
//!   (`AtomicU64`/`AtomicU32`/`AtomicU8`), copying payloads into caller-owned private `Vec<u8>`.
//! - Header parameters (`capacity`, `max_msg_len`) are read once on attach, validated, and cached
//!   in process-private memory.
//! - Producer and consumer each track their own private cursor (`local_head` / `local_tail`) and
//!   validate peer cursors, monotonicity, alignment, bounds, and frame headers on every operation,
//!   returning `Err(RingError::Corrupted(_))` without panicking or accessing out of bounds.

use core::cell::Cell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::sync::atomic::{self, AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::error::RingError;
use crate::memfd::{create_anonymous_shm_fd, stat_regular_file_len, verify_ring_size_sealed};
use crate::wake::{WakeReceiver, WakeSender, wake_channel};

/// Magic bytes at offset `0` of every shared-memory ring header (`"RVSR"`).
pub const RING_MAGIC: [u8; 4] = *b"RVSR";

/// Current shared-memory ring header version.
pub const RING_VERSION: u16 = 1;

/// Oldest shared-memory ring header version accepted for N / N-1 compatibility.
pub const MIN_RING_VERSION: u16 = 1;

/// Minimum supported ring data-region capacity (4 KiB).
pub const MIN_CAPACITY: u32 = 4 * 1024;

/// Maximum supported ring data-region capacity (64 MiB).
pub const MAX_CAPACITY: u32 = 64 * 1024 * 1024;

/// Default ring data-region capacity (64 KiB).
pub const DEFAULT_CAPACITY: u32 = 64 * 1024;

/// Default maximum message payload size (16 KiB).
pub const DEFAULT_MAX_MSG_LEN: u32 = 16 * 1024;

/// Default adaptive busy-spin iterations before falling back to `poll(2)`.
pub const DEFAULT_SPIN_ITERS: u32 = 128;

/// Iterations between monotonic-clock reads during time-bounded spinning (power of two).
pub const SPIN_CLOCK_CHECK_INTERVAL: u32 = 16;

/// Pre-sleep busy-spin policy for blocking ring operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinPolicy {
    /// Spin for a fixed number of `core::hint::spin_loop()` iterations (`0` disables spinning).
    Iters(u32),
    /// Spin until the monotonic clock reports at least `Duration` elapsed
    /// (`Duration::ZERO` disables spinning).
    Duration(Duration),
}

/// Byte offset where the circular data region begins (page-aligned, isolating control atomics from
/// data even on 128-byte cache-line CPUs).
pub const DATA_OFFSET: usize = 4096;

/// Size in bytes of each per-message frame header (`len: u32`, `flags: u32`).
pub const FRAME_HEADER_SIZE: usize = 8;

/// Alignment in bytes of every frame in the data region (guarantees 8-byte aligned frame headers
/// and 8-byte aligned payload start addresses).
pub const FRAME_ALIGN: usize = 8;

/// Byte offset of `magic` in the shared-memory header.
pub const HEADER_OFF_MAGIC: usize = 0;
/// Byte offset of `version` (`u16` LE) in the shared-memory header.
pub const HEADER_OFF_VERSION: usize = 4;
/// Byte offset of `flags` (`u16` LE) in the shared-memory header.
pub const HEADER_OFF_FLAGS: usize = 6;
/// Byte offset of `capacity` (`u32` LE) in the shared-memory header.
pub const HEADER_OFF_CAPACITY: usize = 8;
/// Byte offset of `max_msg_len` (`u32` LE) in the shared-memory header.
pub const HEADER_OFF_MAX_MSG_LEN: usize = 12;
/// Byte offset of `data_offset` (`u32` LE) in the shared-memory header.
pub const HEADER_OFF_DATA_OFFSET: usize = 16;
/// Byte offset of producer `head` (`AtomicU64`, 64-byte aligned).
pub const HEADER_OFF_HEAD: usize = 64;
/// Byte offset of producer `prod_state` (`AtomicU32`).
pub const HEADER_OFF_PROD_STATE: usize = 72;
/// Byte offset of consumer `tail` (`AtomicU64`, 64-byte aligned).
pub const HEADER_OFF_TAIL: usize = 128;
/// Byte offset of consumer `cons_state` (`AtomicU32`).
pub const HEADER_OFF_CONS_STATE: usize = 136;

/// State bit indicating the endpoint has been closed.
const STATE_CLOSED: u32 = 1 << 0;
/// State bit indicating the endpoint is armed/sleeping and requires a wakeup signal.
const STATE_WAITING: u32 = 1 << 1;

const _: () = {
    assert!(core::mem::align_of::<AtomicU64>() <= 8);
    assert!(core::mem::align_of::<AtomicU32>() <= 4);
    assert!(HEADER_OFF_HEAD.is_multiple_of(64));
    assert!(HEADER_OFF_TAIL.is_multiple_of(64));
    assert!(DATA_OFFSET.is_multiple_of(4096));
    assert!(FRAME_HEADER_SIZE == 8);
    assert!(FRAME_ALIGN == 8);
    assert!(SPIN_CLOCK_CHECK_INTERVAL.is_power_of_two());
};

/// Returns `true` if `version` is within the supported `MIN_RING_VERSION..=RING_VERSION` window.
pub const fn is_supported_ring_version(version: u16) -> bool {
    version >= MIN_RING_VERSION && version <= RING_VERSION
}

/// Configuration for creating a shared-memory SPSC ring.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RingConfig {
    /// Power-of-two byte capacity of the data region (`MIN_CAPACITY..=MAX_CAPACITY`).
    pub capacity: u32,
    /// Maximum payload length of a single framed message (`<= capacity - FRAME_HEADER_SIZE`).
    pub max_msg_len: u32,
    /// Busy-spin policy before sleeping in `poll(2)` on blocking operations.
    pub spin: SpinPolicy,
}

impl Default for RingConfig {
    fn default() -> Self {
        Self {
            capacity: DEFAULT_CAPACITY,
            max_msg_len: DEFAULT_MAX_MSG_LEN,
            spin: SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
        }
    }
}

impl RingConfig {
    /// Creates and validates a ring configuration with default adaptive spin count.
    pub fn new(capacity: u32, max_msg_len: u32) -> Result<Self, RingError> {
        let cfg = Self {
            capacity,
            max_msg_len,
            spin: SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Returns a copy of this configuration with a custom adaptive busy-spin count.
    pub const fn with_spin_iters(self, spin_iters: u32) -> Self {
        self.with_spin(SpinPolicy::Iters(spin_iters))
    }

    /// Returns a copy of this configuration with a custom pre-sleep spin policy.
    pub const fn with_spin(mut self, spin: SpinPolicy) -> Self {
        self.spin = spin;
        self
    }

    /// Returns the default configuration sized for virtual NIC GSO/TSO rings (512 KiB capacity,
    /// supporting 64 KiB payloads plus [`NIC_FRAME_META_LEN`](crate::NIC_FRAME_META_LEN)).
    pub const fn nic_default() -> Self {
        Self {
            capacity: crate::nic::NIC_DEFAULT_CAPACITY,
            max_msg_len: crate::nic::NIC_DEFAULT_MAX_MSG_LEN,
            spin: SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
        }
    }

    /// Validates that `capacity` and `max_msg_len` satisfy ring invariants.
    pub fn validate(&self) -> Result<(), RingError> {
        if !self.capacity.is_power_of_two() {
            return Err(RingError::InvalidConfig(
                "ring capacity must be a power of two",
            ));
        }
        if self.capacity < MIN_CAPACITY || self.capacity > MAX_CAPACITY {
            return Err(RingError::InvalidConfig(
                "ring capacity must be within 4 KiB..=64 MiB",
            ));
        }
        let max_allowed = self.capacity - (FRAME_HEADER_SIZE as u32);
        if self.max_msg_len > max_allowed {
            return Err(RingError::InvalidConfig(
                "max_msg_len exceeds capacity - FRAME_HEADER_SIZE",
            ));
        }
        Ok(())
    }
}

/// Descriptor bundle transferred to a remote process via `SCM_RIGHTS` to attach one side of a ring.
#[derive(Debug)]
pub(crate) struct RemoteRingFds {
    pub(crate) shm_fd: OwnedFd,
    pub(crate) wake_rx_fd: OwnedFd,
    pub(crate) wake_tx_fd: OwnedFd,
}

/// Validated metadata parsed once from a shared-memory ring header.
#[derive(Clone, Copy, Debug)]
struct ValidatedHeader {
    capacity: u32,
    max_msg_len: u32,
    initial_head: u64,
    initial_tail: u64,
}

/// RAII `MAP_SHARED` mapping of a ring's shared-memory region.
#[derive(Debug)]
struct ShmMapping {
    ptr: *mut u8,
    total_len: usize,
    fd: OwnedFd,
}

// SAFETY: All reads and writes through `ShmMapping::ptr` use strictly atomic operations
// (`AtomicU64`, `AtomicU32`, `AtomicU8`). No non-atomic Rust slice reference is ever constructed
// over peer-writable shared memory.
unsafe impl Send for ShmMapping {}
// SAFETY: Concurrent access through `&ShmMapping` uses strictly atomic operations. Exclusive
// producer/consumer ownership is enforced by `RingProducer` and `RingConsumer`.
unsafe impl Sync for ShmMapping {}

impl ShmMapping {
    fn map_rw(fd: OwnedFd, total_len: usize) -> Result<Self, RingError> {
        // SAFETY: `fd` is a valid regular file/memfd of at least `total_len` bytes, and
        // `MAP_SHARED` with `PROT_READ | PROT_WRITE` creates a page-aligned mapping.
        let raw = unsafe {
            libc::mmap(
                ptr::null_mut(),
                total_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd_internal(),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(RingError::Io(io::Error::last_os_error()));
        }
        let ptr = raw.cast::<u8>();
        if !(ptr as usize).is_multiple_of(64) {
            // SAFETY: `raw` was just returned by `mmap` with length `total_len`.
            unsafe {
                let _ = libc::munmap(raw, total_len);
            }
            return Err(RingError::Corrupted(
                "mmap returned non-64-byte-aligned address",
            ));
        }
        Ok(Self { ptr, total_len, fd })
    }

    #[inline]
    fn head(&self) -> &AtomicU64 {
        // SAFETY: `self.ptr` is 64-byte aligned, `HEADER_OFF_HEAD == 64` is 8-byte aligned, and
        // `self.total_len >= DATA_OFFSET + MIN_CAPACITY > 72`.
        unsafe { &*self.ptr.add(HEADER_OFF_HEAD).cast::<AtomicU64>() }
    }

    #[inline]
    fn prod_state(&self) -> &AtomicU32 {
        // SAFETY: `self.ptr` is 64-byte aligned, `HEADER_OFF_PROD_STATE == 72` is 4-byte aligned,
        // and within `self.total_len`.
        unsafe { &*self.ptr.add(HEADER_OFF_PROD_STATE).cast::<AtomicU32>() }
    }

    #[inline]
    fn tail(&self) -> &AtomicU64 {
        // SAFETY: `self.ptr` is 64-byte aligned, `HEADER_OFF_TAIL == 128` is 8-byte aligned, and
        // within `self.total_len`.
        unsafe { &*self.ptr.add(HEADER_OFF_TAIL).cast::<AtomicU64>() }
    }

    #[inline]
    fn cons_state(&self) -> &AtomicU32 {
        // SAFETY: `self.ptr` is 64-byte aligned, `HEADER_OFF_CONS_STATE == 136` is 4-byte aligned,
        // and within `self.total_len`.
        unsafe { &*self.ptr.add(HEADER_OFF_CONS_STATE).cast::<AtomicU32>() }
    }

    #[inline]
    fn data_ptr(&self) -> *mut u8 {
        // SAFETY: `DATA_OFFSET < self.total_len`.
        unsafe { self.ptr.add(DATA_OFFSET) }
    }

    #[inline]
    fn load_header_u32(&self, offset: usize) -> u32 {
        debug_assert!(offset.is_multiple_of(4) && offset + 4 <= DATA_OFFSET);
        // SAFETY: `self.ptr` is 64-byte aligned, `offset` is 4-byte aligned and within header.
        let raw = unsafe { (*self.ptr.add(offset).cast::<AtomicU32>()).load(Ordering::Acquire) };
        u32::from_le(raw)
    }

    #[inline]
    fn store_header_u32(&self, offset: usize, val: u32) {
        debug_assert!(offset.is_multiple_of(4) && offset + 4 <= DATA_OFFSET);
        // SAFETY: `self.ptr` is 64-byte aligned, `offset` is 4-byte aligned and within header.
        unsafe {
            (*self.ptr.add(offset).cast::<AtomicU32>()).store(val.to_le(), Ordering::Release);
        }
    }

    fn write_header(&self, cfg: RingConfig) {
        let magic_u32 = u32::from_le_bytes(RING_MAGIC);
        let ver_flags = u32::from(RING_VERSION);
        self.store_header_u32(HEADER_OFF_VERSION, ver_flags);
        self.store_header_u32(HEADER_OFF_CAPACITY, cfg.capacity);
        self.store_header_u32(HEADER_OFF_MAX_MSG_LEN, cfg.max_msg_len);
        self.store_header_u32(HEADER_OFF_DATA_OFFSET, DATA_OFFSET as u32);
        self.head().store(0, Ordering::Release);
        self.prod_state().store(0, Ordering::Release);
        self.tail().store(0, Ordering::Release);
        self.cons_state().store(0, Ordering::Release);
        // Publish magic last with Release ordering.
        self.store_header_u32(HEADER_OFF_MAGIC, magic_u32);
    }

    fn try_clone_fd(&self) -> Result<OwnedFd, RingError> {
        self.fd.try_clone().map_err(RingError::Io)
    }

    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

trait OwnedFdRawExt {
    fn as_raw_fd_internal(&self) -> RawFd;
}

impl OwnedFdRawExt for OwnedFd {
    fn as_raw_fd_internal(&self) -> RawFd {
        std::os::fd::AsRawFd::as_raw_fd(self)
    }
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.total_len` were obtained from a valid `libc::mmap` call
        // and are unmapped exactly once when the final `Arc<ShmMapping>` drops.
        unsafe {
            let _ = libc::munmap(self.ptr.cast::<libc::c_void>(), self.total_len);
        }
    }
}

/// Validates a shared-memory ring file descriptor, maps it, reads and validates the header once
/// into private memory, and returns the mapping plus validated metadata.
///
/// When `validate_cursors` is `false` (used by `attach_standby` on a live ring), skips the
/// unsynchronized `(head, tail)` snapshot check; `StandbyRing*::commit()` validates the cursors
/// after handover quiescence.
fn attach_and_validate_shm(
    fd: OwnedFd,
    validate_cursors: bool,
) -> Result<(Arc<ShmMapping>, ValidatedHeader), RingError> {
    // Verify `F_SEAL_SHRINK` BEFORE querying `fstat` so a malicious peer cannot race
    // `ftruncate(0)` + `F_ADD_SEALS` between `fstat` and `verify_ring_size_sealed` (SIGBUS DoS).
    verify_ring_size_sealed(fd.as_fd())?;
    let file_len = stat_regular_file_len(fd.as_fd())?;

    let min_total = DATA_OFFSET + (MIN_CAPACITY as usize);
    let max_total = DATA_OFFSET + (MAX_CAPACITY as usize);
    if file_len < min_total {
        return Err(RingError::Corrupted(
            "shared-memory ring backing is smaller than minimum ring size",
        ));
    }
    if file_len > max_total {
        return Err(RingError::Corrupted(
            "shared-memory ring backing exceeds maximum allowed ring size",
        ));
    }

    // Map only the initial header page first? File size is already bounded to <= 64 MiB + 4 KiB
    // and sealed against shrinking on Linux, so mapping `file_len` directly and verifying declared
    // capacity <= file_len - DATA_OFFSET is both single-syscall and strictly bounded.
    let mapping = ShmMapping::map_rw(fd, file_len)?;

    let magic = mapping.load_header_u32(HEADER_OFF_MAGIC).to_le_bytes();
    if magic != RING_MAGIC {
        return Err(RingError::Corrupted("invalid ring header magic"));
    }

    let ver_flags = mapping.load_header_u32(HEADER_OFF_VERSION);
    let version = (ver_flags & 0xFFFF) as u16;
    let flags = (ver_flags >> 16) as u16;
    if !is_supported_ring_version(version) {
        return Err(RingError::UnsupportedVersion {
            found: version,
            min: MIN_RING_VERSION,
            max: RING_VERSION,
        });
    }
    if flags != 0 {
        return Err(RingError::Corrupted("unknown non-zero ring header flags"));
    }

    let capacity = mapping.load_header_u32(HEADER_OFF_CAPACITY);
    let max_msg_len = mapping.load_header_u32(HEADER_OFF_MAX_MSG_LEN);
    let data_offset = mapping.load_header_u32(HEADER_OFF_DATA_OFFSET);

    if data_offset as usize != DATA_OFFSET {
        return Err(RingError::Corrupted("unexpected ring header data_offset"));
    }
    if !capacity.is_power_of_two() || !(MIN_CAPACITY..=MAX_CAPACITY).contains(&capacity) {
        return Err(RingError::Corrupted(
            "ring header capacity is not a valid power of two in 4 KiB..=64 MiB",
        ));
    }
    if max_msg_len > capacity - (FRAME_HEADER_SIZE as u32) {
        return Err(RingError::Corrupted(
            "ring header max_msg_len exceeds capacity - FRAME_HEADER_SIZE",
        ));
    }

    let needed = DATA_OFFSET
        .checked_add(capacity as usize)
        .ok_or(RingError::Corrupted("ring size overflow"))?;
    if file_len < needed {
        return Err(RingError::Corrupted(
            "ring backing file is smaller than header-declared capacity",
        ));
    }

    // Validate initial head/tail invariants when attaching directly (skipped on live-ring standby
    // attach, where `commit()` re-reads and validates after quiescence).
    let (head, tail) = if validate_cursors {
        let head = mapping.head().load(Ordering::Acquire);
        let tail = mapping.tail().load(Ordering::Acquire);
        if !head.is_multiple_of(FRAME_ALIGN as u64) || !tail.is_multiple_of(FRAME_ALIGN as u64) {
            return Err(RingError::Corrupted(
                "initial ring head or tail is not frame-aligned",
            ));
        }
        if tail > head || (head - tail) > capacity as u64 {
            return Err(RingError::Corrupted(
                "initial ring head/tail indices are inconsistent with capacity",
            ));
        }
        (head, tail)
    } else {
        (0, 0)
    };

    Ok((
        Arc::new(mapping),
        ValidatedHeader {
            capacity,
            max_msg_len,
            initial_head: head,
            initial_tail: tail,
        },
    ))
}

/// Owned shared-memory SPSC ring before splitting into [`RingProducer`] and [`RingConsumer`].
#[derive(Debug)]
pub struct ShmRing {
    shm: Arc<ShmMapping>,
    cfg: RingConfig,
    prod_wake_tx: WakeSender,
    prod_wake_rx: WakeReceiver,
    cons_wake_tx: WakeSender,
    cons_wake_rx: WakeReceiver,
}

impl ShmRing {
    /// Creates a new shared-memory framed SPSC ring backed by a sealed Linux `memfd` (or unlinked
    /// temp file on non-Linux Unix) and paired wakeup channels.
    pub fn create(cfg: RingConfig) -> Result<Self, RingError> {
        cfg.validate()?;
        let total_len = DATA_OFFSET
            .checked_add(cfg.capacity as usize)
            .ok_or(RingError::InvalidConfig("ring total size overflow"))?;

        let shm_fd = create_anonymous_shm_fd("rvisor-ring", total_len, true)?;
        let mapping = ShmMapping::map_rw(shm_fd, total_len)?;
        mapping.write_header(cfg);

        let (prod_wake_tx, prod_wake_rx) = wake_channel()?;
        let (cons_wake_tx, cons_wake_rx) = wake_channel()?;

        Ok(Self {
            shm: Arc::new(mapping),
            cfg,
            prod_wake_tx,
            prod_wake_rx,
            cons_wake_tx,
            cons_wake_rx,
        })
    }

    /// Convenience constructor that creates a ring and immediately splits it into
    /// `(RingProducer, RingConsumer)`.
    pub fn create_pair(cfg: RingConfig) -> Result<(RingProducer, RingConsumer), RingError> {
        Ok(Self::create(cfg)?.split())
    }

    /// Splits this ring into its exclusive [`RingProducer`] and [`RingConsumer`] endpoints.
    pub fn split(self) -> (RingProducer, RingConsumer) {
        let cap = self.cfg.capacity;
        let max_msg_len = self.cfg.max_msg_len;
        let spin = self.cfg.spin;

        let producer = RingProducer::from_parts(
            Arc::clone(&self.shm),
            cap,
            max_msg_len,
            spin,
            0,
            0,
            self.prod_wake_rx,
            self.cons_wake_tx,
        );
        let consumer = RingConsumer::from_parts(
            self.shm,
            cap,
            max_msg_len,
            spin,
            0,
            0,
            self.cons_wake_rx,
            self.prod_wake_tx,
        );
        (producer, consumer)
    }

    /// Creates a ring where the local side is the [`RingProducer`] and returns the descriptor
    /// bundle to send to a remote process to attach as [`RingConsumer`].
    pub(crate) fn create_for_remote_consumer(
        cfg: RingConfig,
    ) -> Result<(RingProducer, RemoteRingFds), RingError> {
        let ring = Self::create(cfg)?;
        let remote_shm = ring.shm.try_clone_fd()?;
        let producer = RingProducer::from_parts(
            ring.shm,
            cfg.capacity,
            cfg.max_msg_len,
            cfg.spin,
            0,
            0,
            ring.prod_wake_rx,
            ring.cons_wake_tx,
        );
        let remote = RemoteRingFds {
            shm_fd: remote_shm,
            wake_rx_fd: ring.cons_wake_rx.into_fd(),
            wake_tx_fd: ring.prod_wake_tx.into_fd(),
        };
        Ok((producer, remote))
    }

    /// Creates a ring where the local side is the [`RingConsumer`] and returns the descriptor
    /// bundle to send to a remote process to attach as [`RingProducer`].
    pub(crate) fn create_for_remote_producer(
        cfg: RingConfig,
    ) -> Result<(RingConsumer, RemoteRingFds), RingError> {
        let ring = Self::create(cfg)?;
        let remote_shm = ring.shm.try_clone_fd()?;
        let consumer = RingConsumer::from_parts(
            ring.shm,
            cfg.capacity,
            cfg.max_msg_len,
            cfg.spin,
            0,
            0,
            ring.cons_wake_rx,
            ring.prod_wake_tx,
        );
        let remote = RemoteRingFds {
            shm_fd: remote_shm,
            wake_rx_fd: ring.prod_wake_rx.into_fd(),
            wake_tx_fd: ring.cons_wake_tx.into_fd(),
        };
        Ok((consumer, remote))
    }

    /// Returns a borrowed view of the ring's shared-memory backing file descriptor.
    pub fn shm_fd(&self) -> BorrowedFd<'_> {
        self.shm.as_fd()
    }

    /// Returns the ring's data-region capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.cfg.capacity
    }

    /// Returns the ring's maximum message payload length in bytes.
    pub const fn max_msg_len(&self) -> u32 {
        self.cfg.max_msg_len
    }
}

/// Exclusive producer endpoint of a shared-memory framed SPSC ring (`Send`, `!Sync`).
///
/// For concurrent multi-threaded sends on one ring, wrap in [`MultiProducer`].
#[derive(Debug)]
pub struct RingProducer {
    shm: Arc<ShmMapping>,
    capacity: u32,
    mask: usize,
    max_msg_len: u32,
    spin_policy: SpinPolicy,
    local_head: u64,
    last_tail: u64,
    local_closed: AtomicBool,
    prod_wake_rx: WakeReceiver,
    cons_wake_tx: WakeSender,
    wake_waits: Arc<AtomicU64>,
    _not_sync: PhantomData<Cell<()>>,
}

impl RingProducer {
    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        shm: Arc<ShmMapping>,
        capacity: u32,
        max_msg_len: u32,
        spin: SpinPolicy,
        initial_head: u64,
        initial_tail: u64,
        prod_wake_rx: WakeReceiver,
        cons_wake_tx: WakeSender,
    ) -> Self {
        Self {
            shm,
            capacity,
            mask: (capacity as usize) - 1,
            max_msg_len,
            spin_policy: spin,
            local_head: initial_head,
            last_tail: initial_tail,
            local_closed: AtomicBool::new(false),
            prod_wake_rx,
            cons_wake_tx,
            wake_waits: Arc::new(AtomicU64::new(0)),
            _not_sync: PhantomData,
        }
    }

    /// Attaches as the producer of an existing shared-memory ring using file descriptors received
    /// over `SCM_RIGHTS`.
    ///
    /// Validates `F_SEAL_SHRINK` (on Linux), ring magic, version (`MIN_RING_VERSION..=RING_VERSION`),
    /// capacity, `max_msg_len`, and initial `head`/`tail` consistency.
    pub fn attach(
        shm_fd: OwnedFd,
        prod_wake_rx_fd: OwnedFd,
        cons_wake_tx_fd: OwnedFd,
        spin: SpinPolicy,
    ) -> Result<Self, RingError> {
        let (shm, hdr) = attach_and_validate_shm(shm_fd, true)?;
        let prod_wake_rx = WakeReceiver::from_fd(prod_wake_rx_fd)?;
        let cons_wake_tx = WakeSender::from_fd(cons_wake_tx_fd)?;
        Ok(Self::from_parts(
            shm,
            hdr.capacity,
            hdr.max_msg_len,
            spin,
            hdr.initial_head,
            hdr.initial_tail,
            prod_wake_rx,
            cons_wake_tx,
        ))
    }

    /// Attempts to push one framed message without blocking.
    ///
    /// - Returns `Ok(())` when the frame has been published.
    /// - Returns `Err(RingError::Full)` if there is insufficient free space.
    /// - Returns `Err(RingError::Closed)` if either side closed the ring.
    /// - Returns `Err(RingError::MessageTooLarge { .. })` if `msg.len() > self.max_msg_len()`.
    /// - Returns `Err(RingError::Corrupted(_))` if the peer corrupted shared-memory indices.
    pub fn try_push(&mut self, msg: &[u8]) -> Result<(), RingError> {
        if self.local_closed.load(Ordering::Relaxed) {
            return Err(RingError::Closed);
        }
        if msg.len() > self.max_msg_len as usize {
            return Err(RingError::MessageTooLarge {
                len: msg.len(),
                max: self.max_msg_len as usize,
            });
        }

        // Check peer closed before writing so we never enqueue into a closed consumer.
        let cons_state = self.shm.cons_state().load(Ordering::Acquire);
        if (cons_state & STATE_CLOSED) != 0 {
            return Err(RingError::Closed);
        }

        // Detect peer tampering with producer-owned head.
        if self.shm.head().load(Ordering::Relaxed) != self.local_head {
            return Err(RingError::Corrupted("peer tampered with producer head"));
        }

        // Load and validate consumer's tail once into a local register.
        let tail = self.shm.tail().load(Ordering::Acquire);
        if tail < self.last_tail {
            return Err(RingError::Corrupted("consumer tail moved backwards"));
        }
        if tail > self.local_head {
            return Err(RingError::Corrupted("consumer tail exceeded producer head"));
        }
        if !tail.is_multiple_of(FRAME_ALIGN as u64) {
            return Err(RingError::Corrupted("consumer tail is not frame-aligned"));
        }
        let used = self.local_head - tail;
        if used > self.capacity as u64 {
            return Err(RingError::Corrupted("used bytes exceed ring capacity"));
        }
        self.last_tail = tail;

        let frame_size = frame_size_for_payload(msg.len())?;
        let free = (self.capacity as u64) - used;
        if (frame_size as u64) > free {
            return Err(RingError::Full);
        }

        let new_head = self
            .local_head
            .checked_add(frame_size as u64)
            .ok_or(RingError::Corrupted("producer head overflow"))?;

        let hdr_off = (self.local_head as usize) & self.mask;
        let data_base = self.shm.data_ptr();

        // Write 8-byte frame header `(len_le, flags_le = 0)` using aligned atomic stores.
        // Because `hdr_off` is 8-byte aligned and `capacity` is a power of two >= 4096,
        // `hdr_off + 8 <= capacity` always holds without wrapping.
        // SAFETY: `data_base` is 4096-byte aligned and `hdr_off + 8 <= self.capacity`.
        unsafe {
            (*data_base.add(hdr_off).cast::<AtomicU32>())
                .store((msg.len() as u32).to_le(), Ordering::Relaxed);
            (*data_base.add(hdr_off + 4).cast::<AtomicU32>()).store(0u32, Ordering::Relaxed);
        }

        // Write payload + trailing zero alignment padding using atomic stores (never `&mut [u8]`).
        let payload_off = (hdr_off + FRAME_HEADER_SIZE) & self.mask;
        // SAFETY: `data_base` is 4096-byte aligned, `capacity` is power-of-two >= 4096,
        // `payload_off` is 8-byte aligned, and `msg.len() <= capacity - 8`.
        unsafe {
            atomic_write_ring_bytes(data_base, self.capacity as usize, payload_off, msg);
        }

        self.local_head = new_head;
        self.shm.head().store(new_head, Ordering::Release);

        // Dekker SeqCst fence pairs with consumer's SeqCst fence after setting STATE_WAITING so a
        // wakeup can never be lost under store-load reordering.
        atomic::fence(Ordering::SeqCst);
        if (self.shm.cons_state().load(Ordering::Relaxed) & STATE_WAITING) != 0 {
            let _ = self.cons_wake_tx.signal();
        }

        Ok(())
    }

    /// Pushes one framed message, spinning briefly and then blocking in `poll(2)` until space frees
    /// up, the peer closes, or `timeout` elapses.
    pub fn push_blocking(
        &mut self,
        msg: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), RingError> {
        self.push_blocking_or_hangup(msg, timeout, None)
    }

    /// [`Self::push_blocking`] that also fails with [`RingError::Closed`] when `hangup` (the
    /// companion socket) reports the peer gone.
    pub(crate) fn push_blocking_or_hangup(
        &mut self,
        msg: &[u8],
        timeout: Option<Duration>,
        hangup: Option<BorrowedFd<'_>>,
    ) -> Result<(), RingError> {
        match self.try_push(msg) {
            Err(RingError::Full) => {}
            other => return other,
        }
        if timeout == Some(Duration::ZERO) {
            return Err(RingError::TimedOut);
        }

        let mut spin_start = None;
        match self.spin_policy {
            SpinPolicy::Iters(iters) => {
                for _ in 0..iters {
                    core::hint::spin_loop();
                    match self.try_push(msg) {
                        Err(RingError::Full) => {}
                        other => return other,
                    }
                }
            }
            SpinPolicy::Duration(budget) if !budget.is_zero() => {
                let effective = timeout.map_or(budget, |t| budget.min(t));
                let start = Instant::now();
                spin_start = Some(start);
                let mut iter = 0u32;
                loop {
                    core::hint::spin_loop();
                    match self.try_push(msg) {
                        Err(RingError::Full) => {}
                        other => return other,
                    }
                    iter = iter.wrapping_add(1);
                    if (iter & (SPIN_CLOCK_CHECK_INTERVAL - 1)) == 0 && start.elapsed() >= effective
                    {
                        break;
                    }
                }
            }
            SpinPolicy::Duration(_) => {}
        }

        let deadline = timeout.map(|d| spin_start.unwrap_or_else(Instant::now) + d);

        loop {
            self.shm
                .prod_state()
                .fetch_or(STATE_WAITING, Ordering::Release);
            atomic::fence(Ordering::SeqCst);

            match self.try_push(msg) {
                Err(RingError::Full) => {}
                other => {
                    self.shm
                        .prod_state()
                        .fetch_and(!STATE_WAITING, Ordering::Release);
                    return other;
                }
            }

            let remaining = match deadline {
                None => None,
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        self.shm
                            .prod_state()
                            .fetch_and(!STATE_WAITING, Ordering::Release);
                        return Err(RingError::TimedOut);
                    }
                    Some(dl.duration_since(now))
                }
            };

            let woken = self.prod_wake_rx.wait(remaining, hangup);
            if matches!(woken, Ok(true)) {
                self.wake_waits.fetch_add(1, Ordering::Relaxed);
            }
            let _ = self.prod_wake_rx.drain();
            self.shm
                .prod_state()
                .fetch_and(!STATE_WAITING, Ordering::Release);

            match woken {
                Ok(true) => {}
                Ok(false) => match self.try_push(msg) {
                    Err(RingError::Full) => return Err(RingError::TimedOut),
                    other => return other,
                },
                Err(err) => return Err(err),
            }

            match self.try_push(msg) {
                Err(RingError::Full) => {}
                other => return other,
            }
        }
    }

    /// Closes the producer side, sets the shared `CLOSED` bit, and wakes any blocked consumer.
    ///
    /// Already-enqueued messages remain readable by the consumer before it observes
    /// [`RingError::Closed`]. Idempotent.
    pub fn close(&self) {
        if !self.local_closed.swap(true, Ordering::AcqRel) {
            self.shm
                .prod_state()
                .fetch_or(STATE_CLOSED, Ordering::Release);
            atomic::fence(Ordering::SeqCst);
            let _ = self.cons_wake_tx.signal();
        }
    }

    /// Returns `true` if either this producer or the peer consumer has closed the ring.
    pub fn is_closed(&self) -> bool {
        self.local_closed.load(Ordering::Acquire)
            || (self.shm.cons_state().load(Ordering::Acquire) & STATE_CLOSED) != 0
    }

    /// Arms wakeup notifications for external `poll`/`epoll` multiplexing on [`Self::wake_raw_fd`].
    ///
    /// Returns `Ok(true)` if the ring currently has fewer than `min_free_bytes` free (and is not
    /// closed) so the caller should wait on [`Self::wake_raw_fd`]; returns `Ok(false)` if space is
    /// already available or the ring is closed (automatically disarming).
    pub fn arm_wakeup(&self, min_free_bytes: usize) -> Result<bool, RingError> {
        if min_free_bytes > self.capacity as usize {
            return Err(RingError::InvalidConfig(
                "min_free_bytes exceeds ring capacity",
            ));
        }
        self.shm
            .prod_state()
            .fetch_or(STATE_WAITING, Ordering::Release);
        atomic::fence(Ordering::SeqCst);

        if self.shm.head().load(Ordering::Relaxed) != self.local_head {
            self.shm
                .prod_state()
                .fetch_and(!STATE_WAITING, Ordering::Release);
            return Err(RingError::Corrupted("peer tampered with producer head"));
        }

        let tail = self.shm.tail().load(Ordering::Acquire);
        if tail < self.last_tail
            || tail > self.local_head
            || !tail.is_multiple_of(FRAME_ALIGN as u64)
            || (self.local_head - tail) > self.capacity as u64
        {
            self.shm
                .prod_state()
                .fetch_and(!STATE_WAITING, Ordering::Release);
            return Err(RingError::Corrupted(
                "corrupted consumer tail observed in arm_wakeup",
            ));
        }

        let closed = self.is_closed();
        let free = (self.capacity as u64) - (self.local_head - tail);
        if closed || free >= min_free_bytes as u64 {
            self.shm
                .prod_state()
                .fetch_and(!STATE_WAITING, Ordering::Release);
            return Ok(false);
        }
        Ok(true)
    }

    /// Disarms wakeup notifications and drains any pending wakeup event.
    pub fn disarm_wakeup(&self) -> Result<(), RingError> {
        let _ = self.prod_wake_rx.drain();
        self.shm
            .prod_state()
            .fetch_and(!STATE_WAITING, Ordering::Release);
        Ok(())
    }

    /// Returns the raw pollable file descriptor signaled by the consumer when ring space frees up
    /// or the consumer closes.
    pub fn wake_raw_fd(&self) -> RawFd {
        self.prod_wake_rx.as_raw_fd()
    }

    /// Returns a borrowed view of the pollable wakeup file descriptor.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.prod_wake_rx.as_fd()
    }

    /// Duplicates the shared-memory backing file descriptor with `FD_CLOEXEC`.
    pub fn try_clone_shm_fd(&self) -> Result<OwnedFd, RingError> {
        self.shm.try_clone_fd()
    }

    /// Returns the ring's data-region capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Returns the maximum payload length accepted per message.
    pub const fn max_msg_len(&self) -> u32 {
        self.max_msg_len
    }

    /// Sets the adaptive busy-spin iteration count used by [`Self::push_blocking`].
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.spin_policy = SpinPolicy::Iters(spin_iters);
    }

    /// Sets a monotonic-clock time budget for busy-spinning in [`Self::push_blocking`].
    ///
    /// `Duration::ZERO` disables spinning, matching `set_spin_iters(0)`.
    pub fn set_spin_duration(&mut self, budget: Duration) {
        self.spin_policy = SpinPolicy::Duration(budget);
    }

    /// Sets the busy-spin policy used by [`Self::push_blocking`].
    pub fn set_spin_policy(&mut self, policy: SpinPolicy) {
        self.spin_policy = policy;
    }

    /// Returns the active busy-spin policy for [`Self::push_blocking`].
    pub const fn spin_policy(&self) -> SpinPolicy {
        self.spin_policy
    }

    /// Returns the number of kernel wakeup waits (`eventfd`/`poll`) completed by this producer.
    pub fn wake_count(&self) -> u64 {
        self.wake_waits.load(Ordering::Relaxed)
    }

    /// Returns a shared handle to this producer's kernel wakeup counter.
    pub fn wake_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.wake_waits)
    }

    /// Wraps this exclusive producer into a thread-safe, cloneable [`MultiProducer`].
    pub fn into_multi_producer(self) -> MultiProducer {
        MultiProducer::new(self)
    }

    /// Duplicates the `(shm_fd, prod_wake_rx_fd, cons_wake_tx_fd)` triple for handing this
    /// producer endpoint over to a standby process during blue-green upgrade.
    pub fn try_clone_handover_fds(&self) -> Result<(OwnedFd, OwnedFd, OwnedFd), RingError> {
        Ok((
            self.shm.try_clone_fd()?,
            self.prod_wake_rx
                .as_fd()
                .try_clone_to_owned()
                .map_err(RingError::Io)?,
            self.cons_wake_tx
                .as_fd()
                .try_clone_to_owned()
                .map_err(RingError::Io)?,
        ))
    }

    /// Detaches this producer during a planned handover WITHOUT setting the shared `CLOSED` bit
    /// so a committed [`StandbyRingProducer`] can seamlessly take over.
    pub fn detach_for_handover(self) {
        self.local_closed.store(true, Ordering::Release);
    }

    /// Returns the producer's monotonic byte cursor (`head`).
    pub const fn producer_idx(&self) -> u64 {
        self.local_head
    }

    /// Attempts to push up to `msgs.len()` framed messages without blocking.
    ///
    /// Returns `Ok(n)` with the number of messages pushed (`n >= 1`) when at least one message
    /// succeeded; if `msgs` is empty returns `Ok(0)`; if the very first message fails, returns
    /// that error.
    pub fn try_push_batch<B: AsRef<[u8]>>(&mut self, msgs: &[B]) -> Result<usize, RingError> {
        let mut pushed = 0usize;
        for msg in msgs {
            match self.try_push(msg.as_ref()) {
                Ok(()) => pushed += 1,
                Err(RingError::Full) if pushed > 0 => break,
                Err(err) => {
                    if pushed > 0 {
                        return Ok(pushed);
                    }
                    return Err(err);
                }
            }
        }
        Ok(pushed)
    }

    /// Reads every unconsumed frame in `[consumer_idx, self.producer_idx())` without mutating
    /// ring indices or state flags.
    ///
    /// Used by a source worker switch during live migration or blue-green warden cutover to drain
    /// in-flight RX frames after the frozen warden's published `consumer_idx` with zero dropped
    /// or double-delivered packets.
    pub fn drain_unconsumed_from(&self, consumer_idx: u64) -> Result<Vec<Vec<u8>>, RingError> {
        if !consumer_idx.is_multiple_of(FRAME_ALIGN as u64) {
            return Err(RingError::Corrupted("consumer_idx is not frame-aligned"));
        }
        if consumer_idx < self.last_tail {
            return Err(RingError::Corrupted(
                "consumer_idx is behind last observed consumer tail",
            ));
        }
        if consumer_idx > self.local_head {
            return Err(RingError::Corrupted("consumer_idx exceeds producer_idx"));
        }
        let avail = self.local_head - consumer_idx;
        if avail > self.capacity as u64 {
            return Err(RingError::Corrupted(
                "unconsumed byte range exceeds ring capacity",
            ));
        }

        let data_base = self.shm.data_ptr();
        let mut cursor = consumer_idx;
        let mut drained = Vec::new();

        while cursor < self.local_head {
            let remaining = self.local_head - cursor;
            if remaining < FRAME_HEADER_SIZE as u64 {
                return Err(RingError::Corrupted(
                    "truncated frame header while draining unconsumed frames",
                ));
            }
            let hdr_off = (cursor as usize) & self.mask;
            // SAFETY: `data_base` is 4096-byte aligned, `hdr_off` is 8-byte aligned, and
            // `hdr_off + 8 <= self.capacity`.
            let (raw_len, raw_flags) = unsafe {
                let len_raw = (*data_base.add(hdr_off).cast::<AtomicU32>()).load(Ordering::Acquire);
                let flags_raw =
                    (*data_base.add(hdr_off + 4).cast::<AtomicU32>()).load(Ordering::Acquire);
                (u32::from_le(len_raw), u32::from_le(flags_raw))
            };
            if raw_flags != 0 {
                return Err(RingError::Corrupted(
                    "non-zero reserved frame flags while draining unconsumed frames",
                ));
            }
            if raw_len > self.max_msg_len {
                return Err(RingError::Corrupted(
                    "frame length exceeds max_msg_len while draining unconsumed frames",
                ));
            }
            let msg_len = raw_len as usize;
            let frame_size = frame_size_for_payload(msg_len)?;
            if (frame_size as u64) > remaining || frame_size > self.capacity as usize {
                return Err(RingError::Corrupted(
                    "frame extends past producer_idx while draining unconsumed frames",
                ));
            }

            let mut buf = Vec::with_capacity(msg_len);
            let payload_off = (hdr_off + FRAME_HEADER_SIZE) & self.mask;
            let spare = &mut buf.spare_capacity_mut()[..msg_len];
            // SAFETY: `data_base` is 4096-byte aligned, `capacity` is power-of-two >= 4096,
            // `payload_off` is 8-byte aligned, and `msg_len <= capacity - 8`.
            unsafe {
                atomic_read_ring_bytes(data_base, self.capacity as usize, payload_off, spare);
                buf.set_len(msg_len);
            }
            drained.push(buf);
            cursor = cursor
                .checked_add(frame_size as u64)
                .ok_or(RingError::Corrupted("drain cursor overflow"))?;
        }

        Ok(drained)
    }

    /// Attaches to an existing shared-memory ring in standby mode without mutating `head`, `tail`,
    /// or state bits. Dropping the returned [`StandbyRingProducer`] before
    /// [`StandbyRingProducer::commit`] leaves the ring completely untouched.
    pub fn attach_standby(
        shm_fd: OwnedFd,
        prod_wake_rx_fd: OwnedFd,
        cons_wake_tx_fd: OwnedFd,
        spin: SpinPolicy,
    ) -> Result<StandbyRingProducer, RingError> {
        let (shm, hdr) = attach_and_validate_shm(shm_fd, false)?;
        let prod_wake_rx = WakeReceiver::from_fd(prod_wake_rx_fd)?;
        let cons_wake_tx = WakeSender::from_fd(cons_wake_tx_fd)?;
        Ok(StandbyRingProducer {
            shm,
            capacity: hdr.capacity,
            max_msg_len: hdr.max_msg_len,
            spin,
            prod_wake_rx,
            cons_wake_tx,
        })
    }
}

/// Standby producer handle attached to an existing ring without mutating indices or state flags.
///
/// Dropping before [`Self::commit`] performs NO writes to shared memory and does NOT set
/// `STATE_CLOSED`, allowing the previous active producer to resume over untouched state on
/// blue-green upgrade rollback.
#[derive(Debug)]
pub struct StandbyRingProducer {
    shm: Arc<ShmMapping>,
    capacity: u32,
    max_msg_len: u32,
    spin: SpinPolicy,
    prod_wake_rx: WakeReceiver,
    cons_wake_tx: WakeSender,
}

impl StandbyRingProducer {
    /// Activates this standby producer after the previous producer has retired, re-reading and
    /// validating the latest `head`/`tail` cursors from shared memory.
    pub fn commit(self) -> Result<RingProducer, RingError> {
        let head = self.shm.head().load(Ordering::Acquire);
        let tail = self.shm.tail().load(Ordering::Acquire);
        if !head.is_multiple_of(FRAME_ALIGN as u64) || !tail.is_multiple_of(FRAME_ALIGN as u64) {
            return Err(RingError::Corrupted(
                "standby commit observed unaligned ring head or tail",
            ));
        }
        if tail > head || (head - tail) > self.capacity as u64 {
            return Err(RingError::Corrupted(
                "standby commit observed inconsistent head/tail indices",
            ));
        }
        self.shm
            .prod_state()
            .fetch_and(!(STATE_CLOSED | STATE_WAITING), Ordering::Release);
        Ok(RingProducer::from_parts(
            self.shm,
            self.capacity,
            self.max_msg_len,
            self.spin,
            head,
            tail,
            self.prod_wake_rx,
            self.cons_wake_tx,
        ))
    }

    /// Returns the ring's data-region capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Returns the maximum payload length accepted per message.
    pub const fn max_msg_len(&self) -> u32 {
        self.max_msg_len
    }

    /// Duplicates the shared-memory backing file descriptor with `FD_CLOEXEC`.
    pub fn try_clone_shm_fd(&self) -> Result<OwnedFd, RingError> {
        self.shm.try_clone_fd()
    }
}

impl Drop for RingProducer {
    fn drop(&mut self) {
        self.close();
    }
}

/// Exclusive consumer endpoint of a shared-memory framed SPSC ring (`Send`, `!Sync`).
#[derive(Debug)]
pub struct RingConsumer {
    shm: Arc<ShmMapping>,
    capacity: u32,
    mask: usize,
    max_msg_len: u32,
    spin_policy: SpinPolicy,
    local_tail: u64,
    last_head: u64,
    local_closed: AtomicBool,
    cons_wake_rx: WakeReceiver,
    prod_wake_tx: WakeSender,
    wake_waits: Arc<AtomicU64>,
    _not_sync: PhantomData<Cell<()>>,
}

impl RingConsumer {
    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        shm: Arc<ShmMapping>,
        capacity: u32,
        max_msg_len: u32,
        spin: SpinPolicy,
        initial_head: u64,
        initial_tail: u64,
        cons_wake_rx: WakeReceiver,
        prod_wake_tx: WakeSender,
    ) -> Self {
        Self {
            shm,
            capacity,
            mask: (capacity as usize) - 1,
            max_msg_len,
            spin_policy: spin,
            local_tail: initial_tail,
            last_head: initial_head,
            local_closed: AtomicBool::new(false),
            cons_wake_rx,
            prod_wake_tx,
            wake_waits: Arc::new(AtomicU64::new(0)),
            _not_sync: PhantomData,
        }
    }

    /// Attaches as the consumer of an existing shared-memory ring using file descriptors received
    /// over `SCM_RIGHTS`.
    ///
    /// Validates `F_SEAL_SHRINK` (on Linux), ring magic, version (`MIN_RING_VERSION..=RING_VERSION`),
    /// capacity, `max_msg_len`, and initial `head`/`tail` consistency.
    pub fn attach(
        shm_fd: OwnedFd,
        cons_wake_rx_fd: OwnedFd,
        prod_wake_tx_fd: OwnedFd,
        spin: SpinPolicy,
    ) -> Result<Self, RingError> {
        let (shm, hdr) = attach_and_validate_shm(shm_fd, true)?;
        let cons_wake_rx = WakeReceiver::from_fd(cons_wake_rx_fd)?;
        let prod_wake_tx = WakeSender::from_fd(prod_wake_tx_fd)?;
        Ok(Self::from_parts(
            shm,
            hdr.capacity,
            hdr.max_msg_len,
            spin,
            hdr.initial_head,
            hdr.initial_tail,
            cons_wake_rx,
            prod_wake_tx,
        ))
    }

    /// Attempts to pop one framed message into `out` without blocking.
    ///
    /// On success, clears and fills `out` with a private copy of the message bytes and returns
    /// `Ok(msg_len)`.
    ///
    /// - Returns `Err(RingError::Empty)` if no message is available and the producer is still open.
    /// - Returns `Err(RingError::Closed)` once all queued messages have been drained and the
    ///   producer has closed (or if this consumer was closed).
    /// - Returns `Err(RingError::Corrupted(_))` if an untrusted producer corrupted indices or frame
    ///   headers, without panicking or reading out of bounds.
    pub fn try_pop(&mut self, out: &mut Vec<u8>) -> Result<usize, RingError> {
        if self.local_closed.load(Ordering::Relaxed) {
            return Err(RingError::Closed);
        }

        // Detect peer tampering with consumer-owned tail.
        if self.shm.tail().load(Ordering::Relaxed) != self.local_tail {
            return Err(RingError::Corrupted("peer tampered with consumer tail"));
        }

        // Load and validate producer's head once into a local register.
        let head = self.shm.head().load(Ordering::Acquire);
        let mut avail = self.validate_head_and_avail(head)?;

        if avail == 0 {
            if (self.shm.prod_state().load(Ordering::Acquire) & STATE_CLOSED) != 0 {
                // Re-load `head` after observing `STATE_CLOSED` (Acquire synchronizes-with
                // `close()`'s Release): any message published immediately before `close()` is
                // now guaranteed visible and MUST be drained before reporting `Closed`.
                let final_head = self.shm.head().load(Ordering::Acquire);
                avail = self.validate_head_and_avail(final_head)?;
                if avail == 0 {
                    return Err(RingError::Closed);
                }
            } else {
                return Err(RingError::Empty);
            }
        }
        if avail < FRAME_HEADER_SIZE as u64 {
            return Err(RingError::Corrupted("truncated frame header in ring"));
        }

        let hdr_off = (self.local_tail as usize) & self.mask;
        let data_base = self.shm.data_ptr();

        // Read frame length and flags ONCE via aligned atomic loads into local registers.
        // SAFETY: `data_base` is 4096-byte aligned, `hdr_off` is 8-byte aligned, and
        // `hdr_off + 8 <= self.capacity`.
        let (raw_len, raw_flags) = unsafe {
            let len_raw = (*data_base.add(hdr_off).cast::<AtomicU32>()).load(Ordering::Relaxed);
            let flags_raw =
                (*data_base.add(hdr_off + 4).cast::<AtomicU32>()).load(Ordering::Relaxed);
            (u32::from_le(len_raw), u32::from_le(flags_raw))
        };

        if raw_flags != 0 {
            return Err(RingError::Corrupted("non-zero reserved frame header flags"));
        }
        if raw_len > self.max_msg_len {
            return Err(RingError::Corrupted(
                "frame length exceeds configured max_msg_len",
            ));
        }

        let msg_len = raw_len as usize;
        let frame_size = frame_size_for_payload(msg_len)
            .map_err(|_| RingError::Corrupted("frame size calculation overflow"))?;
        if (frame_size as u64) > avail || frame_size > self.capacity as usize {
            return Err(RingError::Corrupted(
                "frame size exceeds available ring bytes",
            ));
        }

        let new_tail = self
            .local_tail
            .checked_add(frame_size as u64)
            .ok_or(RingError::Corrupted("consumer tail overflow"))?;

        // Copy payload into caller's private Vec via atomic loads (never `&[u8]` over shm).
        out.clear();
        out.reserve(msg_len);
        let payload_off = (hdr_off + FRAME_HEADER_SIZE) & self.mask;
        let spare = &mut out.spare_capacity_mut()[..msg_len];
        // SAFETY: `data_base` is 4096-byte aligned, `capacity` is power-of-two >= 4096,
        // `payload_off` is 8-byte aligned, and `msg_len <= capacity - 8`.
        unsafe {
            atomic_read_ring_bytes(data_base, self.capacity as usize, payload_off, spare);
            // SAFETY: Every byte in `spare[..msg_len]` was initialized by `atomic_read_ring_bytes`.
            out.set_len(msg_len);
        }

        self.local_tail = new_tail;
        self.shm.tail().store(new_tail, Ordering::Release);

        // Dekker SeqCst fence pairs with producer's SeqCst fence after setting STATE_WAITING.
        atomic::fence(Ordering::SeqCst);
        if (self.shm.prod_state().load(Ordering::Relaxed) & STATE_WAITING) != 0 {
            let _ = self.prod_wake_tx.signal();
        }

        Ok(msg_len)
    }

    /// Pops one framed message into `out`, spinning briefly and then blocking in `poll(2)` until a
    /// message arrives, the producer closes, or `timeout` elapses.
    pub fn pop_blocking(
        &mut self,
        out: &mut Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<usize, RingError> {
        self.pop_blocking_or_hangup(out, timeout, None)
    }

    /// [`Self::pop_blocking`] that also fails with [`RingError::Closed`] (after draining queued
    /// messages) when `hangup` (the companion socket) reports the peer gone.
    pub(crate) fn pop_blocking_or_hangup(
        &mut self,
        out: &mut Vec<u8>,
        timeout: Option<Duration>,
        hangup: Option<BorrowedFd<'_>>,
    ) -> Result<usize, RingError> {
        match self.try_pop(out) {
            Err(RingError::Empty) => {}
            other => return other,
        }
        if timeout == Some(Duration::ZERO) {
            return Err(RingError::TimedOut);
        }

        let mut spin_start = None;
        match self.spin_policy {
            SpinPolicy::Iters(iters) => {
                for _ in 0..iters {
                    core::hint::spin_loop();
                    match self.try_pop(out) {
                        Err(RingError::Empty) => {}
                        other => return other,
                    }
                }
            }
            SpinPolicy::Duration(budget) if !budget.is_zero() => {
                let effective = timeout.map_or(budget, |t| budget.min(t));
                let start = Instant::now();
                spin_start = Some(start);
                let mut iter = 0u32;
                loop {
                    core::hint::spin_loop();
                    match self.try_pop(out) {
                        Err(RingError::Empty) => {}
                        other => return other,
                    }
                    iter = iter.wrapping_add(1);
                    if (iter & (SPIN_CLOCK_CHECK_INTERVAL - 1)) == 0 && start.elapsed() >= effective
                    {
                        break;
                    }
                }
            }
            SpinPolicy::Duration(_) => {}
        }

        let deadline = timeout.map(|d| spin_start.unwrap_or_else(Instant::now) + d);

        loop {
            self.shm
                .cons_state()
                .fetch_or(STATE_WAITING, Ordering::Release);
            atomic::fence(Ordering::SeqCst);

            match self.try_pop(out) {
                Err(RingError::Empty) => {}
                other => {
                    self.shm
                        .cons_state()
                        .fetch_and(!STATE_WAITING, Ordering::Release);
                    return other;
                }
            }

            let remaining = match deadline {
                None => None,
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        self.shm
                            .cons_state()
                            .fetch_and(!STATE_WAITING, Ordering::Release);
                        return Err(RingError::TimedOut);
                    }
                    Some(dl.duration_since(now))
                }
            };

            let woken = self.cons_wake_rx.wait(remaining, hangup);
            if matches!(woken, Ok(true)) {
                self.wake_waits.fetch_add(1, Ordering::Relaxed);
            }
            let _ = self.cons_wake_rx.drain();
            self.shm
                .cons_state()
                .fetch_and(!STATE_WAITING, Ordering::Release);

            match woken {
                Ok(true) => {}
                Ok(false) => match self.try_pop(out) {
                    Err(RingError::Empty) => return Err(RingError::TimedOut),
                    other => return other,
                },
                Err(RingError::Closed) => match self.try_pop(out) {
                    Err(RingError::Empty) => return Err(RingError::Closed),
                    other => return other,
                },
                Err(err) => return Err(err),
            }

            match self.try_pop(out) {
                Err(RingError::Empty) => {}
                other => return other,
            }
        }
    }

    /// Closes the consumer side, sets the shared `CLOSED` bit, and wakes any blocked producer.
    /// Idempotent.
    pub fn close(&self) {
        if !self.local_closed.swap(true, Ordering::AcqRel) {
            self.shm
                .cons_state()
                .fetch_or(STATE_CLOSED, Ordering::Release);
            atomic::fence(Ordering::SeqCst);
            let _ = self.prod_wake_tx.signal();
        }
    }

    /// Returns `true` if either this consumer or the peer producer has closed the ring.
    pub fn is_closed(&self) -> bool {
        self.local_closed.load(Ordering::Acquire)
            || (self.shm.prod_state().load(Ordering::Acquire) & STATE_CLOSED) != 0
    }

    /// Arms wakeup notifications for external `poll`/`epoll` multiplexing on [`Self::wake_raw_fd`].
    ///
    /// Returns `Ok(true)` if the ring is still empty and open so the caller may sleep on
    /// [`Self::wake_raw_fd`]; returns `Ok(false)` if data is already available or the producer has
    /// closed (automatically disarming).
    pub fn arm_wakeup(&self) -> Result<bool, RingError> {
        self.shm
            .cons_state()
            .fetch_or(STATE_WAITING, Ordering::Release);
        atomic::fence(Ordering::SeqCst);

        let head = self.shm.head().load(Ordering::Acquire);
        let prod_closed = (self.shm.prod_state().load(Ordering::Acquire) & STATE_CLOSED) != 0;
        if head != self.local_tail || prod_closed || self.local_closed.load(Ordering::Acquire) {
            self.shm
                .cons_state()
                .fetch_and(!STATE_WAITING, Ordering::Release);
            return Ok(false);
        }
        Ok(true)
    }

    /// Disarms wakeup notifications and drains any pending wakeup event.
    pub fn disarm_wakeup(&self) -> Result<(), RingError> {
        let _ = self.cons_wake_rx.drain();
        self.shm
            .cons_state()
            .fetch_and(!STATE_WAITING, Ordering::Release);
        Ok(())
    }

    /// Returns the raw pollable file descriptor signaled by the producer when messages arrive or
    /// the producer closes.
    pub fn wake_raw_fd(&self) -> RawFd {
        self.cons_wake_rx.as_raw_fd()
    }

    /// Returns a borrowed view of the pollable wakeup file descriptor.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.cons_wake_rx.as_fd()
    }

    /// Duplicates the shared-memory backing file descriptor with `FD_CLOEXEC`.
    pub fn try_clone_shm_fd(&self) -> Result<OwnedFd, RingError> {
        self.shm.try_clone_fd()
    }

    /// Returns the ring's data-region capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Returns the maximum payload length accepted per message.
    pub const fn max_msg_len(&self) -> u32 {
        self.max_msg_len
    }

    /// Sets the adaptive busy-spin iteration count used by [`Self::pop_blocking`].
    pub fn set_spin_iters(&mut self, spin_iters: u32) {
        self.spin_policy = SpinPolicy::Iters(spin_iters);
    }

    /// Sets a monotonic-clock time budget for busy-spinning in [`Self::pop_blocking`].
    ///
    /// `Duration::ZERO` disables spinning, matching `set_spin_iters(0)`.
    pub fn set_spin_duration(&mut self, budget: Duration) {
        self.spin_policy = SpinPolicy::Duration(budget);
    }

    /// Sets the busy-spin policy used by [`Self::pop_blocking`].
    pub fn set_spin_policy(&mut self, policy: SpinPolicy) {
        self.spin_policy = policy;
    }

    /// Returns the active busy-spin policy for [`Self::pop_blocking`].
    pub const fn spin_policy(&self) -> SpinPolicy {
        self.spin_policy
    }

    /// Returns the number of kernel wakeup waits (`eventfd`/`poll`) completed by this consumer.
    pub fn wake_count(&self) -> u64 {
        self.wake_waits.load(Ordering::Relaxed)
    }

    /// Returns a shared handle to this consumer's kernel wakeup counter.
    pub fn wake_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.wake_waits)
    }

    /// Duplicates the `(shm_fd, cons_wake_rx_fd, prod_wake_tx_fd)` triple for handing this
    /// consumer endpoint over to a standby process during blue-green upgrade.
    pub fn try_clone_handover_fds(&self) -> Result<(OwnedFd, OwnedFd, OwnedFd), RingError> {
        Ok((
            self.shm.try_clone_fd()?,
            self.cons_wake_rx
                .as_fd()
                .try_clone_to_owned()
                .map_err(RingError::Io)?,
            self.prod_wake_tx
                .as_fd()
                .try_clone_to_owned()
                .map_err(RingError::Io)?,
        ))
    }

    /// Detaches this consumer during a planned handover WITHOUT setting the shared `CLOSED` bit
    /// so a committed [`StandbyRingConsumer`] can seamlessly take over.
    pub fn detach_for_handover(self) {
        self.local_closed.store(true, Ordering::Release);
    }

    /// Returns the consumer's exact monotonic byte cursor (`tail`).
    pub const fn consumer_idx(&self) -> u64 {
        self.local_tail
    }

    /// Attempts to pop up to `max_items` framed messages without blocking, appending each message
    /// into `out`.
    pub fn try_pop_batch(
        &mut self,
        out: &mut Vec<Vec<u8>>,
        max_items: usize,
    ) -> Result<usize, RingError> {
        if max_items == 0 {
            return Ok(0);
        }
        let mut popped = 0usize;
        while popped < max_items {
            let mut buf = Vec::new();
            match self.try_pop(&mut buf) {
                Ok(_) => {
                    out.push(buf);
                    popped += 1;
                }
                Err(RingError::Empty) if popped > 0 => break,
                Err(RingError::Closed) if popped > 0 => break,
                Err(err) => {
                    if popped > 0 {
                        return Ok(popped);
                    }
                    return Err(err);
                }
            }
        }
        Ok(popped)
    }

    /// Attaches to an existing shared-memory ring in standby mode without mutating `head`, `tail`,
    /// or state bits. Dropping the returned [`StandbyRingConsumer`] before
    /// [`StandbyRingConsumer::commit`] leaves the ring completely untouched.
    pub fn attach_standby(
        shm_fd: OwnedFd,
        cons_wake_rx_fd: OwnedFd,
        prod_wake_tx_fd: OwnedFd,
        spin: SpinPolicy,
    ) -> Result<StandbyRingConsumer, RingError> {
        let (shm, hdr) = attach_and_validate_shm(shm_fd, false)?;
        let cons_wake_rx = WakeReceiver::from_fd(cons_wake_rx_fd)?;
        let prod_wake_tx = WakeSender::from_fd(prod_wake_tx_fd)?;
        Ok(StandbyRingConsumer {
            shm,
            capacity: hdr.capacity,
            max_msg_len: hdr.max_msg_len,
            spin,
            cons_wake_rx,
            prod_wake_tx,
        })
    }

    #[inline]
    fn validate_head_and_avail(&mut self, head: u64) -> Result<u64, RingError> {
        if head < self.last_head {
            return Err(RingError::Corrupted("producer head moved backwards"));
        }
        if head < self.local_tail {
            return Err(RingError::Corrupted(
                "producer head is behind consumer tail",
            ));
        }
        if !head.is_multiple_of(FRAME_ALIGN as u64) {
            return Err(RingError::Corrupted("producer head is not frame-aligned"));
        }
        let avail = head - self.local_tail;
        if avail > self.capacity as u64 {
            return Err(RingError::Corrupted("available bytes exceed ring capacity"));
        }
        self.last_head = head;
        Ok(avail)
    }
}

/// Standby consumer handle attached to an existing ring without mutating indices or state flags.
///
/// Dropping before [`Self::commit`] performs NO writes to shared memory and does NOT set
/// `STATE_CLOSED`, allowing the previous active consumer to resume over untouched state on
/// blue-green upgrade rollback.
#[derive(Debug)]
pub struct StandbyRingConsumer {
    shm: Arc<ShmMapping>,
    capacity: u32,
    max_msg_len: u32,
    spin: SpinPolicy,
    cons_wake_rx: WakeReceiver,
    prod_wake_tx: WakeSender,
}

impl StandbyRingConsumer {
    /// Activates this standby consumer after the previous consumer has retired, re-reading and
    /// validating the latest `head`/`tail` cursors from shared memory.
    pub fn commit(self) -> Result<RingConsumer, RingError> {
        let head = self.shm.head().load(Ordering::Acquire);
        let tail = self.shm.tail().load(Ordering::Acquire);
        if !head.is_multiple_of(FRAME_ALIGN as u64) || !tail.is_multiple_of(FRAME_ALIGN as u64) {
            return Err(RingError::Corrupted(
                "standby commit observed unaligned ring head or tail",
            ));
        }
        if tail > head || (head - tail) > self.capacity as u64 {
            return Err(RingError::Corrupted(
                "standby commit observed inconsistent head/tail indices",
            ));
        }
        self.shm
            .cons_state()
            .fetch_and(!(STATE_CLOSED | STATE_WAITING), Ordering::Release);
        Ok(RingConsumer::from_parts(
            self.shm,
            self.capacity,
            self.max_msg_len,
            self.spin,
            head,
            tail,
            self.cons_wake_rx,
            self.prod_wake_tx,
        ))
    }

    /// Returns the ring's data-region capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Returns the maximum payload length accepted per message.
    pub const fn max_msg_len(&self) -> u32 {
        self.max_msg_len
    }

    /// Duplicates the shared-memory backing file descriptor with `FD_CLOEXEC`.
    pub fn try_clone_shm_fd(&self) -> Result<OwnedFd, RingError> {
        self.shm.try_clone_fd()
    }
}

impl Drop for RingConsumer {
    fn drop(&mut self) {
        self.close();
    }
}

/// Thread-safe, cloneable wrapper around [`RingProducer`] for multi-threaded senders (such as a
/// multi-vCPU warden) sharing one outgoing ring.
#[derive(Clone, Debug)]
pub struct MultiProducer {
    inner: Arc<Mutex<RingProducer>>,
    capacity: u32,
    max_msg_len: u32,
}

impl MultiProducer {
    /// Wraps an exclusive [`RingProducer`] in a synchronized `MultiProducer`.
    pub fn new(producer: RingProducer) -> Self {
        let capacity = producer.capacity();
        let max_msg_len = producer.max_msg_len();
        Self {
            inner: Arc::new(Mutex::new(producer)),
            capacity,
            max_msg_len,
        }
    }

    /// Attempts to push one framed message without blocking on the ring (acquires the sender lock).
    pub fn try_push(&self, msg: &[u8]) -> Result<(), RingError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.try_push(msg)
    }

    /// Pushes one framed message, blocking until space is available, the peer closes, or `timeout`
    /// elapses.
    pub fn push_blocking(&self, msg: &[u8], timeout: Option<Duration>) -> Result<(), RingError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_blocking(msg, timeout)
    }

    /// Closes the underlying producer and wakes any blocked consumer.
    pub fn close(&self) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.close();
    }

    /// Returns `true` if either side of the ring is closed.
    pub fn is_closed(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.is_closed()
    }

    /// Returns the ring's data-region capacity in bytes.
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Returns the ring's maximum payload length in bytes.
    pub const fn max_msg_len(&self) -> u32 {
        self.max_msg_len
    }
}

/// Computes the 8-byte-aligned total ring frame size (`FRAME_HEADER_SIZE + align_up_8(msg_len)`).
#[inline]
pub(crate) fn frame_size_for_payload(msg_len: usize) -> Result<usize, RingError> {
    let padded = msg_len
        .checked_add(FRAME_ALIGN - 1)
        .map(|v| v & !(FRAME_ALIGN - 1))
        .ok_or(RingError::Corrupted("frame alignment overflow"))?;
    FRAME_HEADER_SIZE
        .checked_add(padded)
        .ok_or(RingError::Corrupted("frame size overflow"))
}

/// Writes `src` into the circular shared-memory data region at `start_off` using aligned atomic
/// stores, zeroing any trailing alignment padding bytes so stale bytes are never exposed.
///
/// # Safety
/// - `data_base` must be 8-byte aligned and point to `capacity` bytes of valid mapped shared memory.
/// - `capacity` must be a power of two >= 8.
/// - `start_off` must be `< capacity` and 8-byte aligned.
/// - `src.len()` must be `<= capacity - FRAME_HEADER_SIZE`.
unsafe fn atomic_write_ring_bytes(
    data_base: *mut u8,
    capacity: usize,
    start_off: usize,
    src: &[u8],
) {
    let mask = capacity - 1;
    let first_len = src.len().min(capacity - start_off);
    // SAFETY: Caller guarantees `data_base` + `start_off` is 8-byte aligned with `first_len` bytes
    // before the end of the data region.
    unsafe {
        atomic_store_aligned(data_base.add(start_off), &src[..first_len]);
    }
    if first_len < src.len() {
        // SAFETY: `data_base` is 8-byte aligned and `src.len() - first_len < capacity`.
        unsafe {
            atomic_store_aligned(data_base, &src[first_len..]);
        }
    }

    // Zero trailing 0..7 padding bytes so stale ring contents are never exposed.
    let padded_len = (src.len() + (FRAME_ALIGN - 1)) & !(FRAME_ALIGN - 1);
    for pad_idx in src.len()..padded_len {
        let off = (start_off + pad_idx) & mask;
        // SAFETY: `off < capacity`, strictly within the mapped data region.
        unsafe {
            (*data_base.add(off).cast::<AtomicU8>()).store(0, Ordering::Relaxed);
        }
    }
}

/// Copies `dst.len()` bytes from the circular shared-memory data region at `start_off` into
/// caller-owned private `dst` using aligned atomic loads.
///
/// # Safety
/// - `data_base` must be 8-byte aligned and point to `capacity` bytes of valid mapped shared memory.
/// - `capacity` must be a power of two >= 8.
/// - `start_off` must be `< capacity` and 8-byte aligned.
/// - `dst.len()` must be `<= capacity - FRAME_HEADER_SIZE`.
unsafe fn atomic_read_ring_bytes(
    data_base: *const u8,
    capacity: usize,
    start_off: usize,
    dst: &mut [MaybeUninit<u8>],
) {
    let first_len = dst.len().min(capacity - start_off);
    // SAFETY: `data_base.add(start_off)` is 8-byte aligned with at least `first_len` bytes before
    // the end of the data region.
    unsafe {
        atomic_load_aligned(data_base.add(start_off), &mut dst[..first_len]);
    }
    if first_len < dst.len() {
        // SAFETY: `data_base` is 8-byte aligned and `dst.len() - first_len < capacity`.
        unsafe {
            atomic_load_aligned(data_base, &mut dst[first_len..]);
        }
    }
}

/// Stores `src` into 8-byte-aligned shared memory `dst` via relaxed `AtomicU64`/`AtomicU8` stores.
///
/// # Safety
/// - `dst` must be 8-byte aligned and valid for `src.len()` bytes in mapped shared memory.
#[inline]
unsafe fn atomic_store_aligned(dst: *mut u8, src: &[u8]) {
    let len = src.len();
    let src_ptr = src.as_ptr();
    let mut off = 0usize;

    while off + 32 <= len {
        // SAFETY: `src_ptr.add(off)` has 32 readable bytes; `dst.add(off)` is 8-byte aligned with
        // 32 writable bytes in mapped shared memory.
        unsafe {
            let w0 = ptr::read_unaligned(src_ptr.add(off).cast::<u64>());
            let w1 = ptr::read_unaligned(src_ptr.add(off + 8).cast::<u64>());
            let w2 = ptr::read_unaligned(src_ptr.add(off + 16).cast::<u64>());
            let w3 = ptr::read_unaligned(src_ptr.add(off + 24).cast::<u64>());
            (*dst.add(off).cast::<AtomicU64>()).store(w0, Ordering::Relaxed);
            (*dst.add(off + 8).cast::<AtomicU64>()).store(w1, Ordering::Relaxed);
            (*dst.add(off + 16).cast::<AtomicU64>()).store(w2, Ordering::Relaxed);
            (*dst.add(off + 24).cast::<AtomicU64>()).store(w3, Ordering::Relaxed);
        }
        off += 32;
    }

    while off + 8 <= len {
        // SAFETY: `src_ptr.add(off)` has 8 readable bytes; `dst.add(off)` is 8-byte aligned.
        unsafe {
            let w = ptr::read_unaligned(src_ptr.add(off).cast::<u64>());
            (*dst.add(off).cast::<AtomicU64>()).store(w, Ordering::Relaxed);
        }
        off += 8;
    }

    while off < len {
        // SAFETY: `off < len` is in bounds for both `src` and `dst`.
        unsafe {
            (*dst.add(off).cast::<AtomicU8>()).store(*src_ptr.add(off), Ordering::Relaxed);
        }
        off += 1;
    }
}

/// Loads `dst.len()` bytes from 8-byte-aligned shared memory `src` into private `dst` via relaxed
/// `AtomicU64`/`AtomicU8` loads.
///
/// # Safety
/// - `src` must be 8-byte aligned and valid for `dst.len()` bytes in mapped shared memory.
#[inline]
unsafe fn atomic_load_aligned(src: *const u8, dst: &mut [MaybeUninit<u8>]) {
    let len = dst.len();
    let dst_ptr = dst.as_mut_ptr().cast::<u8>();
    let mut off = 0usize;

    while off + 32 <= len {
        // SAFETY: `src.add(off)` is 8-byte aligned with 32 bytes in mapped shared memory, and
        // `dst_ptr.add(off)` points to 32 exclusively-owned writable bytes.
        unsafe {
            let w0 = (*src.add(off).cast::<AtomicU64>()).load(Ordering::Relaxed);
            let w1 = (*src.add(off + 8).cast::<AtomicU64>()).load(Ordering::Relaxed);
            let w2 = (*src.add(off + 16).cast::<AtomicU64>()).load(Ordering::Relaxed);
            let w3 = (*src.add(off + 24).cast::<AtomicU64>()).load(Ordering::Relaxed);
            ptr::write_unaligned(dst_ptr.add(off).cast::<u64>(), w0);
            ptr::write_unaligned(dst_ptr.add(off + 8).cast::<u64>(), w1);
            ptr::write_unaligned(dst_ptr.add(off + 16).cast::<u64>(), w2);
            ptr::write_unaligned(dst_ptr.add(off + 24).cast::<u64>(), w3);
        }
        off += 32;
    }

    while off + 8 <= len {
        // SAFETY: `src.add(off)` is 8-byte aligned with 8 bytes in mapped shared memory, and
        // `dst_ptr.add(off)` points to 8 exclusively-owned writable bytes.
        unsafe {
            let w = (*src.add(off).cast::<AtomicU64>()).load(Ordering::Relaxed);
            ptr::write_unaligned(dst_ptr.add(off).cast::<u64>(), w);
        }
        off += 8;
    }

    while off < len {
        // SAFETY: `off < len` is in bounds for both `src` and `dst`.
        unsafe {
            let b = (*src.add(off).cast::<AtomicU8>()).load(Ordering::Relaxed);
            dst_ptr.add(off).write(b);
        }
        off += 1;
    }
}
