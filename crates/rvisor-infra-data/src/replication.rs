//! Cross-region client pool (`SyncDictDelta`, `SyncCounterDelta`, and `Global` home-region
//! forwarding). Replication within a region is Raft (`crate::raft_log`).

use std::collections::HashMap;
use std::io::Write;
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, StreamOwned};
use rustls_pki_types::ServerName;

use crate::error::{DataError, StatusCode};
use crate::proto::{
    BinReader, BinWriter, CounterDeltaSlot, DictDeltaEntry, FrameHeader, Opcode,
    decode_error_payload, read_raw_frame, write_frame,
};
use crate::ring::MAX_LONG_POLL_WAIT_MS;
use crate::tls::{
    BufferedConn, complete_client_handshake, default_tls_server_name, shutdown_client_tls,
};

const PEER_IO_TIMEOUT: Duration = Duration::from_secs(5);
const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_POOLED_CONNS_PER_REGION: usize = 16;

/// Returns `true` ONLY for strictly idempotent opcodes that are safe to retry after request bytes
/// have been written to a socket. Mutating or cursor-advancing opcodes MUST NEVER be retried
/// after writing!
pub const fn is_retryable_opcode(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::Hello
            | Opcode::Ping
            | Opcode::ListObjects
            | Opcode::RingStats
            | Opcode::RingSeek
            | Opcode::QueueStats
            | Opcode::QueueStatsV2
            | Opcode::DictGet
            | Opcode::DictKeys
            | Opcode::DictLen
            | Opcode::CounterGet
            | Opcode::LockCheck
            | Opcode::FutureAwait
            | Opcode::SyncDictDelta
            | Opcode::SyncCounterDelta
    )
}

/// Extract `wait_ms` from long-poll request payloads so forwarded RPCs never prematurely time out.
pub fn extract_wait_ms(opcode: Opcode, payload: &[u8]) -> u32 {
    let mut r = BinReader::new(payload);
    let parsed: Result<u32, DataError> = match opcode {
        Opcode::RingFetch => (|| {
            let _object_id = r.read_u64()?;
            let _reader_id = r.read_str_slice()?;
            let _from_seq = r.read_u64()?;
            let _max_items = r.read_u32()?;
            let _max_bytes = r.read_u32()?;
            r.read_u32()
        })(),
        Opcode::QueueGet => (|| {
            let _object_id = r.read_u64()?;
            let _consumer_id = r.read_str_slice()?;
            let _max_items = r.read_u32()?;
            r.read_u32()
        })(),
        Opcode::LockAcquire => (|| {
            let _object_id = r.read_u64()?;
            let _holder_id = r.read_str_slice()?;
            let _mode = r.read_u8()?;
            let _ttl_ms = r.read_u64()?;
            r.read_u32()
        })(),
        Opcode::FutureAwait => (|| {
            let _object_id = r.read_u64()?;
            let _read_token = r.read_u128()?;
            r.read_u32()
        })(),
        Opcode::FutureSubscribe => (|| {
            let _object_id = r.read_u64()?;
            let _read_token = r.read_u128()?;
            let _subscriber_id = r.read_str_slice()?;
            r.read_u32()
        })(),
        _ => Ok(0),
    };
    parsed.unwrap_or(0)
}

/// Compute per-call socket read timeout (`max(5s, clamped_wait_ms + 5s)`).
pub fn read_timeout_for_request(opcode: Opcode, payload: &[u8]) -> Duration {
    let wait_ms = extract_wait_ms(opcode, payload).min(MAX_LONG_POLL_WAIT_MS);
    PEER_IO_TIMEOUT.max(Duration::from_millis(u64::from(wait_ms)) + PEER_IO_TIMEOUT)
}

/// Bidirectional stream transport used by replication & cross-region clients.
enum PeerTransport {
    Tcp(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl PeerTransport {
    fn connect(
        addr: &str,
        tls_config: Option<&Arc<ClientConfig>>,
        server_name: &ServerName<'static>,
    ) -> Result<Self, DataError> {
        #[cfg(unix)]
        if let Some(path) = addr
            .strip_prefix("unix://")
            .or_else(|| addr.strip_prefix("unix:"))
        {
            if tls_config.is_some() {
                return Err(DataError::InvalidArgument(
                    "TLS is only supported for TCP peer addresses".into(),
                ));
            }
            let stream = UnixStream::connect(path)?;
            let _ = stream.set_read_timeout(Some(PEER_IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(PEER_IO_TIMEOUT));
            return Ok(Self::Unix(stream));
        }
        use std::net::ToSocketAddrs;
        let sock_addr = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| DataError::InvalidArgument(format!("cannot resolve peer '{addr}'")))?;
        let stream = TcpStream::connect_timeout(&sock_addr, PEER_CONNECT_TIMEOUT)?;
        let _ = stream.set_nodelay(true);
        if let Some(cfg) = tls_config {
            let tls_stream = complete_client_handshake(
                Arc::clone(cfg),
                server_name.clone(),
                stream,
                PEER_IO_TIMEOUT,
            )?;
            let _ = tls_stream.sock.set_read_timeout(Some(PEER_IO_TIMEOUT));
            let _ = tls_stream.sock.set_write_timeout(Some(PEER_IO_TIMEOUT));
            return Ok(Self::Tls(Box::new(tls_stream)));
        }
        let _ = stream.set_read_timeout(Some(PEER_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(PEER_IO_TIMEOUT));
        Ok(Self::Tcp(stream))
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            Self::Tls(s) => s.sock.set_read_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn shutdown_tls(&mut self) {
        if let Self::Tls(s) = self {
            shutdown_client_tls(s);
        }
    }
}

impl std::io::Read for PeerTransport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for PeerTransport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Tls(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

/// Persistent `RVDT` connection with auto-reconnect for peer replication or cross-region RPCs.
struct PersistentRpcConn {
    addr: String,
    tls_config: Option<Arc<ClientConfig>>,
    server_name: ServerName<'static>,
    io: Option<BufferedConn<PeerTransport>>,
    next_stream_id: u64,
    read_buf: Vec<u8>,
}

impl PersistentRpcConn {
    fn new(
        addr: String,
        tls_config: Option<Arc<ClientConfig>>,
        server_name: ServerName<'static>,
    ) -> Self {
        Self {
            addr,
            tls_config,
            server_name,
            io: None,
            next_stream_id: 1,
            read_buf: Vec::with_capacity(64 * 1024),
        }
    }

    fn is_connected(&self) -> bool {
        self.io.is_some()
    }

    fn disconnect(&mut self) {
        if let Some(mut io) = self.io.take() {
            io.get_mut().shutdown_tls();
        }
    }

    fn ensure_connected(&mut self) -> Result<(), DataError> {
        if self.io.is_none() {
            let t =
                PeerTransport::connect(&self.addr, self.tls_config.as_ref(), &self.server_name)?;
            self.io = Some(BufferedConn::new(t, 64 * 1024, 64 * 1024));
        }
        Ok(())
    }

    fn set_read_timeout(&mut self, timeout: Duration) {
        if let Some(ref io) = self.io {
            let _ = io.get_ref().set_read_timeout(Some(timeout));
        }
    }

    fn call_raw_with_timeout(
        &mut self,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
        read_timeout: Duration,
    ) -> Result<(FrameHeader, Vec<u8>), DataError> {
        let retryable = is_retryable_opcode(opcode);
        let mut last_err = None;
        for attempt in 0..2 {
            if let Err(e) = self.ensure_connected() {
                last_err = Some(e);
                self.disconnect();
                if attempt == 0 {
                    continue;
                }
                break;
            }
            self.set_read_timeout(read_timeout);
            let sid = self.next_stream_id;
            self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
            let req_hdr = FrameHeader::request(opcode, flags, sid, payload.len() as u32);

            let io = self.io.as_mut().unwrap();
            let mut bytes_written = false;
            let io_res = (|| -> Result<(FrameHeader, Vec<u8>), DataError> {
                bytes_written = true;
                write_frame(io, &req_hdr, payload)?;
                io.flush()?;
                let Some(raw) = read_raw_frame(io, &mut self.read_buf)? else {
                    return Err(DataError::Io("peer closed connection".into()));
                };
                let hdr = raw.validate(true)?;
                if hdr.status != StatusCode::Ok {
                    return Err(decode_error_payload(hdr.status, &self.read_buf));
                }
                Ok((hdr, self.read_buf.clone()))
            })();

            match io_res {
                Ok(res) => return Ok(res),
                Err(DataError::Io(msg)) if attempt == 0 && (!bytes_written || retryable) => {
                    last_err = Some(DataError::Io(msg));
                    self.disconnect();
                }
                Err(err) => {
                    if matches!(
                        err,
                        DataError::Io(_) | DataError::InvalidFrame(_) | DataError::Draining(_)
                    ) {
                        self.disconnect();
                    }
                    return Err(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| DataError::Io("peer RPC failed".into())))
    }
}

struct RegionConnPool {
    addr: String,
    tls_config: Option<Arc<ClientConfig>>,
    server_name: ServerName<'static>,
    idle: Mutex<Vec<PersistentRpcConn>>,
}

impl RegionConnPool {
    fn new(
        addr: String,
        tls_config: Option<Arc<ClientConfig>>,
        server_name: ServerName<'static>,
    ) -> Self {
        Self {
            addr,
            tls_config,
            server_name,
            idle: Mutex::new(Vec::with_capacity(MAX_POOLED_CONNS_PER_REGION)),
        }
    }

    fn checkout(&self) -> PersistentRpcConn {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.pop().unwrap_or_else(|| {
            PersistentRpcConn::new(
                self.addr.clone(),
                self.tls_config.clone(),
                self.server_name.clone(),
            )
        })
    }

    fn checkin(&self, mut conn: PersistentRpcConn) {
        if !conn.is_connected() {
            return;
        }
        conn.set_read_timeout(PEER_IO_TIMEOUT);
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < MAX_POOLED_CONNS_PER_REGION {
            idle.push(conn);
        }
    }
}

/// Pool of persistent `RVDT` connections (up to 16 per remote region) for cross-region CRDT delta
/// synchronization and `Global` home-leader forwarding without head-of-line blocking.
pub struct RemoteRegionPool {
    regions: HashMap<String, Arc<RegionConnPool>>,
}

impl std::fmt::Debug for RemoteRegionPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRegionPool")
            .field("regions", &self.regions.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl RemoteRegionPool {
    pub fn new(remote_regions: HashMap<String, String>) -> Self {
        Self::new_with_tls(remote_regions, None, None)
    }

    /// Construct a [`RemoteRegionPool`] with optional TLS 1.3 / mTLS (`rvisor-infra-svid`)
    /// client credentials for cross-region links.
    pub fn new_with_tls(
        remote_regions: HashMap<String, String>,
        tls_config: Option<Arc<ClientConfig>>,
        server_name: Option<ServerName<'static>>,
    ) -> Self {
        let server_name = server_name.unwrap_or_else(default_tls_server_name);
        let mut regions = HashMap::with_capacity(remote_regions.len());
        for (name, addr) in remote_regions {
            regions.insert(
                name,
                Arc::new(RegionConnPool::new(
                    addr,
                    tls_config.clone(),
                    server_name.clone(),
                )),
            );
        }
        Self { regions }
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    pub fn region_names(&self) -> Vec<String> {
        self.regions.keys().cloned().collect()
    }

    pub fn has_region(&self, name: &str) -> bool {
        self.regions.contains_key(name)
    }

    /// Forward an arbitrary `RVDT` request frame to `region_name` using a pooled connection and
    /// per-call timeout derived from `wait_ms` (`max(5s, wait_ms + 5s)`).
    pub fn forward_raw(
        &self,
        region_name: &str,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
    ) -> Result<(FrameHeader, Vec<u8>), DataError> {
        let pool = self.regions.get(region_name).ok_or_else(|| {
            DataError::InvalidArgument(format!("unknown remote region '{region_name}'"))
        })?;
        let timeout = read_timeout_for_request(opcode, payload);
        let mut conn = pool.checkout();
        let res = conn.call_raw_with_timeout(opcode, flags, payload, timeout);
        pool.checkin(conn);
        res
    }

    /// Push a batch of `Dict` LWW-Element-Map CRDT deltas to `region_name`.
    pub fn send_dict_delta(
        &self,
        region_name: &str,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        deltas: &[DictDeltaEntry],
    ) -> Result<u32, DataError> {
        let mut w = BinWriter::with_capacity(256 + deltas.len() * 64);
        w.write_str(namespace);
        w.write_str(name);
        w.write_u32(source_region_id);
        w.write_u32(deltas.len() as u32);
        for d in deltas {
            w.write_bytes(&d.key);
            w.write_u8(u8::from(d.deleted));
            w.write_u64(d.hlc_ms);
            w.write_u32(d.logical);
            w.write_u32(d.region_id);
            w.write_bytes(&d.value);
        }
        let (_hdr, resp) = self.forward_raw(region_name, Opcode::SyncDictDelta, 0, w.as_slice())?;
        let mut r = BinReader::new(&resp);
        let merged = r.read_u32()?;
        r.finish()?;
        Ok(merged)
    }

    /// Push PN-Counter CRDT slots to `region_name`.
    pub fn send_counter_delta(
        &self,
        region_name: &str,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        slots: &[CounterDeltaSlot],
    ) -> Result<i64, DataError> {
        let mut w = BinWriter::with_capacity(128 + slots.len() * 20);
        w.write_str(namespace);
        w.write_str(name);
        w.write_u32(source_region_id);
        w.write_u32(slots.len() as u32);
        for s in slots {
            w.write_u32(s.region_id);
            w.write_u64(s.pos);
            w.write_u64(s.neg);
        }
        let (_hdr, resp) =
            self.forward_raw(region_name, Opcode::SyncCounterDelta, 0, w.as_slice())?;
        let mut r = BinReader::new(&resp);
        let merged_value = r.read_i64()?;
        r.finish()?;
        Ok(merged_value)
    }
}
