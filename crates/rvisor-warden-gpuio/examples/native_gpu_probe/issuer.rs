//! Who issues the driver ioctls: this process (`Direct`) or a `rvisor-warden-gpuio`
//! broker child (`Broker`). Descriptor numbers are those of the issuing process, so
//! ioctl structs that embed descriptors work unchanged on both.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use rvisor_warden_gpuio::{BrokerClient, BrokerError, BrokerFd};

use crate::sys::{self, Mapping};

pub const ARENA_BASE: u64 = 0x0000_3900_0000_0000;
pub const ARENA_SIZE: usize = 4 * 1024 * 1024;
const NESTED_ALIGN: usize = 64;
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// A pointer field at `ptr_at` inside the ioctl struct that must point at `buf`.
pub struct Nested<'a> {
    pub ptr_at: usize,
    pub buf: &'a mut [u8],
}

pub trait Issuer {
    fn name(&self) -> &'static str;
    fn open(&mut self, path: &str) -> io::Result<i32>;
    fn adopt(&mut self, fd: OwnedFd) -> io::Result<i32>;
    /// A descriptor for `fd` owned by this process, ready to pass over `SCM_RIGHTS`.
    fn export(&self, fd: i32) -> io::Result<OwnedFd>;
    fn ioctl(
        &self,
        fd: i32,
        request: u64,
        arg: &mut [u8],
        nested: Option<Nested<'_>>,
    ) -> io::Result<i32>;
    /// `mmap`s `fd` in the issuing process; `Some` only if this process can read it.
    fn map_in_issuer(&mut self, fd: i32, len: usize) -> io::Result<Option<Mapping>>;
}

#[derive(Default)]
pub struct Direct {
    fds: HashMap<i32, OwnedFd>,
}

impl Issuer for Direct {
    fn name(&self) -> &'static str {
        "direct"
    }

    fn open(&mut self, path: &str) -> io::Result<i32> {
        let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
        self.adopt(file.into())
    }

    fn adopt(&mut self, fd: OwnedFd) -> io::Result<i32> {
        let raw = fd.as_raw_fd();
        self.fds.insert(raw, fd);
        Ok(raw)
    }

    fn export(&self, fd: i32) -> io::Result<OwnedFd> {
        self.fds
            .get(&fd)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EBADF))?
            .try_clone()
    }

    fn ioctl(
        &self,
        fd: i32,
        request: u64,
        arg: &mut [u8],
        nested: Option<Nested<'_>>,
    ) -> io::Result<i32> {
        if let Some(n) = nested {
            let ptr = n.buf.as_mut_ptr() as usize as u64;
            arg[n.ptr_at..n.ptr_at + 8].copy_from_slice(&ptr.to_le_bytes());
        }
        // SAFETY: `arg` holds the struct for `request`; a nested pointer, if any, targets
        // `n.buf`, which outlives this call and is not touched until it returns.
        unsafe { sys::ioctl(fd, request, arg.as_mut_ptr().cast()) }
    }

    fn map_in_issuer(&mut self, fd: i32, len: usize) -> io::Result<Option<Mapping>> {
        Mapping::shared(fd, len, 0, 0).map(Some)
    }
}

pub fn broker_err(e: BrokerError) -> io::Error {
    match e.raw_os_error() {
        Some(errno) => io::Error::from_raw_os_error(errno),
        None => io::Error::other(e.to_string()),
    }
}

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> io::Result<Self> {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-native-probe-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Reaps a spawned child on drop.
pub struct ChildGuard(pub Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A broker child process (this executable re-run with `--broker-child`) and a client.
pub struct Broker {
    pub client: BrokerClient,
    pub use_uds: bool,
    _child: ChildGuard,
    _dir: TempDir,
}

impl Broker {
    pub fn spawn() -> io::Result<Self> {
        let dir = TempDir::new("broker")?;
        let socket = dir.0.join("gpuio.sock");
        let child = Command::new(std::env::current_exe()?)
            .arg("--broker-child")
            .arg("--socket")
            .arg(&socket)
            .args(["--arena-base", &format!("{ARENA_BASE:#x}")])
            .args(["--arena-size", &ARENA_SIZE.to_string()])
            .args(["--workers", "2", "--allow-prefix", "/dev"])
            .stdout(Stdio::piped())
            .spawn()?;
        let mut guard = ChildGuard(Some(child));
        let stdout = guard.0.as_mut().and_then(|c| c.stdout.take());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            if let Some(out) = stdout {
                let _ = BufReader::new(out).read_line(&mut line);
            }
            let _ = tx.send(line);
        });
        let line = rx.recv_timeout(READY_TIMEOUT).unwrap_or_default();
        if !line.starts_with("READY ") {
            return Err(io::Error::other(format!(
                "broker child did not report READY within {READY_TIMEOUT:?}: {line:?}"
            )));
        }
        let client = BrokerClient::connect(&socket).map_err(broker_err)?;
        Ok(Self {
            client,
            use_uds: false,
            _child: guard,
            _dir: dir,
        })
    }
}

impl Issuer for Broker {
    fn name(&self) -> &'static str {
        "broker"
    }

    fn open(&mut self, path: &str) -> io::Result<i32> {
        let fd = self
            .client
            .open_device(path, libc::O_RDWR)
            .map_err(broker_err)?;
        Ok(fd.0 as i32)
    }

    fn adopt(&mut self, fd: OwnedFd) -> io::Result<i32> {
        use std::os::fd::AsFd;
        let bfd = self.client.import_fd(fd.as_fd()).map_err(broker_err)?;
        Ok(bfd.0 as i32)
    }

    fn export(&self, fd: i32) -> io::Result<OwnedFd> {
        self.client
            .export_fd(BrokerFd(fd as u32))
            .map_err(broker_err)
    }

    fn ioctl(
        &self,
        fd: i32,
        request: u64,
        arg: &mut [u8],
        nested: Option<Nested<'_>>,
    ) -> io::Result<i32> {
        let nested_off = arg.len().next_multiple_of(NESTED_ALIGN);
        let total = nested_off + nested.as_ref().map_or(0, |n| n.buf.len());
        let mut lease = self.client.arena().alloc(total).map_err(broker_err)?;
        if let Some(n) = &nested {
            let va = lease.broker_va_at(nested_off).map_err(broker_err)?;
            arg[n.ptr_at..n.ptr_at + 8].copy_from_slice(&va.to_le_bytes());
            lease.write(nested_off, n.buf).map_err(broker_err)?;
        }
        lease.write(0, arg).map_err(broker_err)?;
        let bfd = BrokerFd(fd as u32);
        let res = if self.use_uds {
            self.client
                .ioctl_via_uds(bfd, request, lease.offset() as u64, total as u32)
        } else {
            self.client.ioctl_with_lease(bfd, request, &lease)
        }
        .map_err(broker_err)?;
        lease.read(0, arg).map_err(broker_err)?;
        if let Some(n) = nested {
            lease.read(nested_off, n.buf).map_err(broker_err)?;
        }
        Ok(res.ret)
    }

    fn map_in_issuer(&mut self, fd: i32, len: usize) -> io::Result<Option<Mapping>> {
        let prot = (libc::PROT_READ | libc::PROT_WRITE) as u32;
        let info = self
            .client
            .map_transient(BrokerFd(fd as u32), 0, len as u64, prot)
            .map_err(broker_err)?;
        println!(
            "    broker map_transient ok: broker_va={:#x} len={}",
            info.broker_va, info.len
        );
        Ok(None)
    }
}

/// Runs the broker in this process (the `--broker-child` mode).
pub fn broker_child_main(args: impl Iterator<Item = String>) -> i32 {
    rvisor_warden_gpuio::run_broker_cli(args)
}
