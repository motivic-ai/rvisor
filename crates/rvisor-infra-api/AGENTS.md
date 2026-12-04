# `rvisor-infra-api`

Regional HTTP/1.1 JSON API front and `rvisor-rpc` (`RVRP`) binary SDK edge for sandboxes, functions, cron triggers, workflows, image builds, tunnels, consoles, and internal ingress/service control.

Owned by the `control` swath. Keep the crate `#![forbid(unsafe_code)]`.

## Listener & Transport Architecture

- **Public/internal HTTP/1.1 listener (`--listen <host:port>`):** Serves `/healthz` (always unauthenticated), `/v1/version`, `/v1/sandboxes/*`, `/v1/functions/*`, `/v1/triggers/cron/*`, `/v1/workflows/*`, `/v1/image-builds/*`, `/v1/frontend/*`, `/v1/ingress/*`, and `/v1/internal/*`. Supports ephemeral `127.0.0.1:0` with atomic `--addr-file <path>`.
- **Binary SDK edge listener (`--rpc-listen <host:port>`):** Optional `rvisor-rpc` (`RVRP`) TCP listener (`src/rpc_edge.rs`), optionally secured with TLS 1.3 via `--rpc-tls-cert <path>` and `--rpc-tls-key <path>`.
- **Internal SPIFFE mTLS 1.3 mesh (`--tls-*`):** Optional `--tls-cert`, `--tls-key`, `--tls-trust-bundle`, `--tls-trust-domain`, `--tls-region` (all five or none, SIGHUP-reloadable, plus optional `--tls-log-shard` for single-shard `--log`/`--scheduler`). `src/mtls.rs` provides `ApiMtlsConnector` (dials `Log`, `Membership`, `Worker`, `Scheduler`, `Edge`) and `ApiMtlsListener` (accepts internal/edge mTLS links).
- **Backends:** Connects to replicated `rvisor-infra-membership` (`--membership-addr`), multi-shard `rvisor-infra-log` (`--shard <id>=<host:port[,...]>`), single-shard `--log`/`--scheduler`, or embedded `--state-dir` for local tests; optional `--data-addr` for durable `rvisor-infra-data` function pool storage.

## Module Layout

- **Server, listeners & HTTP/RPC dispatch:**
  - `src/lib.rs`, `src/main.rs`: `ApiServer`, `ApiConfig`, CLI argument parsing, and dual-listener startup/shutdown.
  - `src/http.rs`, `src/json.rs`, `src/cursor.rs`: Blocking HTTP/1.1 parser/responder, JSON helpers, and pagination cursors.
  - `src/routes.rs`, `src/routes_m5.rs`: `/v1/sandboxes`, `/v1/frontend/*`, `/v1/version`, `/v1/ingress/*`, `/v1/internal/*`, and control-plane route handlers.
  - `src/rpc_edge.rs`: `rvisor-rpc` (`RVRP`) binary SDK edge server (TCP and TLS 1.3).
- **Log routing, membership & worker RPC:**
  - `src/backend.rs`, `src/router.rs`: `ApiBackend`, `MultiShardBackend`, deterministic `route_create`/`route_resume`, pipelined leader batching, and automatic `NotLeader`/`StaleLeaderTerm` failover.
  - `src/membership_bridge.rs`: `MembershipApiBridge` for live shard discovery and worker views.
  - `src/mtls.rs`: `ApiMtlsConnector` and `ApiMtlsListener` for the SPIFFE X.509-SVID mTLS 1.3 mesh.
  - `src/worker_rpc.rs`: Direct `RVSP` worker RPCs (`TerminateRequest`, `SnapshotRequest`, console, exec) authenticated via `--peer-key-file` HMAC-SHA256 (`rvisor_protocol::peer_auth`).
- **Auth, tenancy & tokens:**
  - `src/tenancy.rs`: `TenantRegistry`, salted SHA-256 API keys, per-tenant/per-tier token-bucket rate limiting (`429` + `Retry-After`), and per-shard/per-tier quotas.
  - `src/service_auth.rs`: `ServiceTokenStore` and service bearer token authorization (authenticated by default).
  - `src/router_tokens.rs`: `RouterTokenStore` issuing revocable tokens scoped strictly to `(tenant_id, service_id)`.
- **Sandboxes, specs, consoles, exec & tunnels:**
  - `src/spec.rs`: `SpecStore` for inline `ColdBootSpec` composition (`--blob-dir`, `--image-alias`) and `net_policy` header validation.
  - `src/constraints.rs`: Parsing/validation for canonical `rvisor_protocol::JobSchedulingConstraints` and GPU requests.
  - `src/console.rs`: `GET /v1/sandboxes/<id>/attach` (`Upgrade: rvisor-console/1`), `/output`, and resize forwarding.
  - `src/exec.rs`: `POST /v1/sandboxes/<id>/exec` live command execution.
  - `src/tunnels.rs`: Sandbox tunnel registration and derived tunnel tokens (`--tunnel-token-key-file`).
  - `src/locations.rs`: `GET /v1/internal/locations/<job_id>` shard-verified worker location lookups.
- **Ingress, functions, cron, workflows & image builds:**
  - `src/directory.rs`, `src/internal_ingress.rs`: `TenantAliasDirectory`, `IngressDirectory`, `CertificateKeySource`, ACME HTTP-01 challenges, `/v1/internal/ingress/wakeup`, `/v1/internal/ingress/version` (with `directory_epoch`), and remote TLS 1.3 `CertificateVerify` signing (`--ingress-signer-token`).
  - `src/functions.rs`, `src/function_store.rs`: `/v1/functions` CRUD, revisions, `/admissions`, `/v1/internal/functions` discovery/scale, and `rvisor-infra-data` persistence.
  - `src/cron.rs`: `/v1/triggers/cron` 5-field UTC cron triggers firing deterministic `RequestId`s.
  - `src/workflows.rs`: `/v1/workflows` CRUD and durable step-state runs.
  - `src/image_builds.rs`, `src/image_build_contexts.rs`: `POST /v1/image-builds`, context uploads, and `JobKind::ImageBuild` submission/status.

## Core Invariants & Security Rules

- **Never invent `JobId` in the API front:** The request log assigns `JobId` on commit. Route creates deterministically by request/tenant and resumes to `job_id.shard`.
- **Fail-closed auth on non-loopback:** Binding a non-loopback address without `--api-key`, `--api-key-file`, `RVISOR_API_KEY`, or tenants is refused unless `--allow-unauthenticated` is explicitly passed.
- **No API-to-scheduler RPC:** The request log (`rvisor-infra-log`) is the sole interface between API and scheduler. Direct worker RPCs (terminate, snapshot, console, exec) look up the current `PlacementRecord` from the log first.
- **Batch tier gating:** `"tier":"batch"` creates are accepted only when `--enable-batch-tier` is set.
- **Test isolation:** Always bind `127.0.0.1:0` and use unique temp directories for `--state-dir` and `--addr-file`.

## Verification

```sh
cargo xtask test rvisor-infra-api
cargo xtask check
```
