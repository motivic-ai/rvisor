# `rvisor-infra-autoscaler`

Regional fleet autoscaler daemon, multi-cloud spot/on-demand provisioning drivers, spot reclaim and drain orchestration, regional blackout spillover, rollout controller, function replica-pool actuator, and deterministic discrete-event simulator.

Owned by the `control` swath. Keep the crate `#![forbid(unsafe_code)]`.

## Module Layout

- `src/daemon/`: Runnable `rvisor-infra-autoscaler` daemon
  - `mod.rs`: `AutoscalerDaemonHandle` lifecycle, startup/shutdown wiring, and status snapshot construction.
  - `cli.rs`: CLI flag parsing (`parse_args_from`, `usage_text`), `DriverKind`, `ControlAuthMode`, `TlsCliConfig`, and fail-closed validation.
  - `drivers.rs`: Multi-cloud `FleetCloudDriver` construction (`static`, `sim`/`simulated`, `aws-fleet`, `gcp`, `azure`, `burst`).
  - `loops.rs`: Main scaling tick, cloud reconciliation, regional blackout evaluation, and rollout controller loops.
  - `http_status.rs`: Status & control HTTP listener (`/healthz`, `/status`, `POST /v1/shutdown`).
  - `http_notices.rs`: Spot-notice webhook HTTP listener (`POST /v1/notices*`).
  - `mtls.rs`: SPIFFE X.509-SVID mTLS 1.3 acceptor and SIGHUP/periodic PEM reloader for daemon HTTP listeners.
  - `metrics.rs`: Daemon counters and status/metrics formatting.
  - `tests.rs`: Daemon unit and integration tests.
- `src/function_actuator/`: Function replica-pool scaling loop against `rvisor-infra-api` and `rvisor-infra-data`
  - `mod.rs`: Public re-exports and constants (`FUNCTIONS_SCALE_PATH`, `DEFAULT_FUNCTION_INTERVAL_MS`).
  - `actuator.rs`: `FunctionPoolActuator` sampling queues/replicas, posting scale decisions, and retiring drained revisions (`--shadow` posts nothing).
  - `api_client.rs`: `FunctionApiClient` / `HttpFunctionApiClient` HTTP client for the API scale route.
  - `tests.rs`: Actuator unit tests.
- `src/des/`: Deterministic discrete-event simulator (`DesSimulator`) for offline policy backtesting
  - `mod.rs`, `engine.rs`, `cloud_sim.rs`, `scenario.rs`, `scorecard.rs`, `rng.rs` (`SplitMix64`, `WorkloadScenario`, `DesScorecard`, `compare_policies`).
- **Cloud drivers & fleet abstractions:**
  - `src/ec2_fleet.rs`: `AwsEc2FleetDriver` (instant-mode EC2 `CreateFleet`, SigV4 signing, XML parsing).
  - `src/gcp_spot.rs`: `GcpSpotDriver` (`bulkInsert`, OAuth2 bearer auth, GCP preempted metadata parsing).
  - `src/azure_spot.rs`: `AzureSpotDriver` (VMSS Spot, Managed Identity / bearer auth, scheduled events parsing).
  - `src/cloud.rs`: `CloudDriver`, `StaticDriver`, `AwsDriver`, and EventBridge/IMDS spot-notice parsers.
  - `src/fleet_cloud.rs`: `FleetCloudDriver` trait, `SimulatedCloudDriver`, `BareMetalReservationDriver`, `MachineCatalogEntry`, and `CloudQuota`.
  - `src/bursting.rs`: `BurstingCloudRouter` multi-cloud failover across ordered tiers (`sim`, `aws-fleet`, `gcp`, `azure`).
- **Scaling, reconciliation, drain & lifecycle:**
  - `src/fleet_core.rs`: Sans-I/O `AutoscalerCore` state machine, startup reconciliation, and demand bucketing.
  - `src/policy.rs`: `ScalePolicy`, `TargetBandScalePolicy`, Wasm scale-plugin ABI (`RVAS`) + `ScalePluginRuntime`, and `ShadowPolicyRunner`.
  - `src/signals.rs`: `FleetSignals`, `ClassSignals`, `ShapeClassSpec`, and `GpuClassSpec`.
  - `src/drain.rs`: `DrainOrchestrator`, exposure budgets, and preemption/rebalance/maintenance drain workflows.
  - `src/reconcile.rs`: `CloudReconciler` and `SpotNoticeHub`.
  - `src/region_blackout.rs`: `RegionBlackoutScaler`, `RegionBlackoutCloudGuard`, and cross-region spillover planning (`--spillover-region`).
  - `src/rollout.rs`: `RolloutController` (`--rollout-max-unavailable`) for spot-aware worker upgrades.
  - `src/function_discovery.rs`: `FunctionDiscoveryClient` polling `GET /v1/internal/functions`.
  - `src/pool_scaler.rs`: `PoolAutoscaler` and `QueueSignalPoller` (`QueueStats` from `rvisor-infra-data`).
  - `src/membership_adapter.rs`: `MembershipAutoscalerClient` and `MembershipDrainBackend` bridging `rvisor-infra-membership`.
  - `src/host.rs`, `src/state_machine.rs`, `src/shadow.rs`, `src/json.rs`, `src/http_util.rs`, `src/error.rs`.

## Security & CLI Policies

- **Fail-closed HTTP auth (`ControlAuthMode`):** By default (`ControlAuthMode::FailClosed`), mutating endpoints (`POST /v1/shutdown`, `POST /v1/notices*`) return `403 Forbidden` unless authenticated via:
  - Constant-time Bearer token files (`--control-token-file <path>`, `--notice-token-file <path>`),
  - SPIFFE X.509-SVID mTLS 1.3 (`--tls-cert`, `--tls-key`, `--tls-ca` / `--tls-trust-bundle`, `--tls-trust-domain`, `--tls-region`, plus optional `--tls-reload-interval-secs`; all five core `--tls-*` flags are required together and reload on `SIGHUP`), or
  - Explicit loopback-only dev/test opt-in (`--allow-insecure-local-http`, which is refused on non-loopback bind addresses).
- **Fail-loud `--driver aws` policy:** `--driver aws` is explicitly rejected at CLI parse time with an error directing operators to `--driver aws-fleet` (real EC2 Fleet SigV4/XML) or `--driver sim` / `--driver simulated` (local simulation). Never silently fall back to a mock or legacy driver.
- **Singleton function actuator:** Run at most one autoscaler with `--api-addr` per API control plane so two instances do not post conflicting function scale decisions.

## Verification

```sh
cargo xtask test rvisor-infra-autoscaler
cargo xtask check
```
