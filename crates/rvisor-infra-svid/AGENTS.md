# `rvisor-infra-svid`

Owned by the `control` swath.

## Scope

- Per-connection mTLS 1.3 X.509-SVID issuance, verification, and bundle distribution across all
  internal TCP links (`RVSC`, `RVSP`, `RVMB`, `RVDT`, Raft, worker↔control, cross-region).
- Generic `NodeAttestor` trait with per-hyperscaler implementations (AWS IID PKCS#7 first, plus
  bare-metal/static token attestors) driving the worker `Provisioning -> Attesting -> Joining` path.
- Two-loop zero-downtime key rotation (intermediate CA rotation + short-lived workload leaf rotation
  with overlapping trust bundles).
- Short-lived signed direct-attach tickets for interactive sessions (`rvisor shell`) bypassing the
  control plane on the byte stream.
