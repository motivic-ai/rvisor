# `rvisor-infra-svid`

Per-connection mTLS 1.3 X.509-SVID issuance, verification, per-hyperscaler node attestation, zero-downtime two-loop key rotation, centralized service mTLS helpers, signed data grants, and signed direct-attach tickets.

Owned by the `control` swath. Keep the crate `#![forbid(unsafe_code)]`.

## Module Layout

- `src/service.rs`: Centralized service-level mTLS 1.3 listener, connector, and PEM bootstrap helpers (`ServiceMtlsListener`, `ServiceMtlsConnector`, `ServiceMtlsServerConfig`, `ServiceMtlsClientConfig`, `ServicePemBootstrap`, `LoadedServicePem`, `VerifiedPeer`, `PeerValidator`, `DEFAULT_SERVICE_MTLS_TIMEOUT`) reused across control-plane, worker, storage, network, and data daemons.
- `src/ca.rs`: Two-loop zero-downtime CA (`RootCa`, `IntermediateCa`, `LeafSvid`, `TrustBundle`, `TrustBundleStore`, `TwoLoopAuthority`, `Ed25519KeyMaterial`, `now_unix_secs`).
- `src/identity.rs`: SPIFFE identity parsing and role/region authorization (`SvidId`, `SvidRole`, `SvidRoleKind`, `AllowedPeers`, `PeerPolicy`, `SvidError`).
- `src/x509.rs`: Pure-Rust X.509 certificate parser (`ParsedCert`) and SPIFFE SAN URI extraction.
- `src/pem.rs`: PEM file load/write helpers (`load_svid_from_pem_files`, `write_svid_pem_files`, `encode_pem_block`), serialized `PemSvidReloader`, and Unix `SIGHUP` + periodic reloader (`spawn_pem_reloader`, `spawn_sighup_reloader`, `PemSvidReloadHandle`).
- `src/tls.rs`: `rustls` TLS 1.3 mTLS config builders (`build_mtls_server_config`, `build_mtls_client_config`, `RotatingSvidStore`, `SvidResolver`, `SvidServerCertVerifier`, `SvidClientCertVerifier`, `extract_peer_svid`).
- `src/transport.rs`: Synchronous mTLS 1.3 TCP transport (`MtlsTcpAcceptor`, `MtlsTcpConnector`, `MtlsServerStream`, `MtlsClientStream`, `LeafRotationSchedule`, `SvidRotationWorker`, `SvidRotationGuard`).
- `src/attest.rs`: Generic `NodeAttestor` trait, `AttestorRegistry`, `AwsIidAttestor` (pure-Rust BER/DER CMS/PKCS#7 `SignedData` verifier for live EC2 `rsa2048` IID), `BareMetalKeyAttestor`, and `StaticTokenAttestor`.
- `src/gcp_attest.rs`: `GcpIdTokenAttestor` (strict unpadded base64url EdDSA JWT verifier for GCP instance identity tokens).
- `src/revocation.rs`: `SignedRevocationList`, `RevocationStore`, `RevocationEntry`, `RevocationTarget`, `RevocationReason`, and `FederatedTrustBundle`.
- `src/data_grant.rs`: Ed25519 `DataGrantIssuer`, `DataGrantVerifier`, `DataGrantKeyPair`/`DataGrantPublicKey`, and `parse_data_grant_key_file` for `rvisor_protocol::DataGrant` (`RVDG` v2).
- `src/ticket.rs`: Short-lived signed direct-attach tickets (`AttachTicketIssuer`, `AttachTicketVerifier`, `AttachTicketClaims`, `AttachTicketKind`, `ATTACH_TICKET_HEADER`, `DEFAULT_ATTACH_TICKET_TTL_MS`).
- `src/base64url.rs`: Strict unpadded base64url helpers (`Base64UrlError`).

## Core Invariants

- **Prefer `service.rs` for new daemons:** New or updated internal services should use `ServiceMtlsListener`, `ServiceMtlsConnector`, and `ServicePemBootstrap` instead of duplicating `rustls`/PEM/SIGHUP wiring.
- **Zero-downtime rotation:** Loop 1 rotates intermediate CAs with overlapping trust bundles; Loop 2 rotates short-lived workload leaf SVIDs via `RotatingSvidStore` without interrupting open connections.
- **Strict role & trust-domain enforcement:** Every internal TCP link (`RVSC`, `RVSP`, `RVMB`, `RVDT`, Raft, worker-to-control, cross-region) enforces trust domain, region, and explicit `SvidRoleKind` allowlists; empty allowlists are rejected (`ServiceMtlsError::EmptyAllowedRoles`).

## Verification

```sh
cargo xtask test rvisor-infra-svid
cargo xtask check
```
