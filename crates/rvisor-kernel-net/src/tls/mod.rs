//! Package T9: TLS 1.3 warden/worker split (Option A2) backed solely by `ring = "0.17"`.
//!
//! Architecture summary:
//! - [`crypto`]: Hardware-accelerated AEAD (`AES_128_GCM`, `AES_256_GCM`,
//!   `CHACHA20_POLY1305`), HKDF/HMAC/SHA-256/SHA-384, X25519 ECDHE, and safe wipe primitives.
//! - [`signer`]: Worker-side [`WorkerRemoteSigner`] holding private keys scoped by
//!   `(JobId, CertId)`, enforcing RFC 8446 §4.4.3 98-byte domain separation, dedicated
//!   signing queue, per-job token bucket (Hazard B:F4.3), and Unix domain socket IPC.
//! - [`record`]: Plain-data [`SerializableTls13State`] (`120`-byte compact and `216`-byte
//!   full table rows, wiped on drop, `[REDACTED]` Debug), [`Tls13RecordLayer`] with RFC 8446
//!   §4.6.3 `KeyUpdate`, [`SnapshotKind`] durable secret stripping, blue-green standby commit
//!   guard (Hazard S:D11.1), and [`TlsConnTable`] with lazy AEAD side-table expansion.
//! - [`handshake`]: Minimal server-only RFC 8446 TLS 1.3 handshake (`X25519` +
//!   `HelloRetryRequest`, zero session tickets, remote `CertificateVerify`, exact
//!   post-`Finished` leftover preservation, and bounded mid-handshake freeze).
//! - [`ingress`]: Streaming HAProxy PROXY protocol v2 parser (IPv4 & IPv6 + TLVs),
//!   per-port [`PortTlsPolicy`], and [`IngressTlsRouter`].

pub mod crypto;
pub mod handshake;
pub mod ingress;
pub mod record;
pub mod signer;
pub mod state;
pub mod table;

pub use crypto::{CryptoError, SecretBuf, Tls13CipherSuite};
pub use handshake::{
    FreezeHandshakeOutcome, Tls13Established, Tls13HandshakeError, Tls13ServerConfig,
    Tls13ServerHandshake,
};
pub use ingress::{
    IngressAccepted, IngressError, IngressMode, IngressTlsRouter, MAX_PROXY_V2_PAYLOAD_LEN,
    PROXY_V2_FIXED_HEADER_LEN, PROXY_V2_SIG, PortTlsPolicy, ProxyV2Error, ProxyV2Header,
    ProxyV2Tlv, TlsCertChain, encode_proxy_v2, encode_proxy_v2_local, encode_proxy_v2_tlvs,
    parse_proxy_v2, tcp_read_decrypted_app_data,
};
pub use record::Tls13RecordLayer;
pub use signer::{
    CertId, PerJobRateLimit, RemoteSignError, RemoteSigner, TLS13_SERVER_VERIFY_PREFIX,
    TLS13_VERIFY_PAYLOAD_LEN_SHA256, TLS13_VERIFY_PAYLOAD_LEN_SHA384, TlsSignatureScheme,
    WorkerPrivateKey, WorkerRemoteSigner, validate_tls13_server_verify_payload,
};
#[cfg(unix)]
pub use signer::{UnixSocketRemoteSignerClient, UnixSocketRemoteSignerServer};
pub use state::{
    COMPACT_ROW_BYTES, CONTENT_TYPE_ALERT, CONTENT_TYPE_APPLICATION_DATA,
    CONTENT_TYPE_CHANGE_CIPHER_SPEC, CONTENT_TYPE_HANDSHAKE, DecryptedRecord, FULL_ROW_BYTES,
    HANDSHAKE_TYPE_KEY_UPDATE, KeyUpdateRequest, MAX_TLS13_CIPHERTEXT_LEN, MAX_TLS13_PLAINTEXT_LEN,
    RecordLayerError, SerializableTls13State, SnapshotKind, TlsConnStatus, compute_tls13_nonce,
};
pub use table::{TlsConnId, TlsConnTable, TlsTableSnapshotCompact, TlsTableSnapshotFull};
