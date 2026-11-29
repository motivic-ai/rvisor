//! High-throughput pipelined binary `RVDT` v1 TCP/Unix server, background reaper/sync worker,
//! and drop-draining [`DataServerHandle`].

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::error::{DataError, StatusCode};
use crate::proto::{
    BinWriter, FLAG_CANCEL, FRAME_HEADER_LEN, FrameHeader, Opcode, RawFrameHeader, write_frame,
    write_raw_error_frame,
};
use crate::service::DataService;

const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(5);
const IDLE_READ_TIMEOUT: Duration = Duration::from_millis(100);
const ACTIVE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const REAPER_INTERVAL: Duration = Duration::from_millis(25);
const IO_BUF_CAPACITY: usize = 256 * 1024;

/// Requested listen endpoint parsed from `--listen`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ListenEndpoint {
    Tcp(String),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl ListenEndpoint {
    /// Parse a `--listen` specification into a TCP or Unix domain socket endpoint.
    pub fn parse(spec: &str) -> Result<Self, DataError> {
        if spec.is_empty() {
            return Err(DataError::InvalidArgument(
                "--listen endpoint cannot be empty".into(),
            ));
        }
        #[cfg(unix)]
        {
            if let Some(path) = spec.strip_prefix("unix://") {
                return Ok(Self::Unix(PathBuf::from(path)));
            }
            if let Some(path) = spec.strip_prefix("unix:") {
                return Ok(Self::Unix(PathBuf::from(path)));
            }
            if spec.starts_with('/') || spec.starts_with("./") {
                return Ok(Self::Unix(PathBuf::from(spec)));
            }
        }
        Ok(Self::Tcp(spec.to_owned()))
    }
}

/// Concrete bound listener address reported by [`DataServer::bound_addr`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BoundAddress {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl fmt::Display for BoundAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "{addr}"),
            #[cfg(unix)]
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
        }
    }
}

enum Listener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(UnixListener, PathBuf),
}

/// Pipelined binary `RVDT` v1 server exposing a [`DataService`] over TCP or Unix domain sockets.
pub struct DataServer {
    listener: Listener,
    bound: BoundAddress,
    service: Arc<DataService>,
}

impl DataServer {
    /// Bind a listener on `endpoint` backed by `service`.
    pub fn bind(endpoint: ListenEndpoint, service: Arc<DataService>) -> Result<Self, DataError> {
        match endpoint {
            ListenEndpoint::Tcp(addr_str) => {
                let listener = TcpListener::bind(&addr_str)?;
                let local = listener.local_addr()?;
                listener.set_nonblocking(true)?;
                Ok(Self {
                    listener: Listener::Tcp(listener),
                    bound: BoundAddress::Tcp(local),
                    service,
                })
            }
            #[cfg(unix)]
            ListenEndpoint::Unix(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                if path.exists() {
                    let _ = fs::remove_file(&path);
                }
                let listener = UnixListener::bind(&path)?;
                listener.set_nonblocking(true)?;
                Ok(Self {
                    listener: Listener::Unix(listener, path.clone()),
                    bound: BoundAddress::Unix(path),
                    service,
                })
            }
        }
    }

    /// Return the actual bound address (resolving ephemeral TCP port `0`).
    pub fn bound_addr(&self) -> &BoundAddress {
        &self.bound
    }

    /// Atomically write [`Self::bound_addr`] to `path` via temp file + `sync_all` + `rename`.
    pub fn write_addr_file(&self, path: &Path) -> Result<(), DataError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let pid = std::process::id();
        let tmp = loop {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!(".data-addr.tmp-{pid}-{n}"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(mut f) => {
                    writeln!(f, "{}", self.bound)?;
                    f.sync_all()?;
                    break candidate;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(DataError::Io(e.to_string())),
            }
        };
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Run the accept loop and background reaper until `stop` becomes `true`.
    pub fn serve_until(self, stop: Arc<AtomicBool>) -> Result<(), DataError> {
        let reaper_svc = Arc::clone(&self.service);
        let reaper_stop = Arc::clone(&stop);
        let reaper = spawn_reaper_thread(reaper_svc, reaper_stop);
        let res = run_accept_loop(self.listener, Arc::clone(&self.service), Arc::clone(&stop));
        stop.store(true, Ordering::SeqCst);
        self.service.signal_shutdown();
        let _ = reaper.join();
        res
    }

    /// Run the server indefinitely on the current thread.
    pub fn serve_forever(self) -> Result<(), DataError> {
        self.serve_until(Arc::new(AtomicBool::new(false)))
    }

    /// Spawn the server and background reaper onto dedicated threads, returning a RAII handle
    /// that drains and stops cleanly on [`Drop`].
    pub fn spawn(self) -> DataServerHandle {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let bound = self.bound.clone();
        let service = Arc::clone(&self.service);
        let join = thread::Builder::new()
            .name("rvisor-data-server".into())
            .spawn(move || {
                let _ = self.serve_until(stop_bg);
            })
            .expect("spawn data server thread");
        DataServerHandle {
            bound,
            service,
            stop,
            join: Some(join),
        }
    }
}

/// RAII handle to a running background [`DataServer`] that shuts down cleanly on drop.
pub struct DataServerHandle {
    bound: BoundAddress,
    service: Arc<DataService>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl DataServerHandle {
    pub fn bound_addr(&self) -> &BoundAddress {
        &self.bound
    }

    pub fn service(&self) -> &Arc<DataService> {
        &self.service
    }

    /// Signal the server to stop, wake blocked waiters, and join worker threads.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.service.signal_shutdown();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for DataServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn spawn_reaper_thread(service: Arc<DataService>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::Builder::new()
        .name("rvisor-data-reaper".into())
        .spawn(move || {
            let mut sync_ticks = 0u32;
            while !stop.load(Ordering::Relaxed) && !service.is_shutdown() {
                service.tick_reaper();
                sync_ticks = sync_ticks.wrapping_add(1);
                if service.has_remote_regions() && sync_ticks.is_multiple_of(2) {
                    service.sync_cross_region_once();
                }
                thread::sleep(REAPER_INTERVAL);
            }
        })
        .expect("spawn data reaper thread")
}

fn run_accept_loop(
    listener: Listener,
    service: Arc<DataService>,
    stop: Arc<AtomicBool>,
) -> Result<(), DataError> {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        match &listener {
            Listener::Tcp(tcp) => match tcp.accept() {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_nodelay(true);
                    let svc = Arc::clone(&service);
                    let stop_conn = Arc::clone(&stop);
                    if let Ok(h) = thread::Builder::new()
                        .name("rvisor-data-conn".into())
                        .spawn(move || handle_connection(ConnStream::Tcp(stream), svc, stop_conn))
                    {
                        workers.push(h);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(ACCEPT_POLL_SLEEP);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(DataError::Io(e.to_string())),
            },
            #[cfg(unix)]
            Listener::Unix(unix, _) => match unix.accept() {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nonblocking(false);
                    let svc = Arc::clone(&service);
                    let stop_conn = Arc::clone(&stop);
                    if let Ok(h) = thread::Builder::new()
                        .name("rvisor-data-conn".into())
                        .spawn(move || handle_connection(ConnStream::Unix(stream), svc, stop_conn))
                    {
                        workers.push(h);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(ACCEPT_POLL_SLEEP);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(DataError::Io(e.to_string())),
            },
        }
        workers.retain(|h| !h.is_finished());
    }

    #[cfg(unix)]
    if let Listener::Unix(_, path) = listener {
        let _ = fs::remove_file(path);
    }

    for h in workers {
        let _ = h.join();
    }
    Ok(())
}

enum ConnStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl ConnStream {
    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Tcp(s) => Ok(Self::Tcp(s.try_clone()?)),
            #[cfg(unix)]
            Self::Unix(s) => Ok(Self::Unix(s.try_clone()?)),
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(dur),
        }
    }
}

impl Read for ConnStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for ConnStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

fn read_header_interruptible(
    reader: &mut BufReader<ConnStream>,
    stop: &AtomicBool,
) -> Result<Option<[u8; FRAME_HEADER_LEN]>, DataError> {
    let mut hdr = [0u8; FRAME_HEADER_LEN];
    let mut off = 0usize;
    let mut mid_frame_timeouts = 0u32;
    while off < FRAME_HEADER_LEN {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match reader.read(&mut hdr[off..]) {
            Ok(0) => {
                if off == 0 {
                    return Ok(None);
                }
                return Err(DataError::InvalidFrame(format!(
                    "unexpected EOF after {off} header bytes"
                )));
            }
            Ok(n) => {
                off += n;
                mid_frame_timeouts = 0;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if off == 0 {
                    continue;
                }
                mid_frame_timeouts += 1;
                if mid_frame_timeouts > 100 {
                    return Err(DataError::Timeout("timed out reading frame header".into()));
                }
            }
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    Ok(Some(hdr))
}

fn read_payload_interruptible(
    reader: &mut BufReader<ConnStream>,
    buf: &mut [u8],
    stop: &AtomicBool,
) -> Result<(), DataError> {
    let mut off = 0usize;
    let mut timeouts = 0u32;
    while off < buf.len() {
        if stop.load(Ordering::Relaxed) {
            return Err(DataError::Draining("server shutting down".into()));
        }
        match reader.read(&mut buf[off..]) {
            Ok(0) => {
                return Err(DataError::InvalidFrame(
                    "unexpected EOF reading frame payload".into(),
                ));
            }
            Ok(n) => {
                off += n;
                timeouts = 0;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                timeouts += 1;
                if timeouts > 100 {
                    return Err(DataError::Timeout("timed out reading frame payload".into()));
                }
            }
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    Ok(())
}

fn may_block(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::RingFetch
            | Opcode::QueueGet
            | Opcode::LockAcquire
            | Opcode::FutureAwait
            | Opcode::FutureSubscribe
    )
}

fn handle_connection(stream: ConnStream, service: Arc<DataService>, stop: Arc<AtomicBool>) {
    let _ = stream.set_read_timeout(Some(IDLE_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(ACTIVE_WRITE_TIMEOUT));
    let Ok(write_stream) = stream.try_clone() else {
        return;
    };

    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, stream);
    let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, write_stream);
    let mut req_payload = Vec::with_capacity(64 * 1024);
    let mut resp_writer = BinWriter::with_capacity(64 * 1024);
    let mut err_writer = BinWriter::with_capacity(512);

    while !stop.load(Ordering::Relaxed) {
        let hdr_bytes = match read_header_interruptible(&mut reader, &stop) {
            Ok(Some(b)) => b,
            Ok(None) => break,
            Err(err) => {
                let _ = write_raw_error_frame(&mut writer, 0, 0, &err, &mut err_writer);
                let _ = writer.flush();
                break;
            }
        };

        let raw = RawFrameHeader::decode(&hdr_bytes);
        if let Err(err) = raw.check_framing() {
            // Magic mismatch or payload_len > 16 MiB: reject BEFORE allocating payload buffer!
            let _ = write_raw_error_frame(
                &mut writer,
                raw.opcode,
                raw.stream_id,
                &err,
                &mut err_writer,
            );
            let _ = writer.flush();
            break;
        }

        let payload_len = raw.payload_len as usize;
        req_payload.clear();
        req_payload.resize(payload_len, 0);
        if payload_len > 0
            && let Err(err) = read_payload_interruptible(&mut reader, &mut req_payload, &stop)
        {
            let _ = write_raw_error_frame(
                &mut writer,
                raw.opcode,
                raw.stream_id,
                &err,
                &mut err_writer,
            );
            let _ = writer.flush();
            break;
        }

        let hdr = match raw.validate(false) {
            Ok(h) => h,
            Err(err) => {
                // Framing was valid so the stream stays aligned after returning InvalidFrame.
                if write_raw_error_frame(
                    &mut writer,
                    raw.opcode,
                    raw.stream_id,
                    &err,
                    &mut err_writer,
                )
                .is_err()
                {
                    break;
                }
                if reader.buffer().is_empty() && writer.flush().is_err() {
                    break;
                }
                continue;
            }
        };

        // Flush any buffered pipelined responses before parking on a blocking long-poll op.
        if may_block(hdr.opcode) && !writer.buffer().is_empty() && writer.flush().is_err() {
            break;
        }

        if (hdr.flags & FLAG_CANCEL) != 0 && hdr.opcode != Opcode::CancelStream {
            service.cancel_stream(hdr.stream_id);
            let err = DataError::Cancelled(format!("stream {} cancelled", hdr.stream_id));
            if write_raw_error_frame(
                &mut writer,
                hdr.opcode as u16,
                hdr.stream_id,
                &err,
                &mut err_writer,
            )
            .is_err()
            {
                break;
            }
            if reader.buffer().is_empty() && writer.flush().is_err() {
                break;
            }
            continue;
        }

        let (result, recycled_buf) = service.dispatch_frame(
            hdr.opcode,
            hdr.flags,
            hdr.stream_id,
            req_payload,
            &mut resp_writer,
        );
        req_payload = recycled_buf;

        let write_res = match result {
            Ok(()) => {
                let payload = resp_writer.as_slice();
                let resp_hdr = FrameHeader::response(
                    hdr.opcode,
                    StatusCode::Ok,
                    hdr.stream_id,
                    payload.len() as u32,
                );
                write_frame(&mut writer, &resp_hdr, payload)
            }
            Err(err) => write_raw_error_frame(
                &mut writer,
                hdr.opcode as u16,
                hdr.stream_id,
                &err,
                &mut err_writer,
            ),
        };
        if write_res.is_err() {
            break;
        }

        // Smart pipelined flush: flush immediately when no further request bytes are buffered,
        // otherwise batch-write multiple pipelined responses in one write syscall!
        if reader.buffer().is_empty() && writer.flush().is_err() {
            break;
        }
    }

    let _ = writer.flush();
}
