#![forbid(unsafe_code)]

//! Warden ingress port policy, PROXY v2 preamble handling, mid-handshake freeze bound,
//! and blue-green / live-migration transient vs durable snapshot orchestration.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::crypto_backend::AeadBackend;
use crate::custom_tls13::{CustomTls13Config, CustomTls13Error, CustomTls13ServerHandshake};
use crate::proxy_v2::{ProxyV2Error, ProxyV2Header, parse_proxy_v2};
use crate::record_layer::{
    DecryptedRecord, RecordLayerError, SerializableTls13State, SnapshotKind, Tls13RecordLayer,
    TlsConnStatus,
};

/// Per-exposed-port TLS policy from the sandbox spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortTlsPolicy {
    /// Strip PROXY v2 preamble (preserving real client peer addr), terminate TLS 1.3 in the
    /// warden using `WorkerRemoteSigner`, and deliver plaintext to `guest_port`.
    Terminate { guest_port: u16 },
    /// Strip PROXY v2 preamble (preserving real client peer addr) and forward raw TLS
    /// ciphertext unmodified to `guest_port`.
    Passthrough { guest_port: u16 },
}

/// Errors from the ingress connection pipeline.
#[derive(Debug)]
pub enum IngressError {
    ProxyV2(ProxyV2Error),
    TlsHandshake(CustomTls13Error),
    RecordLayer(RecordLayerError),
    Io(std::io::Error),
    UnknownPort(u16),
}

impl From<ProxyV2Error> for IngressError {
    fn from(e: ProxyV2Error) -> Self {
        Self::ProxyV2(e)
    }
}

impl From<CustomTls13Error> for IngressError {
    fn from(e: CustomTls13Error) -> Self {
        Self::TlsHandshake(e)
    }
}

impl From<RecordLayerError> for IngressError {
    fn from(e: RecordLayerError) -> Self {
        Self::RecordLayer(e)
    }
}

impl From<std::io::Error> for IngressError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Result of reading the PROXY v2 preamble and dispatching according to `PortTlsPolicy`.
pub struct IngressAccepted {
    /// Real client peer address extracted from the PROXY v2 preamble (never the edge proxy IP!).
    pub client_peer_addr: SocketAddr,
    /// Target guest port inside the sandbox.
    pub guest_port: u16,
    /// Either a warden-terminated TLS 1.3 record layer or raw passthrough bytes.
    pub mode: IngressMode,
}

pub enum IngressMode {
    Terminated {
        record_layer: Box<Tls13RecordLayer>,
        server_name: Option<String>,
    },
    Passthrough {
        /// Initial ciphertext bytes arriving immediately after the stripped PROXY v2 header.
        initial_ciphertext: Vec<u8>,
    },
}

/// Per-port router inside the warden.
pub struct WardenIngressRouter {
    policies: HashMap<u16, PortTlsPolicy>,
    tls_config: CustomTls13Config,
}

impl WardenIngressRouter {
    pub fn new(tls_config: CustomTls13Config) -> Self {
        Self {
            policies: HashMap::new(),
            tls_config,
        }
    }

    pub fn set_policy(&mut self, exposed_port: u16, policy: PortTlsPolicy) {
        self.policies.insert(exposed_port, policy);
    }

    /// Accepts an internal leg from the edge proxy on `exposed_port`:
    /// 1. Reads and strips the PROXY v2 preamble, extracting `client_peer_addr`.
    /// 2. Under `PortTlsPolicy::Terminate`, completes the TLS 1.3 handshake with remote worker
    ///    signing and transitions to `Tls13RecordLayer`.
    /// 3. Under `PortTlsPolicy::Passthrough`, strips ONLY the PROXY v2 preamble and returns the
    ///    unmodified ciphertext bytes for delivery to `guest_port`.
    pub fn accept_over_tcp(
        &self,
        exposed_port: u16,
        stream: &mut TcpStream,
        fallback_peer: SocketAddr,
    ) -> Result<IngressAccepted, IngressError> {
        let policy = *self
            .policies
            .get(&exposed_port)
            .ok_or(IngressError::UnknownPort(exposed_port))?;

        // Step 1: Stream-parse and strip the PROXY v2 preamble.
        let mut buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 1024];
        let (header, consumed) = loop {
            if let Some(parsed) = parse_proxy_v2(&buf)? {
                break parsed;
            }
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(IngressError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF before PROXY v2 header completed",
                )));
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let client_peer_addr = match header {
            ProxyV2Header::Proxy { client_addr, .. } => client_addr,
            ProxyV2Header::Local => fallback_peer,
        };
        let remaining = buf.split_off(consumed);

        // Step 2: Apply PortTlsPolicy.
        match policy {
            PortTlsPolicy::Passthrough { guest_port } => Ok(IngressAccepted {
                client_peer_addr,
                guest_port,
                mode: IngressMode::Passthrough {
                    initial_ciphertext: remaining,
                },
            }),
            PortTlsPolicy::Terminate { guest_port } => {
                let mut hs = CustomTls13ServerHandshake::new(self.tls_config.clone());
                if !remaining.is_empty() {
                    hs.feed_rx(&remaining);
                }
                let established = loop {
                    if let Some(est) = hs.poll()? {
                        let tx = hs.take_tx();
                        if !tx.is_empty() {
                            stream.write_all(&tx)?;
                            stream.flush()?;
                        }
                        break est;
                    }
                    let tx = hs.take_tx();
                    if !tx.is_empty() {
                        stream.write_all(&tx)?;
                        stream.flush()?;
                    }
                    let n = stream.read(&mut tmp)?;
                    if n == 0 {
                        return Err(IngressError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "EOF during TLS 1.3 handshake",
                        )));
                    }
                    hs.feed_rx(&tmp[..n]);
                };
                Ok(IngressAccepted {
                    client_peer_addr,
                    guest_port,
                    mode: IngressMode::Terminated {
                        record_layer: Box::new(established.record_layer),
                        server_name: established.server_name,
                    },
                })
            }
        }
    }
}

/// Outcome of attempting to freeze a connection that is currently mid-handshake (Hazard B:F4.3 / S:D11.2).
#[derive(Debug)]
pub enum FreezeHandshakeOutcome {
    /// Handshake finished within the freeze bound and was cleanly transitioned into a live
    /// transient snapshot state!
    CompletedAndSnapshotted {
        state: SerializableTls13State,
        leftover_ciphertext: Vec<u8>,
        elapsed: Duration,
    },
    /// Handshake did not finish within `bound`: connection was cleanly reset (never hangs freeze
    /// and never emits corrupt partial-handshake state).
    TimedOutAndReset {
        state: SerializableTls13State,
        elapsed: Duration,
    },
}

/// Freezes a mid-handshake TCP connection with a strict maximum wait `bound` (e.g. 50 ms).
///
/// Enforces a bounded mid-handshake freeze wait:
/// - Waits up to `bound` for the peer's `Finished` flight so fast handshakes complete cleanly.
/// - If the handshake does not complete within `bound`, resets the connection cleanly and emits
///   `TlsConnStatus::Reset` (all secrets zeroed) instead of hanging the sandbox freeze or
///   serializing half-handshake state.
pub fn freeze_mid_handshake_with_bound(
    hs: &mut CustomTls13ServerHandshake,
    stream: &mut TcpStream,
    bound: Duration,
    snapshot_kind: SnapshotKind,
) -> FreezeHandshakeOutcome {
    let start = Instant::now();
    let deadline = start + bound;
    let prev_timeout = stream.read_timeout().ok().flatten();
    let mut tmp = [0u8; 2048];

    loop {
        match hs.poll() {
            Ok(Some(mut est)) => {
                let tx = hs.take_tx();
                if !tx.is_empty() {
                    let _ = stream.write_all(&tx);
                }
                let _ = stream.set_read_timeout(prev_timeout);
                let state = est.record_layer.snapshot(snapshot_kind);
                let leftover = if snapshot_kind == SnapshotKind::Transient {
                    est.record_layer.take_buffered_rx_ciphertext()
                } else {
                    Vec::new()
                };
                return FreezeHandshakeOutcome::CompletedAndSnapshotted {
                    state,
                    leftover_ciphertext: leftover,
                    elapsed: start.elapsed(),
                };
            }
            Ok(None) => {
                let tx = hs.take_tx();
                if !tx.is_empty() {
                    let _ = stream.write_all(&tx);
                }
            }
            Err(_) => {
                let _ = stream.set_read_timeout(prev_timeout);
                return FreezeHandshakeOutcome::TimedOutAndReset {
                    state: SerializableTls13State::reset_state(),
                    elapsed: start.elapsed(),
                };
            }
        }

        let now = Instant::now();
        if now >= deadline {
            let _ = stream.set_read_timeout(prev_timeout);
            return FreezeHandshakeOutcome::TimedOutAndReset {
                state: SerializableTls13State::reset_state(),
                elapsed: start.elapsed(),
            };
        }

        let remaining = deadline.saturating_duration_since(now);
        let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_millis(5))));
        match stream.read(&mut tmp) {
            Ok(0) => {
                let _ = stream.set_read_timeout(prev_timeout);
                return FreezeHandshakeOutcome::TimedOutAndReset {
                    state: SerializableTls13State::reset_state(),
                    elapsed: start.elapsed(),
                };
            }
            Ok(n) => {
                hs.feed_rx(&tmp[..n]);
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                // Re-check deadline on next iteration
            }
            Err(_) => {
                let _ = stream.set_read_timeout(prev_timeout);
                return FreezeHandshakeOutcome::TimedOutAndReset {
                    state: SerializableTls13State::reset_state(),
                    elapsed: start.elapsed(),
                };
            }
        }
    }
}

/// Helper: exchanges encrypted TLS 1.3 records over a `TcpStream` using `Tls13RecordLayer`,
/// automatically responding to peer `KeyUpdate(update_requested)` if received.
pub fn tcp_read_decrypted_app_data(
    layer: &mut Tls13RecordLayer,
    stream: &mut TcpStream,
) -> Result<Option<Vec<u8>>, IngressError> {
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(rec) = layer.try_decrypt_next()? {
            match rec {
                DecryptedRecord::ApplicationData(data) => return Ok(Some(data)),
                DecryptedRecord::KeyUpdatedRxOnly | DecryptedRecord::IgnoredCcs => continue,
                DecryptedRecord::KeyUpdatedRxAndTx { response_record } => {
                    stream.write_all(&response_record)?;
                    stream.flush()?;
                    continue;
                }
                DecryptedRecord::CloseNotify => return Ok(None),
            }
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(None);
        }
        layer.push_rx_ciphertext(&tmp[..n]);
    }
}

/// Models the blue-green warden upgrade commit rule (Hazard S:D11.1):
/// - Old warden freezes and produces a transient snapshot (without advancing seqs).
/// - New warden restores in `Standby` mode (cannot encrypt/send any TLS records until committed!).
/// - If new warden fails before commit, old warden resumes with ZERO nonce reuse.
/// - Once committed, old warden is retired and new warden activates cleanly.
pub struct StandbyTlsConnection {
    layer: Tls13RecordLayer,
    committed: bool,
}

impl StandbyTlsConnection {
    pub fn restore_standby(
        state: SerializableTls13State,
        leftover_rx: Vec<u8>,
        backend: AeadBackend,
    ) -> Result<Self, RecordLayerError> {
        let mut layer = Tls13RecordLayer::from_state(state, backend)?;
        if !leftover_rx.is_empty() {
            layer.push_rx_ciphertext(&leftover_rx);
        }
        Ok(Self {
            layer,
            committed: false,
        })
    }

    pub fn is_ready(&self) -> bool {
        self.layer.status() == TlsConnStatus::Active
    }

    /// Commits the blue-green handover (called ONLY after the old warden is retired!).
    pub fn commit(mut self) -> Tls13RecordLayer {
        self.committed = true;
        self.layer
    }
}
