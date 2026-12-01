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
    VcpuFd, VmExit,
};

use crate::block::{Block, BlockBackend, VIRTIO_BLK_F_RO};
use crate::console::{Console, ConsoleHandle};
use crate::device::{Interrupt, VirtioDevice};
use crate::error::Error;
use crate::loader::{EM_X86_64, load_elf_kernel};
use crate::mem::{GuestAddress, GuestMemory};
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

// Upper bound on split-access exits KVM can produce while finishing one
// in-progress x86-64 instruction inside `VcpuFd::settle`.
const MAX_SETTLE_EXITS: usize = 512;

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
    pub root_disk: Option<Block<Box<dyn BlockBackend>>>,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lifecycle {
    Running,
    Paused,
    Ended,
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
    stop_flag: AtomicBool,
    pause_flag: AtomicBool,
    lock: Mutex<RunState>,
    cv: Condvar,
}

impl RunControl {
    fn new(total_threads: usize) -> Self {
        Self {
            stop_flag: AtomicBool::new(false),
            pause_flag: AtomicBool::new(false),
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
    fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst)
    }

    #[inline]
    fn is_pause_requested(&self) -> bool {
        self.pause_flag.load(Ordering::SeqCst)
    }

    fn is_paused(&self) -> bool {
        lock_unpoison(&self.lock).lifecycle == Lifecycle::Paused
    }

    fn begin_pause(&self) -> BeginPause {
        let mut st = lock_unpoison(&self.lock);
        match st.lifecycle {
            Lifecycle::Running => {
                st.lifecycle = Lifecycle::Paused;
                self.pause_flag.store(true, Ordering::SeqCst);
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
        self.pause_flag.store(false, Ordering::SeqCst);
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
        self.pause_flag.store(false, Ordering::SeqCst);
        self.stop_flag.store(true, Ordering::SeqCst);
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
}

struct SharedState {
    cmdline: String,
    control: RunControl,
    mmio_exits: AtomicU64,
    queue_notify_exits: AtomicU64,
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
        if self.control.request_end(outcome) {
            for kicker in &self.kickers {
                kicker.kick();
            }
            for dev in &self.devices {
                let _ = dev.notify.signal();
            }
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
        more = transport.is_active() && transport.host_event(mem, irq);
    }
    more || handle.output_len() > 0
}

fn device_loop(shared: Arc<SharedState>, slot_idx: usize) {
    let Some(dev) = shared.devices.get(slot_idx) else {
        return;
    };

    while !shared.control.is_stopped() {
        if shared.control.is_pause_requested() {
            if !shared.control.park_until_resumed_or_ended() {
                break;
            }
            continue;
        }

        if dev.notify.wait().is_err() {
            break;
        }
        if shared.control.is_stopped() {
            break;
        }
        if shared.control.is_pause_requested() {
            // Preserve any guest notification that coalesced into `wait()`.
            let _ = dev.notify.signal();
            continue;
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

        if more && !shared.control.is_stopped() {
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

fn handle_vcpu_exit(shared: &SharedState, vcpu_idx: usize, exit: VmExit) -> bool {
    let vcpu_id = vcpu_idx as u32;
    match exit {
        VmExit::Interrupted => true,
        VmExit::Mmio {
            addr,
            len,
            write,
            data,
        } => {
            if let Err(err) = handle_mmio(shared, vcpu_idx, addr, len, write, &data) {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::Platform(err),
                });
                return false;
            }
            true
        }
        VmExit::Pio {
            port,
            size,
            write,
            data,
        } => match handle_pio(shared, vcpu_idx, port, size, write, &data) {
            Ok(true) => false,
            Ok(false) => true,
            Err(err) => {
                shared.request_end(MachineExit::Error {
                    vcpu: vcpu_id,
                    exit: FatalExit::Platform(err),
                });
                false
            }
        },
        VmExit::SystemEvent(SystemEvent::Reset) => {
            shared.request_end(MachineExit::Reset);
            false
        }
        other => {
            shared.request_end(MachineExit::Error {
                vcpu: vcpu_id,
                exit: FatalExit::VmExit(other),
            });
            false
        }
    }
}

fn settle_vcpu(shared: &SharedState, vcpu_idx: usize, vcpu: &VcpuFd) -> bool {
    let vcpu_id = vcpu_idx as u32;
    for _ in 0..MAX_SETTLE_EXITS {
        if shared.control.is_stopped() {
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

fn vcpu_loop(shared: Arc<SharedState>, vcpu_idx: usize) {
    let vcpu_id = vcpu_idx as u32;
    let Some(vcpu) = shared.machine.vcpus.get(vcpu_idx) else {
        shared.request_end(MachineExit::Error {
            vcpu: vcpu_id,
            exit: FatalExit::Platform(PlatformError::InvalidArgument),
        });
        return;
    };

    while !shared.control.is_stopped() {
        if shared.control.is_pause_requested() {
            if !settle_vcpu(&shared, vcpu_idx, vcpu) {
                break;
            }
            if !shared.control.park_until_resumed_or_ended() {
                break;
            }
            continue;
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
        let total_threads = devices.len() + machine.vcpus.len();

        let shared = Arc::new(SharedState {
            cmdline,
            control: RunControl::new(total_threads),
            mmio_exits: AtomicU64::new(0),
            queue_notify_exits: AtomicU64::new(0),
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
        if let Err(err) = X86_64::flush_to_guest_ram(&self.shared.machine) {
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

    /// Captures the x86-64 ISA state blob via `X86_64::save`.
    ///
    /// Refused with [`Error::NotPaused`] unless the machine is currently paused.
    pub fn save_isa_state(&self) -> Result<Vec<u8>, Error> {
        if !self.shared.control.is_paused() {
            return Err(Error::NotPaused);
        }
        let mut out = Vec::new();
        X86_64::save(&self.shared.machine, &mut out).map_err(Error::Platform)?;
        Ok(out)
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

    struct JoinOnDrop<T = ()>(Option<JoinHandle<T>>);

    impl<T> Drop for JoinOnDrop<T> {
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
            while !c0.is_stopped() {
                if c0.is_pause_requested() {
                    if !c0.park_until_resumed_or_ended() {
                        break;
                    }
                    continue;
                }
                t0.fetch_add(1, Ordering::Relaxed);
                thread::yield_now();
            }
        });

        let c1 = Arc::clone(&control);
        let n1 = Arc::clone(&notify);
        let p1 = Arc::clone(&dev_passes);
        let h1 = thread::spawn(move || {
            while !c1.is_stopped() {
                if c1.is_pause_requested() {
                    if !c1.park_until_resumed_or_ended() {
                        break;
                    }
                    continue;
                }
                if n1.wait().is_err() {
                    break;
                }
                if c1.is_stopped() {
                    break;
                }
                if c1.is_pause_requested() {
                    let _ = n1.signal();
                    continue;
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
            while !c.is_stopped() {
                if c.is_pause_requested() {
                    if !c.park_until_resumed_or_ended() {
                        break;
                    }
                    continue;
                }
                if n.wait().is_err() {
                    break;
                }
                if c.is_stopped() {
                    break;
                }
                if c.is_pause_requested() {
                    let _ = n.signal();
                    continue;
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
            while !c0.is_stopped() {
                if c0.is_pause_requested() {
                    let _ = parked_tx.send(());
                    if !c0.park_until_resumed_or_ended() {
                        break;
                    }
                    continue;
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
            while !c0.is_stopped() {
                if c0.is_pause_requested() {
                    if !c0.park_until_resumed_or_ended() {
                        break;
                    }
                    continue;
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
}
