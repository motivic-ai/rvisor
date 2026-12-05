//! High-throughput Rust binary client ([`DataClient`]) for `rvisor-infra-data` over TCP or Unix
//! domain sockets, supporting both unary RPCs and pipelined bursts.

mod admin;
mod debit;
mod kv_sync;
mod streams;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustls::{ClientConfig, ClientConnection, StreamOwned};
use rustls_pki_types::ServerName;

use crate::error::{DataError, StatusCode};
use crate::proto::{
    BinWriter, FLAG_GRANT, FrameHeader, Opcode, decode_error_payload, read_raw_frame, write_frame,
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
            && !matches!(opcode, Opcode::GrantPresent | Opcode::GrantPresentForwarded)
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
}
