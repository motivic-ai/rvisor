# Devex Swath — Roadmap

Last full pass at `origin/main` `25f1cf313` (2026-12-04; post-Train 1 and `#2830` zero-CI local release-train workflow). Swath owns: `crates/rvisor`, `crates/rvisor-sdk`, `python/`, `e2e/`, `crates/rvisor-guest`, `crates/rvisor-conformance`, `crates/rvisor-bench`, `crates/xtask`, `.github/workflows/ci.yml.old`, `.github/workflows/ci-coordinator.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `.github/modal/`, `docker/`, `dashboard/`, `docs/roadmap/devex.md`, and `docs/swaths/devex.md`. Shared contract crate authored by devex (orchestrator queues `[contract]` PRs): `crates/rvisor-rpc`.

---

## State on `main` (`25f1cf313`)

- **`xtask` policy, binary versioning, release helper build, & benchmark dispatch (`crates/xtask`, `docker/`):**
  - Enforces Rule 1/H1 crate DAG, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 workspace deps, toolchain alignment (`1.100.0`, including `docker/dev.Dockerfile` and `docker/gpu-checkpoint.Dockerfile`), `verify_binary_version_alignment` (`vN`), `Cargo.lock` drift check (`[contract]` `#1803`), runtime checkout root detection (`#2027`), `rustfmt`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`.
  - Reports monotonic `vN` via `xtask -V` / `--version` / `version` (`#1182`).
  - Pinned `GLIBC_2.28` container build & ELF audit (`cargo xtask gpu-checkpoint [--check-only]`, `docker/gpu-checkpoint.Dockerfile` on `almalinux:8`, `#2824`, `Part of #1779` Q2): statically links `libgcc_eh.a`/`libgcc.a` (zero `libgcc_s.so.1`) and audits `DT_NEEDED` + `readelf` symbol versions `<= GLIBC_2.28`.
  - Unified benchmark entrypoints: `cargo xtask bench storage` (`#864`), `cargo xtask bench cutover` (`#856`), `cargo xtask bench hooks` (`#998`, baseline `#1235`), and `cargo xtask bench des` (`#1182`).
- **Multi-arch static musl, Ubuntu, & Vivid fixtures (`crates/xtask`, `fixtures/`):** Atomically builds `aarch64-linux-musl/{spinloop,spinloop-raw-sigaction}` and `x86_64-linux-musl/spinloop`, fetches sha256-pinned Alpine v3.21 `busybox-static-1.37.0-r15` from this repository's fixture pre-release first and Alpine's mirror second (`#263`, `#2404`, `#2431`), fetches upstream `ubuntu-base` 24.04.5 tarballs (`#405`), and builds Vivid guest kernel/rootfs + static init cpio (`--vivid`, `--vivid-agent`, `#2271`).
- **Landing & verification workflow (`#2830`, `4db6b4e32`):**
  - Automatic GitHub Actions CI is disabled (`.github/workflows/ci.yml` moved to `ci.yml.old`; prior hosted-runner timeout bump `#2818`, `local_edge` gate `#2581`, and arm64 Vivid monitor agent gate `#2703` are preserved in `ci.yml.old`), and Trunk Merge Queue is retired for day-to-day merges.
  - Swath leads verify locally on their Linux build host (`cargo xtask check` + affected crate suites with `CARGO_INCREMENTAL=0` and `debug = 0`), run one focused independent review pass (`agy --model gemini-4-neon --effort medium`), and mark PRs ready (`gh pr ready`). The orchestrator's local two-machine release train (x86-64 Linux + arm64 Linux `rvisor-dev:arm64`) batches, rebases, verifies cross-PR builds/tests, fast-forward pushes `main`, and closes included PRs.
- **`rvisor-guest` & Vivid guest agent (`crates/rvisor-guest`):**
  - Zero-dep guest library & CLI for `/run/rvisor/{events,maintenance,hold,meta,snapshot,fork,lifetime,load,signal}` and cgroup v2 limits, structured transaction error parsing, live `rvisor-warden` S8 + signal + snapshot-carry tests (`#662`, `#870`, `#1144`), and monotonic `vN` `-V`/`--version`/`version [--json]` (`#1212`).
  - `rvisor-vivid-agent`: `#![forbid(unsafe_code)]` transport-neutral core (`#1445`), control protocol messages (`[contract]` `#2088`), quiesce/release/restore lifecycle handlers and host `Client` (`#2114`), live booted-guest agent channel (`#2192`), and static PID 1 init shipped as a cpio (`vivid_init.rs`, `#2271`).
- **`rvisor-sdk` (`crates/rvisor-sdk`):** Zero-dep pooled HTTP/1.1 keep-alive + unified `RVRP` v2 (`rvrp://`/`rvrps://`) Rust client covering:
  - Sandbox lifecycle: `on-demand`/`spot`/`batch` (`#595`), `runtime` `rvisor|bare|vivid` (`#877`, `#2660`), inline-spec `argv`/`env`/`tty` + `spec_digest` (`#589`), `#794` `JobSchedulingConstraints` (`#1185`), `region_blackout` & `missing` states (`#728`), non-idempotent replay guard (`#557`), `RVISOR_API_KEY_FILE` (`#380`), text `job-…`/`worker-…` IDs (`#2106`), distinct exec errors & read timeout tracking exec timeout (`#1586`), `POST /v1/sandboxes/<id>/fork` (`#2046`, `[contract]` `#2100`), digest-free RVRP resume (`[contract]` `#2282`), and named interactive sandbox create (`#1348`, `#2598`).
  - Binary version & direct attach: `GET /v1/version`, `X-Rvisor-Binary-Version`, `POST /v1/sandboxes/<id>/attach-ticket` (`#1185`), and interactive console `attach_console` / `sandbox_output` (`#424`, `#547`).
  - Snapshot lifecycle (`#402`): snapshot, clone, default `last_snapshot` resume, `SandboxInfo.last_snapshot`, and `DELETE /v1/snapshots/<hex64>[?tenant_id=N]` (`#609`, `#1241`).
  - Compute & M5/M6 surfaces: `/v1/frontend/*`, `WorkerInfo` topology (`#966`), `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/{routes,domains,certs,acme/*}` (`#711`), service bearer tokens & `auth_mode` (`#676`), `/v1/functions` revisions, status, rollback, retire & `max_concurrency` (`#854`, `#1601`), `/v1/triggers/cron` (`#854`), `/v1/workflows` CRUD, durable runs, runner claim (`POST /v1/workflows/<name>/runs/<run_id>/runner`), and step/run `job_id` fields (`#897`, `#2676`), and `rvisor-infra-registry` client (`#846`).
- **`rvisor` CLI & local stack (`crates/rvisor`):**
  - Subcommands: `-V`/`--version`, `version [--json]`, `sandbox`, `frontend`, `alias`, `tenant`, `ingress`, `token`, `function` (revisions/status/rollback/retire/max-concurrency `#1601`), `cron`, `workflow` (displaying `runner_job_id`/`runner_attempt` and step `job_id`, `#2676`), `machines`, `dashboard` (native loopback static server + read-only `/v1` proxy, `#2753`), `local up` / `local smoke`; 20-character job-id table formatting (`#2059`); single-connection `rvisor shell` upgrade (`#1348`, `#2598`); simulator terminal-resume parity (`#2135`), `#402` parity (`#1273`), and `vivid` runtime parity (`#2660`).
  - `rvisor local up --mode real --worker null|real`: `--workers N`, mode-`0600` `--peer-key-file` (`#881`), zero lease stand-ins (`#982`), real-worker `--net` + `--egress-uplink host` by default (`#1174`), hardened `DataUnixBridge` (`--data-socket`) and `--data-relay` (`RVISOR_DATA_WORKER_SOCKET`, `#1312`, `#1335`), `--pid-file` (`#1716`), `--log-dir` (`#1746`), `--edge` service router (`RVISOR_EDGE_URL`/`RVISOR_EDGE_SERVICE_ID`/`RVISOR_EDGE_TUN`, `#2578`), `--vivid` overlay mode + live create/exec/terminate integration test (`crates/rvisor/tests/local_vivid.rs`, `#2780`), `--client-env` with remote `RVISOR_RPC_URL` (`#982`), and `--shell` Ubuntu seeding (`#587`, `#1215`).
- **Python SDK (`python/src/rvisor/`):** Zero-dep Modal-style Python 3.10+ SDK matching every `rvisor-sdk` surface above (including `runtime="vivid"` `#2660` and workflow runner claim `#2676`), plus deployed Function pools & replica entrypoint (`python -m rvisor.replica`, `deploy_function`, `DeployedFunction`, `#2071`, closed `#1384`), pause/resume handles in place or by ID (`#1736`, `#1748`), exec errors (`#1586`), `fork` (`#2046`), `function` revisions/status/rollback/retire/`max_concurrency` (`#1601`), `LockContendedError` (`#1697`), text `job-…`/`worker-…` IDs (`#2106`, `#2126`), pooled HTTP/1.1 + `RVRP` v2 (`#700`), and `RVDT` data client with `DrainingError` (`#570`), `QueueStats`, and `file:///run/rvisor/data` chardev transport (`#631`).
- **Unified tiered E2E suite (`e2e/run_e2e.py`, `e2e/run_gpu_e2e.py`):** Tiers `g1`, `rpc`, `frontend`, `m3`, `m5`, `data`, `compute`, `net`, `perf`, `remote`, `shell`, `fn` (`#2071`), plus scripted GPU E2E (`#1202`) with live `rvisor-gpu-checkpoint` guest PATH delivery and missing-helper snapshot refusal checks (`#2825`, `Part of #1779` Q3), terminal-resume checks (`#2135`), seeded guest real-stack snapshot tests (`#2023`), `--client-env` shell spec digest preservation & help text (`#1444`, `#1532`), `--runtime-bench`, and `--self-test`.
- **Dashboard (`dashboard/`):** Pinned React prototype with windowed inventory, URL as view state, `window.__dash` instrumentation, 20-char job-id grid (`#1425`, `#2059`, `#2106`), served locally via `rvisor dashboard` (`#2753`).
- **`rvisor-conformance` (`crates/rvisor-conformance`):** Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers), 3-column runner (`native | runsc | rvisor`) with staged `--rootfs` (`#525`), `--rvisor-platforms` matrix (`#703`), `tier3`/`net-sockets` (`#903`), x86-64 Tier 0–3 three-column baseline at `3e67bf19` (`#1338`), U2 snapshot-compat corpus with version 3 image-root manifest (`#708`, `#1495`), and monotonic `vN` metadata (`#1204`).
- **`rvisor-bench` (`crates/rvisor-bench`):**
  - Core scoreboards: `null-worker` (with refusal/fence/frame/wait diagnostics `#914`, `#2199`, `#2413`, `#2475`, and `#2198` four-leg ABBA `res-100k` comparison `#2721`), `loadgen`, `join --live`, `drain`, `create`, `cutover`, `snapshot`, settled loopback TCP (`#865`), `runtime`, `workloads`, `storage`, `gpu` & `gpu-snapshot` & `gpu-parity --clone` (`#1135`, `#1191`, `#1955`, `#2325`, `#2474`), SDK lifecycle (`#1349`), runtime workloads (`#1354`), serial create (`#1356`), and idle cohort memory (`#1353`).
  - Committed harnesses & records: dashboard read-load harness (`dashboard_load/`, `#1401`, `#1681`, `#1797`, `#2004`, `#2161`) and grid records (`#2020`, `#2293`, `#2460`); self-checking log chatter workload & tailer (`#1716`, `#1772`); build-context upload harness (`context_upload/`, `#1759`, `#1878`, `--rate-limit-mbps` & `--scenarios` `#2726`); data parity driver, Modal adapter, paired sweep & multi-process `future_wakeup` (`parity/`, `#1547`, `#1975`, `#2644`, closed `#2616` & `#2486`); root-disk lifecycle workload (`#2018`, `#2058`, `#2091`).
- **`crates/rvisor-rpc` (`RVRP` v2 unified transport):** `#![forbid(unsafe_code)]`, `0` proc-macros, `mio` + `rustls` TLS 1.3, dual-target `rvrpc-codegen` (Rust + pure-stdlib Python), parked-durable flush hook (`#425`), EOF-chunk reply delivery (`#488`), `SnapshotSandbox`/`RestoreSandbox` (`#355`), `ForkSandbox` (`[contract]` `#2100`), and digest-free resume (`[contract]` `#2282`).

---

## In flight (`25f1cf313`, 2026-12-04)

| PR / issue | What | State | Next |
|---|---|---|---|
| `#2746` (`devex/deployed-workflow-runner`) | Deployed Workflow runs (`workflow_runner.py`, `workflow_deploy.py`, `--tier wf`; `Closes #1932`) | **Ready** for Train 2; rebased onto `25f1cf313` (`175a7ee89`), verified on Linux x86-64 (`cargo xtask check`, 185 Python tests), independently approved at `175a7ee89` | Release train integration |
| `#1672` (`devex/sdk-tunnels`) | SDKs, CLI, and live E2E for sandbox tunnels (`Part of #1478`, against landed `#1616`) | **Ready** for Train 2; merged `origin/main` (`25f1cf313`), aligned with `#1616` rotate conflict errors, stopped-handle state, and `#2106` text job IDs (`bc4bafbf8`), verified live against `rvisor-infra-api` (`compute.tunnel_get_or_create_stop_and_rotate` PASS), independently approved | Release train integration |
| `#1646` (`devex/dashboard-metrics-charts`) | Dashboard measured CPU and memory charts (`Part of #1543`) | Draft; previously approved by devex reviewer | Held for control's `/v1/frontend/sandboxes/<id>/metrics` route (`#1543`); rebase and test live when route lands |

---

## Work after the `#1362` scrum (remaining)

1. **Train 2 ready queue:** Land `#2746` (`Closes #1932`) and `#1672` (`Part of #1478`, aligned with landed `#1616`).
2. **SDK compute and data parity (`#1557`, `#1874`, `#2485`):** Deployed Server (`@app.server` deploy + two-worker cold/warm E2E case, `#1557`) once control's zero-replica wake (`#1375`) lands; publish the first matched paired Dict/Queue comparison against Modal (`#1874`); add named Queue partition flags/adapter once data's port lands (`#2485`).
3. **Vivid first slice (`#1919`, `#1388`, `#1737`, `#2149`):** Extend `local_vivid.rs` / E2E to snapshot, restore, and resume vs clone, and run the paired lifecycle benchmark once monitor checkpointing (`#1917`) lands on `main`.
4. **Dashboard (`#1543`, `#1580`):** Rebase `#1646` when control's metrics route lands (`#1543`), data primitive browser (`#1580`), and browser pass (DevTools heap/input/event-to-screen lag).
5. **Staged images, Volume, & Project access (`#1366`, `#1379`, `#2287`):** Image build SDK submit/poll and `e2e --tier image` once `#1366` lands; `rvisor local up` volume service and `e2e --tier volume` once mount carrier lands; project/environment naming (`#1379`); add `Batch` to RVRP tier enum in one `[contract]` PR when batch scheduling is in review (`#2287`).
6. **Hardware- & host-gated measurements (`#261`, `#1383`, `#1581`, `#1978`, `#2097`):** Rerun two-machine build-context upload (`#1581`, using `#2726` `--rate-limit-mbps`); bare-metal non-nested x86-64 KVM (`#261`); native arm64 KVM; NVIDIA GPU + MIG / KVM+GPU runs (`#1383`, `#1978`); verify page residency or tmpfs for warm-read benchmarks (`#2097`).
7. **Tunnel UX & L4 modes (owner direction, 2026-12-04):**
   - **Local CLI port-forward (`rvisor forward <sandbox> <port>` → `localhost:<port>`):** Orthogonally expose a sandbox port locally over an authenticated HTTPS/WebSocket stream through the edge/API with zero public URL exposure, working for both browser previews (Jupyter, Vite, TensorBoard) and raw TCP (Postgres, SSH, debuggers).
   - **SDK `protocol` parameter (`sb.tunnel(port, *, public=False, protocol="http")`):** Default to L7 HTTPS (`"http"`), and extend the Rust/Python SDKs and CLI to support `"tls"` (L4 TLS-SNI passthrough on `:443`) and `"tcp"` (L4 raw TCP) when control/network add those modes.
8. **Carried forward (route-gated):** `rvisor worker cordon|uncordon|drain`, hook-chain CLI, SVID mTLS in `rvisor local up`.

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
- **Landing workflow = zero-CI local two-machine release trains (`.github/workflows/ci.yml` retired to `ci.yml.old`, Trunk Merge Queue retired); leads verify locally with `CARGO_INCREMENTAL=0` + `debug = 0`, run one focused delegate review, and mark PRs ready (`gh pr ready`).** (`#2830`, `4db6b4e32`)
- **Guest GPU checkpoint helper floor = `GLIBC_2.28` with zero `libgcc_s.so.1`, built in pinned `almalinux:8` container via `cargo xtask gpu-checkpoint` and audited by `readelf`.** (`#1779`, `#2824`)
- **Dashboard stack = pinned React in top-level `dashboard/`, same-origin serving via `rvisor dashboard` (`#2753`), URL as view state, shared revision history.** (`#1364`)
- **Vivid guest agent = `#![forbid(unsafe_code)]` `rvisor-vivid-agent` in `crates/rvisor-guest` over dedicated virtio console, shipped with static PID 1 init cpio.** (`#1365`, `#2271`)
- **Benchmarks that need controlled history start a fresh local stack per run.** (`#1401`)
- **Delegated implementation and review use `agy --model gemini-4-neon --effort medium`, retaining the two-delegate limit per lead.** (`#2639`, replacing `#2144`)

### Open
- **Bare-metal non-nested KVM comparison (`Ptrace` vs `SeccompTrap` vs `KVM` vs `runsc`):** Waiting on bare-metal x86-64/arm64 KVM hardware (`#261`).
- **Image build submit body (`#1366`), Vivid overlay init location (`#2149`), and `#1848` CI cost ranking disposition after `#2830`:** Waiting on owner/orchestrator decisions.
- **Compact varint option in `rvrpc-codegen`:** Settle with `ListSandboxes(1000)` WAN measurement under load.
- **Dashboard performance targets (provisional targets from closed `#1364`):** Pending browser pass and cursor routes.

---

## Traps

- **Backticks inside double quotes on shell commands (`gh ... --body "..."`):** Bash executes them. Always use `--body-file - <<'EOF'`.
- **Zero-CI local release train workflow (`#2830`):** Do NOT wait on GitHub Actions CI checks, do NOT poll `gh pr checks`, and do NOT comment `/trunk merge`. Verify locally on the assigned Linux build host (`CARGO_INCREMENTAL=0`, `debug = 0`), run one focused independent `agy` review, push, and `gh pr ready`.
- **"ok" does not mean a gated test ran:** Tests gated by `RVISOR_REQUIRE_LOCAL_EDGE`, `RVISOR_REQUIRE_LOCAL_VIVID`, `RVISOR_REQUIRE_EDGE_NETNS`, etc. skip quietly without the env var. Always verify the test actually ran and passed (not skipped).
- **One `CARGO_TARGET_DIR` per checkout:** Never share `CARGO_TARGET_DIR` across worktrees; rebuild binaries after rebase/merge before running tests that spawn them; remove idle secondary `target-*` dirs to protect shared disk.
- **Python & process hygiene:** Always set `PYTHONDONTWRITEBYTECODE=1`, stage by explicit path (never directories), wrap servers/E2E in `timeout` with process-group cleanup (`start_new_session=True` + `killpg`), never use `pkill`/`killall`, no fixed `/tmp` paths or fixed ports.
- **Host & measurement limits:** On WSL2 or nested-KVM x86-64 Linux build hosts, `/dev/kvm` is nested, there is no native `/dev/nvidia*`, and there is no local arm64; macOS has 16 KiB pages and no Linux KVM. Never mix architectures or compare numbers across different hosts/days; always run ≥3 back-to-back trials and report min–max spread. Scrub hostnames, usernames, and local paths from committed raw outputs.
- **Recurring review findings (pre-check):** `rvisor-rpc` `GOAWAY`/`FRAME_OPEN` SeqCst pairing and connection poisoning; SDK/CLI/Python reject `"general"` tier, no replay without `Idempotency-Key`, redact secrets/tickets/tokens in `Debug`/`__repr__`, validate path segments and hex digests client-side, preserve `to_dict()`/`from_dict()` parity, clean up ephemeral sandboxes/tunnels on error, never silently ignore CLI flags.

---

## Asked of others & Hardware

### Open cross-swath asks
- **`#1366` (`storage`, `control`):** Build-context upload and build-submit routes.
- **`#1543` (`control`):** Sandbox metrics route (unblocks `#1646`).
- **`#1375` / `#1557` (`control`):** Zero-replica Server wake route (unblocks deployed Server E2E).
- **`#1917` (`platform-x86`, `platform-arm64`):** Vivid monitor checkpointing (unblocks Vivid snapshot/restore E2E & paired lifecycle benchmark on `#1919`).
- **`#1779` (`control`):** Question 1 host driver-layer directory build step (devex Questions 2 & 3 landed in `#2824` & `#2825`).
- **`#338` (`kernel`):** Guest-driven ready signal to replace fixed settle timers in `local smoke` / `e2e`.

### Hardware (`#261`, `#1383`)
- **Completed:** 2× AWS EC2 `c7i.xlarge` remote run (`#971`); Modal native CI runner characterization (`#1244`, `#1371`); `#356` and `#229` closed.
- **Pending:** Bare-metal non-nested x86-64 KVM (`#261`), native arm64 KVM host for timing, two machines for `#1581` rerun, and NVIDIA GPU + MIG / matched pair / KVM+GPU host (`#1383`, `#1978`).
