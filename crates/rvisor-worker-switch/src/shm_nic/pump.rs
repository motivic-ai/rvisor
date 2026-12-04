use std::fmt;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Token, Waker};
use rvisor_kernel_net::wire::{
    NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_GSO, NIC_FLAG_RX_CSUM,
    NIC_FLAG_TX_CSUM, NicFrameMeta,
};
use rvisor_ring::{PeerCred, RingError, peer_cred};

use crate::nic::{NicFrameFlags, VirtNicFrameHeader};

use super::ShmNicError;
use super::warden::{WardenShmNicHandle, WardenShmRx, WardenShmTx};

// ============================================================================
// Warden-Side Event-Driven Shared-Memory NIC Pump (`WardenShmNicPump`)
// ============================================================================

/// Default RX batch size drained per wakeup in [`WardenShmNicPump`].
const DEFAULT_PUMP_RX_BATCH_SIZE: usize = 64;

/// Default upper bound on one idle RX block. Stop and pause wake the RX thread directly, so this
/// only bounds recovery from a missed wakeup; each expiry costs an idle pump one thread wakeup.
const DEFAULT_PUMP_RX_POLL_TIMEOUT: Duration = Duration::from_secs(1);

const RX_RING_TOKEN: Token = Token(0);
const RX_STOP_TOKEN: Token = Token(1);

/// Maximum per-frame blocking wait on TX `RingError::Full` backpressure before yielding back to
/// the pump loop to re-check shutdown state.
const TX_BACKPRESSURE_WAIT: Duration = Duration::from_millis(5);

/// Short interruptible condvar wait between backpressure retries when the host switch is stalled.
const TX_BACKPRESSURE_RETRY: Duration = Duration::from_millis(2);

/// Stack-allocated batch descriptor capacity avoiding heap allocation on the steady-state RX path.
const RX_STACK_BATCH: usize = 64;

const EMPTY_NIC_META: NicFrameMeta = NicFrameMeta::new(0, 0, 0);
const EMPTY_SLICE: &[u8] = &[];

/// Object-safe warden-side network stack driver bridged by [`WardenShmNicPump`].
///
/// Decouples [`WardenShmNicPump`] from `rvisor-kernel-net` so `rvisor-worker-switch` stays free
/// of kernel-tier dependencies while `rvisor-warden` can wire `rvisor-kernel-net::NetSubsystem`
/// directly onto shared-memory `rvisor-ring` virtual NICs.
///
/// # Threading
///
/// Methods run on the pump's RX thread, its TX/timer thread, and (with
/// [`WardenNicPumpConfig::inline_tx`]) synchronously inside every [`WardenShmNicPump::tx_waker`]
/// call. That includes re-entrant calls: a waker invoked from inside `process_rx_batch` or
/// `poll_timers` runs `drain_tx_batch` and `next_timer_wait` on that thread before returning.
/// `drain_tx_batch` never runs concurrently with itself, but may run concurrently with
/// `process_rx_batch` and `poll_timers`; `next_timer_wait` may run concurrently with anything.
pub trait WardenNicDriver: Send + Sync {
    /// Deliver a batch of decoded RX frames from the host switch into the guest network stack.
    fn process_rx_batch(&self, frames: &[(NicFrameMeta, &[u8])]);

    /// Drain outbound TX frames from the guest network stack, invoking `emit` for each frame.
    ///
    /// Returns the number of frames accepted by `emit`. When `emit` returns `Err(err)` (for
    /// example [`ShmNicError::is_would_block`] on ring backpressure or [`ShmNicError::is_closed`]),
    /// the driver should stop draining and retain unsent frames for the next wakeup.
    #[allow(clippy::type_complexity)]
    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(NicFrameMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize;

    /// Advance network stack timers (TCP RTO, delayed ACK, keepalive, TIME_WAIT, reassembly).
    fn poll_timers(&self);

    /// Return the remaining duration until the next armed timer expires, or `None` when no timers
    /// are pending so the TX/timer thread parks indefinitely with zero idle CPU burn.
    ///
    /// A timer armed on some thread must be visible to this call on any thread once that thread
    /// has then invoked the TX waker: arm first, then wake. Any atomic ordering or a lock is
    /// enough (the pump fences on both sides), but a timer armed after the waker returns, or on a
    /// thread that never wakes, may not be seen until the TX thread's current deadline.
    fn next_timer_wait(&self) -> Option<Duration>;
}

/// Configuration for [`WardenShmNicPump`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WardenNicPumpConfig {
    /// Maximum number of RX frames batched into a single [`WardenNicDriver::process_rx_batch`]
    /// call. Values of `0` are clamped to `1`. Defaults to `64`.
    pub rx_batch_size: usize,
    /// Upper bound on one idle RX block. RX frames wake the thread through `rvisor-ring`'s
    /// `eventfd`, and stop/pause through a dedicated waker, so this only bounds recovery from a
    /// missed wakeup.
    ///
    /// Values of [`Duration::ZERO`] fall back to `1 s`. Defaults to `1 s`.
    pub rx_poll_timeout: Duration,
    /// Optional fallback timer poll interval used only when [`WardenNicDriver::next_timer_wait`]
    /// returns `None`.
    ///
    /// Defaults to `None` (zero idle CPU wakeups when no timers are armed).
    pub default_timer_interval: Option<Duration>,
    /// Busy-poll window after the last RX batch before the RX thread blocks on `eventfd`, so a
    /// reply arriving shortly after traffic skips the kernel wakeup. An idle NIC never spins.
    /// [`Duration::ZERO`] blocks immediately. Defaults to `ZERO`: `l2_wakeup_bench` found no RTT
    /// win beyond run-to-run spread, at 2-3x the CPU of 100 pumps under trickle traffic.
    pub rx_spin: Duration,
    /// Push queued TX frames into the ring on the thread that queued them (the
    /// [`WardenShmNicPump::tx_waker`] caller, or the RX thread after
    /// [`WardenNicDriver::process_rx_batch`]) instead of handing them to the TX thread first.
    /// The TX thread still owns timers and backpressure. Defaults to `true`.
    pub inline_tx: bool,
}

impl Default for WardenNicPumpConfig {
    fn default() -> Self {
        Self {
            rx_batch_size: DEFAULT_PUMP_RX_BATCH_SIZE,
            rx_poll_timeout: DEFAULT_PUMP_RX_POLL_TIMEOUT,
            default_timer_interval: None,
            rx_spin: Duration::ZERO,
            inline_tx: true,
        }
    }
}

/// Runtime counter snapshot maintained by [`WardenShmNicPump`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WardenNicPumpStats {
    /// Total valid RX frames delivered to [`WardenNicDriver::process_rx_batch`].
    pub rx_frames: u64,
    /// Total RX packet payload bytes delivered to [`WardenNicDriver::process_rx_batch`].
    pub rx_bytes: u64,
    /// Total TX frames successfully pushed into the shared-memory TX ring.
    pub tx_frames: u64,
    /// Total TX packet payload bytes successfully pushed into the shared-memory TX ring.
    pub tx_bytes: u64,
    /// Total [`WardenNicDriver::poll_timers`] invocations performed by the TX/timer thread.
    pub timer_polls: u64,
    /// Total TX wakeup notifications triggered via [`WardenShmNicPump::wake_tx`],
    /// [`WardenShmNicPump::tx_waker`], or post-RX wakeups.
    pub tx_wakeups: u64,
}

#[derive(Copy, Clone, Debug)]
struct TxLoopControl {
    tx_pending: bool,
    stop: bool,
}

struct TxWakeState {
    control: Mutex<TxLoopControl>,
    cvar: Condvar,
    tx_wakeups: AtomicU64,
}

impl TxWakeState {
    fn new() -> Self {
        Self {
            control: Mutex::new(TxLoopControl {
                tx_pending: false,
                stop: false,
            }),
            cvar: Condvar::new(),
            tx_wakeups: AtomicU64::new(0),
        }
    }

    fn wake(&self) {
        self.tx_wakeups.fetch_add(1, Ordering::Release);
        let mut ctrl = self.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.tx_pending = true;
        self.cvar.notify_one();
    }

    fn stop(&self) {
        let mut ctrl = self.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.stop = true;
        self.cvar.notify_all();
    }

    fn is_stopping(&self) -> bool {
        self.control.lock().unwrap_or_else(|e| e.into_inner()).stop
    }

    /// Waits up to `timeout` for either stop or a TX wakeup, returning `true` if stopping.
    fn wait_for_retry(&self, timeout: Duration) -> bool {
        let mut ctrl = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if ctrl.stop {
            return true;
        }
        if !timeout.is_zero() {
            let (new_ctrl, _) = self
                .cvar
                .wait_timeout(ctrl, timeout)
                .unwrap_or_else(|e| e.into_inner());
            ctrl = new_ctrl;
        }
        if ctrl.tx_pending {
            ctrl.tx_pending = false;
        }
        ctrl.stop
    }
}

struct PumpShared {
    tx: Mutex<Option<WardenShmTx>>,
    inline_tx: bool,
    epoch: Instant,
    /// Timer deadline the parked TX thread will wake at, in nanoseconds since `epoch`;
    /// `u64::MAX` while it is running or parked without a deadline.
    tx_deadline_ns: AtomicU64,
    rx_stop: AtomicBool,
    rx_waker: Waker,
    rx_consumer_idx: AtomicU64,
    rx_frames: AtomicU64,
    rx_bytes: AtomicU64,
    tx_frames: AtomicU64,
    tx_bytes: AtomicU64,
    timer_polls: AtomicU64,
    tx_wake: Arc<TxWakeState>,
}

impl PumpShared {
    fn stop_rx(&self) {
        self.rx_stop.store(true, Ordering::Release);
        let _ = self.rx_waker.wake();
    }

    fn nanos_since_epoch(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.epoch).as_nanos() as u64
    }

    /// `true` when the driver's next timer is due before the parked TX thread would wake.
    ///
    /// Pairs with the fence after the TX thread clears `tx_deadline_ns`: either this load sees
    /// the clear (and wakes), or the TX thread's next `next_timer_wait` sees the timer armed
    /// before this call.
    fn timer_due_before_tx_wakes(&self, driver: &dyn WardenNicDriver) -> bool {
        let Some(wait) = driver.next_timer_wait() else {
            return false;
        };
        let due = self
            .nanos_since_epoch(Instant::now())
            .saturating_add(wait.as_nanos() as u64);
        fence(Ordering::SeqCst);
        due < self.tx_deadline_ns.load(Ordering::SeqCst)
    }
}

/// Reusable warden-side event-driven shared-memory NIC pump bridging [`WardenShmNicHandle`] to
/// any [`WardenNicDriver`]: `eventfd` RX wakeup, TX pushed inline on the thread that queued it,
/// a condvar-parked TX/timer thread woken only for timers and backpressure, and exact
/// live-migration cursor handoff.
pub struct WardenShmNicPump {
    driver: Arc<dyn WardenNicDriver>,
    shared: Arc<PumpShared>,
    rx_thread: Option<JoinHandle<WardenShmRx>>,
    tx_thread: Option<JoinHandle<()>>,
    /// Retained after [`Self::pause_for_snapshot`] so the switch's [`SharedMemNicPort`] stays open
    /// (without `STATE_CLOSED`) while the switch flushes GRO buckets and drains unconsumed RX
    /// frames via [`SharedMemNicPort::drain_rx_from_checked`]. Dropped on [`Self::shutdown`] or
    /// [`Drop`].
    paused_halves: Option<(WardenShmTx, WardenShmRx)>,
    /// Companion Unix domain socket retained for the pump's lifetime (`SO_PEERCRED` / peer state).
    fd_sock: Option<OwnedFd>,
}

impl fmt::Debug for WardenShmNicPump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WardenShmNicPump")
            .field("running", &self.is_running())
            .field("rx_consumer_idx", &self.rx_consumer_idx())
            .field("stats", &self.stats())
            .finish()
    }
}

impl WardenShmNicPump {
    /// Split `handle` into independent TX and RX rings and spawn the event-driven
    /// `rvisor-warden-nic-rx` and `rvisor-warden-nic-tx` pump threads.
    pub fn spawn(
        handle: WardenShmNicHandle,
        driver: Arc<dyn WardenNicDriver>,
        config: WardenNicPumpConfig,
    ) -> Result<Self, ShmNicError> {
        let rx_batch_size = config.rx_batch_size.max(1);
        let rx_poll_timeout = if config.rx_poll_timeout.is_zero() {
            DEFAULT_PUMP_RX_POLL_TIMEOUT
        } else {
            config.rx_poll_timeout
        };
        let default_timer_interval = config.default_timer_interval.map(|d| {
            if d.is_zero() {
                Duration::from_millis(1)
            } else {
                d
            }
        });

        let (tx, rx, fd_sock) = handle.split();
        let rx_spin = config.rx_spin;
        let initial_rx_idx = rx.rx_consumer_idx();

        let rx_poll = Poll::new()?;
        rx_poll.registry().register(
            &mut SourceFd(&rx.wake_raw_fd()),
            RX_RING_TOKEN,
            Interest::READABLE,
        )?;
        let rx_waker = Waker::new(rx_poll.registry(), RX_STOP_TOKEN)?;

        let shared = Arc::new(PumpShared {
            tx: Mutex::new(Some(tx)),
            inline_tx: config.inline_tx,
            epoch: Instant::now(),
            tx_deadline_ns: AtomicU64::new(u64::MAX),
            rx_stop: AtomicBool::new(false),
            rx_waker,
            rx_consumer_idx: AtomicU64::new(initial_rx_idx),
            rx_frames: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            tx_frames: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            timer_polls: AtomicU64::new(0),
            tx_wake: Arc::new(TxWakeState::new()),
        });

        let rx_driver = Arc::clone(&driver);
        let rx_shared = Arc::clone(&shared);
        let rx_thread = thread::Builder::new()
            .name("rvisor-warden-nic-rx".to_owned())
            .spawn(move || {
                run_rx_loop(
                    rx,
                    rx_poll,
                    rx_driver,
                    rx_shared,
                    rx_batch_size,
                    rx_poll_timeout,
                    rx_spin,
                )
            })?;

        let tx_driver = Arc::clone(&driver);
        let tx_shared = Arc::clone(&shared);
        let tx_thread = match thread::Builder::new()
            .name("rvisor-warden-nic-tx".to_owned())
            .spawn(move || run_tx_loop(tx_driver, tx_shared, default_timer_interval))
        {
            Ok(handle) => handle,
            Err(err) => {
                shared.stop_rx();
                let _ = rx_thread.join();
                return Err(ShmNicError::from(err));
            }
        };

        Ok(Self {
            driver,
            shared,
            rx_thread: Some(rx_thread),
            tx_thread: Some(tx_thread),
            paused_halves: None,
            fd_sock: Some(fd_sock),
        })
    }

    /// Convenience constructor using [`WardenNicPumpConfig::default`].
    pub fn spawn_default(
        handle: WardenShmNicHandle,
        driver: Arc<dyn WardenNicDriver>,
    ) -> Result<Self, ShmNicError> {
        Self::spawn(handle, driver, WardenNicPumpConfig::default())
    }

    /// Return a cloneable TX wakeup closure suitable for passing straight into
    /// `rvisor-kernel-net::NetSubsystem::set_tx_waker(...)`.
    ///
    /// With [`WardenNicPumpConfig::inline_tx`] the closure pushes queued frames into the ring on
    /// the calling thread: it calls [`WardenNicDriver::drain_tx_batch`] and
    /// [`WardenNicDriver::next_timer_wait`] before returning, so it must be invoked with none of
    /// the driver's locks held (see the trait's threading notes). It never blocks on the ring.
    /// It holds the driver weakly, so a driver that owns the waker's installer (`NetSubsystem`)
    /// forms no reference cycle.
    pub fn tx_waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let shared = Arc::clone(&self.shared);
        let driver = Arc::downgrade(&self.driver);
        Arc::new(move || kick_tx(&shared, &driver))
    }

    /// Immediately flush outbound frames (inline when configured) and wake the TX/timer thread.
    pub fn wake_tx(&self) {
        kick_tx(&self.shared, &Arc::downgrade(&self.driver));
    }

    /// Return the latest published exact monotonic RX ring byte cursor (`WardenShmRx::rx_consumer_idx`).
    pub fn rx_consumer_idx(&self) -> u64 {
        self.shared.rx_consumer_idx.load(Ordering::Acquire)
    }

    /// Return a snapshot of runtime RX/TX/timer/wakeup counters.
    pub fn stats(&self) -> WardenNicPumpStats {
        WardenNicPumpStats {
            rx_frames: self.shared.rx_frames.load(Ordering::Acquire),
            rx_bytes: self.shared.rx_bytes.load(Ordering::Acquire),
            tx_frames: self.shared.tx_frames.load(Ordering::Acquire),
            tx_bytes: self.shared.tx_bytes.load(Ordering::Acquire),
            timer_polls: self.shared.timer_polls.load(Ordering::Acquire),
            tx_wakeups: self.shared.tx_wake.tx_wakeups.load(Ordering::Acquire),
        }
    }

    /// Returns `true` while either pump thread is still running.
    pub fn is_running(&self) -> bool {
        self.rx_thread.is_some() || self.tx_thread.is_some()
    }

    /// Query kernel-authenticated peer credentials (`SO_PEERCRED` on Linux) on the retained
    /// companion Unix domain socket.
    pub fn peer_cred(&self) -> Result<PeerCred, ShmNicError> {
        let Some(fd_sock) = self.fd_sock.as_ref() else {
            return Err(ShmNicError::Ring(RingError::Closed));
        };
        Ok(peer_cred(fd_sock.as_fd())?)
    }

    /// Pause this pump without closing the shared rings and reclaim the underlying
    /// [`WardenShmNicHandle`] for blue-green warden handover (`detach_for_handover` /
    /// `send_handover_to_standby`).
    pub fn into_handle_for_handover(mut self) -> Option<WardenShmNicHandle> {
        self.pause_for_snapshot();
        let (tx, rx) = self.paused_halves.take()?;
        let fd_sock = self.fd_sock.take()?;
        Some(WardenShmNicHandle::from_split(tx, rx, fd_sock))
    }

    /// Cleanly pause both pump threads for snapshot or M3/L4 live-migration cutover without
    /// setting `STATE_CLOSED` on the shared rings, drain any remaining outbound TX frames, and
    /// return the exact frozen `rx_consumer_idx` byte cursor suitable for
    /// [`SharedMemNicPort::drain_rx_from_checked`].
    ///
    /// Stopping the RX thread first guarantees every frame popped from the RX ring has already
    /// been delivered to [`WardenNicDriver::process_rx_batch`] (and any generated reply frames
    /// flushed on TX before the TX thread exits), leaving all subsequent in-flight RX frames
    /// untouched in the shared ring at offsets `>= cursor`.
    ///
    /// Idempotent: calling again returns the same frozen cursor.
    pub fn pause_for_snapshot(&mut self) -> u64 {
        if self.rx_thread.is_some() || self.tx_thread.is_some() {
            // Stop RX first so no further RX frames can be popped or produce new TX replies.
            self.shared.stop_rx();
            let rx = self.rx_thread.take().and_then(|h| h.join().ok());
            if let Some(ref rx_half) = rx {
                self.shared
                    .rx_consumer_idx
                    .store(rx_half.rx_consumer_idx(), Ordering::Release);
            }

            // Now wake and stop TX; `run_tx_loop` runs a final non-blocking TX drain before exit.
            self.shared.tx_wake.stop();
            if let Some(h) = self.tx_thread.take() {
                let _ = h.join();
            }
            let tx = lock_tx(&self.shared.tx).take();

            if let (Some(tx_half), Some(rx_half)) = (tx, rx) {
                self.paused_halves = Some((tx_half, rx_half));
            }
        } else if let Some((tx_half, _)) = self.paused_halves.as_mut() {
            // Drain any additional outbound TX frames queued after an earlier pause.
            let _ = drain_tx_into_ring(tx_half, self.driver.as_ref(), &self.shared, None);
        }

        self.shared.rx_consumer_idx.load(Ordering::Acquire)
    }

    /// Cleanly stop both pump threads, drop the underlying shared-memory ring halves (closing
    /// both rings and waking the switch), and wait for both threads to exit.
    ///
    /// Idempotent and automatically invoked on [`Drop`].
    pub fn shutdown(&mut self) {
        self.shared.stop_rx();
        let rx = self.rx_thread.take().and_then(|h| h.join().ok());
        if let Some(ref rx_half) = rx {
            self.shared
                .rx_consumer_idx
                .store(rx_half.rx_consumer_idx(), Ordering::Release);
        }

        self.shared.tx_wake.stop();
        if let Some(h) = self.tx_thread.take() {
            let _ = h.join();
        }
        let tx = lock_tx(&self.shared.tx).take();

        // Dropping both ring halves sets `STATE_CLOSED` and wakes the switch cleanly.
        drop(rx);
        drop(tx);
        self.paused_halves = None;
    }
}

impl Drop for WardenShmNicPump {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[inline]
fn rx_meta_from_header(header: &VirtNicFrameHeader, payload_len: usize) -> NicFrameMeta {
    let mut flags: u16 = 0;
    if header.flags.contains(NicFrameFlags::CSUM_TX_PARTIAL) {
        flags |= NIC_FLAG_TX_CSUM;
    }
    if header.flags.contains(NicFrameFlags::CSUM_RX_VERIFIED) {
        flags |= NIC_FLAG_RX_CSUM;
    }
    let gso_mss = if (header.flags.is_gso() || header.gso_mss > 0) && header.gso_mss > 0 {
        flags |= NIC_FLAG_GSO;
        header.gso_mss
    } else {
        0
    };
    if header.flags.contains(NicFrameFlags::DEDICATED_INGRESS) {
        flags |= NIC_FLAG_DEDICATED_INGRESS;
    }
    if header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
        flags |= NIC_FLAG_CONTROL_ENDPOINT;
    }
    NicFrameMeta::new(flags, gso_mss, payload_len as u32)
}

fn run_rx_loop(
    mut rx: WardenShmRx,
    mut poll: Poll,
    driver: Arc<dyn WardenNicDriver>,
    shared: Arc<PumpShared>,
    batch_cap: usize,
    rx_poll_timeout: Duration,
    rx_spin: Duration,
) -> WardenShmRx {
    let mut scratch_bufs: Vec<Vec<u8>> = (0..batch_cap).map(|_| Vec::new()).collect();
    let mut metas: Vec<NicFrameMeta> = Vec::with_capacity(batch_cap);
    let mut spin_until: Option<Instant> = None;
    let mut events = Events::with_capacity(2);

    while !shared.rx_stop.load(Ordering::Acquire) {
        metas.clear();
        let mut batch_bytes = 0u64;
        let mut exit_after_batch = false;

        let first = match rx.try_recv_into(&mut scratch_bufs[0]) {
            Err(err) if err.is_would_block() => {
                if spin_until.is_some_and(|t| Instant::now() < t) {
                    core::hint::spin_loop();
                    continue;
                }
                spin_until = None;
                // Dekker handshake: arm, re-check the ring, then block until the switch signals.
                match rx.arm_wakeup() {
                    Ok(true) => {
                        let _ = poll.poll(&mut events, Some(rx_poll_timeout));
                        let _ = rx.disarm_wakeup();
                        continue;
                    }
                    Ok(false) => continue,
                    Err(_) => break,
                }
            }
            other => other,
        };
        let mut count = match first {
            Ok(header) => {
                let len = scratch_bufs[0].len();
                metas.push(rx_meta_from_header(&header, len));
                batch_bytes += len as u64;
                1
            }
            Err(err) if err.is_timed_out() || err.is_would_block() => {
                continue;
            }
            Err(err) if err.is_closed() || err.is_corrupted() => {
                break;
            }
            Err(_) => {
                // Single malformed frame already popped from ring; publish updated cursor.
                shared
                    .rx_consumer_idx
                    .store(rx.rx_consumer_idx(), Ordering::Release);
                continue;
            }
        };

        // Opportunistically drain additional immediately-available frames without blocking.
        while count < batch_cap && !shared.rx_stop.load(Ordering::Acquire) {
            match rx.try_recv_into(&mut scratch_bufs[count]) {
                Ok(header) => {
                    let len = scratch_bufs[count].len();
                    metas.push(rx_meta_from_header(&header, len));
                    batch_bytes += len as u64;
                    count += 1;
                }
                Err(err) if err.is_would_block() => break,
                Err(err) if err.is_closed() || err.is_corrupted() => {
                    exit_after_batch = true;
                    break;
                }
                Err(_) => {
                    // Malformed frame skipped without aborting the valid batch.
                }
            }
        }

        // Publish RX stats and the updated ring consumer cursor before invoking
        // `process_rx_batch`, so any observer woken by the driver sees consistent
        // RX counters and cursor even on weakly-ordered architectures (arm64).
        shared.rx_frames.fetch_add(count as u64, Ordering::Release);
        shared.rx_bytes.fetch_add(batch_bytes, Ordering::Release);
        shared
            .rx_consumer_idx
            .store(rx.rx_consumer_idx(), Ordering::Release);

        if count <= RX_STACK_BATCH {
            let mut stack_batch = [(EMPTY_NIC_META, EMPTY_SLICE); RX_STACK_BATCH];
            for ((dst, &meta), buf) in stack_batch
                .iter_mut()
                .zip(metas.iter())
                .zip(scratch_bufs.iter())
                .take(count)
            {
                *dst = (meta, buf.as_slice());
            }
            driver.process_rx_batch(&stack_batch[..count]);
        } else {
            let heap_batch: Vec<(NicFrameMeta, &[u8])> = metas
                .iter()
                .copied()
                .zip(scratch_bufs.iter().map(Vec::as_slice))
                .take(count)
                .collect();
            driver.process_rx_batch(&heap_batch);
        }

        // Flush ACKs/replies generated by `process_rx_batch` and let the TX/timer thread
        // re-evaluate any newly armed delayed-ACK/retransmit timers.
        flush_tx(&shared, driver.as_ref());

        if !rx_spin.is_zero() {
            spin_until = Some(Instant::now() + rx_spin);
        }

        if exit_after_batch {
            break;
        }
    }

    shared
        .rx_consumer_idx
        .store(rx.rx_consumer_idx(), Ordering::Release);
    rx
}

fn lock_tx(tx: &Mutex<Option<WardenShmTx>>) -> MutexGuard<'_, Option<WardenShmTx>> {
    tx.lock().unwrap_or_else(|e| e.into_inner())
}

/// Drains on the TX/timer thread, blocking for the ring lock. A missing TX half (taken by pause
/// or shutdown) reads as a closed ring.
fn drain_locked(
    shared: &PumpShared,
    driver: &dyn WardenNicDriver,
    backpressure_timeout: Option<Duration>,
) -> (bool, bool) {
    match lock_tx(&shared.tx).as_mut() {
        Some(tx) => drain_tx_into_ring(tx, driver, shared, backpressure_timeout),
        None => (false, true),
    }
}

/// Pushes queued TX frames on the calling thread when `inline_tx` is set and the ring is free.
/// The TX/timer thread is only woken when it has work left: the inline path was off or
/// contended (another thread is draining and may have missed these frames), the ring hit
/// backpressure or closed, or a timer is now due before the TX thread's parked deadline.
fn flush_tx(shared: &PumpShared, driver: &dyn WardenNicDriver) {
    if shared.inline_tx {
        let guard = match shared.tx.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(mut guard) = guard
            && let Some(tx) = guard.as_mut()
        {
            let (backpressure, closed) = drain_tx_into_ring(tx, driver, shared, None);
            drop(guard);
            if !backpressure && !closed && !shared.timer_due_before_tx_wakes(driver) {
                return;
            }
        }
    }
    shared.tx_wake.wake();
}

fn kick_tx(shared: &PumpShared, driver: &Weak<dyn WardenNicDriver>) {
    match driver.upgrade() {
        Some(driver) => flush_tx(shared, driver.as_ref()),
        None => shared.tx_wake.wake(),
    }
}

fn drain_tx_into_ring(
    tx: &mut WardenShmTx,
    driver: &dyn WardenNicDriver,
    shared: &PumpShared,
    backpressure_timeout: Option<Duration>,
) -> (bool, bool) {
    let mut hit_backpressure = false;
    let mut ring_closed = false;

    let _ = driver.drain_tx_batch(&mut |meta, packet| match tx.send_meta_or_wait(
        meta,
        packet,
        backpressure_timeout,
    ) {
        Ok(()) => {
            shared.tx_frames.fetch_add(1, Ordering::Release);
            shared
                .tx_bytes
                .fetch_add(packet.len() as u64, Ordering::Release);
            Ok(())
        }
        Err(err) if err.is_timed_out() || err.is_would_block() => {
            hit_backpressure = true;
            Err(ShmNicError::Ring(RingError::Full))
        }
        Err(err) if err.is_closed() => {
            ring_closed = true;
            Err(err)
        }
        Err(err) => Err(err),
    });

    (hit_backpressure, ring_closed)
}

fn run_tx_loop(
    driver: Arc<dyn WardenNicDriver>,
    shared: Arc<PumpShared>,
    default_timer_interval: Option<Duration>,
) {
    enum WakeReason {
        Stop,
        TxPending,
        TimerElapsed,
    }

    let mut next_deadline: Option<Instant> = None;

    loop {
        let (hit_backpressure, ring_closed) =
            drain_locked(&shared, driver.as_ref(), Some(TX_BACKPRESSURE_WAIT));
        if ring_closed || shared.tx_wake.is_stopping() {
            break;
        }

        let mut timer_due_now = false;
        let desired_deadline = match driver.next_timer_wait() {
            Some(wait) if wait.is_zero() => {
                timer_due_now = true;
                None
            }
            Some(wait) => {
                let now = Instant::now();
                let target = now + wait;
                let dl = match next_deadline {
                    Some(prev) => prev.min(target),
                    None => target,
                };
                if now >= dl {
                    timer_due_now = true;
                    None
                } else {
                    Some(dl)
                }
            }
            None => match default_timer_interval {
                Some(interval) => {
                    let now = Instant::now();
                    let dl = next_deadline.unwrap_or(now + interval);
                    if now >= dl {
                        timer_due_now = true;
                        None
                    } else {
                        Some(dl)
                    }
                }
                None => None,
            },
        };

        if timer_due_now {
            next_deadline = None;
            shared.timer_polls.fetch_add(1, Ordering::Release);
            driver.poll_timers();
            let (bp, closed) = drain_locked(&shared, driver.as_ref(), Some(TX_BACKPRESSURE_WAIT));
            if closed || shared.tx_wake.is_stopping() {
                break;
            }
            if bp {
                if shared.tx_wake.wait_for_retry(TX_BACKPRESSURE_RETRY) {
                    break;
                }
                continue;
            }
            if driver.next_timer_wait() == Some(Duration::ZERO) {
                thread::yield_now();
            }
            continue;
        }

        next_deadline = desired_deadline;

        if hit_backpressure {
            let now = Instant::now();
            let wait_until = match next_deadline {
                Some(dl) => dl.min(now + TX_BACKPRESSURE_RETRY),
                None => now + TX_BACKPRESSURE_RETRY,
            };
            let wait_dur = wait_until.saturating_duration_since(now);
            if shared.tx_wake.wait_for_retry(wait_dur) {
                break;
            }
            continue;
        }

        let reason = {
            let mut ctrl = shared
                .tx_wake
                .control
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(dl) = next_deadline {
                shared
                    .tx_deadline_ns
                    .store(shared.nanos_since_epoch(dl), Ordering::SeqCst);
            }
            let reason = loop {
                if ctrl.stop {
                    break WakeReason::Stop;
                }
                if ctrl.tx_pending {
                    ctrl.tx_pending = false;
                    break WakeReason::TxPending;
                }
                match next_deadline {
                    None => {
                        ctrl = shared
                            .tx_wake
                            .cvar
                            .wait(ctrl)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    Some(dl) => {
                        let now = Instant::now();
                        if now >= dl {
                            break WakeReason::TimerElapsed;
                        }
                        let rem = dl.duration_since(now);
                        let (new_ctrl, wait_res) = shared
                            .tx_wake
                            .cvar
                            .wait_timeout(ctrl, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        ctrl = new_ctrl;
                        if ctrl.stop {
                            break WakeReason::Stop;
                        }
                        if ctrl.tx_pending {
                            ctrl.tx_pending = false;
                            break WakeReason::TxPending;
                        }
                        if wait_res.timed_out() || Instant::now() >= dl {
                            break WakeReason::TimerElapsed;
                        }
                    }
                }
            };
            shared.tx_deadline_ns.store(u64::MAX, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            reason
        };

        match reason {
            WakeReason::Stop => break,
            WakeReason::TxPending => {}
            WakeReason::TimerElapsed => {
                next_deadline = None;
                shared.timer_polls.fetch_add(1, Ordering::Release);
                driver.poll_timers();
            }
        }
    }

    // Final non-blocking TX flush so any replies generated before pause/shutdown are delivered
    // without ever blocking shutdown on a stalled switch.
    let _ = drain_locked(&shared, driver.as_ref(), None);
}
