//! Guest networking attached to the sandbox VFS built by [`crate::fs_mount`]: a
//! `NetSubsystem` with `lo`, `/proc/net`, and an optional `eth0` backed by a
//! `rvisor-worker-switch` shared-memory NIC received over a Unix socket.

use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_kernel_fs::attr::AttrTree;
use rvisor_kernel_net::addr::JobId as NetJobId;
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::nic::{NicFrameMeta as NetMeta, TxFrameSink};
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

/// Bridges `NetSubsystem` to `WardenShmNicPump`. Frames the ring refuses stay on the
/// stack's TX queue. Timers run on [`TimerThread`], so the pump's TX thread only wakes for TX.
struct NetNicDriver {
    net: Arc<NetSubsystem>,
    closed: AtomicBool,
}

type RingEmit<'a> = dyn FnMut(RingMeta, &[u8]) -> Result<(), ShmNicError> + 'a;

struct RingSink<'a> {
    emit: &'a mut RingEmit<'a>,
    scratch: Vec<u8>,
    closed: &'a AtomicBool,
}

impl TxFrameSink for RingSink<'_> {
    fn emit_in_place<F: FnOnce(&mut [u8])>(
        &mut self,
        meta: NetMeta,
        len: usize,
        writer: F,
    ) -> bool {
        self.scratch.resize(len, 0);
        writer(&mut self.scratch);
        let meta = RingMeta::new(meta.flags, meta.gso_mss, meta.payload_len);
        match (self.emit)(meta, &self.scratch) {
            Ok(()) => true,
            Err(e) => {
                if e.is_closed() && !self.closed.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "rvisor-warden: the switch closed eth0's NIC rings; eth0 sends nothing from now on"
                    );
                }
                false
            }
        }
    }
}

impl WardenNicDriver for NetNicDriver {
    fn process_rx_batch(&self, frames: &[(RingMeta, &[u8])]) {
        let batch: Vec<(NetMeta, &[u8])> = frames
            .iter()
            .map(|&(m, b)| (NetMeta::new(m.flags, m.gso_mss, m.payload_len), b))
            .collect();
        self.net.process_nic_rx(&batch);
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(RingMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let mut sink = RingSink {
            emit,
            scratch: Vec::new(),
            closed: &self.closed,
        };
        self.net.drain_nic_tx(&mut sink)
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
