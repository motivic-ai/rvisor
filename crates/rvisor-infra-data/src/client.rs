//! High-throughput Rust binary client ([`DataClient`]) for `rvisor-infra-data` over TCP or Unix
//! domain sockets, supporting both unary RPCs and pipelined bursts.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, StreamOwned};
use rustls_pki_types::ServerName;
use rvisor_blob::BlobId;
use rvisor_protocol::JobId;

use crate::error::{DataError, StatusCode};
use crate::proto::{
    BinReader, BinWriter, CounterCasResp, CounterDeltaSlot, CreateOrOpenReq, CreateOrOpenResp,
    DATA_PROTO_VERSION, DictCasResp, DictDeltaEntry, DictGetItem, DictKeysResp, DictScanEntry,
    DictScanResp, DictTxWrite, FLAG_DURABLE, FLAG_GRANT, FLAG_STALE_OK, FrameHeader,
    FutureAwaitResp, FutureSubscribeResp, HelloResp, LockAcquireResp, LockCheckResp, LockMode,
    LockRenewResp, MAX_BLOB_ROOTS_PAGE, MIN_DATA_PROTO_VERSION, ObjectKind, ObjectScanEntry,
    ObjectScanResp, ObjectSummary, Opcode, QueueDelivery, QueuePeekEntry, QueuePeekResp,
    QueuePeekState, QueuePutResp, QueueStatsResp, RingAppendResp, RingFetchItem, RingFetchResp,
    RingSeekResp, RingStatsResp, decode_error_payload, read_raw_frame, write_frame,
};
use crate::server::BoundAddress;
use crate::tls::{
    BufferedConn, DEFAULT_TLS_HANDSHAKE_TIMEOUT, complete_client_handshake,
    default_tls_server_name, parse_tls_server_name, shutdown_client_tls,
};

const CLIENT_BUF_CAP: usize = 256 * 1024;

enum ClientTransport {
    Tcp(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl ClientTransport {
    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            Self::Tls(s) => s.sock.set_read_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            Self::Tls(s) => s.sock.set_write_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(dur),
        }
    }

    fn shutdown(&mut self) {
        match self {
            Self::Tcp(s) => {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            Self::Tls(s) => {
                shutdown_client_tls(s);
                let _ = s.sock.shutdown(std::net::Shutdown::Both);
            }
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn shutdown_tls(&mut self) {
        if let Self::Tls(s) = self {
            shutdown_client_tls(s);
        }
    }
}

impl Read for ClientTransport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for ClientTransport {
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

/// Synchronous, pipelining-capable binary `RVDT` v2 client for `rvisor-infra-data`.
pub struct DataClient {
    io: BufferedConn<ClientTransport>,
    next_stream_id: u64,
    req_buf: BinWriter,
    resp_buf: Vec<u8>,
    /// The server sent its shutdown notice; nothing more is sent on this connection.
    drained: bool,
    /// When set, every unary request runs under this grant handle.
    grant_handle: Option<u32>,
}

impl Drop for DataClient {
    fn drop(&mut self) {
        if !self.drained {
            self.io.get_mut().shutdown_tls();
        }
    }
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<DataClient>();
};

impl DataClient {
    /// Connect to a TCP `rvisor-infra-data` endpoint (`TCP_NODELAY` enabled).
    pub fn connect_tcp(addr: SocketAddr) -> Result<Self, DataError> {
        let stream = TcpStream::connect(addr)?;
        let _ = stream.set_nodelay(true);
        Ok(Self::from_transport(ClientTransport::Tcp(stream)))
    }

    /// Connect to a TCP `rvisor-infra-data` endpoint over TLS 1.3 / mTLS (`rvisor-infra-svid`).
    pub fn connect_tcp_tls(
        addr: SocketAddr,
        tls_config: Arc<ClientConfig>,
        server_name: ServerName<'static>,
    ) -> Result<Self, DataError> {
        let stream = TcpStream::connect(addr)?;
        let _ = stream.set_nodelay(true);
        let tls_stream = complete_client_handshake(
            tls_config,
            server_name,
            stream,
            DEFAULT_TLS_HANDSHAKE_TIMEOUT,
        )?;
        let _ = tls_stream.sock.set_read_timeout(None);
        let _ = tls_stream.sock.set_write_timeout(None);
        Ok(Self::from_transport(ClientTransport::Tls(Box::new(
            tls_stream,
        ))))
    }

    /// Connect to a TCP `rvisor-infra-data` endpoint over TLS 1.3 / mTLS using `host` as the
    /// TLS SNI [`ServerName`].
    pub fn connect_tcp_tls_with_host(
        addr: SocketAddr,
        tls_config: Arc<ClientConfig>,
        host: &str,
    ) -> Result<Self, DataError> {
        let server_name = parse_tls_server_name(host)?;
        Self::connect_tcp_tls(addr, tls_config, server_name)
    }

    /// Connect to a TCP `rvisor-infra-data` endpoint over TLS 1.3 / mTLS using the default
    /// internal server name (`"rvisor-data.internal"`).
    ///
    /// Appropriate when using `rvisor-infra-svid`, which authenticates servers by SPIFFE URI SAN
    /// and `PeerPolicy` rather than DNS hostname.
    pub fn connect_tcp_tls_default_name(
        addr: SocketAddr,
        tls_config: Arc<ClientConfig>,
    ) -> Result<Self, DataError> {
        Self::connect_tcp_tls(addr, tls_config, default_tls_server_name())
    }

    /// Connect to a Unix domain socket `rvisor-infra-data` endpoint.
    #[cfg(unix)]
    pub fn connect_unix(path: impl AsRef<Path>) -> Result<Self, DataError> {
        let stream = UnixStream::connect(path)?;
        Ok(Self::from_transport(ClientTransport::Unix(stream)))
    }

    /// Connect using a [`BoundAddress`].
    pub fn connect(addr: &BoundAddress) -> Result<Self, DataError> {
        match addr {
            BoundAddress::Tcp(sa) => Self::connect_tcp(*sa),
            #[cfg(unix)]
            BoundAddress::Unix(p) => Self::connect_unix(p),
        }
    }

    /// Connect using an address string (`host:port` or `unix:///path`).
    pub fn connect_str(spec: &str) -> Result<Self, DataError> {
        #[cfg(unix)]
        if let Some(p) = spec
            .strip_prefix("unix://")
            .or_else(|| spec.strip_prefix("unix:"))
        {
            return Self::connect_unix(p);
        }
        let sa = spec
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| DataError::InvalidArgument(format!("cannot resolve '{spec}'")))?;
        Self::connect_tcp(sa)
    }

    fn from_transport(t: ClientTransport) -> Self {
        Self {
            io: BufferedConn::new(t, CLIENT_BUF_CAP, CLIENT_BUF_CAP),
            next_stream_id: 1,
            req_buf: BinWriter::with_capacity(64 * 1024),
            resp_buf: Vec::with_capacity(64 * 1024),
            drained: false,
            grant_handle: None,
        }
    }

    pub fn set_timeouts(
        &self,
        read: Option<Duration>,
        write: Option<Duration>,
    ) -> Result<(), DataError> {
        self.io.get_ref().set_read_timeout(read)?;
        self.io.get_ref().set_write_timeout(write)?;
        Ok(())
    }

    fn alloc_stream_id(&mut self) -> u64 {
        let sid = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
        sid
    }

    /// Queue a raw frame into the client write buffer without flushing (for pipelined bursts).
    pub fn send_pipelined(
        &mut self,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
    ) -> Result<u64, DataError> {
        self.check_drained()?;
        let sid = self.alloc_stream_id();
        let hdr = FrameHeader::request(opcode, flags, sid, payload.len() as u32);
        write_frame(&mut self.io, &hdr, payload)?;
        Ok(sid)
    }

    /// Flush all queued pipelined frames to the socket.
    pub fn flush(&mut self) -> Result<(), DataError> {
        self.io.flush()?;
        Ok(())
    }

    /// Receive the next response frame from the server (paired with [`Self::send_pipelined`]).
    pub fn recv_raw(&mut self) -> Result<(FrameHeader, Vec<u8>), DataError> {
        self.check_drained()?;
        let Some(raw) = read_raw_frame(&mut self.io, &mut self.resp_buf)? else {
            return Err(DataError::Io("server closed connection".into()));
        };
        let hdr = raw.validate(true)?;
        if hdr.status != StatusCode::Ok {
            self.take_shutdown_notice(hdr.status, hdr.stream_id);
            return Err(decode_error_payload(hdr.status, &self.resp_buf));
        }
        Ok((hdr, self.resp_buf.clone()))
    }

    /// A stream-0 `Draining` frame is the server's shutdown notice: no request still unanswered
    /// on this connection ran, and what follows is stale, so the connection is closed and every
    /// later send or receive on it answers `Draining` at once.
    fn take_shutdown_notice(&mut self, status: StatusCode, stream_id: u64) -> bool {
        let notice = status == StatusCode::Draining && stream_id == 0;
        if notice {
            self.drained = true;
            self.io.get_mut().shutdown();
        }
        notice
    }

    fn check_drained(&self) -> Result<(), DataError> {
        if self.drained {
            return Err(DataError::Draining(
                "the server closed this connection for shutdown; nothing more ran on it".into(),
            ));
        }
        Ok(())
    }

    fn call_unary(&mut self, opcode: Opcode, mut flags: u16) -> Result<(), DataError> {
        self.check_drained()?;
        if let Some(handle) = self.grant_handle
            && opcode != Opcode::GrantPresent
        {
            self.req_buf.write_u32(handle);
            flags |= FLAG_GRANT;
        }
        let sid = self.alloc_stream_id();
        let payload = self.req_buf.as_slice();
        let hdr = FrameHeader::request(opcode, flags, sid, payload.len() as u32);
        write_frame(&mut self.io, &hdr, payload)?;
        self.io.flush()?;

        let Some(raw) = read_raw_frame(&mut self.io, &mut self.resp_buf)? else {
            return Err(DataError::Io(
                "server closed connection before reply".into(),
            ));
        };
        let resp_hdr = raw.validate(true)?;
        let shutdown_notice = self.take_shutdown_notice(resp_hdr.status, resp_hdr.stream_id);
        if resp_hdr.stream_id != sid && !shutdown_notice {
            return Err(DataError::InvalidFrame(format!(
                "stream_id mismatch: expected {sid}, got {}",
                resp_hdr.stream_id
            )));
        }
        if resp_hdr.status != StatusCode::Ok {
            return Err(decode_error_payload(resp_hdr.status, &self.resp_buf));
        }
        Ok(())
    }

    /// Send raw bytes directly onto the socket (for negative protocol framing tests).
    pub fn write_raw_bytes(&mut self, bytes: &[u8]) -> Result<(), DataError> {
        self.io.write_all(bytes)?;
        self.io.flush()?;
        Ok(())
    }

    /// Read raw header + payload without checking `StatusCode::Ok` (for negative protocol tests).
    pub fn read_raw_unvalidated(
        &mut self,
    ) -> Result<Option<(crate::proto::RawFrameHeader, Vec<u8>)>, DataError> {
        let Some(raw) = read_raw_frame(&mut self.io, &mut self.resp_buf)? else {
            return Ok(None);
        };
        Ok(Some((raw, self.resp_buf.clone())))
    }

    // -----------------------------------------------------------------------
    // Control / Session / Catalog
    // -----------------------------------------------------------------------

    pub fn hello(&mut self, client_name: &str) -> Result<HelloResp, DataError> {
        self.hello_range(MIN_DATA_PROTO_VERSION, DATA_PROTO_VERSION, client_name)
    }

    pub fn hello_range(
        &mut self,
        min_ver: u16,
        max_ver: u16,
        client_name: &str,
    ) -> Result<HelloResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u16(min_ver);
        self.req_buf.write_u16(max_ver);
        self.req_buf.write_str(client_name);
        self.call_unary(Opcode::Hello, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = HelloResp {
            negotiated_ver: r.read_u16()?,
            region_id: r.read_u32()?,
            region_name: r.read_string()?,
            server_id: r.read_u64()?,
            max_frame_bytes: r.read_u32()?,
        };
        r.finish()?;
        Ok(resp)
    }

    /// Present a job's signed grant and answer the handle the server gives it on this
    /// connection. A worker presents; see [`Self::act_under_grant`] for using the handle.
    pub fn present_grant(&mut self, signed_grant: &[u8]) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_raw(signed_grant);
        self.call_unary(Opcode::GrantPresent, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let handle = r.read_u32()?;
        r.finish()?;
        Ok(handle)
    }

    /// Send every later unary request under `handle` (`None` goes back to the peer's own
    /// identity). Pipelined sends carry no grant.
    pub fn act_under_grant(&mut self, handle: Option<u32>) {
        self.grant_handle = handle;
    }

    pub fn ping(&mut self, nonce: u64) -> Result<(u64, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(nonce);
        self.call_unary(Opcode::Ping, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let echo = r.read_u64()?;
        let server_time_ms = r.read_u64()?;
        r.finish()?;
        Ok((echo, server_time_ms))
    }

    pub fn open_session(&mut self, ttl_ms: u64, label: &str) -> Result<(u64, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(ttl_ms);
        self.req_buf.write_str(label);
        self.call_unary(Opcode::OpenSession, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let sid = r.read_u64()?;
        let exp = r.read_u64()?;
        r.finish()?;
        Ok((sid, exp))
    }

    /// Open a session fenced by the job's `(incarnation, placement_epoch)`
    /// (`Opcode::SessionOpenFenced`).
    ///
    /// Rejects with [`DataError::FencingTokenStale`] if the pair is below the highest already
    /// recorded for `job_id`. If it is above, all active sessions for `job_id` below it are
    /// revoked at once (releasing their session-bound locks and deleting their ephemeral
    /// objects).
    pub fn session_open_fenced(
        &mut self,
        ttl_ms: u64,
        job_id: JobId,
        incarnation: u64,
        placement_epoch: u64,
    ) -> Result<(u64, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(ttl_ms);
        self.req_buf.write_u32(u32::from(job_id.shard));
        self.req_buf.write_u64(job_id.sequence);
        self.req_buf.write_u64(incarnation);
        self.req_buf.write_u64(placement_epoch);
        self.call_unary(Opcode::SessionOpenFenced, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let sid = r.read_u64()?;
        let exp = r.read_u64()?;
        r.finish()?;
        Ok((sid, exp))
    }

    pub fn heartbeat_session(&mut self, session_id: u64, ttl_ms: u64) -> Result<u64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(session_id);
        self.req_buf.write_u64(ttl_ms);
        self.call_unary(Opcode::HeartbeatSession, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let exp = r.read_u64()?;
        r.finish()?;
        Ok(exp)
    }

    pub fn close_session(&mut self, session_id: u64) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(session_id);
        self.call_unary(Opcode::CloseSession, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let reaped = r.read_u32()?;
        r.finish()?;
        Ok(reaped)
    }

    pub fn create_or_open(&mut self, req: &CreateOrOpenReq) -> Result<CreateOrOpenResp, DataError> {
        self.req_buf.clear();
        req.encode(&mut self.req_buf);
        self.call_unary(Opcode::CreateOrOpenObject, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = CreateOrOpenResp::decode(&mut r)?;
        r.finish()?;
        Ok(resp)
    }

    pub fn open_object(
        &mut self,
        namespace: &str,
        name: &str,
        kind: Option<ObjectKind>,
    ) -> Result<CreateOrOpenResp, DataError> {
        self.open_object_with_flags(namespace, name, kind, 0)
    }

    pub fn open_object_with_flags(
        &mut self,
        namespace: &str,
        name: &str,
        kind: Option<ObjectKind>,
        flags: u16,
    ) -> Result<CreateOrOpenResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_str(name);
        self.req_buf.write_u8(kind.map_or(0, |k| k as u8));
        self.call_unary(Opcode::OpenObject, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = CreateOrOpenResp::decode(&mut r)?;
        r.finish()?;
        Ok(resp)
    }

    pub fn object_scan(
        &mut self,
        namespace: &str,
        kind_filter: Option<ObjectKind>,
        name_prefix: &str,
        after_name: Option<&str>,
        limit: u32,
    ) -> Result<ObjectScanResp, DataError> {
        self.object_scan_with_flags(namespace, kind_filter, name_prefix, after_name, limit, 0)
    }

    pub fn object_scan_with_flags(
        &mut self,
        namespace: &str,
        kind_filter: Option<ObjectKind>,
        name_prefix: &str,
        after_name: Option<&str>,
        limit: u32,
        flags: u16,
    ) -> Result<ObjectScanResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_u8(kind_filter.map_or(0, |k| k as u8));
        self.req_buf.write_str(name_prefix);
        self.req_buf.write_opt_str(after_name);
        self.req_buf.write_u32(limit);
        self.call_unary(Opcode::ObjectScan, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let done = r.read_bool_u8("done")?;
        let cursor = r.read_string()?;
        let count = r.read_checked_count(22)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let object_id = r.read_u64()?;
            let kind_raw = r.read_u8()?;
            let kind = ObjectKind::from_u8(kind_raw)
                .ok_or_else(|| DataError::InvalidFrame(format!("unknown kind {kind_raw}")))?;
            let cons_raw = r.read_u8()?;
            let consistency = crate::proto::Consistency::from_u8(cons_raw).ok_or_else(|| {
                DataError::InvalidFrame(format!("unknown consistency {cons_raw}"))
            })?;
            let name = r.read_string()?;
            let entry_count = r.read_u64()?;
            entries.push(ObjectScanEntry {
                object_id,
                kind,
                consistency,
                name,
                count: entry_count,
            });
        }
        r.finish()?;
        Ok(ObjectScanResp {
            done,
            cursor,
            entries,
        })
    }

    pub fn delete_object(&mut self, object_id: u64) -> Result<bool, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.call_unary(Opcode::DeleteObject, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let deleted = r.read_bool_u8("deleted")?;
        r.finish()?;
        Ok(deleted)
    }

    pub fn list_objects(
        &mut self,
        namespace: &str,
        kind_filter: Option<ObjectKind>,
    ) -> Result<Vec<ObjectSummary>, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_u8(kind_filter.map_or(0, |k| k as u8));
        self.call_unary(Opcode::ListObjects, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let count = r.read_checked_count(19)?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let object_id = r.read_u64()?;
            let kind_raw = r.read_u8()?;
            let kind = ObjectKind::from_u8(kind_raw)
                .ok_or_else(|| DataError::InvalidFrame(format!("unknown kind {kind_raw}")))?;
            let ephemeral = r.read_bool_u8("ephemeral")?;
            let cons_raw = r.read_u8()?;
            let consistency = crate::proto::Consistency::from_u8(cons_raw).ok_or_else(|| {
                DataError::InvalidFrame(format!("unknown consistency {cons_raw}"))
            })?;
            let namespace = r.read_string()?;
            let name = r.read_string()?;
            items.push(ObjectSummary {
                object_id,
                kind,
                ephemeral,
                consistency,
                namespace,
                name,
            });
        }
        r.finish()?;
        Ok(items)
    }

    /// One `BlobRoots` page: the server's live spilled blob ids above `after`, ascending, and
    /// whether none remain past them. `limit == 0` asks for the server maximum.
    pub fn blob_roots_page(
        &mut self,
        after: BlobId,
        limit: u32,
    ) -> Result<(Vec<BlobId>, bool), DataError> {
        self.req_buf.clear();
        self.req_buf.write_raw(&after.to_bytes());
        self.req_buf.write_u32(limit);
        self.call_unary(Opcode::BlobRoots, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let done = r.read_bool_u8("done")?;
        let count = r.read_checked_count(BlobId::WIRE_LEN)?;
        let max = match limit as usize {
            0 => MAX_BLOB_ROOTS_PAGE,
            n => n.min(MAX_BLOB_ROOTS_PAGE),
        };
        if count > max {
            return Err(DataError::InvalidFrame(format!(
                "BlobRoots page of {count} ids exceeds {max}"
            )));
        }
        let mut ids = Vec::with_capacity(count);
        let mut prev = after;
        for _ in 0..count {
            let id = r.read_blob_id()?;
            if id <= prev {
                return Err(DataError::InvalidFrame(
                    "BlobRoots page is not strictly ascending above the cursor".into(),
                ));
            }
            ids.push(id);
            prev = id;
        }
        r.finish()?;
        Ok((ids, done))
    }

    /// Every spilled blob id the server's state references, read page by page on this connection.
    /// Fails with `InvalidFrame` past `max_total` ids (see
    /// [`crate::proto::DEFAULT_MAX_BLOB_ROOTS_TOTAL`]).
    pub fn blob_roots(&mut self, max_total: usize) -> Result<Vec<BlobId>, DataError> {
        let mut all = Vec::new();
        let mut after = BlobId::ZERO;
        loop {
            let (ids, done) = self.blob_roots_page(after, 0)?;
            if all.len() + ids.len() > max_total {
                return Err(DataError::InvalidFrame(format!(
                    "BlobRoots walk exceeds {max_total} ids"
                )));
            }
            if done {
                all.extend(ids);
                return Ok(all);
            }
            let Some(&last) = ids.last() else {
                return Err(DataError::InvalidFrame(
                    "BlobRoots page is empty but not done".into(),
                ));
            };
            after = last;
            all.extend(ids);
        }
    }

    pub fn cancel_stream(&mut self, target_stream_id: u64) -> Result<bool, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(target_stream_id);
        self.call_unary(Opcode::CancelStream, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let cancelled = r.read_bool_u8("cancelled")?;
        r.finish()?;
        Ok(cancelled)
    }

    // -----------------------------------------------------------------------
    // Ring
    // -----------------------------------------------------------------------

    pub fn ring_append_batch<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        durable: bool,
    ) -> Result<RingAppendResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(items.len() as u32);
        for item in items {
            self.req_buf.write_bytes(item.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::RingAppend, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = RingAppendResp {
            first_seq: r.read_u64()?,
            last_seq: r.read_u64()?,
            tail_seq: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    /// Encode and queue a `RingAppend` request onto the write buffer without flushing (pipelining).
    pub fn ring_append_batch_pipelined<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        durable: bool,
    ) -> Result<u64, DataError> {
        self.check_drained()?;
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(items.len() as u32);
        for item in items {
            self.req_buf.write_bytes(item.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        let sid = self.alloc_stream_id();
        let hdr = FrameHeader::request(Opcode::RingAppend, flags, sid, self.req_buf.len() as u32);
        write_frame(&mut self.io, &hdr, self.req_buf.as_slice())?;
        Ok(sid)
    }

    /// Receive a pipelined `RingAppend` response.
    pub fn recv_ring_append(&mut self) -> Result<RingAppendResp, DataError> {
        self.check_drained()?;
        let Some(raw) = read_raw_frame(&mut self.io, &mut self.resp_buf)? else {
            return Err(DataError::Io("server closed connection".into()));
        };
        let hdr = raw.validate(true)?;
        if hdr.status != StatusCode::Ok {
            self.take_shutdown_notice(hdr.status, hdr.stream_id);
            return Err(decode_error_payload(hdr.status, &self.resp_buf));
        }
        let mut r = BinReader::new(&self.resp_buf);
        let resp = RingAppendResp {
            first_seq: r.read_u64()?,
            last_seq: r.read_u64()?,
            tail_seq: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn ring_fetch(
        &mut self,
        object_id: u64,
        reader_id: &str,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
    ) -> Result<RingFetchResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(reader_id);
        self.req_buf.write_u64(from_seq);
        self.req_buf.write_u32(max_items);
        self.req_buf.write_u32(max_bytes);
        self.req_buf.write_u32(wait_ms);
        self.call_unary(Opcode::RingFetch, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let next_seq = r.read_u64()?;
        let tail_seq = r.read_u64()?;
        let count = r.read_checked_count(12)?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let seq = r.read_u64()?;
            let payload = r.read_bytes_vec()?;
            items.push(RingFetchItem { seq, payload });
        }
        r.finish()?;
        Ok(RingFetchResp {
            next_seq,
            tail_seq,
            items,
        })
    }

    pub fn ring_seek(
        &mut self,
        object_id: u64,
        reader_id: &str,
        target_seq: u64,
    ) -> Result<RingSeekResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(reader_id);
        self.req_buf.write_u64(target_seq);
        self.call_unary(Opcode::RingSeek, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = RingSeekResp {
            new_cursor: r.read_u64()?,
            earliest_seq: r.read_u64()?,
            tail_seq: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn ring_stats(&mut self, object_id: u64) -> Result<RingStatsResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.call_unary(Opcode::RingStats, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = RingStatsResp {
            earliest_seq: r.read_u64()?,
            tail_seq: r.read_u64()?,
            len: r.read_u64()?,
            total_bytes: r.read_u64()?,
            capacity: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Queue
    // -----------------------------------------------------------------------

    pub fn queue_put_batch<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        durable: bool,
    ) -> Result<QueuePutResp, DataError> {
        self.queue_put_batch_with_max_wait(object_id, items, 0, durable)
    }

    pub fn queue_put_batch_with_max_wait<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        max_wait_ms: u64,
        durable: bool,
    ) -> Result<QueuePutResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u64(max_wait_ms);
        self.req_buf.write_u32(items.len() as u32);
        for item in items {
            self.req_buf.write_bytes(item.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::QueuePut, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = QueuePutResp {
            first_seq: r.read_u64()?,
            last_seq: r.read_u64()?,
            backlog: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn queue_put_batch_pipelined<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        durable: bool,
    ) -> Result<u64, DataError> {
        self.queue_put_batch_pipelined_with_max_wait(object_id, items, 0, durable)
    }

    pub fn queue_put_batch_pipelined_with_max_wait<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        max_wait_ms: u64,
        durable: bool,
    ) -> Result<u64, DataError> {
        self.check_drained()?;
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u64(max_wait_ms);
        self.req_buf.write_u32(items.len() as u32);
        for item in items {
            self.req_buf.write_bytes(item.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        let sid = self.alloc_stream_id();
        let hdr = FrameHeader::request(Opcode::QueuePut, flags, sid, self.req_buf.len() as u32);
        write_frame(&mut self.io, &hdr, self.req_buf.as_slice())?;
        Ok(sid)
    }

    pub fn recv_queue_put(&mut self) -> Result<QueuePutResp, DataError> {
        self.check_drained()?;
        let Some(raw) = read_raw_frame(&mut self.io, &mut self.resp_buf)? else {
            return Err(DataError::Io("server closed connection".into()));
        };
        let hdr = raw.validate(true)?;
        if hdr.status != StatusCode::Ok {
            self.take_shutdown_notice(hdr.status, hdr.stream_id);
            return Err(decode_error_payload(hdr.status, &self.resp_buf));
        }
        let mut r = BinReader::new(&self.resp_buf);
        let resp = QueuePutResp {
            first_seq: r.read_u64()?,
            last_seq: r.read_u64()?,
            backlog: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn queue_get(
        &mut self,
        object_id: u64,
        consumer_id: &str,
        max_items: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
    ) -> Result<Vec<QueueDelivery>, DataError> {
        self.queue_get_with_durability(
            object_id,
            consumer_id,
            max_items,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn queue_get_with_durability(
        &mut self,
        object_id: u64,
        consumer_id: &str,
        max_items: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
        durable: bool,
    ) -> Result<Vec<QueueDelivery>, DataError> {
        self.queue_get_with_budget(
            object_id,
            consumer_id,
            max_items,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            durable,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn queue_get_with_budget(
        &mut self,
        object_id: u64,
        consumer_id: &str,
        max_items: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
        durable: bool,
        max_bytes: Option<u32>,
    ) -> Result<Vec<QueueDelivery>, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(consumer_id);
        self.req_buf.write_u32(max_items);
        self.req_buf.write_u32(wait_ms);
        self.req_buf.write_u64(visibility_timeout_ms);
        self.req_buf.write_u8(u8::from(auto_ack));
        if let Some(budget) = max_bytes {
            self.req_buf.write_u32(budget);
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::QueueGet, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let count = r.read_checked_count(24)?;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let delivery_id = r.read_u64()?;
            let seq = r.read_u64()?;
            let attempts = r.read_u32()?;
            let payload = r.read_bytes_vec()?;
            out.push(QueueDelivery {
                delivery_id,
                seq,
                attempts,
                payload,
            });
        }
        r.finish()?;
        Ok(out)
    }

    pub fn queue_ack(
        &mut self,
        object_id: u64,
        delivery_ids: &[u64],
        durable: bool,
    ) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(delivery_ids.len() as u32);
        for &d in delivery_ids {
            self.req_buf.write_u64(d);
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::QueueAck, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let acked = r.read_u32()?;
        r.finish()?;
        Ok(acked)
    }

    pub fn queue_nack(&mut self, object_id: u64, delivery_ids: &[u64]) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(delivery_ids.len() as u32);
        for &d in delivery_ids {
            self.req_buf.write_u64(d);
        }
        self.call_unary(Opcode::QueueNack, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let requeued = r.read_u32()?;
        r.finish()?;
        Ok(requeued)
    }

    pub fn queue_stats(&mut self, object_id: u64) -> Result<QueueStatsResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.call_unary(Opcode::QueueStats, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = QueueStatsResp {
            queued: r.read_u64()?,
            in_flight: r.read_u64()?,
            total_enqueued: r.read_u64()?,
            total_acked: r.read_u64()?,
            total_redelivered: r.read_u64()?,
            single_reader: r.read_bool_u8("single_reader")?,
            oldest_queued_age: r.read_opt_u64()?.map(Duration::from_millis),
            total_expired: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn queue_peek(
        &mut self,
        object_id: u64,
        after_seq: Option<u64>,
        limit: u32,
        preview_bytes: u32,
        stale_ok: bool,
    ) -> Result<QueuePeekResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_opt_u64(after_seq);
        self.req_buf.write_u32(limit);
        self.req_buf.write_u32(preview_bytes);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::QueuePeek, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let done = r.read_bool_u8("done")?;
        let queued = r.read_u64()?;
        let in_flight = r.read_u64()?;
        let count = r.read_checked_count(46)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let seq = r.read_u64()?;
            let state_raw = r.read_u8()?;
            let state = QueuePeekState::from_u8(state_raw).ok_or_else(|| {
                DataError::InvalidFrame(format!("invalid QueuePeek state {state_raw}"))
            })?;
            let attempts = r.read_u32()?;
            let age_ms = r.read_opt_u64()?;
            let expire_at_ms = r.read_u64()?;
            let visible_at_ms = r.read_u64()?;
            let consumer_id = r.read_string()?;
            let body_len = r.read_u64()?;
            let preview = r.read_bytes_vec()?;
            entries.push(QueuePeekEntry {
                seq,
                state,
                attempts,
                age_ms,
                expire_at_ms,
                visible_at_ms,
                consumer_id,
                body_len,
                preview,
            });
        }
        r.finish()?;
        Ok(QueuePeekResp {
            done,
            queued,
            in_flight,
            entries,
        })
    }

    // -----------------------------------------------------------------------
    // Dict
    // -----------------------------------------------------------------------

    pub fn dict_get<K: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        keys: &[K],
        stale_ok: bool,
    ) -> Result<Vec<Option<DictGetItem>>, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(keys.len() as u32);
        for k in keys {
            self.req_buf.write_bytes(k.as_ref());
        }
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::DictGet, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let count = r.read_checked_count(1)?;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let present = r.read_bool_u8("present")?;
            if present {
                let version = r.read_u64()?;
                let value = r.read_bytes_vec()?;
                out.push(Some(DictGetItem { version, value }));
            } else {
                out.push(None);
            }
        }
        r.finish()?;
        Ok(out)
    }

    pub fn dict_put<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        pairs: &[(K, V)],
        durable: bool,
    ) -> Result<(u64, u32), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(pairs.len() as u32);
        for (k, v) in pairs {
            self.req_buf.write_bytes(k.as_ref());
            self.req_buf.write_bytes(v.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictPut, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let version = r.read_u64()?;
        let written = r.read_u32()?;
        r.finish()?;
        Ok((version, written))
    }

    pub fn dict_delete<K: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        keys: &[K],
        durable: bool,
    ) -> Result<(u32, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(keys.len() as u32);
        for k in keys {
            self.req_buf.write_bytes(k.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictDelete, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let deleted = r.read_u32()?;
        let version = r.read_u64()?;
        r.finish()?;
        Ok((deleted, version))
    }

    pub fn dict_cas(
        &mut self,
        object_id: u64,
        key: &[u8],
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
        durable: bool,
    ) -> Result<DictCasResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_bytes(key);
        self.req_buf.write_opt_bytes(expected);
        self.req_buf.write_opt_bytes(new_value);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictCas, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = DictCasResp {
            swapped: r.read_bool_u8("swapped")?,
            version: r.read_u64()?,
            current: r.read_opt_bytes()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn dict_keys(
        &mut self,
        object_id: u64,
        prefix: &[u8],
        cursor: u64,
        limit: u32,
        stale_ok: bool,
    ) -> Result<DictKeysResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_bytes(prefix);
        self.req_buf.write_u64(cursor);
        self.req_buf.write_u32(limit);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::DictKeys, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let next_cursor = r.read_u64()?;
        let done = r.read_bool_u8("done")?;
        let total_len = r.read_u64()?;
        let count = r.read_checked_count(4)?;
        let mut keys = Vec::with_capacity(count);
        for _ in 0..count {
            keys.push(r.read_bytes_vec()?);
        }
        r.finish()?;
        Ok(DictKeysResp {
            next_cursor,
            done,
            total_len,
            keys,
        })
    }

    pub fn dict_scan(
        &mut self,
        object_id: u64,
        prefix: &[u8],
        after_key: Option<&[u8]>,
        limit: u32,
        preview_bytes: u32,
        stale_ok: bool,
    ) -> Result<DictScanResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_bytes(prefix);
        self.req_buf.write_opt_bytes(after_key);
        self.req_buf.write_u32(limit);
        self.req_buf.write_u32(preview_bytes);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::DictScan, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let done = r.read_bool_u8("done")?;
        let dict_version = r.read_u64()?;
        let live_len = r.read_u64()?;
        let count = r.read_checked_count(24)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let key = r.read_bytes_vec()?;
            let version = r.read_u64()?;
            let value_len = r.read_u64()?;
            let preview = r.read_bytes_vec()?;
            entries.push(DictScanEntry {
                key,
                version,
                value_len,
                preview,
            });
        }
        r.finish()?;
        Ok(DictScanResp {
            done,
            dict_version,
            live_len,
            entries,
        })
    }

    pub fn dict_tx<K: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        read_checks: &[(K, u64)],
        writes: &[DictTxWrite],
        durable: bool,
    ) -> Result<(bool, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(read_checks.len() as u32);
        for (k, expected_ver) in read_checks {
            self.req_buf.write_bytes(k.as_ref());
            self.req_buf.write_u64(*expected_ver);
        }
        self.req_buf.write_u32(writes.len() as u32);
        for w in writes {
            match w {
                DictTxWrite::Put { key, value } => {
                    self.req_buf.write_u8(1);
                    self.req_buf.write_bytes(key);
                    self.req_buf.write_bytes(value);
                }
                DictTxWrite::Delete { key } => {
                    self.req_buf.write_u8(2);
                    self.req_buf.write_bytes(key);
                }
            }
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictTx, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let committed = r.read_bool_u8("committed")?;
        let new_version = r.read_u64()?;
        r.finish()?;
        Ok((committed, new_version))
    }

    pub fn dict_len(&mut self, object_id: u64, stale_ok: bool) -> Result<u64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::DictLen, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let len = r.read_u64()?;
        r.finish()?;
        Ok(len)
    }

    pub fn dict_clear(&mut self, object_id: u64, durable: bool) -> Result<(u64, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictClear, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let cleared = r.read_u64()?;
        let version = r.read_u64()?;
        r.finish()?;
        Ok((cleared, version))
    }

    // -----------------------------------------------------------------------
    // Counter
    // -----------------------------------------------------------------------

    pub fn counter_add(
        &mut self,
        object_id: u64,
        delta: i64,
        durable: bool,
    ) -> Result<i64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_i64(delta);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::CounterAdd, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let val = r.read_i64()?;
        r.finish()?;
        Ok(val)
    }

    pub fn counter_get(&mut self, object_id: u64, stale_ok: bool) -> Result<i64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::CounterGet, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let val = r.read_i64()?;
        r.finish()?;
        Ok(val)
    }

    pub fn counter_set(
        &mut self,
        object_id: u64,
        value: i64,
        durable: bool,
    ) -> Result<(i64, i64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_i64(value);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::CounterSet, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let prev = r.read_i64()?;
        let val = r.read_i64()?;
        r.finish()?;
        Ok((prev, val))
    }

    pub fn counter_cas(
        &mut self,
        object_id: u64,
        expected: i64,
        new_value: i64,
        durable: bool,
    ) -> Result<CounterCasResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_i64(expected);
        self.req_buf.write_i64(new_value);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::CounterCas, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = CounterCasResp {
            swapped: r.read_bool_u8("swapped")?,
            current_value: r.read_i64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Lock / RLock / RWLock
    // -----------------------------------------------------------------------

    pub fn lock_acquire(
        &mut self,
        object_id: u64,
        holder_id: &str,
        mode: LockMode,
        ttl_ms: u64,
        wait_ms: u32,
    ) -> Result<LockAcquireResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(holder_id);
        self.req_buf.write_u8(mode as u8);
        self.req_buf.write_u64(ttl_ms);
        self.req_buf.write_u32(wait_ms);
        self.call_unary(Opcode::LockAcquire, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = LockAcquireResp {
            fencing_token: r.read_u64()?,
            expires_at_ms: r.read_u64()?,
            reentrant_depth: r.read_u32()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn lock_release(
        &mut self,
        object_id: u64,
        holder_id: &str,
        fencing_token: u64,
    ) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(holder_id);
        self.req_buf.write_u64(fencing_token);
        self.call_unary(Opcode::LockRelease, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let remaining = r.read_u32()?;
        r.finish()?;
        Ok(remaining)
    }

    pub fn lock_renew(
        &mut self,
        object_id: u64,
        holder_id: &str,
        fencing_token: u64,
        ttl_ms: u64,
    ) -> Result<LockRenewResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(holder_id);
        self.req_buf.write_u64(fencing_token);
        self.req_buf.write_u64(ttl_ms);
        self.call_unary(Opcode::LockRenew, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = LockRenewResp {
            fencing_token: r.read_u64()?,
            expires_at_ms: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn lock_check(
        &mut self,
        object_id: u64,
        holder_id: &str,
        fencing_token: u64,
    ) -> Result<LockCheckResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(holder_id);
        self.req_buf.write_u64(fencing_token);
        self.call_unary(Opcode::LockCheck, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = LockCheckResp {
            fencing_token: r.read_u64()?,
            expires_at_ms: r.read_u64()?,
            reentrant_depth: r.read_u32()?,
            recall_pending: r.read_bool_u8("recall_pending")?,
        };
        r.finish()?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Future
    // -----------------------------------------------------------------------

    pub fn future_resolve(
        &mut self,
        object_id: u64,
        write_token: u128,
        is_error: bool,
        error_code: u32,
        payload: &[u8],
    ) -> Result<u64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u128(write_token);
        self.req_buf.write_u8(u8::from(is_error));
        self.req_buf.write_u32(error_code);
        self.req_buf.write_bytes(payload);
        self.call_unary(Opcode::FutureResolve, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resolved_at_ms = r.read_u64()?;
        r.finish()?;
        Ok(resolved_at_ms)
    }

    pub fn future_await(
        &mut self,
        object_id: u64,
        read_token: u128,
        wait_ms: u32,
    ) -> Result<FutureAwaitResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u128(read_token);
        self.req_buf.write_u32(wait_ms);
        self.call_unary(Opcode::FutureAwait, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = FutureAwaitResp {
            resolved: r.read_bool_u8("resolved")?,
            is_error: r.read_bool_u8("is_error")?,
            error_code: r.read_u32()?,
            payload: r.read_bytes_vec()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn future_subscribe(
        &mut self,
        object_id: u64,
        read_token: u128,
        subscriber_id: &str,
        wait_ms: u32,
    ) -> Result<FutureSubscribeResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u128(read_token);
        self.req_buf.write_str(subscriber_id);
        self.req_buf.write_u32(wait_ms);
        self.call_unary(Opcode::FutureSubscribe, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = FutureSubscribeResp {
            delivered: r.read_bool_u8("delivered")?,
            delivery_id: r.read_u64()?,
            is_error: r.read_bool_u8("is_error")?,
            error_code: r.read_u32()?,
            payload: r.read_bytes_vec()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn future_ack_notification(
        &mut self,
        object_id: u64,
        delivery_id: u64,
    ) -> Result<bool, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u64(delivery_id);
        self.call_unary(Opcode::FutureAckNotification, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let acked = r.read_bool_u8("acked")?;
        r.finish()?;
        Ok(acked)
    }

    // -----------------------------------------------------------------------
    // Replication & Cross-Region Sync
    // -----------------------------------------------------------------------

    pub fn sync_dict_delta(
        &mut self,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        deltas: &[DictDeltaEntry],
    ) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_str(name);
        self.req_buf.write_u32(source_region_id);
        self.req_buf.write_u32(deltas.len() as u32);
        for d in deltas {
            self.req_buf.write_bytes(&d.key);
            self.req_buf.write_u8(u8::from(d.deleted));
            self.req_buf.write_u64(d.hlc_ms);
            self.req_buf.write_u32(d.logical);
            self.req_buf.write_u32(d.region_id);
            self.req_buf.write_bytes(&d.value);
        }
        self.call_unary(Opcode::SyncDictDelta, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let merged = r.read_u32()?;
        r.finish()?;
        Ok(merged)
    }

    pub fn sync_counter_delta(
        &mut self,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        slots: &[CounterDeltaSlot],
    ) -> Result<i64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_str(name);
        self.req_buf.write_u32(source_region_id);
        self.req_buf.write_u32(slots.len() as u32);
        for s in slots {
            self.req_buf.write_u32(s.region_id);
            self.req_buf.write_u64(s.pos);
            self.req_buf.write_u64(s.neg);
        }
        self.call_unary(Opcode::SyncCounterDelta, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let val = r.read_i64()?;
        r.finish()?;
        Ok(val)
    }
}
