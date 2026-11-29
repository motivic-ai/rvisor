//! NVIDIA device nodes on a real `rvisor-warden-gpuio` broker without an NVIDIA driver:
//! each "device" the proxy opens is one end of a local socket pair imported into the
//! broker, so writing to the other end ([`SocketNvidiaTransport::raise`]) is a host driver
//! event the broker's poll monitor really sees. Every ioctl drains the event (an event
//! dequeue), so readiness is level until the guest acks it, as with `nvidia.ko` event data.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Mutex;

use rvisor_kernel_core::{ExtentRun, Prot};
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::passthrough::{
    BrokerFdId, BrokerTransport, PassthroughError, PollNotifier, TransientMapId, TransientMapping,
};

pub struct SocketNvidiaTransport {
    inner: GpuioBrokerTransport,
    /// Broker fd -> (our end, the imported end kept for draining).
    peers: Mutex<BTreeMap<u32, (UnixStream, UnixStream)>>,
}

impl SocketNvidiaTransport {
    pub fn attach(socket: &Path) -> Self {
        Self {
            inner: GpuioBrokerTransport::attach_active(socket).expect("attach broker"),
            peers: Mutex::new(BTreeMap::new()),
        }
    }

    /// Make the broker descriptor `fd` readable.
    pub fn raise(&self, fd: BrokerFdId) {
        let peers = self.peers.lock().unwrap();
        (&peers[&fd.0].0)
            .write_all(&[1])
            .expect("raise device event");
    }
}

fn io_err(e: std::io::Error) -> PassthroughError {
    PassthroughError::BrokerErrno {
        op: "socket device",
        errno: e.raw_os_error().unwrap_or(5),
    }
}

impl BrokerTransport for SocketNvidiaTransport {
    fn open_device(&self, _path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        let (ours, dev) = UnixStream::pair().map_err(io_err)?;
        dev.set_nonblocking(true).map_err(io_err)?;
        let fd = self.inner.import_borrowed_fd(dev.as_fd())?;
        self.peers.lock().unwrap().insert(fd.0, (ours, dev));
        Ok(fd)
    }

    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        self.peers.lock().unwrap().remove(&fd.0);
        self.inner.close_fd(fd)
    }

    fn ioctl(
        &self,
        fd: BrokerFdId,
        _request: u64,
        _arena_offset: u64,
        _param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        let peers = self.peers.lock().unwrap();
        let mut buf = [0u8; 64];
        while matches!((&peers[&fd.0].1).read(&mut buf), Ok(n) if n > 0) {}
        Ok(0)
    }

    fn import_fd(&self, external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
        self.inner.import_fd(external_fd)
    }

    fn export_fd(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        self.inner.export_fd(fd)
    }

    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        self.inner.map_transient(extent, prot)
    }

    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.inner.unmap_transient(id)
    }

    fn arm_poll(&self, fd: BrokerFdId, events: u32) -> Result<(), PassthroughError> {
        self.inner.arm_poll(fd, events)
    }

    fn take_poll_latch(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        self.inner.take_poll_latch(fd)
    }

    fn poll_notifier(&self) -> Result<Option<Box<dyn PollNotifier>>, PassthroughError> {
        self.inner.poll_notifier()
    }

    fn arena_base(&self) -> u64 {
        self.inner.arena_base()
    }

    fn arena_capacity(&self) -> usize {
        self.inner.arena_capacity()
    }
}
