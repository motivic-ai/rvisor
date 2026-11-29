//! Guest networking attached to the sandbox VFS built by [`crate::fs_mount`]: a
//! `NetSubsystem` with `lo`, `/proc/net`, and an optional `eth0` backed by a
//! `rvisor-worker-switch` shared-memory NIC received over a Unix socket.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_kernel_fs::MountFlags;
use rvisor_kernel_fs::attr::AttrTree;
use rvisor_kernel_net::addr::JobId as NetJobId;
use rvisor_kernel_net::vfs_seam::{NetSubsystem, register_proc_net_attrs};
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

pub(crate) struct NetServices {
    net: Arc<NetSubsystem>,
    _proc_net: (AttrTree, AttrTree),
    timers: TimerThread,
    pump: Option<WardenShmNicPump>,
}

impl NetServices {
    /// `eth0`'s addresses derive from `job_id` exactly as `Switch::register_sandbox`
    /// derives them. With `nic_socket`, connect there and receive the switch's
    /// shared-memory NIC (`SCM_RIGHTS`, sent by `SharedMemNicPort::send_to_peer`).
    pub(crate) fn attach(
        fs: &SandboxFs,
        thread: &RegisteredThread,
        job_id: JobId,
        nic_socket: Option<&Path>,
    ) -> Result<Self, WardenError> {
        let net = NetSubsystem::new_default(NetJobId::new(job_id.shard, job_id.sequence));
        net.register_with_vfs(fs.vfs());
        let proc_net = mount_proc_net(&net, fs, thread)?;

        let pump = match nic_socket {
            None => None,
            Some(path) => {
                let io = |context| move |source| WardenError::Io { context, source };
                let sock =
                    UnixStream::connect(path).map_err(io("failed to connect --nic-socket"))?;
                sock.set_read_timeout(Some(NIC_HANDSHAKE_TIMEOUT))
                    .and_then(|()| sock.set_write_timeout(Some(NIC_HANDSHAKE_TIMEOUT)))
                    .map_err(io("failed to set --nic-socket timeout"))?;
                let handle = WardenShmNicHandle::attach_from_peer_default(&sock).map_err(shm)?;
                let driver = Arc::new(NetNicDriver {
                    net: Arc::clone(&net),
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
        self.timers.stop();
        if let Some(mut pump) = self.pump.take() {
            pump.shutdown();
        }
    }
}

/// `/proc/net` and `/proc/sys/net` over the mountpoints `fs_mount` leaves in `/proc`.
fn mount_proc_net(
    net: &Arc<NetSubsystem>,
    fs: &SandboxFs,
    thread: &RegisteredThread,
) -> Result<(AttrTree, AttrTree), WardenError> {
    let vfs = fs.vfs();
    let fs_err = |context: &'static str| {
        move |errno| WardenError::Fs {
            context: context.into(),
            errno,
        }
    };
    let tree = |name| {
        AttrTree::new(
            Arc::clone(vfs.quiescence()),
            thread,
            name,
            Arc::clone(vfs.attr_store()),
        )
    };
    let proc_net = tree("proc_net").map_err(fs_err("create /proc/net"))?;
    let proc_sys_net = tree("proc_sys_net").map_err(fs_err("create /proc/sys/net"))?;
    register_proc_net_attrs(net, thread, &proc_net, &proc_sys_net)
        .map_err(fs_err("populate /proc/net"))?;
    for (path, t) in [
        (&b"/proc/net"[..], &proc_net),
        (b"/proc/sys/net", &proc_sys_net),
    ] {
        vfs.mount_at(thread, fs.fs_ctx(), path, t.filesystem(), MountFlags::EMPTY)
            .map_err(fs_err("mount /proc/net"))?;
    }
    Ok((proc_net, proc_sys_net))
}

fn shm(e: ShmNicError) -> WardenError {
    WardenError::Internal(format!("guest network: shared-memory NIC: {e}"))
}

/// Bridges `NetSubsystem` to `WardenShmNicPump`. Frames the ring refuses stay on the
/// stack's TX queue. Timers run on [`TimerThread`], so the pump's TX thread only wakes for TX.
struct NetNicDriver {
    net: Arc<NetSubsystem>,
}

type RingEmit<'a> = dyn FnMut(RingMeta, &[u8]) -> Result<(), ShmNicError> + 'a;

struct RingSink<'a> {
    emit: &'a mut RingEmit<'a>,
    scratch: Vec<u8>,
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
        (self.emit)(meta, &self.scratch).is_ok()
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
        };
        self.net.drain_nic_tx(&mut sink)
    }

    fn poll_timers(&self) {}

    fn next_timer_wait(&self) -> Option<Duration> {
        None
    }
}

/// Polls `NetSubsystem` timers (RTO, delayed ACK, TIME_WAIT) for `lo` and `eth0`.
struct TimerThread {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl TimerThread {
    fn spawn(net: Arc<NetSubsystem>) -> Result<Self, WardenError> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let bg = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("warden-net-timers".into())
            .spawn(move || {
                let (lock, cv) = &*bg;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    stopped = cv
                        .wait_timeout(stopped, TIMER_TICK)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                    if !*stopped {
                        drop(stopped);
                        net.poll_timers();
                        stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                    }
                }
            })
            .map_err(WardenError::ThreadSpawn)?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    fn stop(&mut self) {
        let (lock, cv) = &*self.stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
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
