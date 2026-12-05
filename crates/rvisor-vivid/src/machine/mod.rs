//! ISA-neutral Vivid machine construction and vCPU execution loop.

mod build;
mod lifecycle;
mod loops;
mod mapped;
mod restore;
mod rollback;
#[cfg(test)]
mod tests;

use core::sync::atomic::Ordering;
use std::io::{self, Read, Seek, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::{VmExit, dirty_page_bytes};

pub use crate::agent_channel::AgentChannelConfig;
use crate::block::{Block, BlockBackend};
use crate::error::Error;
use crate::mem::{GuestAddress, is_all_zero};
use crate::net::{Net, NetBackend};
use crate::output::{ConsoleOutput, lock_unpoison};
use crate::ram_image::{RamImage, RamPiece, WatchedImage, plan_missing_ranges, plan_ram_pieces};
use crate::snapshot::{DeviceSnapshotState, decode_snapshot, encode_snapshot};

pub(crate) use build::{BootParams, ExitAction, SharedState, UnbootedMachine, VividArch};
pub use mapped::{LazyMapped, Mapped, MappedMemory, MappedPrepare, MappedResolver, MappedSink};

use build::{build_unbooted, finish_shared};
use lifecycle::{BeginPause, Lifecycle};
use loops::{device_loop, vcpu_loop};
use restore::{
    io_error_to_platform, restore_into_shared, touched_pages_for_regions, validate_restore_inputs,
};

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
    /// Optional curated CPU generation tag (for example `intel-sapphire-rapids`, `amd-zen4`).
    /// `None` selects sanitized native host CPUID.
    pub cpu_tag: Option<String>,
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
    /// A value of `0` selects [`crate::output::DEFAULT_OUTPUT_CAPACITY`] (256 KiB).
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

/// A validated, loaded Vivid machine whose vCPUs have not yet been started.
pub struct PreparedMachine<A: build::private::VividArch> {
    shared: Arc<SharedState<A>>,
}

impl<A: build::private::VividArch> PreparedMachine<A> {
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
pub struct Machine<A: build::private::VividArch> {
    shared: Arc<SharedState<A>>,
    threads: Vec<JoinHandle<()>>,
}

impl<A: build::private::VividArch> Machine<A> {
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
        Ok(touched_pages_for_regions(
            &regions,
            &accesses,
            dirty_page_bytes(),
        ))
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

    /// Returns `true` once the machine has transitioned to the ended state.
    #[inline]
    pub fn has_ended(&self) -> bool {
        self.shared.control.lifecycle() == Lifecycle::Ended
    }

    /// Rolls this running machine back in place to the snapshot described by `state` and
    /// `pieces` without tearing down the KVM VM, vCPUs, or worker threads.
    ///
    /// Runs `apply_disk` after all pre-validations pass while all vCPUs and device threads are
    /// parked, discards dirty guest RAM, resets vCPU/IRQCHIP/device state, replaces the
    /// agent-channel socket pair (returning the fresh host-side `UnixStream` when configured),
    /// and resumes execution.
    ///
    /// Validation errors (including [`Error::Platform`]`(`[`PlatformError::Unsupported`]`)` when
    /// the host architecture or active `userfaultfd` watches do not support in-place reset)
    /// leave the running machine untouched (`!self.has_ended()`). Post-mutation errors fail
    /// closed by ending the machine (`self.has_ended()`).
    pub fn rollback_mapped<F>(
        &mut self,
        state: &[u8],
        pieces: &[RamPiece<'_>],
        apply_disk: F,
    ) -> Result<Option<UnixStream>, Error>
    where
        F: FnOnce() -> Result<(), Error>,
    {
        rollback::rollback_mapped_in_place(self, state, pieces, apply_disk)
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

    /// Captures the ISA state blob via [`rvisor_kernel_platform::MachineArch::save`].
    ///
    /// Refused with [`Error::NotPaused`] unless the machine is currently paused.
    pub fn save_isa_state(&self) -> Result<Vec<u8>, Error> {
        if !self.shared.control.is_fully_parked() {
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

        let devices = DeviceSnapshotState { serial, transports };
        encode_snapshot(
            A::SNAPSHOT_MAGIC,
            &self.shared.built_config,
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
                && is_all_zero(bytes)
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

impl<A: build::private::VividArch> Drop for Machine<A> {
    fn drop(&mut self) {
        self.shared.request_end(MachineExit::Stopped);
        self.join_threads();
    }
}
