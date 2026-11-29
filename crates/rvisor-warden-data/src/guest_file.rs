//! Guest-visible data file (`/run/rvisor/data`).
//!
//! Each `open(2)` of the file gets its own host Unix-socket connection to the data service
//! (`rvisor-infra-data`, `RVDT` v1). Guest `write(2)` carries request frames, guest `read(2)`
//! returns reply bytes. The file is a byte pipe: frames are validated by the server, not here.
//! Reads block the calling vCPU thread until the server replies (bounded by [`IO_TIMEOUT`]).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, Mount};
use rvisor_kernel_fs::{
    AttrContext, AttrOps, AttrReadMode, AttrTree, MountFlags, PollEvents, Vfs,
};
use rvisor_kernel_table::{Handle, RegisteredThread};

/// Default guest mount point of the data file's directory.
pub const DATA_FILE_DIR: &[u8] = b"/run/rvisor";
/// Guest path of the data file under the default mount point.
pub const DATA_FILE_PATH: &[u8] = b"/run/rvisor/data";
/// Upper bound on any single blocking host read or write.
pub const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Pending bytes at which [`WriteMode::Coalesce`] flushes without waiting for a read.
pub const COALESCE_LIMIT: usize = 256 * 1024;

/// How guest writes reach the host socket.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WriteMode {
    /// One host `write` per guest `write`.
    Forward,
    /// Buffer guest writes; flush on the next read, poll, close, or at [`COALESCE_LIMIT`].
    Coalesce,
}

struct Conn {
    stream: UnixStream,
    pending: Mutex<Vec<u8>>,
}

impl Conn {
    fn flush(&self) -> Result<(), Errno> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.is_empty() {
            return Ok(());
        }
        let res = (&self.stream).write_all(&pending).map_err(io_errno);
        pending.clear();
        res
    }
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
        let stream = UnixStream::connect(&self.socket).map_err(io_errno)?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .and_then(|()| stream.set_write_timeout(Some(IO_TIMEOUT)))
            .map_err(io_errno)?;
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
            let _ = conn.flush();
        }
    }

    fn store(&self, ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        let conn = self.conn(ctx.open_id)?;
        match self.mode {
            WriteMode::Forward => (&conn.stream).write_all(data).map_err(io_errno)?,
            WriteMode::Coalesce => {
                let full = {
                    let mut pending = conn.pending.lock().unwrap_or_else(|e| e.into_inner());
                    pending.extend_from_slice(data);
                    pending.len() >= COALESCE_LIMIT
                };
                if full {
                    conn.flush()?;
                }
            }
        }
        Ok(data.len())
    }

    fn show_chunk(&self, ctx: &AttrContext, _offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        let conn = self.conn(ctx.open_id)?;
        conn.flush()?;
        if buf.is_empty() {
            return Ok(0);
        }
        (&conn.stream).read(buf).map_err(io_errno)
    }

    fn poll_readiness(&self, ctx: &AttrContext) -> PollEvents {
        match self.conn(ctx.open_id).and_then(|c| c.flush()) {
            Ok(()) => PollEvents::IN | PollEvents::OUT,
            Err(_) => PollEvents::ERR,
        }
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

fn io_errno(e: io::Error) -> Errno {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Errno::ETIMEDOUT,
        _ => e.raw_os_error().map_or(Errno::EIO, Errno),
    }
}
