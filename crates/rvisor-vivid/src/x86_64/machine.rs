//! x86-64 Vivid machine construction and vCPU execution loop.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::VecDeque;
use std::io::{Read, Seek};
use std::os::fd::AsFd;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::x86_64::{
    X86_64, X86_64BootState, X86_64LongMode, X86_64VcpuConfig, X86_64VmConfig,
};
use rvisor_kernel_platform::{
    BackingRegistry, EventFd, GuestRam, Kicker, Kvm, LinuxHost, Machine, MachineArch, SystemEvent,
    VmExit,
};

use crate::block::{Block, FileBlockBackend, VIRTIO_BLK_F_RO};
use crate::console::{Console, ConsoleHandle};
use crate::device::{Interrupt, VirtioDevice};
use crate::error::Error;
use crate::loader::{EM_X86_64, load_elf_kernel};
use crate::mem::GuestMemory;
use crate::mmio::{MmioTransport, REG_QUEUE_NOTIFY};
use crate::x86_64::boot::{BootConfig, MAX_VCPUS, virtio_mmio_cmdline, write_boot_data};
use crate::x86_64::layout::{KERNEL_MIN_ADDR, VIRTIO_MMIO_SIZE, ram_regions, virtio_mmio_addr};

/// Default per-console captured output buffer capacity (256 KiB).
pub const DEFAULT_OUTPUT_CAPACITY: usize = 256 * 1024;

const SERIAL_PORT_BASE: u16 = 0x3f8;
const SERIAL_PORT_END: u16 = 0x400;
const KBD_CMD_PORT: u16 = 0x64;
const KBD_CMD_RESET: u8 = 0xfe;

// Bounded per-exit drain iterations for the virtio console output ring.
const CONSOLE_DRAIN_CHUNK: usize = 4096;
const CONSOLE_DRAIN_MAX_PASSES: usize = 512;

fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct OutputState {
    buf: VecDeque<u8>,
    cap: usize,
    total_written: u64,
    closed: bool,
}

impl OutputState {
    fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            cap,
            total_written: 0,
            closed: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total_written = self.total_written.saturating_add(bytes.len() as u64);
        if bytes.len() >= self.cap {
            self.buf.clear();
            let start = bytes.len() - self.cap;
            if let Some(tail) = bytes.get(start..) {
                self.buf.extend(tail);
            }
            return;
        }
        let overflow = self
            .buf
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(self.cap);
        if overflow > 0 {
            self.buf.drain(..overflow);
        }
        self.buf.extend(bytes);
    }

    fn contains(&mut self, needle: &[u8]) -> bool {
        if needle.is_empty() {
            return true;
        }
        let slice = self.buf.make_contiguous();
        slice.windows(needle.len()).any(|w| w == needle)
    }
}

/// Bounded, thread-safe capture buffer for bytes written by a guest console.
#[derive(Clone)]
pub struct ConsoleOutput {
    inner: Arc<(Mutex<OutputState>, Condvar)>,
}

impl ConsoleOutput {
    fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new((Mutex::new(OutputState::new(capacity)), Condvar::new())),
        }
    }

    fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let (lock, cv) = &*self.inner;
        let mut state = lock_unpoison(lock);
        state.push(bytes);
        cv.notify_all();
    }

    fn notify_closed(&self) {
        let (lock, cv) = &*self.inner;
        let mut state = lock_unpoison(lock);
        state.closed = true;
        cv.notify_all();
    }

    /// Waits until `needle` appears in the captured output or `deadline` passes (or the machine
    /// finishes without producing it). Returns `true` if `needle` was observed.
    pub fn wait_for(&self, needle: &[u8], deadline: Instant) -> bool {
        if needle.is_empty() {
            return true;
        }
        let (lock, cv) = &*self.inner;
        let mut state = lock_unpoison(lock);
        loop {
            if state.contains(needle) {
                return true;
            }
            if state.closed {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, timeout) = cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if timeout.timed_out() {
                return state.contains(needle);
            }
        }
    }

    /// Returns a copy of the bytes currently retained in the bounded buffer.
    pub fn snapshot(&self) -> Vec<u8> {
        let (lock, _) = &*self.inner;
        let mut state = lock_unpoison(lock);
        state.buf.make_contiguous().to_vec()
    }

    /// Returns the total number of bytes received since machine creation, including any evicted
    /// older bytes once capacity was reached.
    pub fn total_written(&self) -> u64 {
        let (lock, _) = &*self.inner;
        lock_unpoison(lock).total_written
    }

    /// Returns the maximum number of bytes retained by this buffer.
    pub fn capacity(&self) -> usize {
        let (lock, _) = &*self.inner;
        lock_unpoison(lock).cap
    }
}

/// Fatal vCPU exit or platform error that ended an [`X86_64Machine`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FatalExit {
    /// A vCPU exit the machine does not continue from: a system event other than reset, a
    /// failed entry, a KVM internal error, `Halt` or `DirtyRingFull`.
    VmExit(VmExit),
    /// Platform error returned by `VcpuFd::run` or `VcpuFd::complete_read`.
    Platform(PlatformError),
}

/// Final outcome of an [`X86_64Machine`] run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MachineExit {
    /// The guest triggered a reset (keyboard controller `0xfe` write to port `0x64` or KVM reset).
    Reset,
    /// The caller stopped the machine before any guest-driven end occurred.
    Stopped,
    /// A vCPU encountered a fatal exit or platform error.
    Error {
        /// Zero-based index of the vCPU that ended the machine.
        vcpu: u32,
        /// Fatal exit or platform error observed on that vCPU.
        exit: FatalExit,
    },
}

/// Exit counters observed by vCPU threads on an [`X86_64Machine`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExitCounters {
    /// Total `VmExit::Mmio` exits handled by vCPU threads.
    pub mmio_exits: u64,
    /// `VmExit::Mmio` exits that were 4-byte writes to a device's `QueueNotify` register.
    pub queue_notify_exits: u64,
}

/// Configuration for building an x86-64 Vivid machine.
pub struct MachineConfig {
    /// Total guest RAM in bytes.
    pub ram_bytes: u64,
    /// Number of vCPUs (`1..=MAX_VCPUS`).
    pub vcpus: u8,
    /// Extra kernel command-line arguments appended after the machine's own arguments.
    pub extra_cmdline: String,
    /// Primary virtio console device and its host-side handle.
    pub console: (Console, ConsoleHandle),
    /// Optional virtio block device attached as the root disk (`/dev/vda`).
    pub root_disk: Option<Block<FileBlockBackend>>,
    /// Maximum bytes retained in each captured console output buffer.
    ///
    /// A value of `0` selects [`DEFAULT_OUTPUT_CAPACITY`] (256 KiB).
    pub output_capacity: usize,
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

struct MmioDeviceSlot {
    base: u64,
    end: u64,
    transport: Mutex<MmioTransport>,
    irq: IrqFdInterrupt,
    notify: EventFd,
    console_handle: Option<ConsoleHandle>,
}

// Polled, transmit-only 8250/16550A UART register model at 0x3f8..0x400.
// Checked against Linux 6.1.193 `drivers/tty/serial/8250/8250_port.c`: `autoconfig`,
// `autoconfig_16550a`, `serial8250_console_write`, `serial8250_console_putchar`.
struct Serial8250 {
    dll: u8,
    dlm: u8,
    ier: u8,
    fifo_enabled: bool,
    lcr: u8,
    mcr: u8,
    scr: u8,
}

impl Serial8250 {
    const UART_LCR_DLAB: u8 = 0x80;
    const UART_LCR_CONF_MODE_B: u8 = 0xbf;
    const UART_MCR_DTR: u8 = 0x01;
    const UART_MCR_RTS: u8 = 0x02;
    const UART_MCR_OUT1: u8 = 0x04;
    const UART_MCR_OUT2: u8 = 0x08;
    const UART_MCR_LOOP: u8 = 0x10;
    const UART_IIR_NO_INT: u8 = 0x01;
    const UART_IIR_FIFO_ENABLED: u8 = 0xc0;
    const UART_FCR_ENABLE_FIFO: u8 = 0x01;
    const UART_LSR_THRE: u8 = 0x20;
    const UART_LSR_TEMT: u8 = 0x40;
    const UART_MSR_CTS: u8 = 0x10;
    const UART_MSR_DSR: u8 = 0x20;
    const UART_MSR_RI: u8 = 0x40;
    const UART_MSR_DCD: u8 = 0x80;

    const fn new() -> Self {
        Self {
            dll: 0x0c,
            dlm: 0,
            ier: 0,
            fifo_enabled: false,
            lcr: 0x03,
            mcr: 0,
            scr: 0,
        }
    }

    const fn dlab(&self) -> bool {
        (self.lcr & Self::UART_LCR_DLAB) != 0
    }

    fn read_reg(&self, offset: u16) -> u8 {
        match offset {
            0 => {
                if self.dlab() {
                    self.dll
                } else {
                    0
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm
                } else {
                    self.ier
                }
            }
            2 => {
                let fifo = if self.fifo_enabled {
                    Self::UART_IIR_FIFO_ENABLED
                } else {
                    0
                };
                fifo | Self::UART_IIR_NO_INT
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => Self::UART_LSR_TEMT | Self::UART_LSR_THRE,
            6 => {
                if (self.mcr & Self::UART_MCR_LOOP) != 0 {
                    let mut msr = 0u8;
                    if (self.mcr & Self::UART_MCR_RTS) != 0 {
                        msr |= Self::UART_MSR_CTS;
                    }
                    if (self.mcr & Self::UART_MCR_DTR) != 0 {
                        msr |= Self::UART_MSR_DSR;
                    }
                    if (self.mcr & Self::UART_MCR_OUT1) != 0 {
                        msr |= Self::UART_MSR_RI;
                    }
                    if (self.mcr & Self::UART_MCR_OUT2) != 0 {
                        msr |= Self::UART_MSR_DCD;
                    }
                    msr
                } else {
                    Self::UART_MSR_DCD | Self::UART_MSR_DSR | Self::UART_MSR_CTS
                }
            }
            7 => self.scr,
            _ => 0xff,
        }
    }

    fn write_reg(&mut self, offset: u16, val: u8) -> Option<u8> {
        match offset {
            0 => {
                if self.dlab() {
                    self.dll = val;
                    None
                } else if (self.mcr & Self::UART_MCR_LOOP) != 0 {
                    None
                } else {
                    Some(val)
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm = val;
                } else {
                    self.ier = val & 0x0f;
                }
                None
            }
            2 => {
                if self.lcr != Self::UART_LCR_CONF_MODE_B {
                    self.fifo_enabled = (val & Self::UART_FCR_ENABLE_FIFO) != 0;
                }
                None
            }
            3 => {
                self.lcr = val;
                None
            }
            4 => {
                self.mcr = val & 0x1f;
                None
            }
            7 => {
                self.scr = val;
                None
            }
            _ => None,
        }
    }
}

struct EndState {
    result: Option<MachineExit>,
}

struct SharedState {
    cmdline: String,
    stop_flag: AtomicBool,
    mmio_exits: AtomicU64,
    queue_notify_exits: AtomicU64,
    end_lock: Mutex<EndState>,
    end_cv: Condvar,
    console_output: ConsoleOutput,
    serial_output: ConsoleOutput,
    serial: Mutex<Serial8250>,
    devices: Vec<MmioDeviceSlot>,
    // `kickers` precedes `machine` so kickers drop their `RunPage` references before `machine`.
    kickers: Vec<Kicker>,
    machine: Machine<X86_64>,
    mem: GuestMemory,
}

impl SharedState {
    fn request_end(&self, outcome: MachineExit) {
        let should_kick = {
            let mut end = lock_unpoison(&self.end_lock);
            if end.result.is_none() {
                end.result = Some(outcome);
                self.stop_flag.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        if should_kick {
            for kicker in &self.kickers {
                kicker.kick();
            }
            for dev in &self.devices {
                let _ = dev.notify.signal();
            }
            self.end_cv.notify_all();
            self.console_output.notify_closed();
            self.serial_output.notify_closed();
        }
    }
}

fn compose_cmdline(
    has_root_disk: bool,
    root_read_only: bool,
    mmio_devices: &[(u64, u32)],
    extra: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(String::from("console=hvc0"));
    if has_root_disk {
        if root_read_only {
            parts.push(String::from("root=/dev/vda ro"));
        } else {
            parts.push(String::from("root=/dev/vda rw"));
        }
    }
    parts.push(String::from("reboot=k"));
    let mmio_arg = virtio_mmio_cmdline(mmio_devices);
    if !mmio_arg.is_empty() {
        parts.push(mmio_arg);
    }
    if !extra.is_empty() {
        parts.push(String::from(extra));
    }
    parts.join(" ")
}

fn drain_console(
    transport: &mut MmioTransport,
    handle: &ConsoleHandle,
    output: &ConsoleOutput,
    mem: &GuestMemory,
    irq: &dyn Interrupt,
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
        if transport.is_active() && transport.host_event(mem, irq) {
            more = true;
        }
    }
    more || handle.output_len() > 0
}

fn device_loop(shared: Arc<SharedState>, slot_idx: usize) {
    let Some(dev) = shared.devices.get(slot_idx) else {
        return;
    };

    while !shared.stop_flag.load(Ordering::SeqCst) {
        if dev.notify.wait().is_err() {
            break;
        }
        if shared.stop_flag.load(Ordering::SeqCst) {
            break;
        }

        let more = {
            let mut transport = lock_unpoison(&dev.transport);
            let queue_count = transport.queues().len();
            let mut more = false;
            for q_idx in 0..queue_count {
                if transport.notify_queue(q_idx, &shared.mem, &dev.irq) {
                    more = true;
                }
            }
            if let Some(handle) = &dev.console_handle
                && drain_console(
                    &mut transport,
                    handle,
                    &shared.console_output,
                    &shared.mem,
                    &dev.irq,
                )
            {
                more = true;
            }
            more
        };

        if more && !shared.stop_flag.load(Ordering::SeqCst) {
            let _ = dev.notify.signal();
        }
    }
}

fn handle_mmio(
    shared: &SharedState,
    vcpu_idx: usize,
    addr: u64,
    len: u8,
    write: bool,
    data: &[u8; 8],
) -> Result<(), PlatformError> {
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
            if let Some(slice) = data.get(..access_len) {
                transport.write(offset, slice, &shared.mem, &dev.irq);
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
        return Ok(());
    }

    if !write {
        let ones = [0xffu8; 8];
        if let Some(slice) = ones.get(..access_len)
            && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
        {
            vcpu.complete_read(slice)?;
        }
    }
    Ok(())
}

fn handle_pio(
    shared: &SharedState,
    vcpu_idx: usize,
    port: u16,
    size: u8,
    write: bool,
    data: &[u8; 4],
) -> Result<bool, PlatformError> {
    let access_len = usize::from(size);

    if port == KBD_CMD_PORT {
        if write {
            if size > 0 && data[0] == KBD_CMD_RESET {
                shared.request_end(MachineExit::Reset);
                return Ok(true);
            }
            return Ok(false);
        }
        let zeros = [0u8; 4];
        if let Some(slice) = zeros.get(..access_len)
            && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
        {
            vcpu.complete_read(slice)?;
        }
        return Ok(false);
    }

    if (SERIAL_PORT_BASE..SERIAL_PORT_END).contains(&port) {
        if write {
            let mut tx = [0u8; 4];
            let mut tx_len = 0usize;
            {
                let mut uart = lock_unpoison(&shared.serial);
                for (i, &byte) in data.iter().take(access_len).enumerate() {
                    let Some(p) = port.checked_add(i as u16) else {
                        break;
                    };
                    if p >= SERIAL_PORT_END {
                        break;
                    }
                    if let Some(ch) = uart.write_reg(p - SERIAL_PORT_BASE, byte)
                        && let Some(dst) = tx.get_mut(tx_len)
                    {
                        *dst = ch;
                        tx_len += 1;
                    }
                }
            }
            if tx_len > 0
                && let Some(bytes) = tx.get(..tx_len)
            {
                shared.serial_output.push(bytes);
            }
        } else {
            let mut out = [0xffu8; 4];
            {
                let uart = lock_unpoison(&shared.serial);
                for (i, dst) in out.iter_mut().take(access_len).enumerate() {
                    let Some(p) = port.checked_add(i as u16) else {
                        break;
                    };
                    if p >= SERIAL_PORT_END {
                        break;
                    }
                    *dst = uart.read_reg(p - SERIAL_PORT_BASE);
                }
            }
            if let Some(slice) = out.get(..access_len)
                && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
            {
                vcpu.complete_read(slice)?;
            }
        }
        return Ok(false);
    }

    if !write {
        let ones = [0xffu8; 4];
        if let Some(slice) = ones.get(..access_len)
            && let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx)
        {
            vcpu.complete_read(slice)?;
        }
    }
    Ok(false)
}

fn vcpu_loop(shared: Arc<SharedState>, vcpu_idx: usize) {
    let vcpu_id = vcpu_idx as u32;
    let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx) else {
        shared.request_end(MachineExit::Error {
            vcpu: vcpu_id,
            exit: FatalExit::Platform(PlatformError::InvalidArgument),
        });
        return;
    };

    while !shared.stop_flag.load(Ordering::SeqCst) {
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

        match exit {
            VmExit::Interrupted => {}
            VmExit::Mmio {
                addr,
                len,
                write,
                data,
            } => {
                if let Err(err) = handle_mmio(&shared, vcpu_idx, addr, len, write, &data) {
                    shared.request_end(MachineExit::Error {
                        vcpu: vcpu_id,
                        exit: FatalExit::Platform(err),
                    });
                    break;
                }
            }
            VmExit::Pio {
                port,
                size,
                write,
                data,
            } => match handle_pio(&shared, vcpu_idx, port, size, write, &data) {
                Ok(true) => break,
                Ok(false) => {}
                Err(err) => {
                    shared.request_end(MachineExit::Error {
                        vcpu: vcpu_id,
                        exit: FatalExit::Platform(err),
                    });
                    break;
                }
            },
            VmExit::SystemEvent(SystemEvent::Reset) => {
                shared.request_end(MachineExit::Reset);
                break;
            }
            other => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::VmExit(other),
                });
                break;
            }
        }
    }
}

/// A validated, loaded x86-64 Vivid machine whose vCPUs have not yet been started.
pub struct PreparedMachine {
    shared: Arc<SharedState>,
}

impl PreparedMachine {
    /// Spawns one host thread per device and one per vCPU, and starts executing the guest.
    pub fn start(self) -> Result<X86_64Machine, Error> {
        let dev_count = self.shared.devices.len();
        let vcpu_count = self.shared.machine.vcpus.len();
        let mut running = X86_64Machine {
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

/// A running x86-64 Vivid machine owning its KVM handles, devices, guest memory, and worker
/// threads (vCPU and device threads).
///
/// Dropping this value stops and joins every vCPU and device thread before releasing any
/// descriptor or guest-memory mapping.
pub struct X86_64Machine {
    shared: Arc<SharedState>,
    threads: Vec<JoinHandle<()>>,
}

impl X86_64Machine {
    /// Allocates guest RAM, creates the KVM machine, loads `kernel_image`, wires devices and
    /// interrupts, writes Linux direct-boot tables, and configures the boot vCPU state.
    ///
    /// Fails with [`Error`] before any vCPU runs.
    pub fn build<R>(config: MachineConfig, kernel_image: &mut R) -> Result<PreparedMachine, Error>
    where
        R: Read + Seek,
    {
        if config.vcpus == 0 || config.vcpus > MAX_VCPUS {
            return Err(Error::InvalidVcpuCount);
        }
        let regions = ram_regions(config.ram_bytes)?;

        let kvm = Kvm::open().map_err(Error::Platform)?;
        let vcpu_cfgs = vec![X86_64VcpuConfig; usize::from(config.vcpus)];
        let machine = X86_64::build(&kvm, &X86_64VmConfig, &vcpu_cfgs).map_err(Error::Platform)?;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let mut mem_regions = Vec::with_capacity(regions.len());
        for (slot_idx, &(base, len)) in regions.iter().enumerate() {
            let slot = u32::try_from(slot_idx).map_err(|_| Error::RamSizeOverflow {
                bytes: config.ram_bytes,
            })?;
            let len_usize = usize::try_from(len).map_err(|_| Error::RamSizeOverflow {
                bytes: config.ram_bytes,
            })?;
            let region = host.alloc_backing(len_usize).map_err(Error::Host)?;
            let ram_res = GuestRam::map(&registry, region.id);
            let _ = host.release_region(region.id);
            let ram = Arc::new(ram_res.map_err(Error::Platform)?);
            machine
                .vm
                .set_ram(slot, base.raw(), &ram, false)
                .map_err(Error::Platform)?;
            mem_regions.push((base, ram));
        }

        let mem = GuestMemory::new(mem_regions)?;
        let kernel = load_elf_kernel(&mem, kernel_image, KERNEL_MIN_ADDR, EM_X86_64)?;

        let mut devices = Vec::with_capacity(2);
        let mut mmio_specs: Vec<(u64, u32)> = Vec::with_capacity(2);

        let (console_dev, console_handle) = config.console;
        let console_base = virtio_mmio_addr(0)
            .ok_or(Error::Device(
                "no virtio-mmio address available for console",
            ))?
            .raw();
        let console_end = console_base
            .checked_add(VIRTIO_MMIO_SIZE)
            .ok_or(Error::Device("virtio-mmio console window overflow"))?;
        let console_irq_line = X86_64::irq_line(&machine.irqchip, 0)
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
        });
        mmio_specs.push((console_base, console_irq_line));

        let (has_root_disk, root_read_only) = if let Some(block_dev) = config.root_disk {
            let ro = (block_dev.features() & VIRTIO_BLK_F_RO) != 0;
            let blk_base = virtio_mmio_addr(1)
                .ok_or(Error::Device("no virtio-mmio address available for block"))?
                .raw();
            let blk_end = blk_base
                .checked_add(VIRTIO_MMIO_SIZE)
                .ok_or(Error::Device("virtio-mmio block window overflow"))?;
            let blk_irq_line = X86_64::irq_line(&machine.irqchip, 1)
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
            });
            mmio_specs.push((blk_base, blk_irq_line));
            (true, ro)
        } else {
            (false, false)
        };

        let cmdline = compose_cmdline(
            has_root_disk,
            root_read_only,
            &mmio_specs,
            &config.extra_cmdline,
        );
        let entry = write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: config.ram_bytes,
                vcpus: config.vcpus,
                cmdline: &cmdline,
                kernel,
            },
        )?;

        let boot_state = X86_64BootState {
            rip: entry.rip,
            rsi: entry.rsi,
            long_mode: Some(X86_64LongMode {
                cr3: entry.cr3,
                gdt_base: entry.gdt_base,
                gdt_limit: entry.gdt_limit,
                rsp: entry.rsp,
            }),
        };
        X86_64::set_boot_state(&machine, &boot_state).map_err(Error::Platform)?;

        let output_cap = if config.output_capacity == 0 {
            DEFAULT_OUTPUT_CAPACITY
        } else {
            config.output_capacity
        };
        let kickers = machine.vcpus.iter().map(|v| v.kicker()).collect();

        let shared = Arc::new(SharedState {
            cmdline,
            stop_flag: AtomicBool::new(false),
            mmio_exits: AtomicU64::new(0),
            queue_notify_exits: AtomicU64::new(0),
            end_lock: Mutex::new(EndState { result: None }),
            end_cv: Condvar::new(),
            console_output: ConsoleOutput::new(output_cap),
            serial_output: ConsoleOutput::new(output_cap),
            serial: Mutex::new(Serial8250::new()),
            devices,
            kickers,
            machine,
            mem,
        });

        Ok(PreparedMachine { shared })
    }

    /// Builds and starts an x86-64 Vivid machine.
    pub fn start<R>(config: MachineConfig, kernel_image: &mut R) -> Result<Self, Error>
    where
        R: Read + Seek,
    {
        Self::build(config, kernel_image)?.start()
    }

    /// Returns the composed kernel command line written into guest memory.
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

    /// Waits until `needle` appears on the 8250 serial port (`ttyS0`) or `deadline` passes.
    pub fn wait_serial(&self, needle: &[u8], deadline: Instant) -> bool {
        self.shared.serial_output.wait_for(needle, deadline)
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
        let mut end = lock_unpoison(&self.shared.end_lock);
        loop {
            if let Some(res) = end.result.clone() {
                drop(end);
                self.join_threads();
                return Some(res);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, timeout) = self
                .shared
                .end_cv
                .wait_timeout(end, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            end = guard;
            if timeout.timed_out() && end.result.is_none() {
                return None;
            }
        }
    }

    /// Requests the machine to stop, kicks and joins every vCPU and device thread, and returns
    /// the single recorded [`MachineExit`].
    pub fn stop(&mut self) -> MachineExit {
        self.shared.request_end(MachineExit::Stopped);
        self.join_threads();
        let end = lock_unpoison(&self.shared.end_lock);
        end.result.clone().unwrap_or(MachineExit::Stopped)
    }
}

impl Drop for X86_64Machine {
    fn drop(&mut self) {
        self.shared.request_end(MachineExit::Stopped);
        self.join_threads();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    struct JoinOnDrop(Option<JoinHandle<()>>);

    impl Drop for JoinOnDrop {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn serial8250_passes_linux_autoconfig_and_captures_tx() {
        let mut uart = Serial8250::new();

        // Linux 6.1.193 drivers/tty/serial/8250/8250_port.c::autoconfig IER existence test.
        let saved_ier = uart.read_reg(1);
        assert_eq!(uart.write_reg(1, 0x00), None);
        assert_eq!(uart.read_reg(1) & 0x0f, 0x00);
        assert_eq!(uart.write_reg(1, 0x0f), None);
        assert_eq!(uart.read_reg(1) & 0x0f, 0x0f);
        assert_eq!(uart.write_reg(1, saved_ier), None);

        // Loopback test (MCR = LOOP | 0x0a -> MSR & 0xf0 == 0x90).
        let saved_mcr = uart.read_reg(4);
        assert_eq!(uart.write_reg(4, Serial8250::UART_MCR_LOOP | 0x0a), None);
        assert_eq!(uart.read_reg(6) & 0xf0, 0x90);
        // Loopback writes must not emit console bytes.
        assert_eq!(uart.write_reg(0, b'X'), None);
        assert_eq!(uart.write_reg(4, saved_mcr), None);

        // FIFO detection (LCR = 0xbf, EFR = 0, LCR = 0, FCR = 1 -> IIR >> 6 == 3 => PORT_16550A).
        assert_eq!(uart.write_reg(3, Serial8250::UART_LCR_CONF_MODE_B), None);
        assert_eq!(uart.write_reg(2, 0), None);
        assert_eq!(uart.write_reg(3, 0), None);
        assert_eq!(uart.write_reg(2, Serial8250::UART_FCR_ENABLE_FIFO), None);
        assert_eq!(uart.read_reg(2) >> 6, 3);

        // Scratch register read/write.
        assert_eq!(uart.write_reg(7, 0xa5), None);
        assert_eq!(uart.read_reg(7), 0xa5);

        // LSR reports transmitter ready, and normal THR writes emit bytes.
        assert_eq!(
            uart.read_reg(5),
            Serial8250::UART_LSR_TEMT | Serial8250::UART_LSR_THRE
        );
        assert_eq!(uart.write_reg(0, b'O'), Some(b'O'));
        assert_eq!(uart.write_reg(0, b'K'), Some(b'K'));

        // DLAB divisor latch writes do not emit TX bytes.
        assert_eq!(uart.write_reg(3, Serial8250::UART_LCR_DLAB | 0x03), None);
        assert_eq!(uart.write_reg(0, 0x01), None);
        assert_eq!(uart.write_reg(1, 0x00), None);
        assert_eq!(uart.read_reg(0), 0x01);
        assert_eq!(uart.read_reg(1), 0x00);
    }

    #[test]
    fn console_output_is_bounded_and_wakes_waiter() {
        let out = ConsoleOutput::new(16);
        assert_eq!(out.capacity(), 16);

        let writer = out.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            writer.push(b"0123456789");
            writer.push(b"abcdefghijREADY");
        });
        let _guard = JoinOnDrop(Some(handle));

        assert!(out.wait_for(b"READY", Instant::now() + Duration::from_secs(5)));
        let snap = out.snapshot();
        assert_eq!(snap.len(), 16);
        assert_eq!(&snap, b"9abcdefghijREADY");
        assert_eq!(out.total_written(), 25);

        out.notify_closed();
        assert!(!out.wait_for(b"MISSING", Instant::now() + Duration::from_secs(5)));
        assert!(out.wait_for(b"READY", Instant::now() + Duration::from_secs(5)));
    }

    #[test]
    fn compose_cmdline_orders_machine_args_before_extra() {
        assert_eq!(
            compose_cmdline(false, false, &[(0xd000_0000, 5)], ""),
            "console=hvc0 reboot=k virtio_mmio.device=4K@0xd0000000:5"
        );
        assert_eq!(
            compose_cmdline(
                true,
                false,
                &[(0xd000_0000, 5), (0xd000_1000, 6)],
                "vivid.exit=reboot"
            ),
            "console=hvc0 root=/dev/vda rw reboot=k \
             virtio_mmio.device=4K@0xd0000000:5 virtio_mmio.device=4K@0xd0001000:6 \
             vivid.exit=reboot"
        );
        assert_eq!(
            compose_cmdline(true, true, &[(0xd000_0000, 5), (0xd000_1000, 6)], ""),
            "console=hvc0 root=/dev/vda ro reboot=k \
             virtio_mmio.device=4K@0xd0000000:5 virtio_mmio.device=4K@0xd0001000:6"
        );
    }
}
