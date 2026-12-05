#![forbid(unsafe_code)]

//! Per-connection mTLS 1.3 X.509-SVID issuance, verification, per-hyperscaler node attestation,
//! zero-downtime two-loop key rotation, and signed direct-attach tickets (`rvisor-infra-svid`).
//!
//! Covers all internal control-plane, worker, and cross-region links (`RVSC`, `RVSP`, `RVMB`,
//! `RVDT`, Raft, worker-to-control) as well as short-lived direct interactive attach tickets
//! (`rvisor shell`). Owned by the `control` swath.

pub mod attest;
pub mod base64url;
pub mod ca;
pub mod data_grant;
pub mod enrollment;
pub mod gcp_attest;
pub mod identity;
pub mod pem;
pub mod revocation;
pub mod sealed_secrets;
pub mod service;
pub mod ticket;
pub mod tls;
pub mod transport;
pub mod x509;

pub use attest::{
    AttestationError, AttestorRegistry, AwsIidAttestor, AwsIidConfig, AwsIidEvidence,
    AwsIidTrustKey, BareMetalEvidence, BareMetalKeyAttestor, NodeAttestor, StaticTokenAttestor,
};
pub use base64url::Base64UrlError;
pub use ca::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
    Ed25519KeyMaterial, IntermediateCa, LeafSvid, RootCa, TrustBundle, TrustBundleStore,
    TwoLoopAuthority, now_unix_secs,
};
pub use data_grant::{
    DataGrantError, DataGrantIssuer, DataGrantKeyPair, DataGrantPublicKey, DataGrantVerifier,
    parse_data_grant_key_file,
};
pub use enrollment::{
    AttestationPayload, ControlPlaneEndpoints, DEFAULT_JOIN_TOKEN_CAPACITY,
    DEFAULT_JOIN_TOKEN_TTL_SECS, ENROLLMENT_SCHEMA_VERSION, EnrollRequest, EnrollResponse,
    EnrollmentConfig, EnrollmentError, EnrollmentHttpConfig, EnrollmentHttpServer, IssuedJoinToken,
    JOIN_TOKEN_PREFIX, JoinTokenClaim, JoinTokenError, JoinTokenRecord, JoinTokenSpec,
    JoinTokenStore, MAX_JOIN_TOKEN_TTL_SECS, MIN_JOIN_TOKEN_TTL_SECS, RenewResponse,
    WorkerEnrollmentService,
};
pub use gcp_attest::{
    DEFAULT_GCP_ISSUER, DEFAULT_GCP_MAX_CLOCK_SKEW_SECS, GcpIdTokenAttestor, GcpIdTokenConfig,
    GcpJwtAlgorithm, GcpTrustKey, MAX_GCP_JWT_LEN, sign_gcp_jwt_eddsa,
};
pub use identity::{AllowedPeers, PeerPolicy, SvidError, SvidId, SvidRole, SvidRoleKind};
pub use pem::{
    LoadedSvidPem, PemReloadOutcome, PemReloadTrigger, PemSvidError, PemSvidReloader, SvidPemPaths,
    encode_pem_block, load_svid_from_pem_files, load_svid_from_pem_files_at, write_svid_pem_files,
};
#[cfg(unix)]
pub use pem::{
    PemSvidReloadHandle, spawn_pem_reloader, spawn_sighup_reloader, spawn_sighup_reloader_with_hook,
};
pub use revocation::{
    FederatedTrustBundle, REVOCATION_LIST_DOMAIN_SEPARATOR, RevocationEntry, RevocationError,
    RevocationReason, RevocationStore, RevocationTarget, SignedRevocationList,
};
pub use sealed_secrets::{
    MAX_SEALED_ALLOW_HOSTS, MAX_SEALED_EGRESS_SECRETS, MAX_SEALED_ENV_SECRETS, SEALED_SCOPE_BODY,
    SEALED_SCOPE_HEADERS, SEALED_SCOPE_KNOWN_MASK, SEALED_SECRETS_KEY_LEN, SEALED_SECRETS_VERSION,
    SealedEgressSecret, SealedSecretsError, SpawnSecretsAad, SpawnSecretsBundle,
    parse_secrets_seal_key, read_secrets_seal_key_file, seal_spawn_secrets, unseal_spawn_secrets,
};
pub use service::{
    DEFAULT_SERVICE_MTLS_TIMEOUT, LoadedServicePem, PeerValidator, ServiceMtlsClientConfig,
    ServiceMtlsConnector, ServiceMtlsError, ServiceMtlsListener, ServiceMtlsServerConfig,
    ServicePemBootstrap, VerifiedPeer,
};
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
pub use transport::{
    DEFAULT_RENEW_AT_FRACTION, LeafRotationSchedule, MtlsClientStream, MtlsServerStream,
    MtlsTcpAcceptor, MtlsTcpConnector, MtlsTransportError, SvidRotationGuard, SvidRotationWorker,
};
pub use x509::ParsedCert;
