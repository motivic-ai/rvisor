#![forbid(unsafe_code)]

//! Per-connection mTLS 1.3 X.509-SVID issuance, verification, per-hyperscaler node attestation,
//! zero-downtime two-loop key rotation, and signed direct-attach tickets (`rvisor-infra-svid`).
//!
//! Covers all internal control-plane, worker, and cross-region links (`RVSC`, `RVSP`, `RVMB`,
//! `RVDT`, Raft, worker-to-control) as well as short-lived direct interactive attach tickets
//! (`rvisor shell`). Owned by the `control` swath.

pub mod attest;
pub mod ca;
pub mod identity;
pub mod ticket;
pub mod tls;
pub mod x509;

pub use attest::{
    AttestationError, AttestorRegistry, AwsIidAttestor, AwsIidConfig, AwsIidEvidence,
    AwsIidTrustKey, BareMetalEvidence, BareMetalKeyAttestor, NodeAttestor, StaticTokenAttestor,
};
pub use ca::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
    Ed25519KeyMaterial, IntermediateCa, LeafSvid, RootCa, TrustBundle, TrustBundleStore,
    TwoLoopAuthority, now_unix_secs,
};
pub use identity::{AllowedPeers, PeerPolicy, SvidError, SvidId, SvidRole, SvidRoleKind};
pub use ticket::{
    ATTACH_TICKET_HEADER, AttachTicketClaims, AttachTicketIssuer, AttachTicketKeyPair,
    AttachTicketKind, AttachTicketPublicKey, AttachTicketVerifier, AttachTicketVerifyOptions,
    DEFAULT_ATTACH_TICKET_TTL_MS, MAX_ATTACH_TICKET_LEN, TicketError,
};
pub use tls::{
    RotatingSvidStore, SvidClientCertVerifier, SvidResolver, SvidServerCertVerifier,
    build_mtls_client_config, build_mtls_client_config_with_verifier, build_mtls_server_config,
    build_mtls_server_config_with_verifier, extract_peer_svid, peer_svid_from_client_conn,
    peer_svid_from_server_conn,
};
pub use x509::ParsedCert;
