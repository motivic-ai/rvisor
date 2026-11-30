//! Single-owner buffered transport and TLS 1.3 mTLS handshake helpers for `rvisor-infra-data`.
//!
//! Each `RVDT` connection (`DataServer` handler thread, `DataClient`, and `RemoteRegionPool`
//! pooled connection) reads and writes sequentially on one owner without needing `try_clone()`
//! or a mutex. [`BufferedConn`] holds one stream plus its read and write buffers, keeping
//! zero-copy plaintext fast paths and preserving B1 complete-frame-gated pipelined flush
//! coalescing over both plaintext TCP/Unix and `rustls` TLS 1.3 connections.

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::ServerName;
use rvisor_infra_log::raft::RaftPeerMtlsConfig;
use rvisor_infra_svid::{
    LeafSvid, MtlsTcpAcceptor, MtlsTcpConnector, PeerPolicy, RotatingSvidStore, SvidId, SvidRole,
    SvidRoleKind, TrustBundleStore, build_mtls_client_config, build_mtls_server_config,
};

use crate::error::DataError;

/// Default SPIFFE `SvidRole::Log` shard segment used by `rvisor-infra-data` Raft nodes
/// (`spiffe://<trust_domain>/region/<region>/log/data/<node>`).
pub const DEFAULT_DATA_SVID_SHARD: &str = "data";

/// Default TLS SNI server name used when connecting to internal `rvisor-infra-data` peers.
///
/// `rvisor-infra-svid` authenticates peers via SPIFFE URI SANs and `PeerPolicy` rather than DNS
/// CN/SAN matching, while `rustls` still requires a syntactically valid [`ServerName`].
pub const DEFAULT_TLS_SERVER_NAME: &str = "rvisor-data.internal";

/// Default upper bound on a single TLS 1.3 handshake before timing out.
pub const DEFAULT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const ALERT_FLUSH_TIMEOUT: Duration = Duration::from_millis(200);
const HANDSHAKE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Returns the default internal [`ServerName`] (`"rvisor-data.internal"`).
pub fn default_tls_server_name() -> ServerName<'static> {
    ServerName::try_from(DEFAULT_TLS_SERVER_NAME)
        .expect("DEFAULT_TLS_SERVER_NAME is a valid DNS name")
}

/// Parses a hostname or IP string into an owned [`ServerName`].
pub fn parse_tls_server_name(host: &str) -> Result<ServerName<'static>, DataError> {
    ServerName::try_from(host.to_owned())
        .map_err(|e| DataError::InvalidArgument(format!("invalid TLS server name '{host}': {e}")))
}

/// Configuration builder for wiring `rvisor-infra-data` Raft peer transport onto
/// `rvisor-infra-log::raft`'s mTLS 1.3 hooks ([`RaftPeerMtlsConfig`]).
///
/// Enforces:
/// - TLS 1.3 mutual authentication via [`rvisor_infra_svid::build_mtls_server_config`] and
///   [`rvisor_infra_svid::build_mtls_client_config`] using
///   `PeerPolicy::roles_in_region(&self.trust_domain, &self.region, [SvidRoleKind::Log])`.
/// - Strict post-handshake SPIFFE verification requiring the peer to belong to
///   `trust_domain`, `region`, `SvidRole::Log`, and exact `expected_shard` (default `"data"`),
///   preventing non-data `rvisor-infra-log` shards from joining a `rvisor-infra-data` Raft group.
/// - Zero-downtime Loop 2 leaf SVID rotation via [`Self::rotate_leaf`] backed by
///   [`RotatingSvidStore`].
#[derive(Clone, Debug)]
pub struct DataRaftPeerMtlsConfig {
    /// Expected SPIFFE trust domain for all Raft peers.
    pub trust_domain: String,
    /// Expected region segment in each peer's `SvidRole::Log` SPIFFE ID.
    pub region: String,
    /// Expected shard segment in each peer's `SvidRole::Log` SPIFFE ID (default: `"data"`).
    pub expected_shard: String,
    /// Rotating leaf X.509-SVID store for this node's TLS identity.
    pub resolver: Arc<RotatingSvidStore>,
    /// Live trust bundle store shared with `SvidServerCertVerifier` / `SvidClientCertVerifier`.
    pub trust_bundle: TrustBundleStore,
    /// TLS SNI server name sent on outbound Raft peer connections.
    pub server_name: String,
    /// Timeout applied to outbound TCP connect and inbound/outbound TLS 1.3 handshakes.
    pub handshake_timeout: Duration,
}

impl DataRaftPeerMtlsConfig {
    /// Constructs a new [`DataRaftPeerMtlsConfig`] with default shard (`"data"`),
    /// default TLS SNI ([`DEFAULT_TLS_SERVER_NAME`]), and default handshake timeout
    /// ([`DEFAULT_TLS_HANDSHAKE_TIMEOUT`]).
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            region: region.into(),
            expected_shard: DEFAULT_DATA_SVID_SHARD.to_owned(),
            resolver,
            trust_bundle,
            server_name: DEFAULT_TLS_SERVER_NAME.to_owned(),
            handshake_timeout: DEFAULT_TLS_HANDSHAKE_TIMEOUT,
        }
    }

    /// Overrides the expected `SvidRole::Log` shard identifier.
    pub fn with_expected_shard(mut self, shard: impl Into<String>) -> Self {
        self.expected_shard = shard.into();
        self
    }

    /// Overrides the TLS SNI server name sent on outbound Raft peer connections.
    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = server_name.into();
        self
    }

    /// Overrides the TCP connect and TLS 1.3 handshake timeout.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Atomically swaps this node's active leaf X.509-SVID without restarting listeners
    /// or dropping existing Raft peer streams.
    pub fn rotate_leaf(&self, next_leaf: &LeafSvid) -> Result<(), DataError> {
        self.resolver
            .update(next_leaf)
            .map_err(|e| DataError::InvalidArgument(format!("failed to rotate leaf SVID: {e}")))
    }

    /// Validates configuration and builds a [`RaftPeerMtlsConfig`] ready to pass to
    /// `BoundRaftNode::bind_*_with_mtls` and `RaftConfig::with_peer_mtls`.
    pub fn build(&self) -> Result<RaftPeerMtlsConfig, DataError> {
        if self.trust_domain.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataRaftPeerMtlsConfig trust_domain must not be empty".into(),
            ));
        }
        if self.region.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataRaftPeerMtlsConfig region must not be empty".into(),
            ));
        }
        if self.expected_shard.trim().is_empty() {
            return Err(DataError::InvalidArgument(
                "DataRaftPeerMtlsConfig expected_shard must not be empty".into(),
            ));
        }
        if self.handshake_timeout.is_zero() {
            return Err(DataError::InvalidArgument(
                "DataRaftPeerMtlsConfig handshake_timeout must be non-zero".into(),
            ));
        }
        let _ = parse_tls_server_name(&self.server_name)?;

        let server_policy =
            PeerPolicy::roles_in_region(&self.trust_domain, &self.region, [SvidRoleKind::Log]);
        let client_policy =
            PeerPolicy::roles_in_region(&self.trust_domain, &self.region, [SvidRoleKind::Log]);

        let server_cfg = build_mtls_server_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            server_policy,
        )
        .map_err(|e| {
            DataError::InvalidArgument(format!("failed to build Raft peer mTLS server config: {e}"))
        })?;
        let client_cfg = build_mtls_client_config(
            Arc::clone(&self.resolver),
            self.trust_bundle.clone(),
            client_policy,
        )
        .map_err(|e| {
            DataError::InvalidArgument(format!("failed to build Raft peer mTLS client config: {e}"))
        })?;

        let acceptor =
            MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(self.handshake_timeout);
        let connector = MtlsTcpConnector::new(client_cfg)
            .with_connect_timeout(self.handshake_timeout)
            .with_handshake_timeout(self.handshake_timeout);

        let expected_td = self.trust_domain.clone();
        let expected_region = self.region.clone();
        let expected_shard = self.expected_shard.clone();

        Ok(
            RaftPeerMtlsConfig::new(acceptor, connector, self.server_name.clone())
                .with_peer_verifier(move |peer_svid: &SvidId| {
                    verify_data_raft_peer(
                        peer_svid,
                        &expected_td,
                        &expected_region,
                        &expected_shard,
                    )
                }),
        )
    }
}

fn verify_data_raft_peer(
    peer_svid: &SvidId,
    expected_td: &str,
    expected_region: &str,
    expected_shard: &str,
) -> Result<(), String> {
    if peer_svid.trust_domain != expected_td {
        return Err(format!(
            "unexpected trust domain '{}', expected '{expected_td}'",
            peer_svid.trust_domain
        ));
    }
    match peer_svid.role() {
        Ok(SvidRole::Log { region, shard, .. }) => {
            if region != expected_region {
                return Err(format!(
                    "unexpected region '{region}', expected '{expected_region}'"
                ));
            }
            if shard != expected_shard {
                return Err(format!(
                    "unexpected log shard '{shard}', expected '{expected_shard}'"
                ));
            }
            Ok(())
        }
        Ok(other) => Err(format!(
            "unexpected SPIFFE role '{other:?}' for data Raft peer"
        )),
        Err(e) => Err(format!(
            "invalid SPIFFE role path '{}' for data Raft peer: {e}",
            peer_svid.to_spiffe_uri()
        )),
    }
}

/// Stream capability hook for [`BufferedConn::has_pending_write`].
///
/// Plaintext sockets have no hidden userspace write buffer beyond `BufferedConn::wbuf`,
/// whereas `rustls` TLS streams may hold encrypted ciphertext inside `ConnectionCommon`
/// even after `BufferedConn::wbuf` has been drained (for example on writes `>= wcap`
/// that bypass `wbuf` or after partial `write_tls` / `EINTR`).
pub(crate) trait PendingWrite {
    fn wants_write(&self) -> bool {
        false
    }
}

/// Single-owner buffered bidirectional stream replacing split `BufReader<S>` + `BufWriter<S>`.
///
/// Eliminates `try_clone()` (which is impossible on `rustls` connection state and saves a file
/// descriptor on plaintext sockets too) while exposing [`Self::read_buffer`],
/// [`Self::consume_read`], and [`Self::has_pending_write`] for B1 pipelined burst coalescing.
pub(crate) struct BufferedConn<S> {
    stream: S,
    rbuf: Vec<u8>,
    rpos: usize,
    rlen: usize,
    wbuf: Vec<u8>,
    wcap: usize,
}

impl<S> BufferedConn<S> {
    pub(crate) fn new(stream: S, read_cap: usize, write_cap: usize) -> Self {
        let rcap = read_cap.max(4096);
        let wcap = write_cap.max(4096);
        Self {
            stream,
            rbuf: vec![0u8; rcap],
            rpos: 0,
            rlen: 0,
            wbuf: Vec::with_capacity(wcap),
            wcap,
        }
    }

    #[inline]
    pub(crate) fn get_ref(&self) -> &S {
        &self.stream
    }

    #[inline]
    pub(crate) fn get_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    #[inline]
    pub(crate) fn read_buffer(&self) -> &[u8] {
        &self.rbuf[self.rpos..self.rlen]
    }

    #[inline]
    pub(crate) fn consume_read(&mut self, amt: usize) {
        self.rpos = (self.rpos + amt).min(self.rlen);
    }
}

impl<S: PendingWrite> BufferedConn<S> {
    /// Returns `true` if either `self.wbuf` or the underlying stream (e.g. `rustls`
    /// encrypted output buffer) still has unflushed bytes to write.
    #[inline]
    pub(crate) fn has_pending_write(&self) -> bool {
        !self.wbuf.is_empty() || self.stream.wants_write()
    }
}

impl<S: Write> BufferedConn<S> {
    fn flush_wbuf(&mut self) -> io::Result<()> {
        let mut written = 0usize;
        while written < self.wbuf.len() {
            match self.stream.write(&self.wbuf[written..]) {
                Ok(0) => {
                    self.wbuf.drain(..written);
                    return Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "failed to write buffered data to stream",
                    ));
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.wbuf.drain(..written);
                    return Err(e);
                }
            }
        }
        self.wbuf.clear();
        Ok(())
    }
}

impl<S: Read> Read for BufferedConn<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.rpos < self.rlen {
            let avail = self.rlen - self.rpos;
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&self.rbuf[self.rpos..self.rpos + n]);
            self.rpos += n;
            return Ok(n);
        }
        if buf.len() >= self.rbuf.len() {
            return self.stream.read(buf);
        }
        self.rpos = 0;
        self.rlen = 0;
        let n = self.stream.read(&mut self.rbuf)?;
        self.rlen = n;
        let copy = n.min(buf.len());
        buf[..copy].copy_from_slice(&self.rbuf[..copy]);
        self.rpos = copy;
        Ok(copy)
    }
}

impl<S: Write> Write for BufferedConn<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.wbuf.len() + buf.len() > self.wcap {
            self.flush_wbuf()?;
            if buf.len() >= self.wcap {
                return self.stream.write(buf);
            }
        }
        self.wbuf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_wbuf()?;
        self.stream.flush()
    }
}

fn flush_server_alerts(conn: &mut ServerConnection, stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while conn.wants_write() {
        match conn.write_tls(stream) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.flush();
}

fn flush_client_alerts(conn: &mut ClientConnection, stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while conn.wants_write() {
        match conn.write_tls(stream) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.flush();
}

/// Complete a server-side TLS 1.3 handshake with bounded timeout and shutdown interruption.
///
/// On any handshake failure (including plaintext clients, untrusted CAs, expired certificates,
/// or `PeerPolicy` rejection), any queued TLS alert is flushed before returning the error.
pub(crate) fn complete_server_handshake(
    tls_config: Arc<ServerConfig>,
    mut stream: TcpStream,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<StreamOwned<ServerConnection, TcpStream>, DataError> {
    let mut conn = ServerConnection::new(tls_config)
        .map_err(|e| DataError::Io(format!("TLS server connection init failed: {e}")))?;
    let poll_read = HANDSHAKE_POLL_INTERVAL.min(timeout);
    let _ = stream.set_read_timeout(Some(poll_read));
    let _ = stream.set_write_timeout(Some(timeout));
    let deadline = Instant::now() + timeout;

    while conn.is_handshaking() {
        if stop.load(Ordering::Relaxed) {
            conn.send_close_notify();
            flush_server_alerts(&mut conn, &mut stream);
            return Err(DataError::Draining(
                "server shutting down during TLS handshake".into(),
            ));
        }
        if Instant::now() >= deadline {
            flush_server_alerts(&mut conn, &mut stream);
            return Err(DataError::Timeout("TLS server handshake timed out".into()));
        }
        match conn.complete_io(&mut stream) {
            Ok((0, 0)) if conn.is_handshaking() => {
                return Err(DataError::Io("TLS server handshake EOF".into()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => {
                flush_server_alerts(&mut conn, &mut stream);
                return Err(DataError::Io(format!("TLS server handshake failed: {e}")));
            }
        }
    }

    Ok(StreamOwned::new(conn, stream))
}

/// Complete a client-side TLS 1.3 handshake with a bounded overall timeout.
pub(crate) fn complete_client_handshake(
    tls_config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
    mut stream: TcpStream,
    timeout: Duration,
) -> Result<StreamOwned<ClientConnection, TcpStream>, DataError> {
    let mut conn = ClientConnection::new(tls_config, server_name)
        .map_err(|e| DataError::Io(format!("TLS client connection init failed: {e}")))?;
    let deadline = Instant::now() + timeout;

    while conn.is_handshaking() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            flush_client_alerts(&mut conn, &mut stream);
            return Err(DataError::Timeout("TLS client handshake timed out".into()));
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let _ = stream.set_write_timeout(Some(remaining));
        match conn.complete_io(&mut stream) {
            Ok((0, 0)) if conn.is_handshaking() => {
                return Err(DataError::Io("TLS client handshake EOF".into()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => {
                flush_client_alerts(&mut conn, &mut stream);
                return Err(DataError::Io(format!("TLS client handshake failed: {e}")));
            }
        }
    }

    Ok(StreamOwned::new(conn, stream))
}

/// Send a best-effort TLS `close_notify` alert and flush it on a server TLS stream.
pub(crate) fn shutdown_server_tls(stream: &mut StreamOwned<ServerConnection, TcpStream>) {
    stream.conn.send_close_notify();
    let _ = stream.sock.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while stream.conn.wants_write() {
        match stream.conn.write_tls(&mut stream.sock) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.sock.flush();
}

/// Send a best-effort TLS `close_notify` alert and flush it on a client TLS stream.
pub(crate) fn shutdown_client_tls(stream: &mut StreamOwned<ClientConnection, TcpStream>) {
    stream.conn.send_close_notify();
    let _ = stream.sock.set_write_timeout(Some(ALERT_FLUSH_TIMEOUT));
    while stream.conn.wants_write() {
        match stream.conn.write_tls(&mut stream.sock) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.sock.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    struct MockTlsStream {
        pending_tls: Vec<u8>,
        flushed: Vec<u8>,
    }

    impl PendingWrite for MockTlsStream {
        fn wants_write(&self) -> bool {
            !self.pending_tls.is_empty()
        }
    }

    impl Write for MockTlsStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            // Simulate rustls::Stream::write absorbing payload into internal ciphertext buffer
            // without flushing it to the socket yet.
            self.pending_tls.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushed.append(&mut self.pending_tls);
            Ok(())
        }
    }

    #[test]
    fn buffered_conn_has_pending_write_tracks_inner_wants_write_on_large_bypass() {
        let mock = MockTlsStream {
            pending_tls: Vec::new(),
            flushed: Vec::new(),
        };
        let mut conn = BufferedConn::new(mock, 4096, 4096);
        assert!(!conn.has_pending_write());

        // Write >= wcap (4096) bypasses `wbuf` and writes directly into `stream`.
        let large = vec![0xABu8; 8192];
        conn.write_all(&large).expect("write_all");
        assert!(
            conn.wbuf.is_empty(),
            "large write should bypass BufferedConn::wbuf"
        );
        assert!(
            conn.has_pending_write(),
            "has_pending_write must be true when inner stream wants_write()"
        );

        conn.flush().expect("flush");
        assert!(!conn.has_pending_write());
        assert_eq!(conn.get_ref().flushed.len(), 8192);
    }

    #[test]
    fn complete_client_handshake_classifies_stalled_peer_as_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let _accept = std::thread::spawn(move || {
            let (_s, _) = listener.accept().expect("accept");
            // Hold socket open without sending ServerHello until test finishes.
            std::thread::sleep(Duration::from_millis(500));
        });

        let authority = rvisor_infra_svid::TwoLoopAuthority::new(
            "rvisor.test",
            rvisor_infra_svid::now_unix_secs(),
            rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
            rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("authority");
        let role = rvisor_infra_svid::SvidRole::worker("us-west", "w1");
        let svid_id = rvisor_infra_svid::SvidId::from_role("rvisor.test", &role).expect("svid_id");
        let leaf = authority
            .issue_leaf(
                &svid_id,
                rvisor_infra_svid::now_unix_secs(),
                rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS,
            )
            .expect("leaf");
        let resolver = Arc::new(rvisor_infra_svid::RotatingSvidStore::new(&leaf).expect("store"));
        let client_cfg = rvisor_infra_svid::build_mtls_client_config(
            resolver,
            authority.trust_bundle_store(),
            rvisor_infra_svid::PeerPolicy::any_in_trust_domain("rvisor.test"),
        )
        .expect("client_cfg");

        let stream = TcpStream::connect(addr).expect("connect");
        let res = complete_client_handshake(
            client_cfg,
            default_tls_server_name(),
            stream,
            Duration::from_millis(80),
        );
        assert!(
            matches!(res, Err(DataError::Timeout(_))),
            "expected DataError::Timeout on stalled TLS peer, got {res:?}"
        );
    }

    fn make_test_data_raft_mtls() -> (rvisor_infra_svid::TwoLoopAuthority, DataRaftPeerMtlsConfig) {
        let now = rvisor_infra_svid::now_unix_secs();
        let authority = rvisor_infra_svid::TwoLoopAuthority::new(
            "rvisor.test",
            now,
            rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
            rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("authority");
        let role = SvidRole::log("us-west", DEFAULT_DATA_SVID_SHARD, "node-1");
        let svid_id = SvidId::from_role("rvisor.test", &role).expect("svid_id");
        let leaf = authority
            .issue_leaf(&svid_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .expect("leaf");
        let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("store"));
        let cfg = DataRaftPeerMtlsConfig::new(
            "rvisor.test",
            "us-west",
            resolver,
            authority.trust_bundle_store(),
        );
        (authority, cfg)
    }

    #[test]
    fn data_raft_peer_mtls_config_validation_and_rotate_leaf() {
        let (authority, base) = make_test_data_raft_mtls();

        // Empty trust_domain
        let mut bad_td = base.clone();
        bad_td.trust_domain = "   ".into();
        assert!(matches!(bad_td.build(), Err(DataError::InvalidArgument(_))));

        // Empty region
        let mut bad_region = base.clone();
        bad_region.region = String::new();
        assert!(matches!(
            bad_region.build(),
            Err(DataError::InvalidArgument(_))
        ));

        // Empty expected_shard
        let bad_shard = base.clone().with_expected_shard("");
        assert!(matches!(
            bad_shard.build(),
            Err(DataError::InvalidArgument(_))
        ));

        // Zero handshake_timeout
        let bad_timeout = base.clone().with_handshake_timeout(Duration::ZERO);
        assert!(matches!(
            bad_timeout.build(),
            Err(DataError::InvalidArgument(_))
        ));

        // Invalid SNI server_name
        let bad_sni = base.clone().with_server_name("not a valid sni host!");
        assert!(matches!(
            bad_sni.build(),
            Err(DataError::InvalidArgument(_))
        ));

        // Valid build + custom server name + custom timeout
        let custom = base
            .clone()
            .with_expected_shard("data")
            .with_server_name("data-raft.us-west.internal")
            .with_handshake_timeout(Duration::from_secs(3));
        let built = custom.build().expect("valid DataRaftPeerMtlsConfig::build");
        assert_eq!(built.server_name(), "data-raft.us-west.internal");

        // rotate_leaf swaps the active leaf SVID cleanly
        let now = rvisor_infra_svid::now_unix_secs();
        let next_id = SvidId::from_role(
            "rvisor.test",
            &SvidRole::log("us-west", DEFAULT_DATA_SVID_SHARD, "node-1"),
        )
        .expect("next svid_id");
        let next_leaf = authority
            .issue_leaf(&next_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .expect("next leaf");
        custom
            .rotate_leaf(&next_leaf)
            .expect("rotate_leaf should succeed");
    }

    #[test]
    fn verify_data_raft_peer_checks_trust_domain_region_role_and_shard() {
        let ok = SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "data", "n1")).unwrap();
        assert!(verify_data_raft_peer(&ok, "rvisor.test", "us-west", "data").is_ok());

        let wrong_td =
            SvidId::from_role("other.test", &SvidRole::log("us-west", "data", "n1")).unwrap();
        assert!(verify_data_raft_peer(&wrong_td, "rvisor.test", "us-west", "data").is_err());

        let wrong_region =
            SvidId::from_role("rvisor.test", &SvidRole::log("eu-west", "data", "n1")).unwrap();
        assert!(verify_data_raft_peer(&wrong_region, "rvisor.test", "us-west", "data").is_err());

        let wrong_shard =
            SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "0", "n1")).unwrap();
        assert!(verify_data_raft_peer(&wrong_shard, "rvisor.test", "us-west", "data").is_err());

        let wrong_role =
            SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "w1")).unwrap();
        assert!(verify_data_raft_peer(&wrong_role, "rvisor.test", "us-west", "data").is_err());
    }
}
