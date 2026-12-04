# Devex Swath — Roadmap

Last full pass at `origin/main` `2256b477` (2026-12-03; post-pause resume, `#2639`). Swath owns: `crates/rvisor`, `crates/rvisor-sdk`, `python/`, `e2e/`, `crates/rvisor-guest`, `crates/rvisor-conformance`, `crates/rvisor-bench`, `crates/xtask`, `.github/workflows/ci.yml`, `.github/workflows/ci-coordinator.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `.github/modal/`, `docker/`, `dashboard/`, `docs/roadmap/devex.md`, and `docs/swaths/devex.md`. Shared contract crate authored by devex (orchestrator queues `[contract]` PRs): `crates/rvisor-rpc`.

---

## State on `main` (`2256b477`)

- **`xtask` policy, binary versioning, & benchmark dispatch (`crates/xtask`):**
  - Enforces Rule 1/H1 crate DAG, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 workspace deps, toolchain alignment (`1.100.0`), `verify_binary_version_alignment` (`vN`), `Cargo.lock` drift check (`[contract]` `#1803`), runtime checkout root detection (`#2027`), `rustfmt`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`.
  - Reports monotonic `vN` via `xtask -V` / `--version` / `version` (`#1182`).
  - Unified benchmark entrypoints: `cargo xtask bench storage` (`#864`), `cargo xtask bench cutover` (`#856`), `cargo xtask bench hooks` (`#998`, baseline `#1235`), and `cargo xtask bench des` (`#1182`).
- **Multi-arch static musl, Ubuntu, & Vivid fixtures (`crates/xtask`, `fixtures/`):** Atomically builds `aarch64-linux-musl/{spinloop,spinloop-raw-sigaction}` and `x86_64-linux-musl/spinloop`, fetches sha256-pinned Alpine v3.21 `busybox-static-1.37.0-r15` from this repository's fixture pre-release first and Alpine's mirror second (`#263`, `#2404`, `#2431`), fetches upstream `ubuntu-base` 24.04.5 tarballs (`#405`), and builds Vivid guest kernel/rootfs + static init cpio (`--vivid`, `--vivid-agent`, `#2271`).
- **Native Modal VM runners, CI coordinator, & CI workflow (`.github/modal/`, `.github/workflows/ci-coordinator.yml`, `.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `docker/dev.Dockerfile`):**
  - Single-use native Ubuntu 24.04 Modal VMs restored from compiled caches of `main`, with whole-workspace PR/queue runs sharded across restored VMs (`#1357`–`#1361`, `#1459`, `#1494`, `#1527`, `#1545`, `#1583`, `#1598`, `#1618`, `#1641`, `#1671`, `#1948`, `#2214`, `#2268`). Falls back to hosted 4-vCPU Blacksmith runners when `RVISOR_CI_HEARTBEAT` is stale. `.github/modal/live_shards.py` pins `.github/workflows/ci.yml` by `WORKFLOW_SHA256`.
  - 2-arch required CI (`Linux (x86_64)` and `Linux (arm64)`) with 8-output change-scoped planning (`ci-plan.py`: `check`, `tests`, `test_filter`, `stack`, `warden`, `gpu`, `vivid`, `edge`), `cargo-nextest` parallel execution with `-E` filter, single retry, and 3-minute slow-test limit (`#763`, `#782`, `#1032`, `#2077`), machine-state sampling (`#1525`), kernel-mode userfaultfd on Modal x86-64 (`#2080`), tracked-file zero-byte verification before and after test builds (`#2502`, for `#2472`), U2 snapshot-compat CI gating (`#708`), guarded `tcp_rtt_us`/`tcp_bulk_mbps` checks (`#865`), and **Trunk Merge Queue** (`/trunk merge`, `#734`).
  - Required no-skip steps: x86-64 Vivid fixture & `/dev/kvm` on Modal runners only (`#1851`, `#1902`), Vivid boot/partial-restore/guest-agent checks by name (`#2030`, `#2099`, `#2425`), arm64 KVM and Vivid monitor/agent tests in an emulated-EL2 guest on x86-64 PR/queue jobs (`#2273`, `#2453`, `#2495`, `#2540`), and the edge's two network-namespace tests (`#2462`).
- **`rvisor-guest` & Vivid guest agent (`crates/rvisor-guest`):**
  - Zero-dep guest library & CLI for `/run/rvisor/{events,maintenance,hold,meta,snapshot,fork,lifetime,load,signal}` and cgroup v2 limits, structured transaction error parsing, live `rvisor-warden` S8 + signal + snapshot-carry tests (`#662`, `#870`, `#1144`), and monotonic `vN` `-V`/`--version`/`version [--json]` (`#1212`).
  - `rvisor-vivid-agent`: `#![forbid(unsafe_code)]` transport-neutral core (`#1445`), control protocol messages (`[contract]` `#2088`), quiesce/release/restore lifecycle handlers and host `Client` (`#2114`), live booted-guest agent channel (`#2192`), and static PID 1 init shipped as a cpio (`vivid_init.rs`, `#2271`).
- **`rvisor-sdk` (`crates/rvisor-sdk`):** Zero-dep pooled HTTP/1.1 keep-alive + unified `RVRP` v2 (`rvrp://`/`rvrps://`) Rust client covering:
  - Sandbox lifecycle: `on-demand`/`spot`/`batch` (`#595`), `runtime` `rvisor|bare` (`#877`), inline-spec `argv`/`env`/`tty` + `spec_digest` (`#589`), `#794` `JobSchedulingConstraints` (`#1185`), `region_blackout` & `missing` states (`#728`), non-idempotent replay guard (`#557`), `RVISOR_API_KEY_FILE` (`#380`), text `job-…`/`worker-…` IDs (`#2106`), distinct exec errors & read timeout tracking exec timeout (`#1586`), `POST /v1/sandboxes/<id>/fork` (`#2046`, `[contract]` `#2100`), digest-free RVRP resume (`[contract]` `#2282`), and named interactive sandbox create (`#1348`, `#2598`).
  - Binary version & direct attach: `GET /v1/version`, `X-Rvisor-Binary-Version`, `POST /v1/sandboxes/<id>/attach-ticket` (`#1185`), and interactive console `attach_console` / `sandbox_output` (`#424`, `#547`).
  - Snapshot lifecycle (`#402`): snapshot, clone, default `last_snapshot` resume, `SandboxInfo.last_snapshot`, and `DELETE /v1/snapshots/<hex64>[?tenant_id=N]` (`#609`, `#1241`).
  - Compute & M5/M6 surfaces: `/v1/frontend/*`, `WorkerInfo` topology (`#966`), `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/{routes,domains,certs,acme/*}` (`#711`), service bearer tokens & `auth_mode` (`#676`), `/v1/functions` revisions, status, rollback, retire & `max_concurrency` (`#854`, `#1601`), `/v1/triggers/cron` (`#854`), `/v1/workflows` CRUD & durable runs (`#897`), and `rvisor-infra-registry` client (`#846`).
- **`rvisor` CLI & local stack (`crates/rvisor`):**
  - Subcommands: `-V`/`--version`, `version [--json]`, `sandbox`, `frontend`, `alias`, `tenant`, `ingress`, `token`, `function` (revisions/status/rollback/retire/max-concurrency `#1601`), `cron`, `workflow`, `machines`, `local up` / `local smoke`; 20-character job-id table formatting (`#2059`); single-connection `rvisor shell` upgrade (`#1348`, `#2598`); simulator terminal-resume parity (`#2135`) and `#402` parity (`#1273`).
  - `rvisor local up --mode real --worker null|real`: `--workers N`, mode-`0600` `--peer-key-file` (`#881`), zero lease stand-ins (`#982`), real-worker `--net` + `--egress-uplink host` by default (`#1174`), hardened `DataUnixBridge` (`--data-socket`) and `--data-relay` (`RVISOR_DATA_WORKER_SOCKET`, `#1312`, `#1335`), `--pid-file` (`#1716`), `--log-dir` (`#1746`), `--edge` service router (`RVISOR_EDGE_URL`/`RVISOR_EDGE_SERVICE_ID`/`RVISOR_EDGE_TUN`, `#2578`), `--client-env` with remote `RVISOR_RPC_URL` (`#982`), and `--shell` Ubuntu seeding (`#587`, `#1215`).
- **Python SDK (`python/src/rvisor/`):** Zero-dep Modal-style Python 3.10+ SDK matching every `rvisor-sdk` surface above, plus pause/resume handles in place or by ID (`#1736`, `#1748`), exec errors (`#1586`), `fork` (`#2046`), `function` revisions/status/rollback/retire/`max_concurrency` (`#1601`), `LockContendedError` (`#1697`), text `job-…`/`worker-…` IDs (`#2106`, `#2126`), pooled HTTP/1.1 + `RVRP` v2 (`#700`), and `RVDT` data client with `DrainingError` (`#570`), `QueueStats`, and `file:///run/rvisor/data` chardev transport (`#631`).
- **Unified tiered E2E suite (`e2e/run_e2e.py`, `e2e/run_gpu_e2e.py`):** Tiers `g1`, `rpc`, `frontend`, `m3`, `m5`, `data`, `compute`, `net`, `perf`, `remote`, `shell`, plus scripted GPU E2E (`#1202`), terminal-resume checks (`#2135`), seeded guest real-stack snapshot tests (`#2023`), `--client-env` shell spec digest preservation & help text (`#1444`, `#1532`), `--runtime-bench`, and `--self-test`.
- **Dashboard (`dashboard/`):** Pinned React prototype with windowed inventory, URL as view state, `window.__dash` instrumentation, 20-char job-id grid (`#1425`, `#2059`, `#2106`).
- **`rvisor-conformance` (`crates/rvisor-conformance`):** Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers), 3-column runner (`native | runsc | rvisor`) with staged `--rootfs` (`#525`), `--rvisor-platforms` matrix (`#703`), `tier3`/`net-sockets` (`#903`), x86-64 Tier 0–3 three-column baseline at `3e67bf19` (`#1338`), U2 snapshot-compat corpus with version 3 image-root manifest (`#708`, `#1495`), and monotonic `vN` metadata (`#1204`).
- **`rvisor-bench` (`crates/rvisor-bench`):**
  - Core scoreboards: `null-worker` (with refusal/fence/frame/wait diagnostics `#914`, `#2199`, `#2413`, `#2475`), `loadgen`, `join --live`, `drain`, `create`, `cutover`, `snapshot`, settled loopback TCP (`#865`), `runtime`, `workloads`, `storage`, `gpu` & `gpu-snapshot` & `gpu-parity --clone` (`#1135`, `#1191`, `#1955`, `#2325`, `#2474`), SDK lifecycle (`#1349`), runtime workloads (`#1354`), serial create (`#1356`), and idle cohort memory (`#1353`).
  - Committed harnesses & records: dashboard read-load harness (`dashboard_load/`, `#1401`, `#1681`, `#1797`, `#2004`, `#2161`) and grid records (`#2020`, `#2293`, `#2460`); self-checking log chatter workload & tailer (`#1716`, `#1772`); build-context upload harness & two-machine record (`context_upload/`, `#1759`, `#1878`); data parity driver, Modal adapter & paired sweep (`parity/`, `#1547`, `#1975`); root-disk lifecycle workload (`#2018`, `#2058`, `#2091`).
- **`crates/rvisor-rpc` (`RVRP` v2 unified transport):** `#![forbid(unsafe_code)]`, `0` proc-macros, `mio` + `rustls` TLS 1.3, dual-target `rvrpc-codegen` (Rust + pure-stdlib Python), parked-durable flush hook (`#425`), EOF-chunk reply delivery (`#488`), `SnapshotSandbox`/`RestoreSandbox` (`#355`), `ForkSandbox` (`[contract]` `#2100`), and digest-free resume (`[contract]` `#2282`).

---

## In flight (`2256b477`, 2026-12-03)

| PR / issue | What | State | Next |
|---|---|---|---|
| `#2581` (`devex/ci-local-edge`) | CI: require `local_edge_routes_to_sandbox` (`RVISOR_REQUIRE_LOCAL_EDGE=1`) and run `rvisor` tests on edge changes (`Part of #2367`) | Draft; merged with `main` (4 `.github/` files); pass-2 independent review approved at `235e0b9d`; CI running | Verify `RAN` lines in both CI job logs, mark ready, `/trunk merge`, close `#2367` |
| `#2644` (`devex/parity-future-wakeup`) | Parity driver `future_wakeup` multi-process mode + test-only future adapter (`Part of #2486`, `Closes #2616`) | Ready, approved, CI green, queued in Trunk Merge Queue (`/trunk merge` posted at `bd577cf4`); 50 unit tests + 4 live loopback `rvisor-infra-data` trials passed on Linux x86-64; notes posted on `#2616` | Watch Trunk merge and verify covering `main` CI run |
| `#2071` (`devex/function-deploy`) | Python SDK deployed Function + replica + inline-spec support in `functions.rs` (`#1384`, prereq for `#1932`) | Draft; merged with `main` (`61217ad1`); control approved the `SpecStore` disposition and requested two changes in `functions.rs` + tests in `create_inline_spec.rs` | Address control's two `functions.rs` findings + tests, get independent review of Python/e2e files and control's re-read, then hand off to orchestrator for queue |
| `#1672` (`devex/sdk-tunnels`) | SDKs and CLI sandbox tunnels | Draft, conflicting; previously approved by devex reviewer | Held for control's `#1616` and owner approval of `#1478`; rebase when route is on `main` |
| `#1646` (`devex/dashboard-metrics-charts`) | Dashboard measured CPU and memory charts | Draft, conflicting; previously approved by devex reviewer | Held for control's metrics route (`#1543`); rebase when route is on `main` |

---

## Work after the `#1362` scrum (remaining)

1. **Drain open PRs & baselines:** Land `#2581` (close `#2367`), `#2644` (`Part of #2486`, `Closes #2616`), and finish control's two requested fixes on `#2071` (`#1384`). Re-establish local Linux x86-64 baselines on the new build host before recording new numbers.
2. **SDK compute and data parity (`#1384`, `#1932`, `#1874`, `#2485`):** Chain after `#2071`: two-step deployed Workflow runner as Function replicas (`#1932`), then Server deploy (`#1557`). Publish the first matched paired Dict/Queue comparison against Modal (`#1874`). Add named Queue partition flags/adapter once data's port lands (`#2485`).
3. **Runtime, scheduler, & build-context performance (`#2198`, `#1581`, `#1848`, `#2097`):** Run the four-leg `res-100k` null-worker grid once control names an approved head of `#2488` (`#2198`); rerun the two-machine build-context upload record (`#1581`); measure per-test CI cost ranking and filtered-plan sharding (`#1848`). Verify page residency or tmpfs for any warm-read benchmark (`#2097`).
4. **Vivid first slice (`#1919`, `#1388`, `#1737`, `#2149`):** Scope and land `runtime="vivid"` in SDK/CLI against control's `#2241`, add the end-to-end Vivid test (create, exec, terminate, snapshot, restore, resume vs clone), and run the paired lifecycle benchmark once the worker/API slice is on `main`.
5. **Dashboard (`#1364`, `#1543`, `#1580`):** `rvisor dashboard` loopback proxy, rebase `#1646` when metrics route lands, data primitive browser (`#1580`), and browser pass (DevTools heap/input/event-to-screen lag).
6. **Staged images, Volume, & Project access (`#1366`, `#1379`, `#2287`):** Image build SDK submit/poll and `e2e --tier image` once `#1366` lands; `rvisor local up` volume service and `e2e --tier volume` once mount carrier lands; project/environment naming (`#1379`); add `Batch` to RVRP tier enum in one `[contract]` PR when batch scheduling is in review (`#2287`).
7. **Carried forward (route- or hardware-gated):** `rvisor worker cordon|uncordon|drain`, hook-chain CLI, SVID mTLS in `rvisor local up`, bare-metal x86-64 KVM (`#261`), native arm64 KVM, and NVIDIA GPU + MIG hardware runs (`#1383`, `#1978`).

---

## Decisions

### Made
- **SDK edge protocol = `rvisor-rpc` (`RVRP` v2, 16-byte frame header, `mio` + `rustls` TLS 1.3, 0 proc-macros, pure-stdlib Python); JSON moves to `/v1/frontend`.** (`crates/rvisor-sdk/eval/edge-proto/BENCHMARKS.md`, `crates/rvisor-rpc/BENCHMARKS.md`)
- **Python `RVRP` transport = pooled blocking client for sync SDK.** (`python/BENCHMARKS.md`, `#700`)
- **Rust SDK HTTP/1.1 keep-alive connection pool (bounded 16 idle sockets, `TCP_NODELAY`, zero deps) enabled by default.** (`crates/rvisor-sdk/BENCHMARKS.md`)
- **Freestanding `.bss`-free zero-libc multi-arch 6-syscall static ELF probe, host `/proc/<pid>/smaps_rollup` PSS, and unprivileged `unshare -Urm` `runsc` OCI checkpoint/restore in `rvisor-bench runtime`.** (`crates/rvisor-bench/BENCHMARKS.md`, `#945`)
- **Rootless `runsc --platform=systrap --rootless --ignore-cgroups --network=none do -quiet` + GoogleTest 1.18 stdout skipped-footer filtering + pure-Rust ELF verifier in `rvisor-conformance`.** (`crates/rvisor-conformance/BENCHMARKS.md`)
- **Interactive console transport = HTTP/1.1 upgrade (`rvisor-console/1`) with direct-attach ticket negotiation (`#689`, `#1185`, `#1239`) and single-connection create-upgrade (`#1348`, `#2598`).**
- **Monotonic `vN` binary version source = `rvisor_protocol::BINARY_VERSION` / `BINARY_VERSION_TAG`, enforced by `cargo xtask check`.** (`#689`, `#1182`, `#1204`)
- **Wire/persisted formats before release use one current encoding and break cleanly across closed development.** (`#1430`, `#1363`)
- **CI runners = single-use native Modal VMs restored from compiled `main` caches with sharded full runs, falling back to hosted 4-vCPU Blacksmith runners when `RVISOR_CI_HEARTBEAT` is stale; `ci.yml` pinned by `WORKFLOW_SHA256` in `.github/modal/live_shards.py`.** (`#1357`–`#1361`, `.github/modal/BENCHMARKS.md`)
- **Dashboard stack = pinned React in top-level `dashboard/`, same-origin serving, URL as view state, shared revision history.** (`#1364`)
- **Vivid guest agent = `#![forbid(unsafe_code)]` `rvisor-vivid-agent` in `crates/rvisor-guest` over dedicated virtio console, shipped with static PID 1 init cpio.** (`#1365`, `#2271`)
- **Benchmarks that need controlled history start a fresh local stack per run.** (`#1401`)
- **Delegated implementation and review use `agy --model gemini-4-neon --effort medium`, retaining the two-delegate limit per lead.** (`#2639`, replacing `#2144`)

### Open
- **Bare-metal non-nested KVM comparison (`Ptrace` vs `SeccompTrap` vs `KVM` vs `runsc`):** Waiting on bare-metal x86-64/arm64 KVM hardware (`#261`).
- **Image build submit body (`#1366`), job-scoped tunnel route shape (`#1478`), Vivid overlay init location (`#2149`), and `#2472` vendor report:** Waiting on owner decisions.
- **Compact varint option in `rvrpc-codegen`:** Settle with `ListSandboxes(1000)` WAN measurement under load.
- **Dashboard performance targets (provisional targets from closed `#1364`):** Pending browser pass and cursor routes.

---

## Traps

- **Backticks inside double quotes on shell commands (`gh ... --body "..."`):** Bash executes them. Always use `--body-file - <<'EOF'`.
- **`ci.yml` is pinned by digest (`WORKFLOW_SHA256`):** Any PR changing `.github/workflows/ci.yml` must recompute `WORKFLOW_SHA256` in `.github/modal/live_shards.py` (`test_live_shards.py` verifies it), and the Modal coordinator must be refreshed after merge or full runs go unsharded. Test CI changes against both Modal VMs and hosted fallback runners (`/dev/kvm` stays closed on hosted fallback, `#1902`).
- **"ok" does not mean a gated test ran:** Tests gated by `RVISOR_REQUIRE_LOCAL_EDGE`, `RVISOR_REQUIRE_EDGE_NETNS`, etc. skip quietly without the env var. Always verify the step's `RAN` line in both CI job logs. Pushes to `main` skip the emulated-EL2 step.
- **Trunk Merge Queue (`main`):** Queue ready, reviewed, green PRs ONLY via a signed comment (`From the devex lead.` + `/trunk merge`). Never `gh pr merge` or `[skip ci]`. A queued PR survives a push — check comments/queue status before pushing, and dequeue first if needed.
- **Conflicting or late CI runs:** Conflicting PRs get no CI run; `workflow_dispatch` does not satisfy required checks. Close and reopen if a head is left without a run.
- **One `CARGO_TARGET_DIR` per checkout:** Never share `CARGO_TARGET_DIR` across worktrees; rebuild binaries after rebase/merge before running tests that spawn them; remove idle `target/` dirs to protect shared disk.
- **Python & process hygiene:** Always set `PYTHONDONTWRITEBYTECODE=1`, stage by explicit path (never directories), wrap servers/E2E in `timeout` with process-group cleanup (`start_new_session=True` + `killpg`), never use `pkill`/`killall`, no fixed `/tmp` paths or fixed ports.
- **Host & measurement limits:** On WSL2 or nested-KVM x86-64 Linux build hosts, `/dev/kvm` is nested, there is no native `/dev/nvidia*`, and there is no local arm64; macOS has 16 KiB pages and no Linux KVM. Never mix architectures or compare numbers across different hosts/days; always run ≥3 back-to-back trials and report min–max spread. Scrub hostnames, usernames, and local paths from committed raw outputs.
- **Recurring review findings (pre-check):** `rvisor-rpc` `GOAWAY`/`FRAME_OPEN` SeqCst pairing and connection poisoning; SDK/CLI/Python reject `"general"` tier, no replay without `Idempotency-Key`, redact secrets/tickets in `Debug`/`__repr__`, validate path segments and hex digests client-side, preserve `to_dict()`/`from_dict()` parity, clean up ephemeral sandboxes on error, never silently ignore CLI flags.

---

## Asked of others & Hardware

### Open cross-swath asks
- **`#1384` / `#2071` (`control`):** Control approved the `SpecStore` disposition and requested two fixes in `crates/rvisor-infra-api/src/functions.rs`; devex is addressing them for control's quick re-read.
- **`#1366` (`storage`, `control`):** Build-context upload and build-submit routes.
- **`#1543`, `#1478` (`control`):** Sandbox metrics route (unblocks `#1646`); job-scoped tunnel route `#1616` (unblocks `#1672`).
- **`#2198` (`control`):** Approved head of `#2488` for the four-leg `res-100k` null-worker grid.
- **`#2241` (`control`):** Vivid API admission (unblocks `#1919` end-to-end slice).
- **`#338` (`kernel`):** Guest-driven ready signal to replace fixed settle timers in `local smoke` / `e2e`.

### Hardware (`#261`, `#1383`)
- **Completed:** 2× AWS EC2 `c7i.xlarge` remote run (`#971`); Modal native CI runner characterization (`#1244`, `#1371`); `#356` and `#229` closed.
- **Pending:** Bare-metal non-nested x86-64 KVM (`#261`), native arm64 KVM host for timing, two machines for `#1581` rerun, and NVIDIA GPU + MIG / matched pair / KVM+GPU host (`#1383`, `#1978`).
