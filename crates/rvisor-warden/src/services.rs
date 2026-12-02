//! Guest networking attached to the sandbox VFS built by [`crate::fs_mount`]: a
//! `NetSubsystem` with `lo`, `/proc/net`, and an optional `eth0` backed by a
//! `rvisor-worker-switch` shared-memory NIC received over a Unix socket.

use std::collections::VecDeque;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_kernel_fs::attr::AttrTree;
use rvisor_kernel_net::addr::JobId as NetJobId;
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::nic::{CapturedFrame, NicFrameMeta as NetMeta};
use rvisor_kernel_table::RegisteredThread;
use rvisor_protocol::JobId;
use rvisor_ring::NicFrameMeta as RingMeta;
use rvisor_worker_switch::{
    ShmNicError, WardenNicDriver, WardenNicPumpConfig, WardenShmNicHandle, WardenShmNicPump,
};

use crate::error::WardenError;
use crate::fs_mount::SandboxFs;

const TIMER_TICK: Duration = Duration::from_millis(5);
const NIC_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Where `eth0`'s shared-memory NIC comes from.
#[derive(Clone, Debug)]
pub enum NicSource {
    /// `--run`: connect here; the peer sends the NIC.
    Connect(PathBuf),
    /// `--control-socket`: the warden never connects out, so the worker connects here
    /// and sends the NIC before its start message. Only a connection from the warden's
    /// parent (the worker that started it) is taken; any other is dropped unread.
    Accept(Arc<UnixListener>),
}

impl NicSource {
    pub fn listen(path: &Path) -> Result<Self, WardenError> {
        let io = |context| move |source| WardenError::Io { context, source };
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).map_err(io("failed to bind --nic-socket"))?;
        listener
            .set_nonblocking(true)
            .map_err(io("failed to configure --nic-socket"))?;
        Ok(Self::Accept(Arc::new(listener)))
    }

    fn stream(&self) -> Result<UnixStream, WardenError> {
        let io = |context| move |source| WardenError::Io { context, source };
        let sock = match self {
            Self::Connect(path) => {
                UnixStream::connect(path).map_err(io("failed to connect --nic-socket"))?
            }
            Self::Accept(listener) => {
                let worker = std::os::unix::process::parent_id();
                let sock = loop {
                    let (sock, _) = listener.accept().map_err(io(
                        "the worker handed over no NIC on --nic-socket before the start",
                    ))?;
                    if rvisor_ring::peer_cred(&sock).is_ok_and(|c| c.pid as u32 == worker) {
                        break sock;
                    }
                };
                sock.set_nonblocking(false)
                    .map_err(io("failed to configure --nic-socket"))?;
                sock
            }
        };
        sock.set_read_timeout(Some(NIC_HANDSHAKE_TIMEOUT))
            .and_then(|()| sock.set_write_timeout(Some(NIC_HANDSHAKE_TIMEOUT)))
            .map_err(io("failed to set --nic-socket timeout"))?;
        Ok(sock)
    }
}

pub(crate) struct NetServices {
    net: Arc<NetSubsystem>,
    _proc_net: (AttrTree, AttrTree),
    timers: TimerThread,
    pump: Option<WardenShmNicPump>,
}

impl NetServices {
    /// `eth0`'s addresses derive from `job_id` exactly as `Switch::register_sandbox`
    /// derives them. With `nic`, receive the switch's shared-memory NIC over it
    /// (`SCM_RIGHTS`, sent by `SharedMemNicPort::send_to_peer`). With no NIC, `eth0` has
    /// no routes, so off-box destinations get `ENETUNREACH`.
    pub(crate) fn attach(
        fs: &SandboxFs,
        thread: &mut RegisteredThread,
        job_id: JobId,
        nic: Option<&NicSource>,
    ) -> Result<Self, WardenError> {
        let net = NetSubsystem::new_default(NetJobId::new(job_id.shard, job_id.sequence));
        net.register_with_vfs(fs.vfs());
        Self::attach_registered(net, fs, thread, nic)
    }

    pub(crate) fn attach_registered(
        net: Arc<NetSubsystem>,
        fs: &SandboxFs,
        thread: &mut RegisteredThread,
        nic: Option<&NicSource>,
    ) -> Result<Self, WardenError> {
        let fs_err = |errno| WardenError::Fs {
            context: "mount /proc/net".into(),
            errno,
        };
        let proc_net = net
            .mount_proc_net(fs.vfs(), thread, fs.fs_ctx())
            .map_err(fs_err)?;

        let pump = match nic {
            None => {
                net.stack().remove_eth0_routes();
                None
            }
            Some(nic) => {
                let handle = thread.while_offline(|| receive_nic(nic))?;
                let driver = Arc::new(NetNicDriver {
                    net: Arc::clone(&net),
                    closed: AtomicBool::new(false),
                    pending_tx: Mutex::new(VecDeque::new()),
                });
                let pump = WardenShmNicPump::spawn(handle, driver, WardenNicPumpConfig::default())
                    .map_err(shm)?;
                net.set_tx_waker(Some(pump.tx_waker()));
                Some(pump)
            }
        };
        let timers = TimerThread::spawn(Arc::clone(&net))?;

        Ok(Self {
            net,
            _proc_net: proc_net,
            timers,
            pump,
        })
    }

    pub(crate) fn net(&self) -> &Arc<NetSubsystem> {
        &self.net
    }

    /// Stop and join the NIC pump and timer threads. Sockets close with the fds.
    pub(crate) fn shutdown(mut self) {
        self.net.set_tx_waker(None);
        self.net.set_timer_waker(None);
        self.timers.stop();
        if let Some(mut pump) = self.pump.take() {
            pump.shutdown();
        }
    }
}

/// Receive the switch's shared-memory NIC from `nic`.
fn receive_nic(nic: &NicSource) -> Result<WardenShmNicHandle, WardenError> {
    WardenShmNicHandle::attach_from_peer_default(&nic.stream()?).map_err(shm)
}

fn shm(e: ShmNicError) -> WardenError {
    WardenError::Internal(format!("guest network: shared-memory NIC: {e}"))
}

/// Bridges `NetSubsystem` to `WardenShmNicPump`. Frames are swapped out of `NetStack`'s TX queue
/// without copying payloads or holding `tx_queue` across shared-memory ring writes or `eventfd`
/// wakeups; any frames the ring refuses stay at the front of `pending_tx` for the next wakeup,
/// and `tx_queue` is only drained again once `pending_tx` empties so total queued frames remain
/// bounded by `TX_QUEUE_MAX_FRAMES`. Timers run on [`TimerThread`], so the pump's TX thread only
/// wakes for TX backpressure.
struct NetNicDriver {
    net: Arc<NetSubsystem>,
    closed: AtomicBool,
    pending_tx: Mutex<VecDeque<CapturedFrame>>,
}

impl NetNicDriver {
    #[allow(clippy::type_complexity)]
    fn emit_pending(
        &self,
        pending: &mut VecDeque<CapturedFrame>,
        emit: &mut dyn FnMut(RingMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> (usize, bool) {
        let mut emitted = 0usize;
        while let Some(frame) = pending.pop_front() {
            let meta = RingMeta::new(frame.meta.flags, frame.meta.gso_mss, frame.meta.payload_len);
            match emit(meta, &frame.bytes) {
                Ok(()) => emitted += 1,
                Err(e) => {
                    if e.is_closed() && !self.closed.swap(true, Ordering::Relaxed) {
                        eprintln!(
                            "rvisor-warden: the switch closed eth0's NIC rings; eth0 sends nothing from now on"
                        );
                    }
                    pending.push_front(frame);
                    return (emitted, true);
                }
            }
        }
        (emitted, false)
    }
}

impl WardenNicDriver for NetNicDriver {
    fn process_rx_batch(&self, frames: &[(RingMeta, &[u8])]) {
        if frames.is_empty() {
            return;
        }
        const STACK_CAP: usize = 64;
        if frames.len() <= STACK_CAP {
            let mut batch = [(NetMeta::new(0, 0, 0), &[][..]); STACK_CAP];
            for (dst, &(m, b)) in batch.iter_mut().zip(frames.iter()) {
                *dst = (NetMeta::new(m.flags, m.gso_mss, m.payload_len), b);
            }
            self.net.process_nic_rx(&batch[..frames.len()]);
        } else {
            let batch: Vec<(NetMeta, &[u8])> = frames
                .iter()
                .map(|&(m, b)| (NetMeta::new(m.flags, m.gso_mss, m.payload_len), b))
                .collect();
            self.net.process_nic_rx(&batch);
        }
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(RingMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut pending = self.pending_tx.lock().unwrap_or_else(|e| e.into_inner());
        let (mut emitted, backpressured) = self.emit_pending(&mut pending, emit);
        if backpressured {
            // Do not drain `NetStack::tx_queue` while the ring is still refusing previously
            // buffered frames, so `TX_QUEUE_MAX_FRAMES` stays enforced under sustained stalls.
            return emitted;
        }

        let _ = self.net.drain_nic_tx_frames(&mut pending);
        let (more, _) = self.emit_pending(&mut pending, emit);
        emitted += more;
        emitted
    }

    fn poll_timers(&self) {}

    fn next_timer_wait(&self) -> Option<Duration> {
        None
    }
}

/// Polls `NetSubsystem` timers (RTO, delayed ACK, TIME_WAIT) for `lo` and `eth0` at their
/// deadlines. With no timer armed it sleeps until a socket operation wakes it, so an idle
/// sandbox has no network wakeups.
struct TimerThread {
    wake: Arc<(Mutex<TimerWake>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct TimerWake {
    stopped: bool,
    kicked: bool,
}

impl TimerThread {
    fn spawn(net: Arc<NetSubsystem>) -> Result<Self, WardenError> {
        let wake = Arc::new((Mutex::new(TimerWake::default()), Condvar::new()));
        let kick = Arc::clone(&wake);
        net.set_timer_waker(Some(Arc::new(move || {
            let (lock, cv) = &*kick;
            lock.lock().unwrap_or_else(|e| e.into_inner()).kicked = true;
            cv.notify_one();
        })));
        let bg = Arc::clone(&wake);
        let handle = thread::Builder::new()
            .name("warden-net-timers".into())
            .spawn(move || {
                let (lock, cv) = &*bg;
                loop {
                    let now = net.now_us();
                    let soon = now + TIMER_TICK.as_micros() as u64;
                    let deadline = match net.next_timer_deadline_us() {
                        Some(d) if d <= soon => Some(d),
                        _ => net.park_timers(),
                    };
                    let mut w = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !w.kicked && !w.stopped {
                        w = match deadline {
                            Some(d) => {
                                let wait = Duration::from_micros(d.saturating_sub(now));
                                cv.wait_timeout(w, wait)
                                    .unwrap_or_else(|e| e.into_inner())
                                    .0
                            }
                            None => cv.wait(w).unwrap_or_else(|e| e.into_inner()),
                        };
                    }
                    if w.stopped {
                        return;
                    }
                    w.kicked = false;
                    drop(w);
                    net.unpark_timers();
                    net.poll_timers();
                }
            })
            .map_err(WardenError::ThreadSpawn)?;
        Ok(Self {
            wake,
            handle: Some(handle),
        })
    }

    fn stop(&mut self) {
        let (lock, cv) = &*self.wake;
        lock.lock().unwrap_or_else(|e| e.into_inner()).stopped = true;
        cv.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for TimerThread {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_net::abi::{AF_INET, IPPROTO_TCP};
    use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig};
    use rvisor_kernel_net::wire::ip::IpAddrBytes;
    use rvisor_ring::RingError;

    #[test]
    fn net_nic_driver_retains_tx_frames_in_fifo_order_across_backpressure() {
        let net = NetSubsystem::new_default(NetJobId::new(1, 42));
        let stack = net.stack();
        let sock = stack.tcp_socket(AF_INET).expect("tcp_socket");
        let _ = stack.tcp_connect(
            sock,
            NetSocketAddr::new(IpAddrBytes::v4(198, 51, 100, 10), 80),
            1_000_000,
        );
        // Second SYN-producing connection so at least 2 frames are queued.
        let sock2 = stack.tcp_socket(AF_INET).expect("tcp_socket 2");
        let _ = stack.tcp_connect(
            sock2,
            NetSocketAddr::new(IpAddrBytes::v4(198, 51, 100, 11), 81),
            1_000_001,
        );
        let _ = (IPPROTO_TCP, TcpConfig::default());

        let driver = NetNicDriver {
            net: Arc::clone(&net),
            closed: AtomicBool::new(false),
            pending_tx: Mutex::new(VecDeque::new()),
        };

        // First drain accepts 1 frame and simulates ring backpressure (`RingError::Full`) on the 2nd.
        let mut first_batch = Vec::new();
        let n1 = driver.drain_tx_batch(&mut |meta, bytes| {
            if first_batch.is_empty() {
                first_batch.push((meta.payload_len, bytes.to_vec()));
                Ok(())
            } else {
                Err(ShmNicError::Ring(RingError::Full))
            }
        });
        assert_eq!(n1, 1);
        assert_eq!(first_batch.len(), 1);

        // Queue a 3rd frame while the ring is still backpressured; repeated drains while full
        // must NOT pull the 3rd frame out of `tx_queue` into `pending_tx` (preserving the
        // `TX_QUEUE_MAX_FRAMES` bound).
        let sock3 = stack.tcp_socket(AF_INET).expect("tcp_socket 3");
        let _ = stack.tcp_connect(
            sock3,
            NetSocketAddr::new(IpAddrBytes::v4(198, 51, 100, 12), 82),
            1_000_002,
        );
        let n_stalled = driver.drain_tx_batch(&mut |_, _| Err(ShmNicError::Ring(RingError::Full)));
        assert_eq!(n_stalled, 0);
        assert_eq!(
            driver.pending_tx.lock().unwrap().len(),
            1,
            "stalled drain must not pull additional frames from tx_queue into pending_tx"
        );

        // Once the ring accepts frames again, drain emits the retained 2nd frame followed by the
        // 3rd frame in strict FIFO order.
        let mut second_batch = Vec::new();
        let n2 = driver.drain_tx_batch(&mut |meta, bytes| {
            second_batch.push((meta.payload_len, bytes.to_vec()));
            Ok(())
        });
        assert_eq!(n2, 2);
        assert_eq!(second_batch.len(), 2);
        assert_ne!(first_batch[0].1, second_batch[0].1);
        assert_ne!(second_batch[0].1, second_batch[1].1);

        // Process empty and small RX batches cleanly without panicking.
        driver.process_rx_batch(&[]);
        let dummy = [0u8; 20];
        let meta = RingMeta::new(0, 0, dummy.len() as u32);
        let small = [(meta, &dummy[..]); 4];
        driver.process_rx_batch(&small);
        let large = vec![(meta, &dummy[..]); 70];
        driver.process_rx_batch(&large);
    }
}
