//! ISA-neutral Vivid machine construction and vCPU execution loop.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock, RwLockWriteGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::{
    BackingRegistry, EventFd, GuestRam, Kvm, LinuxHost, Machine as KvmMachine, MachineArch,
    MissingWatch, POLLIN, POLLOUT, PollFd, VcpuFd, VmExit, dirty_page_bytes, poll_fds,
};

use crate::agent_channel::{AgentChannel, AgentSocket};
use crate::block::{Block, BlockBackend, VIRTIO_BLK_F_RO};
use crate::console::{Console, ConsoleHandle, RX_QUEUE, TX_QUEUE};
use crate::device::{Interrupt, VirtioDevice};

pub use crate::agent_channel::AgentChannelConfig;
use crate::error::Error;
use crate::mem::{GuestAddress, GuestMemory};
use crate::mmio::{MmioTransport, REG_QUEUE_NOTIFY, validate_transport_state_against_regions};
use crate::net::{NET_RX_QUEUE, Net, NetBackend};
use crate::output::{ConsoleOutput, DEFAULT_OUTPUT_CAPACITY, lock_unpoison};
use crate::pmem::{PMEM_ALIGN, Pmem};
use crate::ram_image::{
    RamImage, RamPiece, RegionPiece, WatchedImage, plan_missing_ranges, plan_ram_pieces,
};
use crate::serial::Serial8250;
use crate::snapshot::{
    DecodedSnapshot, DeviceSnapshotState, DiskSnapshotConfig, MachineSnapshotConfig,
    NetSnapshotConfig, check_config_match, decode_snapshot, encode_snapshot,
};

// Bounded per-exit drain iterations for the virtio console output ring.
const CONSOLE_DRAIN_CHUNK: usize = 4096;
const CONSOLE_DRAIN_MAX_PASSES: usize = 512;

// Upper bound on exits KVM can produce while finishing one in-progress
// instruction inside `VcpuFd::settle`.
const MAX_SETTLE_EXITS: usize = 512;

/// Fatal vCPU exit or platform error that ended a Vivid [`Machine`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FatalExit {
    /// A vCPU exit the machine does not continue from: an unhandled system event, a failed
    /// entry, a KVM internal error, `Halt`, or `DirtyRingFull`.
    VmExit(VmExit),
    /// Platform error returned while running, settling, or answering an exit on a vCPU.
    Platform(PlatformError),
}

/// Final outcome of a Vivid [`Machine`] run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MachineExit {
    /// The guest triggered a reset (x86-64 keyboard controller `0xfe` write or KVM system reset).
    Reset,
    /// The guest powered off cleanly (KVM system shutdown, e.g. arm64 PSCI `SYSTEM_OFF`).
    PowerOff,
    /// The caller stopped the machine before any guest-driven end occurred.
    Stopped,
    /// A vCPU encountered a fatal exit or platform error.
    Error {
        /// Zero-based index of the vCPU that ended the machine.
        vcpu: u32,
        /// Fatal exit or platform error observed on that vCPU.
        exit: FatalExit,
    },
    /// A device thread got a platform error from guest memory: the guest handed the device a
    /// buffer, or put a queue, in a page the host could not supply.
    DeviceError {
        /// Zero-based index of the device's virtio-mmio slot.
        device: u32,
        /// The platform error.
        error: PlatformError,
    },
}

/// Exit counters observed by vCPU threads on a Vivid [`Machine`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExitCounters {
    /// Total `VmExit::Mmio` exits handled by vCPU threads.
    pub mmio_exits: u64,
    /// `VmExit::Mmio` exits that were 4-byte writes to a device's `QueueNotify` register.
    pub queue_notify_exits: u64,
}

/// Configuration for a Vivid [`Machine`]'s primary virtio console device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConsoleConfig {
    /// Fixed byte capacity of the guest-to-host output ring (must be non-zero).
    pub output_capacity: usize,
    /// Fixed byte capacity of the host-to-guest input ring (must be non-zero).
    pub input_capacity: usize,
    /// Receive virtqueue size (power of two in `2..=QUEUE_MAX_SIZE`). Each entry costs the guest
    /// one page and one notification when the driver binds, and bounds host input bytes in flight.
    pub input_queue_size: u16,
}

/// Devices beyond the console, the root disk and the agent channel.
#[derive(Default)]
pub struct ExtraDevices {
    /// Further virtio block devices, attached in this order after the agent channel. With a
    /// root disk the guest names them `/dev/vdb`, `/dev/vdc` and so on.
    pub disks: Vec<Block<Box<dyn BlockBackend>>>,
    /// Memory the guest gets as persistent-memory disks (`/dev/pmem0`, `/dev/pmem1`, and so on),
    /// attached in this order after the disks. A filesystem on one, mounted with `dax`, maps its
    /// pages into guest processes without a copy. What the guest writes stays in the machine:
    /// every page can be written and a written page is the machine's own, so a machine can come
    /// to hold its RAM and the whole length of its mapped memory. Each length is a non-zero
    /// multiple of 2 MiB.
    pub mapped: Vec<Mapped>,
    /// Optional virtio-net device (`eth0`), attached after any mapped devices.
    pub net: Option<Net<Box<dyn NetBackend>>>,
}

/// The memory of one persistent-memory disk.
pub enum Mapped {
    /// The whole of a file, mapped privately: the guest's writes never reach it. The file must
    /// not shrink while the machine has it: a guest's read of a range that is gone does not
    /// complete, and the machine does not end with an error for it.
    File(File),
    /// Memory with nothing in it at start, supplied when the guest first touches it.
    Lazy(LazyMapped),
}

impl From<File> for Mapped {
    fn from(file: File) -> Self {
        Self::File(file)
    }
}

/// Memory of `len` bytes that `resolve` supplies.
///
/// `resolve(memory, offset, len)` is called for each first touch of a page that has not been
/// supplied, with the page's range, on the one thread the device has for it. The calls come
/// one at a time: while it works on one page, every other first touch of the device waits
/// behind it. The vCPU or monitor thread that touched the page waits until that page is
/// there; `resolve` may supply more than it was asked for. It must return.
///
/// If it fails, or returns without supplying the page, the page stays inaccessible. A vCPU
/// that touches it ends the machine with [`MachineExit::Error`], and a device thread that
/// touches it, through a buffer the guest handed a device, ends it with
/// [`MachineExit::DeviceError`]. [`Machine::read_guest_memory`] returns the platform error
/// for it and the machine runs on. Retry what can be retried inside it.
/// Needs kernel-mode `userfaultfd` on the host.
///
/// Pages can also be supplied before the guest touches them, from any thread, through
/// [`Machine::mapped_memory`]; `resolve` is not called for a page that is there.
///
/// With `missing`, only those ranges are `resolve`'s to supply. The rest is never asked for:
/// it holds what `prepare` put there and reads as zeroes elsewhere, and a page the guest
/// writes there is the machine's own like any other.
pub struct LazyMapped {
    /// Bytes of memory the guest sees.
    pub len: u64,
    /// The `(offset, len)` ranges `resolve` supplies, or `None` for all of the memory. A range
    /// is whole host pages, not empty, inside the memory, and overlaps no other; anything
    /// else is refused by a start and by a restore with the error [`Machine::restore_partial`]
    /// gives for its ranges. With no range at all nothing is watched, `resolve` is never
    /// called, and the host needs no `userfaultfd`.
    pub missing: Option<Vec<(u64, u64)>>,
    /// Called once while the machine is built, before any range is watched, to place what is
    /// already on the host. Inside it the handle places outside `missing` only, replacing
    /// what is there, and [`MappedMemory::fill`] takes any range of bytes. If it fails the
    /// machine is not built.
    pub prepare: Option<MappedPrepare>,
    /// Supplies the pages of a range.
    pub resolve: MappedResolver,
}

/// What [`LazyMapped::prepare`] is: `(memory)`.
pub type MappedPrepare = Box<dyn FnOnce(&MappedMemory) -> Result<(), PlatformError> + Send>;

/// A [`LazyMapped`] resolver: `(memory, offset, len)`.
pub type MappedResolver =
    Box<dyn FnMut(&MappedMemory, u64, u64) -> Result<(), PlatformError> + Send>;

/// What [`Machine::save_mapped`] hands pages to: `(offset, bytes)`.
pub type MappedSink<'a> = dyn FnMut(u64, &[u8]) -> Result<(), Error> + 'a;

/// What the pages of a [`LazyMapped`] device are supplied through: by its resolver, and by any
/// thread that holds a clone ([`Machine::mapped_memory`]). Offsets and lengths are multiples
/// of the host page size. A page that is already there is left as it is, so a range may be
/// supplied twice, by two threads at once, or after the guest wrote to it.
///
/// Once the machine is built it supplies the ranges the device's resolver has
/// ([`LazyMapped::missing`]) and refuses any other with [`PlatformError::InvalidArgument`]:
/// outside them a page is the guest's from the start. It does not keep the machine's
/// memory: from the moment the machine is torn down every call is refused the same way.
#[derive(Clone)]
pub struct MappedMemory {
    inner: Arc<MappedInner>,
}

struct MappedInner {
    ram: Weak<GuestRam>,
    /// The ranges the resolver supplies, as `(start, end)`, ascending and merged.
    watched: Vec<(u64, u64)>,
    /// Where `prepare` placed, by a copy or a file piece, as `(start, end)`; ascending and
    /// merged once the device is watched.
    placed: Mutex<Vec<(u64, u64)>>,
    // A call holds the read side while it places, so a change of phase waits for the calls
    // in flight and none straddles one.
    phase: RwLock<MappedPhase>,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum MappedPhase {
    /// Inside `prepare`: places outside the watched ranges, replacing what is there.
    Preparing,
    /// Supplies the pages of the watched ranges that are still missing.
    Watching,
    /// Places nothing.
    Closed,
}

/// Whether `[start, end)` reaches into one of `ranges`, which are `(start, end)`, ascending
/// and apart.
fn reaches(ranges: &[(u64, u64)], start: u64, end: u64) -> bool {
    let next = ranges.partition_point(|&(_, range_end)| range_end <= start);
    ranges
        .get(next)
        .is_some_and(|&(range_start, _)| range_start < end)
}

/// Whether one of `ranges` holds all of `[start, end)`.
fn holds(ranges: &[(u64, u64)], start: u64, end: u64) -> bool {
    let next = ranges.partition_point(|&(_, range_end)| range_end <= start);
    ranges
        .get(next)
        .is_some_and(|&(range_start, range_end)| range_start <= start && end <= range_end)
}

impl MappedMemory {
    fn new(ram: &Arc<GuestRam>, watched: Vec<(u64, u64)>) -> Self {
        Self {
            inner: Arc::new(MappedInner {
                ram: Arc::downgrade(ram),
                watched,
                placed: Mutex::new(Vec::new()),
                phase: RwLock::new(MappedPhase::Preparing),
            }),
        }
    }

    /// Waits for the calls in flight; none is let through until the guard is dropped.
    fn phase_mut(&self) -> RwLockWriteGuard<'_, MappedPhase> {
        self.inner
            .phase
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends `prepare`'s phase. Every watched range must have its watch by now.
    fn start_watching(&self) {
        // The phase first, as a call takes it before it records: none records after the merge.
        let mut phase = self.phase_mut();
        let mut placed = lock_unpoison(&self.inner.placed);
        placed.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(placed.len());
        for &(start, end) in placed.iter() {
            match merged.last_mut() {
                Some((_, last_end)) if start <= *last_end => *last_end = end.max(*last_end),
                _ => merged.push((start, end)),
            }
        }
        *placed = merged;
        *phase = MappedPhase::Watching;
    }

    /// Waits for calls in flight, then refuses every later one.
    fn close(&self) {
        *self.phase_mut() = MappedPhase::Closed;
    }

    /// Whether `[start, end)` reads as zeroes until the machine writes there: no resolver
    /// supplies it and `prepare` placed nothing in it.
    fn starts_as_zeroes(&self, start: u64, end: u64) -> bool {
        !reaches(&self.inner.watched, start, end)
            && !reaches(&lock_unpoison(&self.inner.placed), start, end)
    }

    /// Runs `place` on the device's memory if this phase lets `[offset, offset + len)` be
    /// placed.
    fn place(
        &self,
        offset: u64,
        len: u64,
        place: impl FnOnce(&GuestRam, MappedPhase) -> Result<(), PlatformError>,
    ) -> Result<(), PlatformError> {
        let phase = self
            .inner
            .phase
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let ram = self
            .inner
            .ram
            .upgrade()
            .ok_or(PlatformError::InvalidArgument)?;
        let end = offset
            .checked_add(len)
            .ok_or(PlatformError::InvalidArgument)?;
        let watched = &self.inner.watched;
        let allowed = match *phase {
            MappedPhase::Preparing => !reaches(watched, offset, end),
            MappedPhase::Watching => len == 0 || holds(watched, offset, end),
            MappedPhase::Closed => false,
        };
        if !allowed {
            return Err(PlatformError::InvalidArgument);
        }
        place(&ram, *phase)?;
        if *phase == MappedPhase::Preparing && len != 0 {
            lock_unpoison(&self.inner.placed).push((offset, end));
        }
        Ok(())
    }

    /// Copies `bytes` in at `offset`.
    pub fn fill(&self, offset: u64, bytes: &[u8]) -> Result<(), PlatformError> {
        let len = u64::try_from(bytes.len()).map_err(|_| PlatformError::InvalidArgument)?;
        self.place(offset, len, |ram, phase| match phase {
            MappedPhase::Preparing => ram.write(offset, bytes),
            _ => ram.fill(offset, bytes),
        })
    }

    /// Maps `len` bytes of `file` from `file_offset` privately at `offset`, without a copy.
    pub fn map_piece(
        &self,
        offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> Result<(), PlatformError> {
        self.place(offset, len, |ram, _| {
            ram.map_piece(offset, file, file_offset, len)
        })
    }
}

/// A [`LazyMapped`] device's handle and its watch, ended in the one safe order: the handle is
/// closed before the watch is dropped, because a platform `map_piece` on memory with no watch
/// replaces what is there.
struct LazyDevice {
    memory: MappedMemory,
    _watch: Option<MissingWatch>,
}

impl Drop for LazyDevice {
    fn drop(&mut self) {
        self.memory.close();
    }
}

/// The ranges of a [`LazyMapped`] device of `len` bytes that its resolver supplies, as
/// `(offset, len)`, ascending and merged.
fn watched_ranges(len: u64, missing: Option<&[(u64, u64)]>) -> Result<Vec<(u64, u64)>, Error> {
    let Some(missing) = missing else {
        return Ok(vec![(0, len)]);
    };
    let planned = plan_missing_ranges(&[(GuestAddress(0), len)], missing, dirty_page_bytes())?;
    Ok(planned
        .per_region
        .into_iter()
        .flat_map(|region| region.ranges)
        .collect())
}

/// Configuration for building a Vivid machine.
pub struct MachineConfig {
    /// Total guest RAM in bytes.
    pub ram_bytes: u64,
    /// Number of vCPUs (`1..=MAX_VCPUS` for the target architecture).
    pub vcpus: u8,
    /// Optional initial RAM disk supplied at boot.
    pub initrd: Option<Vec<u8>>,
    /// Extra kernel command-line arguments appended after the machine's own arguments.
    pub extra_cmdline: String,
    /// Configuration for the primary virtio console device (`hvc0`).
    pub console: ConsoleConfig,
    /// Optional virtio block device attached as the root disk (`/dev/vda`).
    pub root_disk: Option<Block<Box<dyn BlockBackend>>>,
    /// Maximum bytes retained in each captured console output buffer.
    ///
    /// A value of `0` selects [`DEFAULT_OUTPUT_CAPACITY`] (256 KiB).
    pub output_capacity: usize,
    /// Optional second virtio console (`/dev/hvc1`) carrying bytes between the guest and the
    /// embedder's Unix stream socket, the device after the console and the root disk.
    ///
    /// The embedder has to take the socket and read it: guest output waits in the socket, and
    /// the guest's writes block once it is full.
    pub agent_channel: Option<AgentChannelConfig>,
    /// Devices after those above; empty by default.
    pub extra: ExtraDevices,
}

struct IrqFdInterrupt {
    fd: EventFd,
}

impl Interrupt for IrqFdInterrupt {
    fn signal_used_queue(&self) {
        let _ = self.fd.signal();
    }

    fn signal_config_change(&self) {
        let _ = self.fd.signal();
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BuiltConfig {
    ram_bytes: u64,
    vcpus: u8,
    console_output_capacity: usize,
    console_input_capacity: usize,
    console_input_queue_size: u16,
    root_disk: Option<DiskSnapshotConfig>,
    agent_channel: Option<AgentChannelConfig>,
    extra_disks: Vec<DiskSnapshotConfig>,
    mapped: Vec<u64>,
    net: Option<NetSnapshotConfig>,
}

fn net_snapshot_config(net: &Net<Box<dyn NetBackend>>) -> NetSnapshotConfig {
    let cfg = net.config();
    NetSnapshotConfig {
        mac: cfg.mac,
        mtu: cfg.mtu,
        queue_size: cfg.queue_size,
    }
}

fn disk_snapshot_config(blk: &Block<Box<dyn BlockBackend>>) -> DiskSnapshotConfig {
    DiskSnapshotConfig {
        sectors: blk.capacity_sectors(),
        read_only: blk.is_read_only(),
        queue_size: blk.queue_size(),
    }
}

struct MmioDeviceSlot {
    base: u64,
    end: u64,
    transport: Mutex<MmioTransport>,
    irq: IrqFdInterrupt,
    notify: EventFd,
    console_handle: Option<ConsoleHandle>,
    agent_socket: Option<Arc<AgentSocket>>,
    net_rx_wake: Option<OwnedFd>,
}

impl MmioDeviceSlot {
    #[inline]
    fn signal_irq(&self) {
        let _ = self.irq.fd.signal();
    }

    #[inline]
    fn signal_notify(&self) {
        let _ = self.notify.signal();
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lifecycle {
    Running = 0,
    Paused = 1,
    Ended = 2,
}

enum BeginPause {
    Started,
    AlreadyPaused,
    Ended,
}

struct RunState {
    lifecycle: Lifecycle,
    parked: usize,
    total_threads: usize,
    result: Option<MachineExit>,
}

struct RunControl {
    state: AtomicU8,
    lock: Mutex<RunState>,
    cv: Condvar,
}

impl RunControl {
    fn new(total_threads: usize) -> Self {
        Self {
            state: AtomicU8::new(Lifecycle::Running as u8),
            lock: Mutex::new(RunState {
                lifecycle: Lifecycle::Running,
                parked: 0,
                total_threads,
                result: None,
            }),
            cv: Condvar::new(),
        }
    }

    #[inline]
    fn lifecycle(&self) -> Lifecycle {
        match self.state.load(Ordering::SeqCst) {
            0 => Lifecycle::Running,
            1 => Lifecycle::Paused,
            _ => Lifecycle::Ended,
        }
    }

    fn is_paused(&self) -> bool {
        lock_unpoison(&self.lock).lifecycle == Lifecycle::Paused
    }

    fn is_fully_parked(&self) -> bool {
        let st = lock_unpoison(&self.lock);
        st.lifecycle == Lifecycle::Paused && st.parked == st.total_threads
    }

    fn begin_pause(&self) -> BeginPause {
        let mut st = lock_unpoison(&self.lock);
        match st.lifecycle {
            Lifecycle::Running => {
                st.lifecycle = Lifecycle::Paused;
                self.state.store(Lifecycle::Paused as u8, Ordering::SeqCst);
                BeginPause::Started
            }
            Lifecycle::Paused => BeginPause::AlreadyPaused,
            Lifecycle::Ended => BeginPause::Ended,
        }
    }

    fn wait_all_parked(&self) -> Result<(), Error> {
        let mut st = lock_unpoison(&self.lock);
        while st.lifecycle == Lifecycle::Paused && st.parked < st.total_threads {
            st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        if st.lifecycle == Lifecycle::Ended {
            return Err(Error::MachineEnded);
        }
        Ok(())
    }

    fn resume(&self) {
        let mut st = lock_unpoison(&self.lock);
        if st.lifecycle != Lifecycle::Paused {
            return;
        }
        st.lifecycle = Lifecycle::Running;
        self.state.store(Lifecycle::Running as u8, Ordering::SeqCst);
        drop(st);
        self.cv.notify_all();
    }

    // Parks the calling worker thread while `lifecycle == Lifecycle::Paused`.
    // Returns `true` if the worker should continue running, `false` if the machine ended.
    fn park_until_resumed_or_ended(&self) -> bool {
        let mut st = lock_unpoison(&self.lock);
        if st.lifecycle == Lifecycle::Ended {
            return false;
        }
        if st.lifecycle != Lifecycle::Paused {
            return true;
        }
        st.parked += 1;
        if st.parked == st.total_threads {
            self.cv.notify_all();
        }
        while st.lifecycle == Lifecycle::Paused {
            st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        st.parked -= 1;
        st.lifecycle != Lifecycle::Ended
    }

    fn request_end(&self, outcome: MachineExit) -> bool {
        let mut st = lock_unpoison(&self.lock);
        if st.lifecycle == Lifecycle::Ended {
            return false;
        }
        st.lifecycle = Lifecycle::Ended;
        st.result = Some(outcome);
        self.state.store(Lifecycle::Ended as u8, Ordering::SeqCst);
        drop(st);
        self.cv.notify_all();
        true
    }

    fn wait_exit_result(&self, deadline: Instant) -> Option<MachineExit> {
        let mut st = lock_unpoison(&self.lock);
        loop {
            if let Some(res) = st.result.clone() {
                return Some(res);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, timeout) = self
                .cv
                .wait_timeout(st, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            st = guard;
            if timeout.timed_out() && st.result.is_none() {
                return None;
            }
        }
    }

    fn recorded_exit(&self) -> Option<MachineExit> {
        lock_unpoison(&self.lock).result.clone()
    }

    #[cfg(test)]
    fn all_parked(&self) -> bool {
        let st = lock_unpoison(&self.lock);
        st.parked == st.total_threads
    }
}

mod private {
    use core::sync::atomic::AtomicU64;
    use std::io::{Read, Seek};
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::{Kicker, Kvm, Machine as KvmMachine, MachineArch, VmExit};

    use crate::error::Error;
    use crate::loader::LoadedKernel;
    use crate::mem::{GuestAddress, GuestMemory};
    use crate::output::ConsoleOutput;
    use crate::ram_image::WatchedImage;
    use crate::serial::Serial8250;

    use super::{BuiltConfig, LazyDevice, MachineExit, MmioDeviceSlot, RunControl};

    pub struct SharedState<A: MachineArch> {
        pub(super) cmdline: String,
        pub(super) built_config: BuiltConfig,
        pub(super) control: RunControl,
        pub(super) mmio_exits: AtomicU64,
        pub(super) queue_notify_exits: AtomicU64,
        pub(super) console_output: ConsoleOutput,
        pub serial_output: ConsoleOutput,
        pub serial: Mutex<Serial8250>,
        pub(super) agent_channel_peer: Mutex<Option<UnixStream>>,
        pub(super) devices: Vec<MmioDeviceSlot>,
        // `kickers` precedes `machine` so kickers drop their `RunPage` references before `machine`.
        pub(super) kickers: Vec<Kicker>,
        pub machine: KvmMachine<A>,
        /// One entry per mapped device: a [`Mapped::Lazy`] one's handle and watch. After
        /// `machine`, so no vCPU can wait on a page when the watches end, and before `mem`,
        /// so they end while the memory they watch is still mapped.
        pub(super) lazy_mapped: Vec<Option<LazyDevice>>,
        // Dropped after `machine` (and after vCPU/device threads join) and before `mem`. Its
        // own drop closes the `RamImage` handle before the watches end.
        pub(super) _missing_watches: Option<WatchedImage>,
        pub(super) mem: GuestMemory,
    }

    pub struct BootParams<'a> {
        pub ram_bytes: u64,
        pub vcpus: u8,
        pub has_root_disk: bool,
        pub root_read_only: bool,
        pub mmio_devices: &'a [(u64, u32)],
        pub initrd: Option<&'a [u8]>,
        pub extra_cmdline: &'a str,
    }

    pub enum ExitAction {
        Continue,
        End(MachineExit),
        Unhandled,
    }

    pub trait VividArch:
        MachineArch<
            IrqChip: Send + Sync + 'static,
            VmConfig: Send + Sync + 'static,
            VcpuConfig: Send + Sync + 'static,
        > + Sized
        + 'static
    {
        const MAX_VCPUS: u8;
        const VIRTIO_MMIO_SIZE: u64;
        /// Upper bound known from the layout alone, before decoding a saved machine view.
        const LAYOUT_END: u64 = u64::MAX;
        const SNAPSHOT_MAGIC: &'static [u8; 8];

        /// Exclusive end of the guest physical addresses of a built or saved machine view.
        fn physical_address_end(_view: &[u8]) -> Result<u64, Error> {
            Ok(Self::LAYOUT_END)
        }

        /// Guest physical `(address, len)` ranges KVM may access while a saved ISA state is set.
        fn restore_accesses(
            _config: &(Self::VmConfig, Vec<Self::VcpuConfig>),
            _view: &[u8],
            _state: &[u8],
        ) -> Result<Vec<(u64, u64)>, PlatformError> {
            Err(PlatformError::Unsupported)
        }

        fn ram_regions(ram_bytes: u64) -> Result<Vec<(GuestAddress, u64)>, Error>;

        /// Returns the fixed VM-wide KVM configuration Vivid builds and expects on restore.
        fn vm_config() -> Self::VmConfig;

        fn build_kvm(kvm: &Kvm, vcpus: u8) -> Result<KvmMachine<Self>, PlatformError>;

        fn virtio_mmio_addr(index: u32) -> Option<GuestAddress>;

        /// Where guest physical memory that is not RAM starts on a machine with `ram_bytes` of
        /// RAM, or `None` if the architecture has no place for it.
        fn device_memory_start(ram_bytes: u64) -> Option<GuestAddress>;

        fn virtio_irq_line(irqchip: &Self::IrqChip, index: u32) -> Option<u32>;

        fn load_kernel<R: Read + Seek>(
            mem: &GuestMemory,
            kernel_image: &mut R,
        ) -> Result<LoadedKernel, Error>;

        fn boot(
            machine: &KvmMachine<Self>,
            mem: &GuestMemory,
            kernel: LoadedKernel,
            params: &BootParams<'_>,
        ) -> Result<String, Error>;

        fn handle_exit(
            shared: &SharedState<Self>,
            vcpu_idx: usize,
            exit: VmExit,
        ) -> Result<ExitAction, PlatformError>;
    }
}

pub(crate) use private::{BootParams, ExitAction, SharedState, VividArch};

impl<A: MachineArch> SharedState<A> {
    fn request_end(&self, outcome: MachineExit) {
        if self.control.request_end(outcome) {
            for kicker in &self.kickers {
                kicker.kick();
            }
            for dev in &self.devices {
                if let Some(sock) = &dev.agent_socket {
                    sock.shutdown();
                }
                let _ = dev.notify.signal();
            }
            let _ = lock_unpoison(&self.agent_channel_peer).take();
            self.console_output.notify_closed();
            self.serial_output.notify_closed();
        }
    }
}

fn drain_ring_to_output(handle: &ConsoleHandle, output: &ConsoleOutput, buf: &mut [u8]) {
    loop {
        let n = handle.read_output(buf);
        if n == 0 {
            break;
        }
        if let Some(bytes) = buf.get(..n) {
            output.push(bytes);
        }
    }
}

fn drain_console(
    transport: &mut MmioTransport,
    handle: &ConsoleHandle,
    output: &ConsoleOutput,
    mem: &GuestMemory,
    irq: &dyn Interrupt,
    control: &RunControl,
) -> bool {
    let mut buf = [0u8; CONSOLE_DRAIN_CHUNK];
    let mut more = false;
    for _ in 0..CONSOLE_DRAIN_MAX_PASSES {
        let n = handle.read_output(&mut buf);
        if n == 0 {
            return more;
        }
        if let Some(bytes) = buf.get(..n) {
            output.push(bytes);
        }
        if control.lifecycle() != Lifecycle::Running {
            break;
        }
        more = transport.is_active() && transport.host_event(mem, irq);
    }
    // Finish any in-flight TX chain and flush the ring without popping new chains.
    loop {
        drain_ring_to_output(handle, output, &mut buf);
        if !transport.is_active() || !transport.finish_pending(mem, irq) {
            break;
        }
    }
    drain_ring_to_output(handle, output, &mut buf);
    transport.is_active()
}

/// Returns the platform error a device event got from guest memory, if that ended the loop.
fn run_device_loop(
    dev: &MmioDeviceSlot,
    control: &RunControl,
    mem: &GuestMemory,
    console_output: &ConsoleOutput,
) -> Option<PlatformError> {
    loop {
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                if !control.park_until_resumed_or_ended() {
                    break;
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        if dev.notify.wait().is_err() {
            break;
        }
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                // Preserve any guest notification that coalesced into `wait()`.
                let _ = dev.notify.signal();
                continue;
            }
            Lifecycle::Running => {}
        }

        let (more, failed) = {
            let mut transport = lock_unpoison(&dev.transport);
            let queue_count = transport.queues().len();
            let mut more = false;
            for q_idx in 0..queue_count {
                if transport.notify_queue(q_idx, mem, &dev.irq) {
                    more = true;
                }
            }
            if let Some(handle) = &dev.console_handle
                && drain_console(
                    &mut transport,
                    handle,
                    console_output,
                    mem,
                    &dev.irq,
                    control,
                )
            {
                more = true;
            }
            (more, transport.take_host_error())
        };
        if failed.is_some() {
            return failed;
        }

        if more && control.lifecycle() != Lifecycle::Ended {
            let _ = dev.notify.signal();
        }
    }
    None
}

fn agent_channel_poll_state(
    dev: &MmioDeviceSlot,
    agent_sock: &AgentSocket,
    mem: &GuestMemory,
) -> (bool, i16) {
    let transport = lock_unpoison(&dev.transport);
    if !transport.is_active() {
        return (false, 0);
    }
    let rx_avail = transport
        .queues()
        .get(RX_QUEUE)
        .is_some_and(|q| q.is_ready() && q.has_available(mem) == Ok(true));
    if agent_sock.rx_staged() && rx_avail {
        return (true, 0);
    }
    let mut events: i16 = 0;
    if rx_avail && !agent_sock.peer_read_eof() {
        events |= POLLIN;
    }
    if !agent_sock.peer_write_closed() {
        let tx_ready = transport.queues().get(TX_QUEUE).is_some_and(|q| {
            q.is_ready() && (agent_sock.tx_pending() || q.has_available(mem) == Ok(true))
        });
        if tx_ready {
            events |= POLLOUT;
        }
    }
    (false, events)
}

/// Returns the platform error a device event got from guest memory, if that ended the loop.
fn run_agent_channel_loop(
    dev: &MmioDeviceSlot,
    agent_sock: &AgentSocket,
    control: &RunControl,
    mem: &GuestMemory,
) -> Option<PlatformError> {
    loop {
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                if !control.park_until_resumed_or_ended() {
                    break;
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let (staged_ready, sock_events) = agent_channel_poll_state(dev, agent_sock, mem);
        let notify_ready = if staged_ready {
            false
        } else if sock_events != 0 {
            let mut fds = [
                PollFd::new(dev.notify.as_fd(), POLLIN),
                PollFd::new(agent_sock.as_fd(), sock_events),
            ];
            if poll_fds(&mut fds).is_err() {
                break;
            }
            fds[0].revents() != 0
        } else {
            let mut fds = [PollFd::new(dev.notify.as_fd(), POLLIN)];
            if poll_fds(&mut fds).is_err() {
                break;
            }
            fds[0].revents() != 0
        };

        if notify_ready && dev.notify.wait().is_err() {
            break;
        }
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                // Preserve any guest notification that coalesced into `wait()`.
                if notify_ready {
                    let _ = dev.notify.signal();
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let (more, failed) = {
            let mut transport = lock_unpoison(&dev.transport);
            (
                transport.host_event(mem, &dev.irq),
                transport.take_host_error(),
            )
        };
        if failed.is_some() {
            return failed;
        }
        if more && control.lifecycle() != Lifecycle::Ended {
            let _ = dev.notify.signal();
        }
    }
    None
}

/// Returns the platform error a device event got from guest memory, if that ended the loop.
fn run_net_loop(
    dev: &MmioDeviceSlot,
    rx_wake_fd: BorrowedFd<'_>,
    control: &RunControl,
    mem: &GuestMemory,
) -> Option<PlatformError> {
    loop {
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                if !control.park_until_resumed_or_ended() {
                    break;
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let (poll_rx, ready_now, host_err) = {
            let mut transport = lock_unpoison(&dev.transport);
            if !transport.is_active() {
                (false, false, None)
            } else {
                let rx_avail = transport
                    .queues()
                    .get(NET_RX_QUEUE)
                    .is_some_and(|q| q.is_ready() && q.has_available(mem) == Ok(true));
                if !rx_avail {
                    (false, false, None)
                } else {
                    match transport.arm_host_wakeup(mem) {
                        Ok(true) => (true, true, None),
                        Ok(false) => (true, false, None),
                        Err(Error::Platform(err)) => (false, false, Some(err)),
                        Err(_) => (true, false, None),
                    }
                }
            }
        };
        if host_err.is_some() {
            return host_err;
        }

        let notify_ready = if ready_now {
            false
        } else if poll_rx {
            let mut fds = [
                PollFd::new(dev.notify.as_fd(), POLLIN),
                PollFd::new(rx_wake_fd, POLLIN),
            ];
            if poll_fds(&mut fds).is_err() {
                break;
            }
            fds[0].revents() != 0
        } else {
            let mut fds = [PollFd::new(dev.notify.as_fd(), POLLIN)];
            if poll_fds(&mut fds).is_err() {
                break;
            }
            fds[0].revents() != 0
        };

        if notify_ready && dev.notify.wait().is_err() {
            break;
        }
        match control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                // Preserve any guest notification that coalesced into `wait()`.
                if notify_ready {
                    let _ = dev.notify.signal();
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let (more, failed) = {
            let mut transport = lock_unpoison(&dev.transport);
            (
                transport.host_event(mem, &dev.irq),
                transport.take_host_error(),
            )
        };
        if failed.is_some() {
            return failed;
        }
        if more && control.lifecycle() != Lifecycle::Ended {
            let _ = dev.notify.signal();
        }
    }
    None
}

fn device_loop<A: VividArch>(shared: Arc<SharedState<A>>, slot_idx: usize) {
    let Some(dev) = shared.devices.get(slot_idx) else {
        return;
    };
    let failed = if let Some(agent_sock) = &dev.agent_socket {
        run_agent_channel_loop(dev, agent_sock, &shared.control, &shared.mem)
    } else if let Some(rx_wake_fd) = &dev.net_rx_wake {
        run_net_loop(dev, rx_wake_fd.as_fd(), &shared.control, &shared.mem)
    } else {
        run_device_loop(dev, &shared.control, &shared.mem, &shared.console_output)
    };
    if let Some(error) = failed {
        shared.request_end(MachineExit::DeviceError {
            device: slot_idx as u32,
            error,
        });
    }
}

fn handle_mmio<A: MachineArch>(
    shared: &SharedState<A>,
    vcpu_idx: usize,
    addr: u64,
    len: u8,
    write: bool,
    data: &[u8; 8],
) -> Result<bool, PlatformError> {
    shared.mmio_exits.fetch_add(1, Ordering::Relaxed);
    let access_len = usize::from(len);
    let access_end = addr.checked_add(u64::from(len));
    let slot = access_end.and_then(|end| {
        shared
            .devices
            .iter()
            .find(|dev| addr >= dev.base && end <= dev.end)
    });

    if let Some(dev) = slot {
        let offset = addr - dev.base;
        if write && len == 4 && offset == REG_QUEUE_NOTIFY {
            shared.queue_notify_exits.fetch_add(1, Ordering::Relaxed);
        }
        let mut transport = lock_unpoison(&dev.transport);
        if write {
            let was_active = transport.is_active();
            if let Some(slice) = data.get(..access_len) {
                transport.write(offset, slice, &shared.mem, &dev.irq);
            }
            let activated = !was_active && transport.is_active();
            drop(transport);
            if activated {
                let _ = dev.notify.signal();
            }
        } else {
            let mut out = [0u8; 8];
            if let Some(slice) = out.get_mut(..access_len) {
                transport.read(offset, slice);
                drop(transport);
                if let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx) {
                    vcpu.complete_read(slice)?;
                }
            }
        }
        return Ok(true);
    }

    Ok(false)
}

fn handle_isa_exit<A: VividArch>(shared: &SharedState<A>, vcpu_idx: usize, exit: VmExit) -> bool {
    let vcpu_id = vcpu_idx as u32;
    match A::handle_exit(shared, vcpu_idx, exit) {
        Ok(ExitAction::Continue) => true,
        Ok(ExitAction::End(outcome)) => {
            shared.request_end(outcome);
            false
        }
        Ok(ExitAction::Unhandled) => match exit {
            VmExit::Mmio { len, write, .. } => {
                if !write {
                    let ones = [0xffu8; 8];
                    if let Some(slice) = ones.get(..usize::from(len))
                        && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
                        && let Err(err) = vcpu.complete_read(slice)
                    {
                        shared.request_end(MachineExit::Error {
                            vcpu: vcpu_id,
                            exit: FatalExit::Platform(err),
                        });
                        return false;
                    }
                }
                true
            }
            other => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::VmExit(other),
                });
                false
            }
        },
        Err(err) => {
            shared.request_end(MachineExit::Error {
                vcpu: vcpu_id,
                exit: FatalExit::Platform(err),
            });
            false
        }
    }
}

fn handle_vcpu_exit<A: VividArch>(shared: &SharedState<A>, vcpu_idx: usize, exit: VmExit) -> bool {
    let vcpu_id = vcpu_idx as u32;
    match exit {
        VmExit::Interrupted => true,
        VmExit::Mmio {
            addr,
            len,
            write,
            data,
        } => match handle_mmio(shared, vcpu_idx, addr, len, write, &data) {
            Ok(true) => true,
            Ok(false) => handle_isa_exit(shared, vcpu_idx, exit),
            Err(err) => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::Platform(err),
                });
                false
            }
        },
        other => handle_isa_exit(shared, vcpu_idx, other),
    }
}

fn settle_vcpu<A: VividArch>(shared: &SharedState<A>, vcpu_idx: usize, vcpu: &VcpuFd) -> bool {
    let vcpu_id = vcpu_idx as u32;
    for _ in 0..MAX_SETTLE_EXITS {
        if shared.control.lifecycle() == Lifecycle::Ended {
            return false;
        }
        match vcpu.settle() {
            Ok(None) => return true,
            Ok(Some(exit)) => {
                if !handle_vcpu_exit(shared, vcpu_idx, exit) {
                    return false;
                }
            }
            Err(err) => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::Platform(err),
                });
                return false;
            }
        }
    }
    shared.request_end(MachineExit::Error {
        vcpu: vcpu_id,
        exit: FatalExit::Platform(PlatformError::InvalidArgument),
    });
    false
}

fn vcpu_loop<A: VividArch>(shared: Arc<SharedState<A>>, vcpu_idx: usize) {
    let vcpu_id = vcpu_idx as u32;
    let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx) else {
        shared.request_end(MachineExit::Error {
            vcpu: vcpu_id,
            exit: FatalExit::Platform(PlatformError::InvalidArgument),
        });
        return;
    };

    loop {
        match shared.control.lifecycle() {
            Lifecycle::Ended => break,
            Lifecycle::Paused => {
                if !settle_vcpu(&shared, vcpu_idx, vcpu)
                    || !shared.control.park_until_resumed_or_ended()
                {
                    break;
                }
                continue;
            }
            Lifecycle::Running => {}
        }

        let exit = match vcpu.run() {
            Ok(exit) => exit,
            Err(err) => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::Platform(err),
                });
                break;
            }
        };

        if !handle_vcpu_exit(&shared, vcpu_idx, exit) {
            break;
        }
    }
}

pub(crate) struct UnbootedMachine<A: private::VividArch> {
    built_config: BuiltConfig,
    output_cap: usize,
    agent_channel_peer: Option<UnixStream>,
    devices: Vec<MmioDeviceSlot>,
    machine: KvmMachine<A>,
    lazy_mapped: Vec<Option<LazyDevice>>,
    mem: GuestMemory,
    mmio_specs: Vec<(u64, u32)>,
    has_root_disk: bool,
    root_read_only: bool,
}

impl<A: private::VividArch> UnbootedMachine<A> {
    pub(crate) fn view_digest(&self) -> [u8; 32] {
        crate::snapshot::view_digest(A::SNAPSHOT_MAGIC, A::machine_view(&self.machine))
    }

    pub(crate) fn new(config: MachineConfig) -> Result<Self, Error> {
        if config.vcpus == 0 || config.vcpus > A::MAX_VCPUS {
            return Err(Error::InvalidVcpuCount);
        }
        let regions = A::ram_regions(config.ram_bytes)?;
        let (console_dev, console_handle) = Console::new(
            config.console.output_capacity,
            config.console.input_capacity,
            config.console.input_queue_size,
        )?;
        let agent_channel = config
            .agent_channel
            .map(|ac| AgentChannel::pair(ac.input_queue_size))
            .transpose()?;

        let kvm = Kvm::open().map_err(Error::Platform)?;
        let machine = A::build_kvm(&kvm, config.vcpus).map_err(Error::Platform)?;
        build_unbooted(
            config,
            console_dev,
            console_handle,
            agent_channel,
            &regions,
            machine,
            None,
        )
    }
}

fn build_unbooted<A: private::VividArch>(
    config: MachineConfig,
    console_dev: Console,
    console_handle: ConsoleHandle,
    agent_channel: Option<(AgentChannel, UnixStream)>,
    regions: &[(GuestAddress, u64)],
    machine: KvmMachine<A>,
    mapped_pieces: Option<&[RegionPiece<'_>]>,
) -> Result<UnbootedMachine<A>, Error> {
    let limit = physical_address_end::<A>(A::machine_view(&machine), config.ram_bytes, regions)?;
    let placed = place_mapped::<A>(config.ram_bytes, &config.extra.mapped, limit)?;
    let built_config = BuiltConfig {
        ram_bytes: config.ram_bytes,
        vcpus: config.vcpus,
        console_output_capacity: config.console.output_capacity,
        console_input_capacity: config.console.input_capacity,
        console_input_queue_size: config.console.input_queue_size,
        root_disk: config.root_disk.as_ref().map(disk_snapshot_config),
        agent_channel: config.agent_channel,
        extra_disks: config
            .extra
            .disks
            .iter()
            .map(disk_snapshot_config)
            .collect(),
        mapped: placed.iter().map(|&(_, len)| len).collect(),
        net: config.extra.net.as_ref().map(net_snapshot_config),
    };

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let mut mem_regions = Vec::with_capacity(regions.len());
    for (slot_idx, &(base, len)) in regions.iter().enumerate() {
        let slot = u32::try_from(slot_idx).map_err(|_| Error::RamSizeOverflow {
            bytes: config.ram_bytes,
        })?;
        let ram = match mapped_pieces {
            None => {
                let len_usize = usize::try_from(len).map_err(|_| Error::RamSizeOverflow {
                    bytes: config.ram_bytes,
                })?;
                let region = host.alloc_backing(len_usize).map_err(Error::Host)?;
                let ram_res = GuestRam::map(&registry, region.id);
                let _ = host.release_region(region.id);
                ram_res.map_err(Error::Platform)?
            }
            Some(pieces) => {
                let ram = GuestRam::reserve(len).map_err(Error::Platform)?;
                for piece in pieces.iter().filter(|p| p.region_index == slot_idx) {
                    ram.map_piece(
                        piece.region_offset,
                        piece.file,
                        piece.file_offset,
                        piece.len,
                    )
                    .map_err(Error::Platform)?;
                }
                ram
            }
        };
        let ram = Arc::new(ram);
        machine
            .vm
            .set_ram(slot, base.raw(), &ram, false)
            .map_err(Error::Platform)?;
        mem_regions.push((base, ram));
    }

    let mut mem = GuestMemory::new(mem_regions)?;

    let mut devices = Vec::with_capacity(3);
    let mut mmio_specs: Vec<(u64, u32)> = Vec::with_capacity(3);

    let console_base = A::virtio_mmio_addr(0)
        .ok_or(Error::Device(
            "no virtio-mmio address available for console",
        ))?
        .raw();
    let console_end = console_base
        .checked_add(A::VIRTIO_MMIO_SIZE)
        .ok_or(Error::Device("virtio-mmio console window overflow"))?;
    let console_irq_line = A::virtio_irq_line(&machine.irqchip, 0)
        .ok_or(Error::Device("no IRQ line available for console"))?;
    let console_irq_fd = EventFd::new().map_err(Error::Platform)?;
    machine
        .vm
        .irqfd(console_irq_line, console_irq_fd.as_fd())
        .map_err(Error::Platform)?;
    let console_notify_fd = EventFd::new().map_err(Error::Platform)?;
    let console_notify_addr = console_base
        .checked_add(REG_QUEUE_NOTIFY)
        .ok_or(Error::Device("virtio-mmio console notify address overflow"))?;
    machine
        .vm
        .ioeventfd(console_notify_addr, 4, console_notify_fd.as_fd())
        .map_err(Error::Platform)?;
    let console_transport = MmioTransport::new(Box::new(console_dev))?;
    devices.push(MmioDeviceSlot {
        base: console_base,
        end: console_end,
        transport: Mutex::new(console_transport),
        irq: IrqFdInterrupt { fd: console_irq_fd },
        notify: console_notify_fd,
        console_handle: Some(console_handle),
        agent_socket: None,
        net_rx_wake: None,
    });
    mmio_specs.push((console_base, console_irq_line));

    let (has_root_disk, root_read_only) = if let Some(block_dev) = config.root_disk {
        let ro = (block_dev.features() & VIRTIO_BLK_F_RO) != 0;
        let blk_base = A::virtio_mmio_addr(1)
            .ok_or(Error::Device("no virtio-mmio address available for block"))?
            .raw();
        let blk_end = blk_base
            .checked_add(A::VIRTIO_MMIO_SIZE)
            .ok_or(Error::Device("virtio-mmio block window overflow"))?;
        let blk_irq_line = A::virtio_irq_line(&machine.irqchip, 1)
            .ok_or(Error::Device("no IRQ line available for block"))?;
        let blk_irq_fd = EventFd::new().map_err(Error::Platform)?;
        machine
            .vm
            .irqfd(blk_irq_line, blk_irq_fd.as_fd())
            .map_err(Error::Platform)?;
        let blk_notify_fd = EventFd::new().map_err(Error::Platform)?;
        let blk_notify_addr = blk_base
            .checked_add(REG_QUEUE_NOTIFY)
            .ok_or(Error::Device("virtio-mmio block notify address overflow"))?;
        machine
            .vm
            .ioeventfd(blk_notify_addr, 4, blk_notify_fd.as_fd())
            .map_err(Error::Platform)?;
        let blk_transport = MmioTransport::new(Box::new(block_dev))?;
        devices.push(MmioDeviceSlot {
            base: blk_base,
            end: blk_end,
            transport: Mutex::new(blk_transport),
            irq: IrqFdInterrupt { fd: blk_irq_fd },
            notify: blk_notify_fd,
            console_handle: None,
            agent_socket: None,
            net_rx_wake: None,
        });
        mmio_specs.push((blk_base, blk_irq_line));
        (true, ro)
    } else {
        (false, false)
    };

    // Device slot order is fixed: console (`hvc0`), optional root disk (`vda`), optional agent
    // channel (`hvc1`), then the extra disks.
    let agent_channel_peer = if let Some((agent_dev, peer)) = agent_channel {
        let slot_idx = u32::try_from(devices.len())
            .map_err(|_| Error::Device("virtio-mmio agent channel slot overflow"))?;
        let agent_base = A::virtio_mmio_addr(slot_idx)
            .ok_or(Error::Device(
                "no virtio-mmio address available for agent channel",
            ))?
            .raw();
        let agent_end = agent_base
            .checked_add(A::VIRTIO_MMIO_SIZE)
            .ok_or(Error::Device("virtio-mmio agent channel window overflow"))?;
        let agent_irq_line = A::virtio_irq_line(&machine.irqchip, slot_idx)
            .ok_or(Error::Device("no IRQ line available for agent channel"))?;
        let agent_irq_fd = EventFd::new().map_err(Error::Platform)?;
        machine
            .vm
            .irqfd(agent_irq_line, agent_irq_fd.as_fd())
            .map_err(Error::Platform)?;
        let agent_notify_fd = EventFd::new().map_err(Error::Platform)?;
        let agent_notify_addr = agent_base
            .checked_add(REG_QUEUE_NOTIFY)
            .ok_or(Error::Device(
                "virtio-mmio agent channel notify address overflow",
            ))?;
        machine
            .vm
            .ioeventfd(agent_notify_addr, 4, agent_notify_fd.as_fd())
            .map_err(Error::Platform)?;
        let agent_socket = agent_dev.socket();
        let agent_transport = MmioTransport::new(Box::new(agent_dev))?;
        devices.push(MmioDeviceSlot {
            base: agent_base,
            end: agent_end,
            transport: Mutex::new(agent_transport),
            irq: IrqFdInterrupt { fd: agent_irq_fd },
            notify: agent_notify_fd,
            console_handle: None,
            agent_socket: Some(agent_socket),
            net_rx_wake: None,
        });
        mmio_specs.push((agent_base, agent_irq_line));
        Some(peer)
    } else {
        None
    };

    for disk in config.extra.disks {
        attach_device(
            &machine,
            &mut devices,
            &mut mmio_specs,
            Box::new(disk),
            &EXTRA_DISK_ERRORS,
        )?;
    }

    let mut lazy_mapped = Vec::new();
    for (index, (mapped, (start, len))) in config.extra.mapped.into_iter().zip(placed).enumerate() {
        let ram = Arc::new(GuestRam::reserve(len).map_err(Error::Platform)?);
        lazy_mapped.push(match mapped {
            Mapped::File(file) => {
                ram.map_piece(0, file.as_fd(), 0, len)
                    .map_err(Error::Platform)?;
                None
            }
            Mapped::Lazy(LazyMapped {
                missing,
                prepare,
                mut resolve,
                ..
            }) => {
                let ranges = watched_ranges(len, missing.as_deref())?;
                let watched = ranges.iter().map(|&(at, len)| (at, at + len)).collect();
                let memory = MappedMemory::new(&ram, watched);
                // Dropped on every way out of here, which closes the handle.
                let mut device = LazyDevice {
                    memory: memory.clone(),
                    _watch: None,
                };
                if let Some(prepare) = prepare {
                    prepare(&memory).map_err(Error::Platform)?;
                }
                if !ranges.is_empty() {
                    let watch = ram
                        .watch_missing(&ranges, move |offset, len| resolve(&memory, offset, len))
                        .map_err(Error::Platform)?;
                    device._watch = Some(watch);
                }
                device.memory.start_watching();
                Some(device)
            }
        });
        let ram_slot = u32::try_from(regions.len() + index)
            .map_err(|_| Error::Device("mapped file memory slot overflow"))?;
        machine
            .vm
            .set_ram(ram_slot, start.raw(), &ram, false)
            .map_err(Error::Platform)?;
        mem.add_device_region(start, ram)?;
        attach_device(
            &machine,
            &mut devices,
            &mut mmio_specs,
            Box::new(Pmem::new(start, len)?),
            &MAPPED_FILE_ERRORS,
        )?;
    }

    if let Some(net_dev) = config.extra.net {
        let rx_wake = net_dev
            .clone_rx_wake_fd()
            .map_err(|e| Error::Io(e.kind()))?;
        attach_device(
            &machine,
            &mut devices,
            &mut mmio_specs,
            Box::new(net_dev),
            &NET_DEVICE_ERRORS,
        )?;
        if let Some(slot) = devices.last_mut() {
            slot.net_rx_wake = rx_wake;
        }
    }

    let output_cap = if config.output_capacity == 0 {
        DEFAULT_OUTPUT_CAPACITY
    } else {
        config.output_capacity
    };

    Ok(UnbootedMachine {
        built_config,
        output_cap,
        agent_channel_peer,
        devices,
        machine,
        lazy_mapped,
        mem,
        mmio_specs,
        has_root_disk,
        root_read_only,
    })
}

struct AttachErrors {
    address: &'static str,
    irq_line: &'static str,
    overflow: &'static str,
}

const EXTRA_DISK_ERRORS: AttachErrors = AttachErrors {
    address: "no virtio-mmio address available for extra disk",
    irq_line: "no IRQ line available for extra disk",
    overflow: "virtio-mmio extra disk address overflow",
};

const MAPPED_FILE_ERRORS: AttachErrors = AttachErrors {
    address: "no virtio-mmio address available for mapped file",
    irq_line: "no IRQ line available for mapped file",
    overflow: "virtio-mmio mapped file address overflow",
};

const NET_DEVICE_ERRORS: AttachErrors = AttachErrors {
    address: "no virtio-mmio address available for network device",
    irq_line: "no IRQ line available for network device",
    overflow: "virtio-mmio network device address overflow",
};

/// Gives `device` the next virtio-mmio slot, its interrupt line and its notification eventfd.
fn attach_device<A: private::VividArch>(
    machine: &KvmMachine<A>,
    devices: &mut Vec<MmioDeviceSlot>,
    mmio_specs: &mut Vec<(u64, u32)>,
    device: Box<dyn VirtioDevice>,
    errors: &AttachErrors,
) -> Result<(), Error> {
    let slot_idx = u32::try_from(devices.len()).map_err(|_| Error::Device(errors.overflow))?;
    let base = A::virtio_mmio_addr(slot_idx)
        .ok_or(Error::Device(errors.address))?
        .raw();
    let end = base
        .checked_add(A::VIRTIO_MMIO_SIZE)
        .ok_or(Error::Device(errors.overflow))?;
    let irq_line =
        A::virtio_irq_line(&machine.irqchip, slot_idx).ok_or(Error::Device(errors.irq_line))?;
    let irq_fd = EventFd::new().map_err(Error::Platform)?;
    machine
        .vm
        .irqfd(irq_line, irq_fd.as_fd())
        .map_err(Error::Platform)?;
    let notify_fd = EventFd::new().map_err(Error::Platform)?;
    let notify_addr = base
        .checked_add(REG_QUEUE_NOTIFY)
        .ok_or(Error::Device(errors.overflow))?;
    machine
        .vm
        .ioeventfd(notify_addr, 4, notify_fd.as_fd())
        .map_err(Error::Platform)?;
    devices.push(MmioDeviceSlot {
        base,
        end,
        transport: Mutex::new(MmioTransport::new(device)?),
        irq: IrqFdInterrupt { fd: irq_fd },
        notify: notify_fd,
        console_handle: None,
        agent_socket: None,
        net_rx_wake: None,
    });
    mmio_specs.push((base, irq_line));
    Ok(())
}

fn finish_shared<A: private::VividArch>(
    unbooted: UnbootedMachine<A>,
    cmdline: String,
    missing_watches: Option<WatchedImage>,
) -> Arc<SharedState<A>> {
    let kickers = unbooted.machine.vcpus.iter().map(|v| v.kicker()).collect();
    let total_threads = unbooted.devices.len() + unbooted.machine.vcpus.len();
    Arc::new(SharedState {
        cmdline,
        built_config: unbooted.built_config,
        control: RunControl::new(total_threads),
        mmio_exits: AtomicU64::new(0),
        queue_notify_exits: AtomicU64::new(0),
        console_output: ConsoleOutput::new(unbooted.output_cap),
        serial_output: ConsoleOutput::new(unbooted.output_cap),
        serial: Mutex::new(Serial8250::new()),
        agent_channel_peer: Mutex::new(unbooted.agent_channel_peer),
        devices: unbooted.devices,
        kickers,
        machine: unbooted.machine,
        lazy_mapped: unbooted.lazy_mapped,
        _missing_watches: missing_watches,
        mem: unbooted.mem,
    })
}

/// Checks RAM against the view before allocating backing, and returns the limit for devices.
fn physical_address_end<A: VividArch>(
    view: &[u8],
    ram_bytes: u64,
    regions: &[(GuestAddress, u64)],
) -> Result<u64, Error> {
    let limit = A::physical_address_end(view)?;
    // ram_regions returns ascending regions and checks their ends for overflow.
    if regions
        .last()
        .is_some_and(|&(base, len)| base.raw() + len > limit)
    {
        return Err(Error::RamSizeOverflow { bytes: ram_bytes });
    }
    Ok(limit)
}

fn mapped_end(start: GuestAddress, len: u64, limit: u64) -> Result<u64, Error> {
    start
        .raw()
        .checked_add(len)
        .filter(|&end| end <= limit)
        .ok_or(Error::Device(
            "a mapped file does not fit in the guest's address space",
        ))
}

/// Where each mapped device's memory goes and how long it is, in the order given.
fn place_mapped<A: private::VividArch>(
    ram_bytes: u64,
    mapped: &[Mapped],
    limit: u64,
) -> Result<Vec<(GuestAddress, u64)>, Error> {
    let mut next = A::device_memory_start(ram_bytes);
    let mut placed = Vec::with_capacity(mapped.len());
    for device in mapped {
        let len = match device {
            Mapped::File(file) => file.metadata().map_err(|e| Error::Io(e.kind()))?.len(),
            Mapped::Lazy(lazy) => lazy.len,
        };
        if len == 0 || !len.is_multiple_of(PMEM_ALIGN) {
            return Err(Error::Device(
                "a mapped file's length is not a non-zero multiple of 2 MiB",
            ));
        }
        if let Mapped::Lazy(lazy) = device {
            watched_ranges(len, lazy.missing.as_deref())?;
        }
        let start = next.ok_or(Error::Device(
            "no guest address available for a mapped file",
        ))?;
        next = Some(GuestAddress(mapped_end(start, len, limit)?));
        placed.push((start, len));
    }
    Ok(placed)
}

fn snapshot_config_from(config: &MachineConfig, mapped: Vec<u64>) -> MachineSnapshotConfig {
    MachineSnapshotConfig {
        ram_bytes: config.ram_bytes,
        vcpus: config.vcpus,
        console_output_capacity: config.console.output_capacity,
        console_input_capacity: config.console.input_capacity,
        console_input_queue_size: config.console.input_queue_size,
        root_disk: config.root_disk.as_ref().map(disk_snapshot_config),
        agent_channel: config.agent_channel,
        extra_disks: config
            .extra
            .disks
            .iter()
            .map(disk_snapshot_config)
            .collect(),
        mapped,
        net: config.extra.net.as_ref().map(net_snapshot_config),
    }
}

fn snapshot_config_from_built(config: &BuiltConfig) -> MachineSnapshotConfig {
    MachineSnapshotConfig {
        ram_bytes: config.ram_bytes,
        vcpus: config.vcpus,
        console_output_capacity: config.console_output_capacity,
        console_input_capacity: config.console_input_capacity,
        console_input_queue_size: config.console_input_queue_size,
        root_disk: config.root_disk,
        agent_channel: config.agent_channel,
        extra_disks: config.extra_disks.clone(),
        mapped: config.mapped.clone(),
        net: config.net,
    }
}

struct ValidatedRestore<'a, A: private::VividArch> {
    regions: Vec<(GuestAddress, u64)>,
    console_dev: Console,
    console_handle: ConsoleHandle,
    agent_channel: Option<(AgentChannel, UnixStream)>,
    decoded: DecodedSnapshot<'a>,
    vm_cfg: A::VmConfig,
    vcpu_cfgs: Vec<A::VcpuConfig>,
}

impl<A: private::VividArch> ValidatedRestore<'_, A> {
    fn build_machine(&self) -> Result<KvmMachine<A>, Error> {
        let kvm = Kvm::open().map_err(Error::Platform)?;
        let machine = A::build(&kvm, &self.vm_cfg, &self.vcpu_cfgs).map_err(Error::Platform)?;
        A::prepare_restore(&machine, self.decoded.machine_view, self.decoded.isa_state)?;
        Ok(machine)
    }
}

fn validate_restore_inputs<'a, A: private::VividArch>(
    config: &MachineConfig,
    state: &'a [u8],
) -> Result<ValidatedRestore<'a, A>, Error> {
    if config.vcpus == 0 || config.vcpus > A::MAX_VCPUS {
        return Err(Error::InvalidVcpuCount);
    }
    let regions = A::ram_regions(config.ram_bytes)?;
    let placed = place_mapped::<A>(config.ram_bytes, &config.extra.mapped, A::LAYOUT_END)?;
    let (console_dev, console_handle) = Console::new(
        config.console.output_capacity,
        config.console.input_capacity,
        config.console.input_queue_size,
    )?;
    if let Some(ac) = config.agent_channel {
        ac.validate()?;
    }
    let target_cfg = snapshot_config_from(config, placed.iter().map(|&(_, len)| len).collect());

    let decoded = decode_snapshot(A::SNAPSHOT_MAGIC, A::MAX_VCPUS, state)?;
    check_config_match(&decoded.config, &target_cfg)?;
    let limit = physical_address_end::<A>(decoded.machine_view, config.ram_bytes, &regions)?;
    // Devices are contiguous and in ascending order. Checking the last includes them all.
    if let Some(&(start, len)) = placed.last() {
        mapped_end(start, len, limit)?;
    }

    let (vm_cfg, vcpu_cfgs) = A::decode_config(decoded.platform_config).map_err(Error::Platform)?;
    if vm_cfg != A::vm_config() {
        return Err(Error::SnapshotConfigMismatch {
            field: "platform_config.vm",
        });
    }
    if vcpu_cfgs.len() != usize::from(config.vcpus) {
        return Err(Error::SnapshotConfigMismatch {
            field: "platform_config.vcpus",
        });
    }

    let Some(console_state) = decoded.devices.transports.first() else {
        return Err(Error::SnapshotMalformed("missing console transport state"));
    };
    validate_transport_state_against_regions(
        console_dev.device_type(),
        console_dev.features(),
        console_dev.config_generation(),
        console_dev.queue_max_sizes(),
        console_state,
        &regions,
    )?;
    let mut next_transport = 1;
    if let Some(block_dev) = config.root_disk.as_ref() {
        let Some(block_state) = decoded.devices.transports.get(next_transport) else {
            return Err(Error::SnapshotMalformed("missing block transport state"));
        };
        validate_transport_state_against_regions(
            block_dev.device_type(),
            block_dev.features(),
            block_dev.config_generation(),
            block_dev.queue_max_sizes(),
            block_state,
            &regions,
        )?;
        next_transport += 1;
    }
    if let Some(net_dev) = config.extra.net.as_ref() {
        let Some(net_state) = decoded.devices.transports.get(next_transport) else {
            return Err(Error::SnapshotMalformed("missing net transport state"));
        };
        validate_transport_state_against_regions(
            net_dev.device_type(),
            net_dev.features(),
            net_dev.config_generation(),
            net_dev.queue_max_sizes(),
            net_state,
            &regions,
        )?;
    }
    let agent_channel = match config.agent_channel {
        Some(ac) => {
            let Some(agent_state) = decoded.devices.transports.get(next_transport) else {
                return Err(Error::SnapshotMalformed(
                    "missing agent channel transport state",
                ));
            };
            let (agent_dev, peer) = AgentChannel::pair(ac.input_queue_size)?;
            validate_transport_state_against_regions(
                agent_dev.device_type(),
                agent_dev.features(),
                agent_dev.config_generation(),
                agent_dev.queue_max_sizes(),
                agent_state,
                &regions,
            )?;
            next_transport += 1;
            Some((agent_dev, peer))
        }
        None => None,
    };
    for disk in &config.extra.disks {
        let Some(disk_state) = decoded.devices.transports.get(next_transport) else {
            return Err(Error::SnapshotMalformed(
                "missing extra disk transport state",
            ));
        };
        validate_transport_state_against_regions(
            disk.device_type(),
            disk.features(),
            disk.config_generation(),
            disk.queue_max_sizes(),
            disk_state,
            &regions,
        )?;
        next_transport += 1;
    }
    if let Some(net_dev) = config.extra.net.as_ref() {
        let Some(net_state) = decoded.devices.transports.get(next_transport) else {
            return Err(Error::SnapshotMalformed("missing net transport state"));
        };
        validate_transport_state_against_regions(
            net_dev.device_type(),
            net_dev.features(),
            net_dev.config_generation(),
            net_dev.queue_max_sizes(),
            net_state,
            &regions,
        )?;
    }
    for &(start, len) in &placed {
        let Some(state) = decoded.devices.transports.get(next_transport) else {
            return Err(Error::SnapshotMalformed(
                "missing mapped device transport state",
            ));
        };
        let pmem = Pmem::new(start, len)?;
        validate_transport_state_against_regions(
            pmem.device_type(),
            pmem.features(),
            pmem.config_generation(),
            pmem.queue_max_sizes(),
            state,
            &regions,
        )?;
        next_transport += 1;
    }
    if let Some(net_dev) = config.extra.net.as_ref() {
        let Some(net_state) = decoded.devices.transports.get(next_transport) else {
            return Err(Error::SnapshotMalformed("missing net transport state"));
        };
        validate_transport_state_against_regions(
            net_dev.device_type(),
            net_dev.features(),
            net_dev.config_generation(),
            net_dev.queue_max_sizes(),
            net_state,
            &regions,
        )?;
    }

    Ok(ValidatedRestore {
        regions,
        console_dev,
        console_handle,
        agent_channel,
        decoded,
        vm_cfg,
        vcpu_cfgs,
    })
}

fn restore_into_shared<A: private::VividArch>(
    shared: &SharedState<A>,
    decoded: &DecodedSnapshot<'_>,
    ram: Option<&mut dyn Read>,
) -> Result<(), Error> {
    if decoded.devices.transports.len() != shared.devices.len() {
        return Err(Error::SnapshotMalformed("virtio transport count mismatch"));
    }

    if let Some(ram) = ram {
        shared.mem.fill_all_from(ram, true)?;
    }
    A::restore_state(&shared.machine, decoded.isa_state).map_err(Error::Platform)?;
    lock_unpoison(&shared.serial).restore(decoded.devices.serial)?;

    for (dev, state) in shared.devices.iter().zip(&decoded.devices.transports) {
        let active = {
            let mut transport = lock_unpoison(&dev.transport);
            transport.restore(state, &shared.mem)?;
            transport.is_active()
        };
        // Re-assert pending virtio IRQ after ISA restore in case the irqfd workqueue had not yet
        // latched it into the interrupt controller (IOAPIC/LAPIC or vGIC) before pause.
        if state.interrupt_status != 0 {
            dev.signal_irq();
        }
        // Wake the device thread once on start so any available descriptors written before pause
        // are processed even though this machine uses a fresh eventfd.
        if active {
            dev.signal_notify();
        }
    }
    Ok(())
}

fn io_error_to_platform(err: &io::Error) -> PlatformError {
    if let Some(code) = err.raw_os_error() {
        return PlatformError::Backend(code);
    }
    match err.kind() {
        io::ErrorKind::OutOfMemory => PlatformError::OutOfMemory,
        io::ErrorKind::InvalidInput => PlatformError::InvalidArgument,
        io::ErrorKind::Unsupported => PlatformError::Unsupported,
        _ => PlatformError::Backend(5), // EIO
    }
}

/// A validated, loaded Vivid machine whose vCPUs have not yet been started.
pub struct PreparedMachine<A: private::VividArch> {
    shared: Arc<SharedState<A>>,
}

impl<A: private::VividArch> PreparedMachine<A> {
    /// Populates host page-table entries for `[image_offset, image_offset + len)`
    /// in raw guest RAM image order for read access ahead of starting the machine.
    pub fn populate_ram(&self, image_offset: u64, len: u64) -> Result<(), Error> {
        self.shared
            .mem
            .populate_image_range(image_offset, len, dirty_page_bytes())
    }

    /// Takes the embedder's Unix stream socket for the agent channel (`/dev/hvc1`).
    ///
    /// Returns `Some` at most once when the machine was configured with an agent channel, and
    /// `None` otherwise or after it has already been taken. Until it is taken the machine holds
    /// the socket open and nothing reads it. Closing it ends the channel for the guest: unread
    /// guest output is lost and later output is discarded.
    pub fn take_agent_channel(&self) -> Option<UnixStream> {
        lock_unpoison(&self.shared.agent_channel_peer).take()
    }

    /// What the `index`th mapped device is supplied through, for supplying its pages ahead of
    /// the guest's first touch from any thread, alongside its resolver. `None` for a device
    /// given as a file, which has nothing left to supply, and for an `index` the machine has
    /// no mapped device at.
    pub fn mapped_memory(&self, index: usize) -> Option<MappedMemory> {
        let device = self.shared.lazy_mapped.get(index)?.as_ref()?;
        Some(device.memory.clone())
    }

    /// Spawns one host thread per device and one per vCPU, and starts executing the guest.
    pub fn start(self) -> Result<Machine<A>, Error> {
        let dev_count = self.shared.devices.len();
        let vcpu_count = self.shared.machine.vcpus.len();
        let mut running = Machine {
            shared: self.shared,
            threads: Vec::with_capacity(dev_count + vcpu_count),
        };
        for idx in 0..dev_count {
            let shared = Arc::clone(&running.shared);
            let handle = thread::Builder::new()
                .name(format!("vivid-dev-{idx}"))
                .spawn(move || device_loop(shared, idx))
                .map_err(|e| Error::ThreadSpawn(e.kind()))?;
            running.threads.push(handle);
        }
        for idx in 0..vcpu_count {
            let shared = Arc::clone(&running.shared);
            let handle = thread::Builder::new()
                .name(format!("vivid-vcpu-{idx}"))
                .spawn(move || vcpu_loop(shared, idx))
                .map_err(|e| Error::ThreadSpawn(e.kind()))?;
            running.threads.push(handle);
        }
        Ok(running)
    }
}

/// A running Vivid machine owning its KVM handles, devices, guest memory, and worker
/// threads (vCPU and device threads).
///
/// Dropping this value stops and joins every vCPU and device thread before releasing any
/// descriptor or guest-memory mapping.
pub struct Machine<A: private::VividArch> {
    shared: Arc<SharedState<A>>,
    threads: Vec<JoinHandle<()>>,
}

impl<A: private::VividArch> Machine<A> {
    /// Allocates guest RAM, creates the KVM machine, loads `kernel_image`, wires devices and
    /// interrupts, writes Linux direct-boot data, and configures the boot vCPU state.
    ///
    /// Fails with [`Error`] before any vCPU runs.
    pub fn build<R>(
        mut config: MachineConfig,
        kernel_image: &mut R,
    ) -> Result<PreparedMachine<A>, Error>
    where
        R: Read + Seek,
    {
        let initrd = config.initrd.take();
        let extra_cmdline = core::mem::take(&mut config.extra_cmdline);
        let unbooted = UnbootedMachine::<A>::new(config)?;
        let kernel = A::load_kernel(&unbooted.mem, kernel_image)?;
        let cmdline = A::boot(
            &unbooted.machine,
            &unbooted.mem,
            kernel,
            &BootParams {
                ram_bytes: unbooted.built_config.ram_bytes,
                vcpus: unbooted.built_config.vcpus,
                has_root_disk: unbooted.has_root_disk,
                root_read_only: unbooted.root_read_only,
                mmio_devices: &unbooted.mmio_specs,
                initrd: initrd.as_deref(),
                extra_cmdline: &extra_cmdline,
            },
        )?;

        Ok(PreparedMachine {
            shared: finish_shared(unbooted, cmdline, None),
        })
    }

    /// Builds and starts a Vivid machine.
    pub fn start<R>(config: MachineConfig, kernel_image: &mut R) -> Result<Self, Error>
    where
        R: Read + Seek,
    {
        Self::build(config, kernel_image)?.start()
    }

    /// Rebuilds an unbooted Vivid machine from `config`, validates `state` against it before
    /// touching any guest state, fills guest RAM from `ram` in ascending guest physical address
    /// order, restores ISA and device state, and returns a [`PreparedMachine`] ready to resume
    /// execution from the saved point.
    ///
    /// Refuses any configuration mismatch (reporting the differing field) before opening KVM,
    /// allocating RAM, or reading from `ram`. `initrd`, `extra_cmdline` and `output_capacity` need
    /// not match the saved machine. On x86-64 a state from another machine view, an ISA state of
    /// the wrong structure and a TSC frequency KVM will not set are refused on the fresh KVM
    /// machine, before RAM is allocated or `ram` is read; a register value KVM rejects is found
    /// after.
    pub fn restore(
        config: MachineConfig,
        state: &[u8],
        ram: &mut dyn Read,
    ) -> Result<PreparedMachine<A>, Error> {
        let validated = validate_restore_inputs::<A>(&config, state)?;

        let kvm_machine = validated.build_machine()?;
        let unbooted = build_unbooted(
            config,
            validated.console_dev,
            validated.console_handle,
            validated.agent_channel,
            &validated.regions,
            kvm_machine,
            None,
        )?;
        let shared = finish_shared(unbooted, String::new(), None);
        restore_into_shared(&shared, &validated.decoded, Some(ram))?;
        Ok(PreparedMachine { shared })
    }

    /// Rebuilds an unbooted Vivid machine from `config`, validates `state` and `pieces` before
    /// opening KVM or reserving memory, maps each piece privately (`MAP_PRIVATE`) into a reserved
    /// guest RAM region without copying bytes, restores ISA and device state, and returns a
    /// [`PreparedMachine`] ready to resume execution from the saved point. On x86-64 the machine
    /// view, the ISA state's structure and the TSC frequency are checked on the fresh KVM machine
    /// before a piece is mapped.
    ///
    /// Image ranges not covered by any piece read as zero. Guest and monitor writes go to private
    /// pages and never modify any backing file or sibling machine restored from the same files.
    pub fn restore_mapped(
        config: MachineConfig,
        state: &[u8],
        pieces: &[RamPiece<'_>],
    ) -> Result<PreparedMachine<A>, Error> {
        let validated = validate_restore_inputs::<A>(&config, state)?;
        let planned = plan_ram_pieces(&validated.regions, pieces, dirty_page_bytes())?;

        let kvm_machine = validated.build_machine()?;
        let unbooted = build_unbooted(
            config,
            validated.console_dev,
            validated.console_handle,
            validated.agent_channel,
            &validated.regions,
            kvm_machine,
            Some(&planned),
        )?;
        let shared = finish_shared(unbooted, String::new(), None);
        restore_into_shared(&shared, &validated.decoded, None)?;
        Ok(PreparedMachine { shared })
    }

    /// The RAM image ranges a restore of `state` may itself touch before the guest runs, as
    /// sorted, merged, page-aligned `(image_offset, len)` pairs in the coordinates of
    /// [`Self::restore_partial`]'s `missing`. A caller that places these in `prepare` gets a
    /// restore that returns without calling its resolver. Needs neither KVM nor the RAM image.
    ///
    /// On x86-64 KVM may access these pages when the saved registers are set: each vCPU's
    /// paravirtual wall clock, its enabled system-time page, and the page-directory pointers of
    /// a vCPU in legacy PAE paging. A source that names no page in RAM adds nothing. Vivid's own
    /// device restore reads no guest RAM.
    ///
    /// The list bounds what a restore touches; a restore need not touch all of it. KVM's setter
    /// in Linux 5.15 leaves the system-time page until the vCPU runs, where the one in 6.1 and
    /// 7.0 maps it at once, and a wall clock whose first page cannot be supplied is given up
    /// before its second. On Linux 7.0, with every page supplied, the pages touched were the
    /// list.
    ///
    /// What the guest and the device threads touch once the machine starts is not listed. The
    /// state is decoded, not validated: for one that a restore refuses (a configuration that
    /// does not match, registers KVM rejects) the list says nothing about that restore.
    ///
    /// arm64 has not been examined and returns [`Error::Platform`]`(`[`PlatformError::Unsupported`]`)`.
    pub fn restore_touched_ranges(state: &[u8]) -> Result<Vec<(u64, u64)>, Error> {
        let decoded = decode_snapshot(A::SNAPSHOT_MAGIC, A::MAX_VCPUS, state)?;
        let regions = A::ram_regions(decoded.config.ram_bytes)?;
        let config = A::decode_config(decoded.platform_config).map_err(Error::Platform)?;
        let accesses = A::restore_accesses(&config, decoded.machine_view, decoded.isa_state)
            .map_err(Error::Platform)?;

        let page = dirty_page_bytes();
        let mut pages = Vec::new();
        let mut image_base = 0;
        for (base, len) in regions {
            for &(addr, width) in &accesses {
                if let Some(off) = addr.checked_sub(base.raw()).filter(|&off| off < len) {
                    let last = off + width.min(len - off) - 1;
                    pages.extend((off / page..=last / page).map(|p| image_base + p * page));
                }
            }
            image_base += len;
        }
        pages.sort_unstable();
        pages.dedup();
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for off in pages {
            match ranges.last_mut() {
                Some((start, len)) if *start + *len == off => *len += page,
                _ => ranges.push((off, page)),
            }
        }
        Ok(ranges)
    }

    /// Rebuilds an unbooted Vivid machine from `config` and `state` whose guest RAM image is only
    /// partly resident on the host.
    ///
    /// Validates `config`, `state`, and `missing` before opening KVM or reserving memory, reserves
    /// every RAM region, calls `prepare(handle)` to place resident ranges, then switches `handle`
    /// to missing-only mode and watches `missing` via `userfaultfd` before restoring ISA and
    /// device state. When `missing` is empty no watch is created and `userfaultfd` is not needed;
    /// when `missing` is non-empty and the host refuses `userfaultfd`, returns
    /// [`Error::Platform`]`(`[`PlatformError::Unsupported`]`)` before the remaining ISA and device
    /// state is applied. On x86-64 the machine view, the ISA state's structure and the TSC
    /// frequency are checked on the fresh KVM machine, and the frequency set there, before
    /// `prepare` is called.
    ///
    /// `handle` and its clones place anywhere only until `prepare` returns. If `prepare` fails
    /// or panics they are closed for good. Otherwise they are closed while the watches are set
    /// up, serve the missing ranges for the life of the machine, and are closed again before
    /// the machine's watches end; see [`RamImage`].
    ///
    /// If the resolver `R` returns an error (or returns `Ok(())` without supplying the faulting
    /// page), that page becomes inaccessible: a vCPU touching it ends the machine with
    /// [`MachineExit::Error`] carrying [`FatalExit::Platform`], a device thread touching it
    /// ends the machine with [`MachineExit::DeviceError`], and [`Machine::read_guest_memory`]
    /// returns the platform error.
    ///
    /// The cause of a failure does not come back through this API: an error from `prepare` is
    /// returned as [`Error::Io`] with its kind only, and an error from the resolver shows only
    /// as the machine's fatal exit. A caller that needs the cause records it inside `prepare`
    /// and the resolver.
    pub fn restore_partial<P, R>(
        config: MachineConfig,
        state: &[u8],
        missing: &[(u64, u64)],
        prepare: P,
    ) -> Result<PreparedMachine<A>, Error>
    where
        P: FnOnce(RamImage) -> io::Result<R>,
        R: FnMut(u64, u64) -> io::Result<()> + Send + 'static,
    {
        let validated = validate_restore_inputs::<A>(&config, state)?;
        let page_size = dirty_page_bytes();
        let planned_missing = plan_missing_ranges(&validated.regions, missing, page_size)?;

        let kvm_machine = validated.build_machine()?;
        let unbooted = build_unbooted(
            config,
            validated.console_dev,
            validated.console_handle,
            validated.agent_channel,
            &validated.regions,
            kvm_machine,
            Some(&[]),
        )?;

        let region_rams = unbooted.mem.region_rams();
        let handle = RamImage::new(&region_rams, page_size, planned_missing.merged_image_ranges)?;
        // Dropped on every way out of here, a panic in `prepare` included; that closes the handle.
        let mut watched = WatchedImage::new(handle.clone());
        let resolver = prepare(handle).map_err(|err| Error::Io(err.kind()))?;

        watched.watch(|| {
            let mut watches = Vec::with_capacity(planned_missing.per_region.len());
            if planned_missing.per_region.is_empty() {
                return Ok(watches);
            }
            let resolver = Arc::new(Mutex::new(resolver));
            for region_plan in planned_missing.per_region {
                let (_, ram) =
                    region_rams
                        .get(region_plan.region_index)
                        .ok_or(Error::SnapshotMalformed(
                            "missing region index out of bounds",
                        ))?;
                let resolver_cb = Arc::clone(&resolver);
                let image_base = region_plan.image_base;
                let watch = ram
                    .watch_missing(&region_plan.ranges, move |region_offset, len| {
                        let image_offset = image_base + region_offset;
                        let mut cb = lock_unpoison(&resolver_cb);
                        (cb)(image_offset, len).map_err(|err| io_error_to_platform(&err))
                    })
                    .map_err(Error::Platform)?;
                watches.push(watch);
            }
            Ok(watches)
        })?;

        let shared = finish_shared(unbooted, String::new(), Some(watched));
        restore_into_shared(&shared, &validated.decoded, None)?;
        Ok(PreparedMachine { shared })
    }

    /// Takes the embedder's Unix stream socket for the agent channel (`/dev/hvc1`).
    ///
    /// Returns `Some` at most once when the machine was configured with an agent channel, and
    /// `None` otherwise or after it has already been taken (including from [`PreparedMachine`]).
    /// Until it is taken the machine holds the socket open and nothing reads it. Closing it ends
    /// the channel for the guest: unread guest output is lost and later output is discarded.
    pub fn take_agent_channel(&self) -> Option<UnixStream> {
        lock_unpoison(&self.shared.agent_channel_peer).take()
    }

    /// What the `index`th mapped device is supplied through, for supplying its pages ahead of
    /// the guest's first touch from any thread, alongside its resolver, as on
    /// [`PreparedMachine::mapped_memory`]. `None` for a device
    /// given as a file, which has nothing left to supply, and for an `index` the machine has
    /// no mapped device at.
    pub fn mapped_memory(&self, index: usize) -> Option<MappedMemory> {
        let device = self.shared.lazy_mapped.get(index)?.as_ref()?;
        Some(device.memory.clone())
    }

    /// Returns the kernel command line `build` wrote into guest memory. Empty on a restored
    /// machine, whose command line is whatever the saved RAM holds.
    #[inline]
    pub fn cmdline(&self) -> &str {
        &self.shared.cmdline
    }

    /// Returns relaxed vCPU exit counters observed so far.
    #[inline]
    pub fn exit_counters(&self) -> ExitCounters {
        ExitCounters {
            mmio_exits: self.shared.mmio_exits.load(Ordering::Relaxed),
            queue_notify_exits: self.shared.queue_notify_exits.load(Ordering::Relaxed),
        }
    }

    /// Returns a handle to the bounded virtio console output capture buffer.
    #[inline]
    pub fn console_output(&self) -> ConsoleOutput {
        self.shared.console_output.clone()
    }

    /// Returns a handle to the bounded 8250 serial output capture buffer.
    #[inline]
    pub fn serial_output(&self) -> ConsoleOutput {
        self.shared.serial_output.clone()
    }

    /// Waits until `needle` appears on the virtio console (`hvc0`) or `deadline` passes.
    pub fn wait_console(&self, needle: &[u8], deadline: Instant) -> bool {
        self.shared.console_output.wait_for(needle, deadline)
    }

    /// Waits until `needle` appears on the 8250 serial UART or `deadline` passes.
    pub fn wait_serial(&self, needle: &[u8], deadline: Instant) -> bool {
        self.shared.serial_output.wait_for(needle, deadline)
    }

    /// Queues bytes for delivery to the guest's virtio console (`hvc0`) without blocking and
    /// returns how many bytes were accepted into the bounded input ring.
    ///
    /// While paused, accepted bytes wait in the host-side ring and are delivered after
    /// [`Self::resume`]; they are not guest state. Once the machine has ended, returns `0`.
    pub fn write_console_input(&self, bytes: &[u8]) -> usize {
        if bytes.is_empty() || self.shared.control.lifecycle() == Lifecycle::Ended {
            return 0;
        }
        let Some(dev) = self.shared.devices.first() else {
            return 0;
        };
        let Some(handle) = &dev.console_handle else {
            return 0;
        };
        let written = handle.write_input(bytes);
        if written > 0 {
            let _ = dev.notify.signal();
        }
        written
    }

    /// Copies `out.len()` bytes starting at guest physical address `addr` out of guest RAM.
    pub fn read_guest_memory(&self, addr: GuestAddress, out: &mut [u8]) -> Result<(), Error> {
        self.shared.mem.read(addr, out)
    }

    /// Returns `true` while the machine is paused.
    #[inline]
    pub fn is_paused(&self) -> bool {
        self.shared.control.is_paused()
    }

    /// Parks every vCPU at an instruction boundary and every device thread at a request boundary,
    /// then flushes platform state to guest RAM.
    ///
    /// Pausing an already-paused machine is a no-op. Pausing a machine that has ended returns
    /// [`Error::MachineEnded`].
    pub fn pause(&mut self) -> Result<(), Error> {
        match self.shared.control.begin_pause() {
            BeginPause::AlreadyPaused => return Ok(()),
            BeginPause::Ended => return Err(Error::MachineEnded),
            BeginPause::Started => {}
        }
        for kicker in &self.shared.kickers {
            kicker.kick();
        }
        for dev in &self.shared.devices {
            let _ = dev.notify.signal();
        }
        self.shared.control.wait_all_parked()?;
        if let Err(err) = A::flush_to_guest_ram(&self.shared.machine) {
            self.shared.control.resume();
            return Err(Error::Platform(err));
        }
        Ok(())
    }

    /// Resumes every parked vCPU and device thread.
    ///
    /// Resuming a machine that is not paused is a no-op.
    pub fn resume(&mut self) {
        self.shared.control.resume();
    }

    /// Captures the ISA state blob via [`MachineArch::save`].
    ///
    /// Refused with [`Error::NotPaused`] unless the machine is currently paused.
    pub fn save_isa_state(&self) -> Result<Vec<u8>, Error> {
        if !self.shared.control.is_paused() {
            return Err(Error::NotPaused);
        }
        let mut out = Vec::new();
        A::save(&self.shared.machine, &mut out).map_err(Error::Platform)?;
        Ok(out)
    }

    /// Captures the versioned machine state blob (configuration, platform configuration, ISA
    /// state, 8250 serial registers, and virtio-mmio transport and queue state).
    ///
    /// Refused with [`Error::NotPaused`] unless the machine is currently paused. Checks that no
    /// virtio device has an in-flight chain. Host-side buffers that are not guest state (captured
    /// console/serial output and console input not yet delivered to the guest) are not saved.
    pub fn save_state(&self) -> Result<Vec<u8>, Error> {
        if !self.shared.control.is_fully_parked() {
            return Err(Error::NotPaused);
        }
        let (vm_cfg, vcpu_cfgs) = &self.shared.machine.config;
        let mut platform_config = Vec::new();
        A::encode_config(vm_cfg, vcpu_cfgs, &mut platform_config);

        let mut isa_state = Vec::new();
        A::save(&self.shared.machine, &mut isa_state).map_err(Error::Platform)?;

        let serial = lock_unpoison(&self.shared.serial).snapshot();
        let mut transports = Vec::with_capacity(self.shared.devices.len());
        for dev in &self.shared.devices {
            transports.push(lock_unpoison(&dev.transport).snapshot()?);
        }

        let snapshot_config = snapshot_config_from_built(&self.shared.built_config);
        let devices = DeviceSnapshotState { serial, transports };
        encode_snapshot(
            A::SNAPSHOT_MAGIC,
            &snapshot_config,
            &platform_config,
            &isa_state,
            &devices,
            A::machine_view(&self.shared.machine),
        )
    }

    /// Writes guest RAM to `out` region by region in ascending guest physical address order,
    /// matching the stream order consumed by [`Self::restore`].
    ///
    /// Refused with [`Error::NotPaused`] unless the machine is currently paused. Host-side buffers
    /// that are not guest state (captured output and undelivered console input) are not included.
    /// The memory of mapped devices is not RAM and is not here; see [`Self::save_mapped`].
    pub fn save_ram(&self, out: &mut dyn Write) -> Result<(), Error> {
        if !self.shared.control.is_fully_parked() {
            return Err(Error::NotPaused);
        }
        self.shared.mem.copy_all_to(out)
    }

    /// Hands `sink` what has to be kept of the `index`th mapped device's memory, as
    /// `(offset, bytes)` in ascending order and whole host pages: every page that belongs to
    /// this machine alone. Those are the pages the guest, a device or the monitor wrote, the
    /// pages a resolver supplied by a copy, and, on an x86-64 host, a page whose first touch
    /// the machine had to wait for: KVM brings such a page in writable there, so it is the
    /// machine's own even when a resolver mapped a file and the guest only read. A page that
    /// is still a file's, or was never touched, is left out, and the device's file or
    /// resolver supplies it again. So is a page of zeroes where a [`LazyMapped`] device has
    /// neither a range of its resolver's nor anything `prepare` placed: the memory reads as
    /// zeroes there without it. A page of zeroes over what `prepare` placed, by a copy or a
    /// file piece, is handed over, so a restore's `prepare` may place the same again.
    ///
    /// A restore takes mapped devices of the same lengths in [`ExtraDevices::mapped`] whose
    /// memory reads as it did here: what the device's file or resolver gave, with these pages
    /// over it. A [`Mapped::Lazy`] whose resolver serves both does that.
    ///
    /// Refused with [`Error::NotPaused`] unless the machine is currently paused, and with
    /// [`Error::Device`] for an `index` the machine has no mapped device at.
    pub fn save_mapped(&self, index: usize, sink: &mut MappedSink<'_>) -> Result<(), Error> {
        const CHUNK_BYTES: u64 = 64 * 1024;
        if !self.shared.control.is_fully_parked() {
            return Err(Error::NotPaused);
        }
        let ram = self
            .shared
            .mem
            .device_region(index)
            .ok_or(Error::Device("no mapped device at this index"))?;
        let lazy = self.shared.lazy_mapped.get(index).and_then(Option::as_ref);
        let page = dirty_page_bytes();
        let left_out = |at: u64, bytes: &[u8]| {
            lazy.is_some_and(|device| device.memory.starts_as_zeroes(at, at + page))
                && bytes.iter().all(|&byte| byte == 0)
        };
        let mut buf = vec![0u8; CHUNK_BYTES as usize];
        for (start, len) in ram.private_runs().map_err(Error::Platform)? {
            let mut done = 0u64;
            while done < len {
                let take = (len - done).min(CHUNK_BYTES);
                let Some(chunk) = buf.get_mut(..take as usize) else {
                    return Err(Error::Device("mapped device chunk out of bounds"));
                };
                ram.read(start + done, chunk).map_err(Error::Platform)?;
                // The chunk in stretches of pages that are all handed over or all left out.
                let (mut at, mut rest) = (start + done, &*chunk);
                while let Some(first) = rest.chunks(page as usize).next() {
                    let leave = left_out(at, first);
                    let pages = (at..)
                        .step_by(page as usize)
                        .zip(rest.chunks(page as usize))
                        .take_while(|&(at, bytes)| left_out(at, bytes) == leave)
                        .count();
                    let (stretch, after) = rest.split_at(rest.len().min(pages * page as usize));
                    if !leave {
                        sink(at, stretch)?;
                    }
                    (at, rest) = (at + stretch.len() as u64, after);
                }
                done += take;
            }
        }
        Ok(())
    }

    fn join_threads(&mut self) {
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }

    /// Waits until the machine ends or `deadline` passes.
    ///
    /// When the machine has ended, joins every vCPU and device thread before returning
    /// `Some(exit)`.
    pub fn wait_exit(&mut self, deadline: Instant) -> Option<MachineExit> {
        let res = self.shared.control.wait_exit_result(deadline)?;
        self.join_threads();
        Some(res)
    }

    /// Requests the machine to stop, kicks and joins every vCPU and device thread, and returns
    /// the single recorded [`MachineExit`].
    pub fn stop(&mut self) -> MachineExit {
        self.shared.request_end(MachineExit::Stopped);
        self.join_threads();
        self.shared
            .control
            .recorded_exit()
            .unwrap_or(MachineExit::Stopped)
    }
}

impl<A: private::VividArch> Drop for Machine<A> {
    fn drop(&mut self) {
        self.shared.request_end(MachineExit::Stopped);
        self.join_threads();
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::*;

    const VIRTIO_MMIO_SIZE: u64 = 0x1000;

    /// A machine view whose CPUID.80000008H:EAX gives `bits` physical and 48 linear address bits.
    #[cfg(target_arch = "x86_64")]
    fn view_with_physical_bits(bits: u32) -> Vec<u8> {
        let max_leaf = [0x8000_0000, 0, 0, 0x8000_0008, 0, 0, 0];
        let widths = [0x8000_0008, 0, 0, 0x3000 | bits, 0, 0, 0];
        [[4096, 2].as_slice(), &max_leaf, &widths]
            .concat()
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn mapped_devices_fit_up_to_the_cpuid_limit() {
        use crate::x86_64::layout::{MIN_RAM_BYTES, MMIO_WINDOW_END};
        use rvisor_kernel_platform::kvm::x86_64::X86_64;

        let view = view_with_physical_bits(39);
        let limit = X86_64::physical_address_end(&view).unwrap();
        let capacity = (1 << 39) - MMIO_WINDOW_END;
        let base = GuestAddress(MMIO_WINDOW_END);
        let device = |len| {
            Mapped::Lazy(LazyMapped {
                len,
                missing: None,
                prepare: None,
                resolve: Box::new(|_, _, _| unreachable!()),
            })
        };
        let place = |devices: &[Mapped]| place_mapped::<X86_64>(MIN_RAM_BYTES, devices, limit);
        let refused = Err(Error::Device(
            "a mapped file does not fit in the guest's address space",
        ));
        assert_eq!(place(&[device(capacity)]), Ok(vec![(base, capacity)]));
        assert_eq!(place(&[device(capacity + PMEM_ALIGN)]), refused);

        let mut devices = vec![device(capacity - PMEM_ALIGN), device(PMEM_ALIGN)];
        assert_eq!(
            place(&devices),
            Ok(vec![
                (base, capacity - PMEM_ALIGN),
                (GuestAddress((1 << 39) - PMEM_ALIGN), PMEM_ALIGN),
            ])
        );
        devices.push(device(PMEM_ALIGN));
        devices.push(device(0)); // The crossing is refused before inspecting the fourth device.
        assert_eq!(place(&devices), refused);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn high_ram_ends_at_the_cpuid_limit_after_the_mmio_hole() {
        use crate::x86_64::layout::{MMIO_WINDOW_END, MMIO_WINDOW_START, RAM_ALIGN, ram_regions};
        use rvisor_kernel_platform::kvm::x86_64::X86_64;

        let view = view_with_physical_bits(39);
        let limit = 1 << 39;
        let fits = limit - (MMIO_WINDOW_END - MMIO_WINDOW_START);
        let check =
            |bytes| physical_address_end::<X86_64>(&view, bytes, &ram_regions(bytes).unwrap());
        assert_eq!(check(fits), Ok(limit));
        assert_eq!(
            check(fits + RAM_ALIGN),
            Err(Error::RamSizeOverflow {
                bytes: fits + RAM_ALIGN
            })
        );
    }

    struct JoinOnDrop<T = ()>(Option<JoinHandle<T>>);

    #[test]
    fn a_lazy_devices_handle_places_by_phase_and_is_closed_before_its_watch_ends() {
        let page = dirty_page_bytes();
        let a_page = vec![7u8; page as usize];
        let refused = Err(PlatformError::InvalidArgument);
        let ram = Arc::new(GuestRam::reserve(10 * page).expect("reserve"));
        // Unlinked at once: the open file is all the test needs.
        static FILES: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-lazy-device-handle-{}-{}",
            std::process::id(),
            FILES.fetch_add(1, Ordering::Relaxed)
        ));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create a file");
        std::fs::remove_file(&path).expect("unlink the file");
        file.set_len(10 * page).expect("size the file");
        let piece =
            |memory: &MappedMemory, at: u64, len: u64| memory.map_piece(at, file.as_fd(), at, len);

        // Pages 2 and 3 are the resolver's. Before they are watched the handle places
        // anywhere else, any bytes, and nothing that reaches them.
        let memory = MappedMemory::new(&ram, vec![(2 * page, 4 * page)]);
        assert_eq!(memory.fill(2 * page - 1, &[1, 2]), refused);
        assert_eq!(piece(&memory, 3 * page, page), refused);
        assert_eq!(memory.fill(5, b"placed"), Ok(()));
        assert_eq!(memory.fill(8 * page - 1, &[1, 2]), Ok(()));
        // A piece, then a larger one over it that ends past it.
        assert_eq!(piece(&memory, 5 * page, page), Ok(()));
        assert_eq!(piece(&memory, 4 * page, 3 * page), Ok(()));

        let watch = match ram.watch_missing(&[(2 * page, 2 * page)], |_, _| Ok(())) {
            Ok(watch) => watch,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping Vivid lazy device handle test: no kernel-mode userfaultfd");
                return;
            }
            Err(err) => panic!("watch_missing: {err:?}"),
        };
        let device = LazyDevice {
            memory: memory.clone(),
            _watch: Some(watch),
        };
        memory.start_watching();

        // Watched, it supplies the resolver's pages and refuses the rest.
        assert_eq!(memory.fill(0, &a_page), refused);
        assert_eq!(piece(&memory, 6 * page, page), refused);
        assert_eq!(piece(&memory, 3 * page, 2 * page), refused);
        assert_eq!(memory.fill(2 * page, &a_page), Ok(()));
        let mut placed = [0u8; 6];
        ram.read(5, &mut placed).expect("read what was placed");
        assert_eq!(&placed, b"placed");
        // Pages 1 and 9 have no resolver and nothing placed: bytes were copied into page 0
        // and across where pages 7 and 8 meet, and pages 4 to 6 are file pieces.
        for at in 0..10 {
            assert_eq!(
                memory.starts_as_zeroes(at * page, (at + 1) * page),
                [1, 9].contains(&at),
                "page {at}"
            );
        }

        // The memory outlives the device here. Its handle is closed all the same, so no
        // piece is mapped over memory whose watch has ended.
        drop(device);
        assert_eq!(piece(&memory, 3 * page, page), refused);
        assert_eq!(memory.fill(3 * page, &a_page), refused);
    }

    impl<T> Drop for JoinOnDrop<T> {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                let _ = h.join();
            }
        }
    }

    struct ControlWorkersGuard {
        control: Arc<RunControl>,
        notifys: Vec<Arc<EventFd>>,
        handles: Vec<JoinHandle<()>>,
    }

    impl Drop for ControlWorkersGuard {
        fn drop(&mut self) {
            self.control.request_end(MachineExit::Stopped);
            for notify in &self.notifys {
                let _ = notify.signal();
            }
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn run_control_pause_resume_and_idempotence() {
        let control = Arc::new(RunControl::new(2));
        let notify = Arc::new(EventFd::new().expect("EventFd::new"));
        let ticks = Arc::new(AtomicU64::new(0));
        let dev_passes = Arc::new(AtomicU64::new(0));

        let c0 = Arc::clone(&control);
        let t0 = Arc::clone(&ticks);
        let h0 = thread::spawn(move || {
            loop {
                match c0.lifecycle() {
                    Lifecycle::Ended => break,
                    Lifecycle::Paused if !c0.park_until_resumed_or_ended() => break,
                    Lifecycle::Paused => continue,
                    Lifecycle::Running => {}
                }
                t0.fetch_add(1, Ordering::Relaxed);
                thread::yield_now();
            }
        });

        let c1 = Arc::clone(&control);
        let n1 = Arc::clone(&notify);
        let p1 = Arc::clone(&dev_passes);
        let h1 = thread::spawn(move || {
            loop {
                match c1.lifecycle() {
                    Lifecycle::Ended => break,
                    Lifecycle::Paused if !c1.park_until_resumed_or_ended() => break,
                    Lifecycle::Paused => continue,
                    Lifecycle::Running => {}
                }
                if n1.wait().is_err() {
                    break;
                }
                match c1.lifecycle() {
                    Lifecycle::Ended => break,
                    Lifecycle::Paused => {
                        let _ = n1.signal();
                        continue;
                    }
                    Lifecycle::Running => {}
                }
                p1.fetch_add(1, Ordering::AcqRel);
            }
        });

        let _guard = ControlWorkersGuard {
            control: Arc::clone(&control),
            notifys: vec![Arc::clone(&notify)],
            handles: vec![h0, h1],
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while ticks.load(Ordering::Relaxed) == 0 {
            assert!(Instant::now() < deadline, "worker did not advance");
            thread::sleep(Duration::from_millis(1));
        }

        // Resume while running is a no-op.
        assert!(!control.is_paused());
        control.resume();
        assert!(!control.is_paused());

        // Pause parks both threads.
        assert!(matches!(control.begin_pause(), BeginPause::Started));
        notify.signal().expect("signal device");
        assert_eq!(control.wait_all_parked(), Ok(()));
        assert!(control.is_paused());

        // Second pause while already paused is a no-op.
        assert!(matches!(control.begin_pause(), BeginPause::AlreadyPaused));

        let frozen = ticks.load(Ordering::Relaxed);
        for _ in 0..3 {
            thread::sleep(Duration::from_millis(15));
            assert_eq!(ticks.load(Ordering::Relaxed), frozen);
        }

        // Resume lets progress continue.
        control.resume();
        assert!(!control.is_paused());
        let deadline = Instant::now() + Duration::from_secs(5);
        while ticks.load(Ordering::Relaxed) <= frozen {
            assert!(
                Instant::now() < deadline,
                "worker did not advance after resume"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn run_control_notification_while_parked_is_serviced_on_resume() {
        let control = Arc::new(RunControl::new(1));
        let notify = Arc::new(EventFd::new().expect("EventFd::new"));
        let work_queued = Arc::new(AtomicBool::new(false));
        let serviced = Arc::new(AtomicU64::new(0));

        let c = Arc::clone(&control);
        let n = Arc::clone(&notify);
        let w = Arc::clone(&work_queued);
        let s = Arc::clone(&serviced);
        let h = thread::spawn(move || {
            loop {
                match c.lifecycle() {
                    Lifecycle::Ended => break,
                    Lifecycle::Paused if !c.park_until_resumed_or_ended() => break,
                    Lifecycle::Paused => continue,
                    Lifecycle::Running => {}
                }
                if n.wait().is_err() {
                    break;
                }
                match c.lifecycle() {
                    Lifecycle::Ended => break,
                    Lifecycle::Paused => {
                        let _ = n.signal();
                        continue;
                    }
                    Lifecycle::Running => {}
                }
                if w.swap(false, Ordering::AcqRel) {
                    s.fetch_add(1, Ordering::AcqRel);
                }
            }
        });

        let _guard = ControlWorkersGuard {
            control: Arc::clone(&control),
            notifys: vec![Arc::clone(&notify)],
            handles: vec![h],
        };

        // Pause the device thread.
        assert!(matches!(control.begin_pause(), BeginPause::Started));
        notify.signal().expect("wake device for pause");
        assert_eq!(control.wait_all_parked(), Ok(()));

        // Deliver a notification while the device thread is parked.
        work_queued.store(true, Ordering::Release);
        notify.signal().expect("notify while parked");

        for _ in 0..3 {
            thread::sleep(Duration::from_millis(15));
            assert_eq!(
                serviced.load(Ordering::Acquire),
                0,
                "work must not be serviced while parked"
            );
        }

        // Resume without sending any further notification: the counter kept in `EventFd`
        // wakes the device thread and services the queued work.
        control.resume();
        let deadline = Instant::now() + Duration::from_secs(5);
        while serviced.load(Ordering::Acquire) == 0 {
            assert!(
                Instant::now() < deadline,
                "notification arriving while parked was not serviced after resume"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(serviced.load(Ordering::Acquire), 1);
    }

    #[test]
    fn run_control_end_racing_with_pause_returns_machine_ended() {
        let control = Arc::new(RunControl::new(2));
        let (parked_tx, parked_rx) = std::sync::mpsc::channel();
        let (release_end_tx, release_end_rx) = std::sync::mpsc::channel();

        // Worker 0 parks normally on pause.
        let c0 = Arc::clone(&control);
        let h0 = thread::spawn(move || {
            loop {
                match c0.lifecycle() {
                    Lifecycle::Ended => break,
                    Lifecycle::Paused => {
                        let _ = parked_tx.send(());
                        if !c0.park_until_resumed_or_ended() {
                            break;
                        }
                        continue;
                    }
                    Lifecycle::Running => {}
                }
                thread::yield_now();
            }
        });

        // Worker 1 ends the machine instead of parking once triggered.
        let c1 = Arc::clone(&control);
        let h1 = thread::spawn(move || {
            if release_end_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                c1.request_end(MachineExit::Reset);
            }
        });

        let mut guard = ControlWorkersGuard {
            control: Arc::clone(&control),
            notifys: Vec::new(),
            handles: vec![h0, h1],
        };

        assert!(matches!(control.begin_pause(), BeginPause::Started));
        parked_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker 0 reached pause check");

        let c_wait = Arc::clone(&control);
        let waiter = thread::spawn(move || c_wait.wait_all_parked());
        let mut waiter_guard = JoinOnDrop(Some(waiter));

        release_end_tx.send(()).expect("trigger worker 1 end");
        let res = waiter_guard
            .0
            .take()
            .expect("waiter")
            .join()
            .expect("waiter join");
        assert_eq!(res, Err(Error::MachineEnded));
        assert!(!control.is_paused());
        assert_eq!(control.recorded_exit(), Some(MachineExit::Reset));
        assert!(matches!(control.begin_pause(), BeginPause::Ended));

        // Both workers must exit promptly.
        for h in guard.handles.drain(..) {
            h.join().expect("worker join");
        }
    }

    #[test]
    fn run_control_end_and_wait_exit_deadline_while_paused() {
        let control = Arc::new(RunControl::new(1));
        let c0 = Arc::clone(&control);
        let h0 = thread::spawn(move || {
            loop {
                match c0.lifecycle() {
                    Lifecycle::Ended => break,
                    Lifecycle::Paused if !c0.park_until_resumed_or_ended() => break,
                    Lifecycle::Paused => continue,
                    Lifecycle::Running => {}
                }
                thread::yield_now();
            }
        });

        let mut guard = ControlWorkersGuard {
            control: Arc::clone(&control),
            notifys: Vec::new(),
            handles: vec![h0],
        };

        assert!(matches!(control.begin_pause(), BeginPause::Started));
        assert_eq!(control.wait_all_parked(), Ok(()));
        assert!(control.is_paused());

        // `wait_exit_result` respects its deadline while paused and keeps the machine paused.
        let t0 = Instant::now();
        assert_eq!(
            control.wait_exit_result(t0 + Duration::from_millis(30)),
            None
        );
        assert!(t0.elapsed() >= Duration::from_millis(20));
        assert!(control.is_paused());

        // Ending while paused wakes the parked worker so it exits cleanly.
        assert!(control.request_end(MachineExit::Stopped));
        assert!(!control.is_paused());
        assert_eq!(
            control.wait_exit_result(Instant::now() + Duration::from_secs(5)),
            Some(MachineExit::Stopped)
        );
        for h in guard.handles.drain(..) {
            h.join().expect("worker exited after stop while paused");
        }
    }

    #[test]
    fn boxed_block_backend_works_in_block_device() {
        struct DummyBackend;
        impl BlockBackend for DummyBackend {
            fn len(&self) -> u64 {
                4096
            }
            fn read_at(&self, _offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
                buf.fill(0x5a);
                Ok(())
            }
            fn write_at(&self, _offset: u64, _buf: &[u8]) -> std::io::Result<()> {
                Ok(())
            }
            fn flush(&self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let boxed: Box<dyn BlockBackend> = Box::new(DummyBackend);
        let blk = Block::new(boxed, true, 16).expect("Block::new with Box<dyn BlockBackend>");
        assert_ne!(blk.features() & VIRTIO_BLK_F_RO, 0);
    }

    struct ConsoleLoopFixture {
        mem: Arc<GuestMemory>,
        dev: Arc<MmioDeviceSlot>,
        handle: ConsoleHandle,
        output: ConsoleOutput,
        control: Arc<RunControl>,
    }

    const TEST_RAM_BASE: u64 = 0x1000_0000;
    const TEST_RX_DESC: u64 = TEST_RAM_BASE + 0x1000;
    const TEST_RX_AVAIL: u64 = TEST_RAM_BASE + 0x2000;
    const TEST_RX_USED: u64 = TEST_RAM_BASE + 0x3000;
    const TEST_TX_DESC: u64 = TEST_RAM_BASE + 0x4000;
    const TEST_TX_AVAIL: u64 = TEST_RAM_BASE + 0x5000;
    const TEST_TX_USED: u64 = TEST_RAM_BASE + 0x6000;
    const TEST_BUF_BASE: u64 = TEST_RAM_BASE + 0x1_0000;

    fn make_console_loop_fixture(
        ram_bytes: usize,
        q_size: u16,
        ring_cap: usize,
        capture_cap: usize,
    ) -> ConsoleLoopFixture {
        make_console_loop_fixture_with_caps(ram_bytes, q_size, ring_cap, 64, capture_cap)
    }

    fn make_console_loop_fixture_with_caps(
        ram_bytes: usize,
        q_size: u16,
        ring_cap: usize,
        in_ring_cap: usize,
        capture_cap: usize,
    ) -> ConsoleLoopFixture {
        use crate::mmio::{
            REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
            REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH,
            REG_QUEUE_DRIVER_LOW, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS,
            STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
        };

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(ram_bytes).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        host.release_region(region.id).expect("release_region");
        let mem = Arc::new(
            GuestMemory::new([(GuestAddress(TEST_RAM_BASE), Arc::new(ram))]).expect("GuestMemory"),
        );

        let (console, handle) = Console::new(ring_cap, in_ring_cap, q_size).expect("Console::new");
        let mut transport = MmioTransport::new(Box::new(console)).expect("MmioTransport::new");
        let irq = IrqFdInterrupt {
            fd: EventFd::new().expect("irq EventFd"),
        };
        let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
            t.write(off, &v.to_le_bytes(), &mem, &irq);
        };
        write_u32(&mut transport, REG_STATUS, STATUS_ACKNOWLEDGE);
        write_u32(
            &mut transport,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        );
        write_u32(&mut transport, REG_DRIVER_FEATURES_SEL, 1);
        write_u32(&mut transport, REG_DRIVER_FEATURES, 1);
        write_u32(
            &mut transport,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        for (q_idx, desc, avail, used) in [
            (0u32, TEST_RX_DESC, TEST_RX_AVAIL, TEST_RX_USED),
            (1u32, TEST_TX_DESC, TEST_TX_AVAIL, TEST_TX_USED),
        ] {
            write_u32(&mut transport, REG_QUEUE_SEL, q_idx);
            write_u32(&mut transport, REG_QUEUE_NUM, u32::from(q_size));
            write_u32(&mut transport, REG_QUEUE_DESC_LOW, desc as u32);
            write_u32(&mut transport, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
            write_u32(&mut transport, REG_QUEUE_DRIVER_LOW, avail as u32);
            write_u32(&mut transport, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
            write_u32(&mut transport, REG_QUEUE_DEVICE_LOW, used as u32);
            write_u32(&mut transport, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
            write_u32(&mut transport, REG_QUEUE_READY, 1);
        }
        write_u32(
            &mut transport,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
        assert!(transport.is_active());

        let dev = Arc::new(MmioDeviceSlot {
            base: 0,
            end: VIRTIO_MMIO_SIZE,
            transport: Mutex::new(transport),
            irq,
            notify: EventFd::new().expect("notify EventFd"),
            console_handle: Some(handle.clone()),
            agent_socket: None,
            net_rx_wake: None,
        });
        ConsoleLoopFixture {
            mem,
            dev,
            handle,
            output: ConsoleOutput::new(capture_cap),
            control: Arc::new(RunControl::new(1)),
        }
    }

    fn write_tx_desc(mem: &GuestMemory, idx: u16, addr: u64, len: u32) {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        mem.write(GuestAddress(TEST_TX_DESC + u64::from(idx) * 16), &raw)
            .expect("write tx desc");
    }

    struct DeviceLoopGuard {
        control: Arc<RunControl>,
        dev: Arc<MmioDeviceSlot>,
        handle: Option<JoinHandle<()>>,
    }

    impl Drop for DeviceLoopGuard {
        fn drop(&mut self) {
            self.control.request_end(MachineExit::Stopped);
            let _ = self.dev.notify.signal();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn console_pause_parks_at_request_boundary_past_drain_budget() {
        use crate::console::TX_QUEUE;

        const Q_SIZE: u16 = 256;
        const RING_CAP: usize = 16;
        const CHAIN_LEN: usize = 2400;
        const TOTAL_CHAINS: usize = 256;
        const TOTAL_BYTES: usize = TOTAL_CHAINS * CHAIN_LEN;
        const PREFIX: &[u8; 16] = b"VIVID-CON-PAUSE!";

        let f = make_console_loop_fixture(1024 * 1024, Q_SIZE, RING_CAP, TOTAL_BYTES);
        let mut expected = vec![0u8; TOTAL_BYTES];
        expected[..PREFIX.len()].copy_from_slice(PREFIX);
        for (i, b) in expected[PREFIX.len()..].iter_mut().enumerate() {
            *b = ((i % 127) as u8) | 0x80;
        }
        f.mem
            .write(GuestAddress(TEST_BUF_BASE), &expected)
            .expect("write tx payload");
        for i in 0..TOTAL_CHAINS {
            let addr = TEST_BUF_BASE + (i * CHAIN_LEN) as u64;
            write_tx_desc(&f.mem, i as u16, addr, CHAIN_LEN as u32);
            f.mem
                .store_u16(
                    GuestAddress(TEST_TX_AVAIL + 4 + (i as u64) * 2),
                    i as u16,
                    Ordering::Relaxed,
                )
                .expect("avail ring");
        }
        f.mem
            .store_u16(
                GuestAddress(TEST_TX_AVAIL + 2),
                TOTAL_CHAINS as u16,
                Ordering::Release,
            )
            .expect("avail idx");

        let dev_t = Arc::clone(&f.dev);
        let ctrl_t = Arc::clone(&f.control);
        let mem_t = Arc::clone(&f.mem);
        let out_t = f.output.clone();
        let worker = thread::spawn(move || {
            run_device_loop(&dev_t, &ctrl_t, &mem_t, &out_t);
        });
        let _guard = DeviceLoopGuard {
            control: Arc::clone(&f.control),
            dev: Arc::clone(&f.dev),
            handle: Some(worker),
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        f.dev.notify.signal().expect("initial tx notify");
        assert!(
            f.output.wait_for(PREFIX, deadline),
            "console did not emit initial bytes before deadline"
        );

        assert!(matches!(f.control.begin_pause(), BeginPause::Started));
        f.dev.notify.signal().expect("wake device for pause");
        assert_eq!(f.control.wait_all_parked(), Ok(()));

        let used_at_pause = f
            .mem
            .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
            .expect("used at pause");
        // A late pause finds every chain done: weaker, never wrong. The budget path has its
        // own count-based test below.
        assert!(used_at_pause >= 1, "pause before the first chain completed");
        let in_flight = lock_unpoison(&f.dev.transport).queues()[TX_QUEUE].in_flight();
        assert_eq!(
            in_flight, 0,
            "console parked with in-flight TX chain (used={used_at_pause})"
        );
        assert_eq!(
            f.handle.output_len(),
            0,
            "console output ring still had unread bytes when parked"
        );
        let expected_bytes_at_pause = usize::from(used_at_pause) * CHAIN_LEN;
        assert_eq!(
            f.output.total_written(),
            expected_bytes_at_pause as u64,
            "captured byte count did not match completed chains at pause"
        );
        assert_eq!(
            f.output.snapshot().as_slice(),
            &expected[..expected_bytes_at_pause],
            "captured bytes at pause did not match completed chains in order"
        );

        for sample in 0..3 {
            thread::sleep(Duration::from_millis(15));
            assert_eq!(
                f.mem
                    .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                    .expect("used sample"),
                used_at_pause,
                "used.idx moved while paused (sample {sample})"
            );
            assert_eq!(
                f.output.total_written(),
                expected_bytes_at_pause as u64,
                "captured output moved while paused (sample {sample})"
            );
            assert_eq!(
                f.handle.output_len(),
                0,
                "output ring changed while paused (sample {sample})"
            );
        }

        // Resume with no further guest notification: the remaining chains must complete in order.
        f.control.resume();
        let resume_deadline = Instant::now() + Duration::from_secs(5);
        while f
            .mem
            .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
            .expect("used resume")
            < TOTAL_CHAINS as u16
            || f.output.total_written() < TOTAL_BYTES as u64
        {
            assert!(
                Instant::now() < resume_deadline,
                "remaining TX chains did not finish after resume"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            lock_unpoison(&f.dev.transport).queues()[TX_QUEUE].in_flight(),
            0
        );
        assert_eq!(f.handle.output_len(), 0);
        assert_eq!(f.output.snapshot(), expected);
    }

    #[test]
    fn console_pause_bound_stops_after_at_most_one_pending_chain() {
        use crate::console::TX_QUEUE;

        struct PublisherGuard {
            stop: Arc<AtomicBool>,
            handle: Option<JoinHandle<()>>,
        }

        impl Drop for PublisherGuard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }

        const Q_SIZE: u16 = 128;
        const RING_CAP: usize = 64;
        // Not a multiple of `RING_CAP`: the ring has room when the pending chain ends, so a pop
        // of the next chain would show.
        const CHAIN_LEN: usize = 500;

        let spawn_publisher = |mem: Arc<GuestMemory>, dev: Option<Arc<MmioDeviceSlot>>| {
            let payload = vec![0x5au8; CHAIN_LEN];
            for i in 0..Q_SIZE {
                let addr = TEST_BUF_BASE + u64::from(i) * (CHAIN_LEN as u64);
                mem.write(GuestAddress(addr), &payload)
                    .expect("write chain");
                write_tx_desc(&mem, i, addr, CHAIN_LEN as u32);
            }
            let stop = Arc::new(AtomicBool::new(false));
            let stop_t = Arc::clone(&stop);
            let h = thread::spawn(move || {
                let mut next_avail: u16 = 0;
                while !stop_t.load(Ordering::Acquire) {
                    let used = mem
                        .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                        .expect("pub used");
                    if next_avail.wrapping_sub(used) < Q_SIZE {
                        let slot = next_avail & (Q_SIZE - 1);
                        mem.store_u16(
                            GuestAddress(TEST_TX_AVAIL + 4 + u64::from(slot) * 2),
                            slot,
                            Ordering::Relaxed,
                        )
                        .expect("pub avail ring");
                        next_avail = next_avail.wrapping_add(1);
                        mem.store_u16(
                            GuestAddress(TEST_TX_AVAIL + 2),
                            next_avail,
                            Ordering::Release,
                        )
                        .expect("pub avail idx");
                        if let Some(d) = &dev {
                            let _ = d.notify.signal();
                        }
                    } else {
                        thread::yield_now();
                    }
                }
            });
            PublisherGuard {
                stop,
                handle: Some(h),
            }
        };

        // 1. Pause requested with one pending TX chain: drain finishes only that 1 chain even
        // while a guest thread continuously refills the transmit queue.
        {
            let f = make_console_loop_fixture(256 * 1024, Q_SIZE, RING_CAP, 64 * 1024);
            let _pub_guard = spawn_publisher(Arc::clone(&f.mem), None);
            let deadline = Instant::now() + Duration::from_secs(5);
            while f
                .mem
                .load_u16(GuestAddress(TEST_TX_AVAIL + 2), Ordering::Acquire)
                .expect("avail fill")
                < Q_SIZE
            {
                assert!(Instant::now() < deadline, "publisher did not fill ring");
                thread::yield_now();
            }

            let mut transport = lock_unpoison(&f.dev.transport);
            let _ = transport.notify_queue(TX_QUEUE, &f.mem, &f.dev.irq);
            assert_eq!(transport.queues()[TX_QUEUE].in_flight(), 1);
            assert_eq!(
                f.mem
                    .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                    .expect("used before"),
                0
            );

            assert!(matches!(f.control.begin_pause(), BeginPause::Started));
            assert!(drain_console(
                &mut transport,
                &f.handle,
                &f.output,
                &f.mem,
                &f.dev.irq,
                &f.control,
            ));

            assert_eq!(
                f.mem
                    .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                    .expect("used after pause drain"),
                1,
                "pause drain popped more than the single pending chain"
            );
            assert_eq!(transport.queues()[TX_QUEUE].in_flight(), 0);
            assert_eq!(f.handle.output_len(), 0);
            assert_eq!(f.output.total_written(), CHAIN_LEN as u64);
            assert!(
                f.mem
                    .load_u16(GuestAddress(TEST_TX_AVAIL + 2), Ordering::Acquire)
                    .expect("avail after")
                    > 1
            );
        }

        // 2. Pass budget spent without pause: finishes the budget plus at most the 1 pending
        // chain despite continuous guest publishing.
        {
            let f = make_console_loop_fixture(256 * 1024, Q_SIZE, RING_CAP, 64 * 1024);
            let _pub_guard = spawn_publisher(Arc::clone(&f.mem), None);
            let deadline = Instant::now() + Duration::from_secs(5);
            while f
                .mem
                .load_u16(GuestAddress(TEST_TX_AVAIL + 2), Ordering::Acquire)
                .expect("avail fill 2")
                < Q_SIZE
            {
                assert!(Instant::now() < deadline, "publisher did not fill ring");
                thread::yield_now();
            }

            let mut transport = lock_unpoison(&f.dev.transport);
            let _ = transport.notify_queue(TX_QUEUE, &f.mem, &f.dev.irq);
            assert!(drain_console(
                &mut transport,
                &f.handle,
                &f.output,
                &f.mem,
                &f.dev.irq,
                &f.control,
            ));

            let budget_chains = (CONSOLE_DRAIN_MAX_PASSES * RING_CAP / CHAIN_LEN) as u16;
            let expected_used = budget_chains + 1;
            let used = f
                .mem
                .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                .expect("used budget");
            assert_eq!(
                used, expected_used,
                "budget drain completed {used} chains, expected {budget_chains} + 1 pending"
            );
            assert_eq!(transport.queues()[TX_QUEUE].in_flight(), 0);
            assert_eq!(f.handle.output_len(), 0);
            assert_eq!(
                f.output.total_written(),
                u64::from(expected_used) * CHAIN_LEN as u64
            );
            assert_ne!(
                f.mem
                    .load_u16(GuestAddress(TEST_TX_AVAIL + 2), Ordering::Acquire)
                    .expect("avail after budget"),
                used
            );
        }

        // 3. Live device loop pauses cleanly at a request boundary under continuous guest
        // publishing and notifications, and nothing moves while parked.
        {
            let f = make_console_loop_fixture(256 * 1024, Q_SIZE, RING_CAP, 64 * 1024);
            let dev_t = Arc::clone(&f.dev);
            let ctrl_t = Arc::clone(&f.control);
            let mem_t = Arc::clone(&f.mem);
            let out_t = f.output.clone();
            let worker = thread::spawn(move || {
                run_device_loop(&dev_t, &ctrl_t, &mem_t, &out_t);
            });
            let _dev_guard = DeviceLoopGuard {
                control: Arc::clone(&f.control),
                dev: Arc::clone(&f.dev),
                handle: Some(worker),
            };
            let _pub_guard = spawn_publisher(Arc::clone(&f.mem), Some(Arc::clone(&f.dev)));

            let deadline = Instant::now() + Duration::from_secs(5);
            while f.output.total_written() == 0 {
                assert!(Instant::now() < deadline, "device did not start draining");
                thread::sleep(Duration::from_millis(1));
            }

            assert!(matches!(f.control.begin_pause(), BeginPause::Started));
            f.dev.notify.signal().expect("wake device for pause");
            assert_eq!(f.control.wait_all_parked(), Ok(()));

            let used_at_pause = f
                .mem
                .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                .expect("used live pause");
            let total_at_pause = f.output.total_written();
            assert_eq!(
                lock_unpoison(&f.dev.transport).queues()[TX_QUEUE].in_flight(),
                0
            );
            assert_eq!(f.handle.output_len(), 0);
            assert_eq!(total_at_pause % (CHAIN_LEN as u64), 0);

            for sample in 0..3 {
                thread::sleep(Duration::from_millis(15));
                assert_eq!(
                    f.mem
                        .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                        .expect("used live sample"),
                    used_at_pause,
                    "used.idx moved while paused (sample {sample})"
                );
                assert_eq!(
                    f.output.total_written(),
                    total_at_pause,
                    "captured output moved while paused (sample {sample})"
                );
            }
        }
    }

    #[test]
    fn device_loop_preserves_coalesced_guest_notification_across_pause() {
        const Q_SIZE: u16 = 8;
        const WARMUP: &[u8] = b"warmup";
        const COALESCED: &[u8] = b"coalesced-tx";

        let f = make_console_loop_fixture(128 * 1024, Q_SIZE, 64, 4096);
        f.mem
            .write(GuestAddress(TEST_BUF_BASE), WARMUP)
            .expect("write warmup");
        write_tx_desc(&f.mem, 0, TEST_BUF_BASE, WARMUP.len() as u32);
        f.mem
            .store_u16(GuestAddress(TEST_TX_AVAIL + 4), 0, Ordering::Relaxed)
            .expect("avail 0");
        f.mem
            .store_u16(GuestAddress(TEST_TX_AVAIL + 2), 1, Ordering::Release)
            .expect("avail idx 1");

        let dev_t = Arc::clone(&f.dev);
        let ctrl_t = Arc::clone(&f.control);
        let mem_t = Arc::clone(&f.mem);
        let out_t = f.output.clone();
        let worker = thread::spawn(move || {
            run_device_loop(&dev_t, &ctrl_t, &mem_t, &out_t);
        });
        let _guard = DeviceLoopGuard {
            control: Arc::clone(&f.control),
            dev: Arc::clone(&f.dev),
            handle: Some(worker),
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        f.dev.notify.signal().expect("warmup notify");
        assert!(f.output.wait_for(WARMUP, deadline));
        while f
            .mem
            .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
            .expect("used warmup")
            < 1
        {
            assert!(Instant::now() < deadline, "warmup chain did not complete");
            thread::sleep(Duration::from_millis(1));
        }

        // Catch the device thread while it is blocked inside `dev.notify.wait()`.
        let mut caught_in_wait = false;
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
            assert!(matches!(f.control.begin_pause(), BeginPause::Started));
            thread::sleep(Duration::from_millis(10));
            if !f.control.all_parked() {
                caught_in_wait = true;
                break;
            }
            f.control.resume();
        }
        assert!(
            caught_in_wait,
            "device thread did not settle inside notify.wait()"
        );

        // Publish a guest TX chain and deliver one wake-up so the guest notification and the
        // pause wake-up coalesce into a single `wait()` return that zeroes the eventfd counter.
        let addr1 = TEST_BUF_BASE + 0x100;
        f.mem
            .write(GuestAddress(addr1), COALESCED)
            .expect("write coalesced");
        write_tx_desc(&f.mem, 1, addr1, COALESCED.len() as u32);
        f.mem
            .store_u16(GuestAddress(TEST_TX_AVAIL + 6), 1, Ordering::Relaxed)
            .expect("avail 1");
        f.mem
            .store_u16(GuestAddress(TEST_TX_AVAIL + 2), 2, Ordering::Release)
            .expect("avail idx 2");
        f.dev.notify.signal().expect("coalesced wake");

        assert_eq!(f.control.wait_all_parked(), Ok(()));

        for sample in 0..3 {
            thread::sleep(Duration::from_millis(15));
            assert_eq!(
                f.mem
                    .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                    .expect("used parked"),
                1,
                "coalesced chain serviced while parked (sample {sample})"
            );
        }

        // Resume with no further guest notification: the put-back signal must wake the device.
        f.control.resume();
        let resume_deadline = Instant::now() + Duration::from_secs(2);
        assert!(
            f.output.wait_for(COALESCED, resume_deadline),
            "coalesced guest notification was lost across pause/resume"
        );
        assert_eq!(
            f.mem
                .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                .expect("used after resume"),
            2
        );
    }

    #[test]
    fn device_loop_delivers_console_input_on_every_path() {
        use crate::queue::VIRTQ_DESC_F_WRITE;

        const Q_SIZE: u16 = 32;
        const IN_CAP: usize = 16;
        const RX_BUF_BASE: u64 = TEST_BUF_BASE;
        const TX_BUF_BASE: u64 = TEST_BUF_BASE + 0x4000;

        let f = make_console_loop_fixture_with_caps(256 * 1024, Q_SIZE, 16, IN_CAP, 64 * 1024);
        let write_rx_desc = |idx: u16, addr: u64, len: u32| {
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&len.to_le_bytes());
            raw[12..14].copy_from_slice(&VIRTQ_DESC_F_WRITE.to_le_bytes());
            f.mem
                .write(GuestAddress(TEST_RX_DESC + u64::from(idx) * 16), &raw)
                .expect("write rx desc");
        };
        let mut next_rx_avail: u16 = 0;
        let mut post_rx = |idx: u16, len: u32| -> u64 {
            let addr = RX_BUF_BASE + u64::from(idx) * 64;
            f.mem
                .write(GuestAddress(addr), &vec![0xa5u8; len as usize])
                .expect("sentinel rx buf");
            write_rx_desc(idx, addr, len);
            let slot = next_rx_avail & (Q_SIZE - 1);
            f.mem
                .store_u16(
                    GuestAddress(TEST_RX_AVAIL + 4 + u64::from(slot) * 2),
                    idx,
                    Ordering::Relaxed,
                )
                .expect("rx avail ring");
            next_rx_avail = next_rx_avail.wrapping_add(1);
            f.mem
                .store_u16(
                    GuestAddress(TEST_RX_AVAIL + 2),
                    next_rx_avail,
                    Ordering::Release,
                )
                .expect("rx avail idx");
            addr
        };
        let mut last_rx_used: u16 = 0;
        let mut wait_rx_bytes = |expected: &[u8], deadline: Instant| {
            let mut got = Vec::new();
            while got.len() < expected.len() {
                let used_idx = f
                    .mem
                    .load_u16(GuestAddress(TEST_RX_USED + 2), Ordering::Acquire)
                    .expect("rx used idx");
                while last_rx_used != used_idx {
                    let slot = u64::from(last_rx_used & (Q_SIZE - 1));
                    let elem = TEST_RX_USED + 4 + slot * 8;
                    let head = f
                        .mem
                        .load_u32(GuestAddress(elem), Ordering::Relaxed)
                        .expect("rx used id");
                    let len = f
                        .mem
                        .load_u32(GuestAddress(elem + 4), Ordering::Relaxed)
                        .expect("rx used len") as usize;
                    let mut chunk = vec![0u8; len];
                    f.mem
                        .read(GuestAddress(RX_BUF_BASE + u64::from(head) * 64), &mut chunk)
                        .expect("read rx payload");
                    got.extend_from_slice(&chunk);
                    last_rx_used = last_rx_used.wrapping_add(1);
                }
                if got.len() < expected.len() {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for RX bytes: got {:?}, expected {:?}",
                        String::from_utf8_lossy(&got),
                        String::from_utf8_lossy(expected)
                    );
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert_eq!(got.as_slice(), expected);
        };

        let dev_t = Arc::clone(&f.dev);
        let ctrl_t = Arc::clone(&f.control);
        let mem_t = Arc::clone(&f.mem);
        let out_t = f.output.clone();
        let worker = thread::spawn(move || {
            run_device_loop(&dev_t, &ctrl_t, &mem_t, &out_t);
        });
        let _guard = DeviceLoopGuard {
            control: Arc::clone(&f.control),
            dev: Arc::clone(&f.dev),
            handle: Some(worker),
        };
        let deadline = Instant::now() + Duration::from_secs(5);

        // Path 1: guest already has an RX buffer posted; host writes and signals notify.
        post_rx(0, 64);
        assert_eq!(f.handle.write_input(b"already-posted"), 14);
        f.dev.notify.signal().expect("signal path 1");
        wait_rx_bytes(b"already-posted", deadline);

        // Path 2: host writes (filling the bounded ring) before guest posts RX buffers.
        assert_eq!(f.handle.write_input(b"0123456789abcdefOVERFLOW"), IN_CAP);
        assert_eq!(f.handle.write_input(b"z"), 0);
        f.dev.notify.signal().expect("signal path 2 before rx");
        post_rx(1, 8);
        post_rx(2, 64);
        f.dev.notify.signal().expect("guest rx queue notify");
        wait_rx_bytes(b"0123456789abcdef", deadline);

        // Path 3: input arrives while device thread is busy in a TX pass.
        let tx_payload = vec![b'T'; 512];
        for i in 0..16u16 {
            let addr = TX_BUF_BASE + u64::from(i) * 512;
            f.mem.write(GuestAddress(addr), &tx_payload).expect("tx");
            write_tx_desc(&f.mem, i, addr, 512);
            f.mem
                .store_u16(
                    GuestAddress(TEST_TX_AVAIL + 4 + u64::from(i) * 2),
                    i,
                    Ordering::Relaxed,
                )
                .expect("tx avail ring");
        }
        f.mem
            .store_u16(GuestAddress(TEST_TX_AVAIL + 2), 16, Ordering::Release)
            .expect("tx avail idx");
        post_rx(3, 64);
        f.dev.notify.signal().expect("start tx pass");
        while f.output.total_written() == 0 {
            assert!(Instant::now() < deadline, "tx pass did not start");
            thread::yield_now();
        }
        assert_eq!(f.handle.write_input(b"mid-pass"), 8);
        f.dev.notify.signal().expect("signal mid-pass");
        wait_rx_bytes(b"mid-pass", deadline);

        // Path 4: machine is paused when host writes; nothing arrives until resume.
        let rx_paused_addr = post_rx(4, 64);
        assert!(matches!(f.control.begin_pause(), BeginPause::Started));
        f.dev.notify.signal().expect("wake for pause");
        assert_eq!(f.control.wait_all_parked(), Ok(()));

        let used_at_pause = f
            .mem
            .load_u16(GuestAddress(TEST_RX_USED + 2), Ordering::Acquire)
            .expect("used at pause");
        assert_eq!(f.handle.write_input(b"while-paused"), 12);
        f.dev.notify.signal().expect("signal while paused");

        for sample in 0..3 {
            thread::sleep(Duration::from_millis(15));
            assert_eq!(
                f.mem
                    .load_u16(GuestAddress(TEST_RX_USED + 2), Ordering::Acquire)
                    .expect("used parked sample"),
                used_at_pause,
                "RX delivered while paused (sample {sample})"
            );
            let mut probe = [0u8; 12];
            f.mem
                .read(GuestAddress(rx_paused_addr), &mut probe)
                .expect("read paused sentinel");
            assert_eq!(
                probe, [0xa5u8; 12],
                "RX guest buffer modified while paused (sample {sample})"
            );
        }

        // Resume with no further notify signal: queued bytes arrive immediately.
        f.control.resume();
        wait_rx_bytes(b"while-paused", Instant::now() + Duration::from_secs(5));
        assert_eq!(f.handle.input_len(), 0);
    }
}
