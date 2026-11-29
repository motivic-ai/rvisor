//! Guest-visible data file (`/run/rvisor/data`).
//!
//! Each `open(2)` of the file gets its own host Unix-socket connection to the data service
//! (`rvisor-infra-data`, `RVDT` v1). Guest `write(2)` carries request frames, guest `read(2)`
//! returns reply bytes. The file is a byte pipe: frames are validated by the server, not here.
//! `O_NONBLOCK` is honoured per call; a blocking read waits for the server's reply.
//!
//! Known gaps, each needing a kernel seam:
//! - A blocking read or write waits inside the host `recv`/`send` while the guest thread is
//!   still online in its quiescence domain (`Vfs::with_pinned_file_ops` holds a pin across
//!   `FileOps::read`). A long wait (`FutureAwait`, `LockAcquire`, a waiting `QueueGet`)
//!   stalls reclamation for the whole domain, and a guest signal cannot interrupt it.
//!   [`IO_TIMEOUT`] bounds the wait; on expiry the call fails with `EAGAIN`, as a Linux
//!   socket with `SO_RCVTIMEO`/`SO_SNDTIMEO` does.
//! - `poll_readiness` reports the socket's state at the time of the call, but there is no
//!   wait queue, so a blocked `poll`/`epoll` is not woken when a reply arrives.
//! - `pread(2)` reads the stream like `read(2)` and `lseek(2)` succeeds; Linux fails both
//!   with `ESPIPE` on a socket.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{RecvFlags, SendFlags, recv, send};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, Mount};
use rvisor_kernel_fs::{
    AttrContext, AttrOps, AttrReadMode, AttrTree, MountFlags, OpenFlags, PollEvents, Vfs,
};
use rvisor_kernel_table::{Handle, RegisteredThread};

/// Default guest mount point of the data file's directory.
pub const DATA_FILE_DIR: &[u8] = b"/run/rvisor";
/// Guest path of the data file under the default mount point.
pub const DATA_FILE_PATH: &[u8] = b"/run/rvisor/data";
/// Upper bound on any single blocking host read or write.
pub const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Pending bytes at which [`WriteMode::Coalesce`] flushes before buffering more.
pub const COALESCE_LIMIT: usize = 256 * 1024;

/// How guest writes reach the host socket.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WriteMode {
    /// One host `send` per guest `write`.
    Forward,
    /// Buffer guest writes; flush on the next read, poll, close, or at [`COALESCE_LIMIT`].
    Coalesce,
}

struct Conn {
    stream: UnixStream,
    pending: Mutex<Vec<u8>>,
}

impl Conn {
    fn pending(&self) -> MutexGuard<'_, Vec<u8>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Send `pending` until empty; unsent bytes stay buffered on error (`EAGAIN` when `nonblock`).
fn drain(stream: &UnixStream, pending: &mut Vec<u8>, nonblock: bool) -> Result<(), Errno> {
    while !pending.is_empty() {
        let n = send_once(stream, pending, nonblock)?;
        pending.drain(..n);
    }
    Ok(())
}

fn send_once(stream: &UnixStream, data: &[u8], nonblock: bool) -> Result<usize, Errno> {
    let mut flags = SendFlags::NOSIGNAL;
    if nonblock {
        flags |= SendFlags::DONTWAIT;
    }
    send(stream, data, flags).map_err(errno)
}

fn recv_once(stream: &UnixStream, buf: &mut [u8], nonblock: bool) -> Result<usize, Errno> {
    let flags = if nonblock {
        RecvFlags::DONTWAIT
    } else {
        RecvFlags::empty()
    };
    recv(stream, buf, flags).map(|(n, _)| n).map_err(errno)
}

fn errno(e: rustix::io::Errno) -> Errno {
    Errno(e.raw_os_error())
}

fn nonblock(ctx: &AttrContext) -> bool {
    ctx.flags.contains(OpenFlags::NONBLOCK)
}

/// [`AttrOps`] node backing the guest data file; one host connection per open file description.
pub struct DataFile {
    socket: PathBuf,
    mode: WriteMode,
    conns: RwLock<HashMap<u64, Arc<Conn>>>,
}

impl DataFile {
    /// Data file forwarding to the `rvisor-infra-data` Unix socket at `socket`.
    pub fn new(socket: impl Into<PathBuf>, mode: WriteMode) -> Arc<Self> {
        Arc::new(Self {
            socket: socket.into(),
            mode,
            conns: RwLock::new(HashMap::new()),
        })
    }

    pub fn mode(&self) -> WriteMode {
        self.mode
    }

    /// Number of guest open file descriptions holding a host connection.
    pub fn open_count(&self) -> usize {
        self.conns.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn conn(&self, open_id: u64) -> Result<Arc<Conn>, Errno> {
        self.conns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&open_id)
            .cloned()
            .ok_or(Errno::EBADF)
    }
}

impl AttrOps for DataFile {
    fn mode(&self) -> u32 {
        0o666
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::Streaming
    }

    fn on_open(&self, ctx: &AttrContext) -> Result<(), Errno> {
        let io = |e: std::io::Error| e.raw_os_error().map_or(Errno::EIO, Errno);
        let stream = UnixStream::connect(&self.socket).map_err(io)?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .and_then(|()| stream.set_write_timeout(Some(IO_TIMEOUT)))
            .map_err(io)?;
        let conn = Arc::new(Conn {
            stream,
            pending: Mutex::new(Vec::new()),
        });
        self.conns
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ctx.open_id, conn);
        Ok(())
    }

    fn on_close(&self, ctx: &AttrContext) {
        let conn = self
            .conns
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ctx.open_id);
        if let Some(conn) = conn {
            let _ = drain(&conn.stream, &mut conn.pending(), false);
        }
    }

    fn store(&self, ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        let conn = self.conn(ctx.open_id)?;
        match self.mode {
            WriteMode::Forward => send_once(&conn.stream, data, nonblock(ctx)),
            WriteMode::Coalesce => {
                let mut pending = conn.pending();
                if pending.len() >= COALESCE_LIMIT {
                    drain(&conn.stream, &mut pending, nonblock(ctx))?;
                }
                pending.extend_from_slice(data);
                Ok(data.len())
            }
        }
    }

    fn show_chunk(&self, ctx: &AttrContext, _offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        let conn = self.conn(ctx.open_id)?;
        let nonblock = nonblock(ctx);
        match drain(&conn.stream, &mut conn.pending(), nonblock) {
            Ok(()) => {}
            Err(Errno::EAGAIN) if nonblock => {}
            Err(e) => return Err(e),
        }
        if buf.is_empty() {
            return Ok(0);
        }
        recv_once(&conn.stream, buf, nonblock)
    }

    fn poll_readiness(&self, ctx: &AttrContext) -> PollEvents {
        let Ok(conn) = self.conn(ctx.open_id) else {
            return PollEvents::ERR;
        };
        let backlog = {
            let mut pending = conn.pending();
            let _ = drain(&conn.stream, &mut pending, true);
            pending.len() >= COALESCE_LIMIT
        };
        let mut fds = [PollFd::new(&conn.stream, PollFlags::IN | PollFlags::OUT)];
        let now = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if poll(&mut fds, Some(&now)).is_err() {
            return PollEvents::ERR;
        }
        let mut ev = PollEvents(
            fds[0].revents().bits() as u32
                & (PollEvents::IN.0 | PollEvents::OUT.0 | PollEvents::ERR.0 | PollEvents::HUP.0),
        );
        if backlog {
            ev.0 &= !PollEvents::OUT.0;
        }
        ev
    }
}

/// Mount a fresh attribute tree holding `file` as `data` at `dir` (created if missing).
///
/// Returns the tree (keep it alive as long as the mount) and the mount handle.
pub fn mount_data_file(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    dir: &[u8],
    file: Arc<DataFile>,
) -> Result<(AttrTree, Handle<Mount>), Errno> {
    let mut prefix = Vec::with_capacity(dir.len());
    for comp in dir.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
        prefix.push(b'/');
        prefix.extend_from_slice(comp);
        match vfs.mkdir(thread, fs_ctx, &prefix, 0o755) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(e),
        }
    }
    let tree = AttrTree::new(
        Arc::clone(vfs.quiescence()),
        thread,
        "rvisor-data",
        Arc::clone(vfs.attr_store()),
    )?;
    tree.add_file(thread, b"/data", file)?;
    let mount = vfs.mount_at(
        thread,
        fs_ctx,
        dir,
        tree.filesystem(),
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
    )?;
    Ok((tree, mount))
}
