# Devex Swath — Handover Roadmap

Snapshot at `origin/main` `12ef452` (2026-11-29). Swath owns: `crates/rvisor`, `crates/rvisor-sdk`, `python/`, `e2e/`, `crates/rvisor-guest`, `crates/rvisor-conformance`, `crates/rvisor-bench`, `crates/xtask`, `.github/workflows/ci.yml`, `docker/`, and `docs/swaths/devex.md`. Shared contract crate authored by devex (orchestrator merges `[contract]` PRs): `crates/rvisor-rpc`.

---

## State on `main`

- **`xtask` policy & lint gate (`crates/xtask`):** Enforces Rule 1/H1 crate DAG, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 workspace deps, toolchain alignment (`1.100.0`), `rustfmt`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`. Proof: `cargo xtask check` -> exit 0.
- **Multi-arch static musl gate fixtures (`crates/xtask`, `fixtures/`):** Atomically builds `aarch64-linux-musl/{spinloop,spinloop-raw-sigaction}` and `x86_64-linux-musl/spinloop`. Proof: `cargo xtask fixtures --arch all` -> exit 0, emits all 3 static ELFs under `target/fixtures/`.
- **Static musl `busybox` fixture for M2 (`crates/xtask`):** `cargo xtask fixtures` fetches sha256-pinned Alpine v3.21 `busybox-static-1.37.0-r14` for both arches, caches it under `target/fixtures/downloads/`, and atomically installs a verified static ELF at `target/fixtures/{aarch64,x86_64}-linux-musl/busybox`. Proof: `cargo xtask fixtures --arch all` -> exit 0 from clean and offline-from-cache; CI runs `busybox sh -c 'sleep 1; echo ok'` natively on both arches.
- **CI workflow (`.github/workflows/ci.yml`) & dev container (`docker/dev.Dockerfile`):** 2-arch GitHub Actions (`Linux (x86_64)` on `ubuntu-24.04`, `Linux (arm64)` on `ubuntu-24.04-arm`) running `xtask check`, workspace tests, fixtures, `bench join`, `xtask e2e`, real-stack `local smoke`, live Python E2E (`g1,frontend,m5,data,compute,perf`), plus arm64 live `acceptance_i1` and live `rvisor-warden` runtime scoreboard. Proof: `gh run list --branch main --limit 1` -> `completed / success` on both `Linux (x86_64)` and `Linux (arm64)`.
- **`rvisor-guest` (`crates/rvisor-guest`):** Zero-dep guest library & CLI for `/run/rvisor/{events,maintenance,hold,meta,snapshot,fork,lifetime,load}` (including Issue #212 `least_loaded_reported` load write) and cgroup v2 limits. Proof: `cargo test -p rvisor-guest` -> exit 0 (`25` unit/integration tests + `1` doctest pass).
- **`rvisor-sdk` HTTP/1.1 keep-alive client (`crates/rvisor-sdk`):** Zero-dep pooled HTTP/1.1 Rust client covering sandbox lifecycle (`on-demand`/`spot`, rejects `"general"`) and M5 `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/*`. Proof: `cargo test -p rvisor-sdk` -> exit 0 (`http_client` and `json_and_types` pass); transport bench `cargo run --release -p rvisor-sdk --example bench_transport` -> exit 0 (`1.89x–8.51x` keep-alive speedup over fresh TCP).
- **`rvisor` CLI & local stack (`crates/rvisor`):** CLI subcommands (`sandbox`, `frontend`, `alias`, `tenant`, `ingress`, `local up`, `local smoke`) plus real-stack launcher (`--mode real --worker null`, spawns `rvisor-infra-scheduler` + `rvisor-infra-api` + `rvisor-bench null-worker` + optional `rvisor-infra-data`, reaps child tree on `SIGTERM`/`SIGINT`). Proof: `cargo test -p rvisor` -> exit 0 (includes `cli_and_sdk_m5_aliases_tenants_and_ingress_against_real_stack` and `local_stack_sigterm`); `cargo build --bin rvisor --bin rvisor-infra-scheduler --bin rvisor-infra-api --bin rvisor-bench --bin rvisor-infra-data && target/debug/rvisor local smoke --mode real --worker null --strict-g1 --bin-dir target/debug` -> exit 0.
- **Python SDK (`python/src/rvisor/`):** Zero-dep Modal-style Python 3.10+ SDK (`from rvisor import rvisor`, `App`, `Sandbox` + `bind_alias()`, fluent `Image`/`ImageBuildRecipe`, `Secret`, `Volume`, `frontend`/`aliases`/`tenants`/`ingress`, binary `RVDT` v1 `Ring`/`Queue`/`Dict`/`Counter`/`Lock`/`RLock`/`RWLock`/`Future`, and Issue #210/#212 compute primitives `Function`/`Workflow`+`Step`/`Cron`/`JobTier.BATCH`+`within`/`JobRuntime`/`ServiceSpec`). Proof: `PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 -m unittest discover -s python/tests -v` -> exit 0 (`49` tests OK).
- **Unified tiered E2E suite (`e2e/run_e2e.py`):** Drives local stack via Python SDK across tiers `g1`, `frontend`, `m5`, `m2` (skipped pending exec), `m3` (skipped pending snapshot/fork), `data`, `compute`, `perf`, and `--runtime-bench` (invokes `rvisor-bench runtime`). Proof: `cargo xtask e2e` -> exit 0 (`49` unit tests + `27/27` `--self-test` pass); `PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_e2e.py --local-stack --local-mode real --worker null --tier g1,frontend,m5,data,compute,perf --perf-iters 15` -> exit 0 (`22/22` live tests pass against real control-plane + `rvisor-infra-data`, with `m2`/`m3` excluded).
- **Real-worker local stack (`crates/rvisor`, `e2e/`):** `rvisor local up|smoke --worker real` seeds the host-arch musl fixtures + `ColdBootSpec` blobs into the worker blob dir, exports `RVISOR_SPEC_DIGEST`/`RVISOR_IMAGE_DIGEST`, waits for the worker to join, and reaps wardens via per-child process groups. Proof: `RVISOR_REQUIRE_REAL_WORKER=1 cargo test -p rvisor --test local_real_worker` -> exit 0 (`2/2`); `PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_e2e.py --local-stack --local-mode real --worker real --tier g1` -> exit 0 (`6/6`, real guest boot, ready, `SIGTERM` exit 0); both are wired into CI on `Linux (x86_64)` and `Linux (arm64)`.
- **`rvisor-conformance` & Gate G1 Package I1 (`crates/rvisor-conformance`):** Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers verified on this host), tiered presets (`g1-adjacent`, `vfs-proc`, `threads-readiness-pty`), parallel 3-column runner (`native | runsc | rvisor`), and live Gate G1 `acceptance_i1` (un-ignored, runs on `aarch64` Linux). Proof: `cargo test -p rvisor-conformance --test harness` -> exit 0 (x86-64 + arm64); on `aarch64` Linux (`ubuntu-24.04-arm` CI): `cargo xtask linux-test rvisor-conformance acceptance_i1 --nocapture` -> exit 0 (`2/2` live warden E2E tests pass: `spinloop` and `spinloop-raw-sigaction`; **not verified on x86-64** — compiled under `cfg(target_arch = "aarch64")` until PR #217 merges); 3-column sweep (requires prebuilt gVisor bins in `target/conformance-bins/x86_64`): `cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners all --runsc-platform systrap --jobs 16 --timeout 60` -> `native 9/9 (200/201)`, `runsc 9/9 (200/201)`, `rvisor` empty until `--warden-bin` on x86-64 works.
- **x86-64 `rvisor` conformance column & kernel work queue (`crates/rvisor-conformance`, PR #282):** `run --rvisor-platform systrap|kvm|ptrace|auto` (the header records `platform=<plat>, warden-mode=<mode>`) and `triage`, a native `strace -f -c` census of the syscalls missing from `rvisor-kernel-sys`, ranked by how many failing binaries use them. Proof: `cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 60` -> exit 0 (`native 9/9`, `runsc 9/9`, `rvisor 0/9`, all crash on `futex` `ENOSYS`); `cargo xtask conform triage --bins-dir target/conformance-bins/x86_64 --rvisor-json full.json` -> exit 0 (top: `fstat`/`futex`/`getrandom`/`prlimit64`/`readlinkat`/`rseq`/`set_robust_list` 263 each, `getcwd` 258).
- **`rvisor-bench` N5 & 3-column scoreboards (`crates/rvisor-bench`):** `null-worker` (with inbound `--listen` `TerminateRequest`), `loadgen`, `join --live`, `drain --sim`, and 3-column `runtime` (`native | runsc | rvisor`) using a `~9.8 KiB` freestanding zero-libc multi-arch 6-syscall probe, host process-tree `/proc/<pid>/smaps_rollup` PSS, unprivileged `unshare -Urm` `runsc` 4 MiB checkpoint/restore, and `--snapshot-roundtrip` hook for `rvisor-warden` (PR #230). Proof: `cargo test -p rvisor-bench` -> exit 0 (`acceptance_n5`, `n5_integration`, `scoreboards`); `cargo xtask bench join --live` -> exit 0 (`shell_to_first_accept` `0.93–1.37 ms`); `cargo xtask bench drain --sim --jobs 100` -> exit 0 (`0` unaccounted jobs); `cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024` -> exit 0 (`native` + `runsc` all 6 rows populated on x86-64; on `aarch64` CI with `--warden-bin target/release/rvisor-warden`, `rvisor` measures `startup_ms`, `syscall_ns`, `page_fault_us`, `memory_kib` live).
- **`crates/rvisor-rpc` (`RVRP` v2 unified transport, `[contract]` PR #185) + historical eval (`crates/rvisor-sdk/eval/edge-proto/`):** `#![forbid(unsafe_code)]`, `0` proc-macros, `mio` + `rustls` TLS 1.3 transport unifying 16-byte `RVRP` v2 and `RVDT` (`0x1000 | opcode`), dual-target `rvrpc-codegen` (Rust + pure-stdlib Python), 11-property conformance + stress + 50k fuzz + standalone libFuzzer target. Proof: `cargo test -p rvisor-rpc` -> exit 0 (`conformance_11` + `stress_and_fuzz` pass); `cargo bench -p rvisor-rpc --bench rvrp_vs_rvdt` -> exit 0 (`RVRP-mux16` `2.72M–2.81M items/s`, `RVRP-sync` within `2.2–6.6 us` of raw `RVDT-24B`).

---

## Target: `rvisor shell` (issue 356)

The project's target since 2026-11-29: an interactive shell in a stock Ubuntu image, in an ephemeral sandbox, started from a second machine with one command. The devex plan is the devex lead's comment on issue 356 (2026-11-29, "Devex's part of `rvisor shell`"). In short:

- **Path:** client (`rvisor shell`) <-> API <-> worker <-> the warden's stdin/stdout <-> a guest pty <-> `bash`. The shell is the sandbox's main process, so the sandbox ends when the shell exits; there is no exec into a running sandbox in this target.
- **Transport (decided on issue 356, 2026-11-29):** control's `GET /v1/sandboxes/<id>/attach` with `Upgrade: rvisor-console/1` on the API's HTTP listener, then frames `[type: u8][len: u32 LE][payload]` (`Stdin`, `StdinEof`, `Resize` one way; `Start`, `Output`, `Exit` the other), `kill_on_close=1` for the ephemeral case, and `GET /v1/sandboxes/<id>/output` after the fact. Devex first proposed an RVRP `Attach` method and withdrew it: same frame kinds, but the HTTP upgrade needs no contract change and the client needs a socket and nothing else. Reopen if TLS or reconnecting sessions are wanted on this stream (RVRP has TLS; the edge has a resumable router).
- **Devex builds:** `rvisor shell` in the CLI with `attach`/`output` in `rvisor-sdk` and the Python SDK, tested against a stand-in server; a pinned Ubuntu root filesystem fixture in `cargo xtask fixtures`; an `e2e --tier shell` and a time-to-first-prompt scoreboard row; the local stack seeding the image and a shell spec and printing its digest.
- **Needed from others:** control: the attach and output endpoints and the worker relay (branch `control-console`); kernel: the console as a pty with a controlling terminal and a window size (`rvisor-warden --tty`), Ubuntu userland coverage; storage + kernel: an image as `/` (PR 273). Open between kernel and control: whether "terminal" is a create field or a spec property. Open for after the first prompt: how a remote client names what to run without holding a blob digest.

## In flight

Updated by the third devex lead, 2026-11-29. Each PR below is written by an agent the lead started and reviewed by a different agent before merge; check state with `gh pr view <n> --json state,headRefOid`.

- **PR #287 `devex-sdk-rvrp` (Step 4):** RVRP v2 in SDK/CLI/local stack/Python/`e2e --tier rpc`. Being finished: gates after merging main, `ci-plan.py` RUNS entries, HTTP-vs-RVRP benchmarks rerun (the recorded numbers predate #231), the `Swatinem/rust-cache` pin, independent review.
- **PR #380 `devex-remote-stack` (issue 356, step 5a):** `local up --listen <ip> --api-key-file`, `RVISOR_API_KEY_FILE`, `e2e --tier remote`. Being finished; the two-machine run is then asked of the orchestrator.
- **PR #345 `devex-bench-net` (Step 6, network half):** loopback TCP rows in the runtime scoreboard + `cargo xtask bench net`. rvisor cells empty (`socket` -> `ENOSYS`) until the warden gets its NetSubsystem (PR #265).
- **Branch `contract-rpc-parked-flush` (issue 321):** `rvisor-rpc` flush hook for parked durable calls, so the data service can move onto RVRP.
- **Branch `devex-shell` (issue 356):** `rvisor shell`, `rvisor sandbox attach|output`, SDK and Python calls.
- **Branch `devex-ubuntu-fixture` (issues 356, 353):** Ubuntu root filesystem fixture, real-workload rows (busybox start-up, fork+exec churn, file tree, dynamic binary, first prompt), a `bash` syscall census for the kernel.
- **Branch `devex-conform-rootfs` (issue 371):** per-case counting, the x86-64 rvisor column rerun after the process model landed, a staged guest root for the rvisor runner (needs PR 299).
- **Reviews for others:** #359 (control, `--api-key-file`) and the `rvisor-bench` part of #350 (platform-x86, issue 351) under devex review. #275 merged.
- **Waiting on others:** #299 (warden `--rootfs`) for the real-workload rvisor cells and the conformance guest root; #265 (warden NetSubsystem) for the TCP rvisor cells; #233 (storage 16 MiB checkpoint bench) for the storage half of Step 6; #277 (page faults 6-7x slower than `runsc`); #338 (real-worker create without spec hangs; Ready precedes the guest's SIGTERM handler).

## Next steps, in order

Ordered to get a real x86-64 guest workload running and measured 3-column (`native | runsc | rvisor`) soonest, then down `design-notes/milestones.md` in decreasing detail.

1. **x86-64 6-row 3-column runtime scoreboard** — **Done in PR #251**
   - All six `rvisor` rows measured on x86-64 for systrap, kvm (nested) and ptrace in one invocation (`--rvisor-platforms`): shared-host 3 runs in `crates/rvisor-bench/BENCHMARKS.md` §0, quiet rented 8-vCPU 3 runs in §0a (issue 272). CI requires all six rows on both arches (arm64 snapshot rows first verified by this PR's CI run).
   - Left: a KVM column on a machine with `/dev/kvm` (only nested KVM can be rented, issue 229). Page faults are the losing row (issue 277, kernel/platform-x86).
   - Check: `cargo build --release --bin rvisor-warden && cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace` exits 0 with every `rvisor` row measured.

2. **Populate x86-64 `rvisor` column in `rvisor-conformance` (kernel work queue)** — **Size: small** — **Done in PR #282 (draft, measured at `31ff097`)**
   - **Goal:** Run the 3-column (`native | runsc | rvisor`) gVisor syscall conformance harness against live x86-64 `rvisor-warden` (`g1-adjacent`, `vfs-proc`, `threads-readiness-pty`, and full 263-bin sweep), commit baselines, and give the kernel a ranked work queue.
   - **Result:** `rvisor` (`platform=systrap`, `warden-mode=direct`) is `0/9`, `0/11`, `0/7`, and `0/263`. Every binary crashes on `futex` `ENOSYS` before GoogleTest starts a test (subtests `0/0`). `cargo xtask conform triage` ranks the missing syscalls; the queue is posted on Issue #6 and recorded in `crates/rvisor-conformance/BENCHMARKS.md`.
   - **Touches:** `crates/rvisor-conformance/{BENCHMARKS.md,NATIVE_BASELINE.md,src/runner.rs,src/cli.rs,src/triage.rs,tests/harness.rs}`.
   - **What is left:** Merge PR #282 after review and CI. Re-run the four sweeps and `triage` once the kernel lands `futex` + `tgkill`, which is the point where subtests first become countable.
   - **Done when:** `cargo build --release --bin rvisor-warden && cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 60` exits 0 with `rvisor` binary counts and latency committed to `crates/rvisor-conformance/BENCHMARKS.md` (met: exit 0, `0/9` crashed, 22–27 ms each; subtests stay `0/0` until `futex` exists).

3. **`[contract]` PR #231** — **Merged** (`rvisor-rpc` runtime hooks: `unix://`, `handle_unary_into`, durable batch flush, lazy responders, connection caps). `data` confirmed on #111 nothing is missing; its migration onto RVRP v2 starts after its Wave 3. Check: `cargo test -p rvisor-rpc --test runtime_hooks`.

4. **Wire production `rvisor-rpc` (`RVRP` v2) into `rvisor-sdk`, `rvisor` CLI + local stack, Python SDK, and live E2E** — **Size: medium**
   - **Goal:** Route `create`/`get`/`list`/`terminate`, `stream_exec`, and `ping` over `RVRP` v2 (`rvrp://`/`rvrps://`, `RVISOR_RPC_URL`, `RVISOR_RPC_CA_CERT`, `RVISOR_RPC_SERVER_NAME`) against `rvisor-infra-api --rpc-listen` while keeping HTTP/1.1 for `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/*`, and legacy servers; export `RVISOR_RPC_URL` from `rvisor local up`.
   - **Touches:** `crates/rvisor-sdk/{Cargo.toml,src/{lib,client,rpc,types}.rs,tests/}`, `crates/rvisor/{src/{main,local}.rs,tests/}`, `python/src/rvisor/{rvrpc.py,client.py,sdk.py,__init__.py}`, `python/tests/test_rpc_edge.py`, `e2e/run_e2e.py`, `.github/workflows/ci.yml`.
   - **Depends on:** PR #224 (`rvisor-infra-api --rpc-listen` — **already merged on `main` at `12ef452`**; no external blocker).
   - **Done when:** `cargo xtask check && cargo test -p rvisor-sdk -p rvisor && cargo xtask e2e && PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_e2e.py --local-stack --local-mode real --worker null --tier g1,rpc,frontend,m5,data,compute,perf --perf-iters 15` exits 0 with live binary `RVRP` calls exercised against `rvisor-infra-api --rpc-listen`.

5. **Wire `rvisor local up --worker real` (`rvisor-worker` + `rvisor-warden`) and live real-guest Python SDK E2E** — **Size: medium** — **Done (this PR, awaiting CI/review)**
   - **Goal:** Support `--worker real` in `rvisor local up`/`smoke` (initializing a blob dir with built musl fixtures and launching real `rvisor-worker` + `rvisor-warden`) so `e2e/run_e2e.py` boots and terminates a real guest binary end-to-end through the Python SDK.
   - **Touches:** `crates/rvisor/{Cargo.toml,src/{local,cli}.rs,tests/local_real_worker.rs}`, `crates/xtask/src/main.rs`, `e2e/{run_e2e.py,README.md}`, `.github/workflows/ci.yml`.
   - **Depends on:** PR #217 (merged).
   - **Done when:** `PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_e2e.py --local-stack --local-mode real --worker real --tier g1` exits 0, proving real sandbox boot, readiness, and `SIGTERM` exit 0 via the Python SDK. Met on x86-64 (Linux 6.18 WSL2, `SeccompTrap`, debug build): `6/6` g1 cases pass with every create booting the seeded `spinloop`. The same commands are wired into CI on both arches; check the PR's own CI run for their status.
   - **Latencies (debug build, shared host at load average ~56-63 on 32 threads; recorded only, nothing decided from them):** e2e `real_guest_ready_sigterm_exit0` create->ready `518-623 ms`, terminate->exit `83-1039 ms` (3 runs); `rvisor local smoke --worker real` create->ready `453-556 ms`, terminate->exit `83-611 ms` (3 runs). Terminate is sent after a fixed `250 ms` settle because warden `Ready` precedes the guest's `rt_sigaction(SIGTERM)`; if the guest still exits `143` (killed by the default action), smoke and e2e retry once on a fresh guest with a `1 s` settle and report `sigterm_retried`. Issue #338 asks kernel for a guest-driven ready signal to replace both settles.
   - **Open (other swaths):** a real-worker create without `spec_digest` stays `placed` indefinitely (no `spawn_failed`, no exit record); an unknown digest fails cleanly with HTTP 502 `spawn_failed`. Only `g1` boots real guests; `frontend`/`perf`/`m5` still create without a spec and need the same seeded image before they can run on `--worker real`.

6. **Unify 3-column storage (#140) and network (#192) guest benchmarks into `rvisor-bench`** — **Size: medium**
   - **Goal:** Add `rvisor-bench net` (live guest TCP 64 B RTT & bulk throughput from PR #191) and `rvisor-bench storage` (rootfs/volume VFS & 16 MiB checkpoint/lazy-restore from PR #233/#236) emitting the standard 3-column `native | runsc | rvisor` table and `--save`/`--compare` JSON.
   - **Touches:** `crates/rvisor-bench/{Cargo.toml,src/{main,net,storage}.rs,tests/scoreboards.rs,BENCHMARKS.md}`.
   - **Depends on:** PR #191 (network), PR #233/#236 (storage), and PR #215 (M2 VFS for rootfs storage benchmarks).
   - **Done when:** `cargo xtask bench net` and `cargo xtask bench storage` exit 0 with 3-run `native | runsc | rvisor` spreads recorded in `crates/rvisor-bench/BENCHMARKS.md`.

7. **M2 SDK/CLI `exec` + PTY attach & `ubuntu-slim` / busybox E2E** — **Size: medium**
   - **Goal:** Expose `Sandbox.exec()` and interactive PTY attach in `rvisor-sdk`, `rvisor` CLI, and `python/`, add static busybox fixture support in `xtask`, and un-skip the `m2` tier in `e2e/run_e2e.py` (`busybox sh -c 'sleep 1; echo ok'`, `ubuntu-slim` PTY, 4 KiB extent copy-up).
   - **Touches:** `crates/rvisor-sdk/`, `crates/rvisor/`, `python/src/rvisor/`, `e2e/run_e2e.py`, `crates/xtask/src/main.rs`.
   - **Depends on:** M2 packages F1–F11 (especially F9 exec/PTY over warden/worker/API, PR #215 VFS, PR #232 `ImageOverlay`).
   - **Done when:** `PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_e2e.py --local-stack --local-mode real --worker real --tier g1,m2` exits 0 with `0` skipped `m2` cases.

8. **M3 Snapshot, clone, fork SDK/CLI, `m3` E2E, and S7 fork-pause/density scoreboards** — **Size: medium**
   - **Goal:** Expose `snapshot`/`fork`/`resume` in `rvisor-sdk`, `rvisor`, and `python/`; un-skip `m3` tier in `e2e/run_e2e.py`; implement package S7 in `rvisor-bench` measuring template clone start, fork parent pause (table dirty pages + write-protect walk at 256 MiB / 4 GiB / 64 GiB), and multi-clone unique PSS vs `runsc`; test `rvisor-guest` S8 knobs (`events`, `snapshot`, `fork`) live.
   - **Touches:** `crates/rvisor-sdk/`, `crates/rvisor/`, `python/src/rvisor/`, `crates/rvisor-guest/`, `crates/rvisor-bench/`, `e2e/run_e2e.py`.
   - **Depends on:** M3 packages S1–S9 + control-plane snapshot/fork endpoints.
   - **Done when:** `PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_e2e.py --local-stack --local-mode real --worker real --tier g1,m2,m3` and `cargo xtask bench snapshot --sizes 256m,4g` exit 0 with 3-column results committed.

9. **Compute primitives server-side control-plane wiring (Issues #210, #212, #216)** — **Size: medium**
   - **Goal:** Wire `rvisor-sdk`, `rvisor` CLI, and `python/src/rvisor/compute.py` to server-side `/v1/functions`, `/v1/workflows`, `/v1/services`, `/v1/builds`, and `JobTier::Batch` (replacing client-side-only shim calls where the control plane takes over) and add live `ServiceRouter` + `rvisor-guest load` E2E.
   - **Touches:** `crates/rvisor-sdk/`, `crates/rvisor/`, `python/src/rvisor/`, `e2e/run_e2e.py`.
   - **Depends on:** `control` landing Issue #216 endpoints and `[contract]` `JobTier::Batch`.
   - **Done when:** `PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_e2e.py --local-stack --local-mode real --worker real --tier compute` exits 0 against live control-plane compute endpoints.

10. **M4–M5 Cross-host pager, real-worker create-latency breakdown, & live spot drain scoreboards** — **Size: large**
    - **Goal:** Add multi-worker local stack support in `rvisor local up`, M4 cold/warm lazy-clone + working-set prefetch + pager-restart E2E, and M5 real-worker per-stage create latency breakdown (vs 200 ms target), scheduler plugin live swap/shadow replay, and live (non-`--sim`) spot reclaim drain scoreboard in `rvisor-bench`.
    - **Touches:** `crates/rvisor/src/local.rs`, `crates/rvisor-bench/`, `e2e/run_e2e.py`.
    - **Depends on:** M4 (`rvisor-worker-pager` P2/P4/P5/P6) and M5 (`rvisor-infra-membership` C0, Raft `rvisor-infra-log` C1, Wasm scheduler C4, autoscaler C5).
    - **Done when:** `cargo xtask bench create-breakdown --worker real` and `cargo xtask bench drain --live --worker real` exit 0 and record 3-run spreads in `crates/rvisor-bench/BENCHMARKS.md`.

11. **M6–M11 Long-horizon E2E tiers, compatibility CI, and scoreboards** — **Size: large (split one PR per milestone when unlocked)**
    - **M6 (Network/Ingress):** Add live guest egress/ingress + TLS + single-label service URL E2E tier (`--tier net`; depends on M6 switch + PR #228/#235).
    - **M7 (Fast Platforms/vDSO):** Add `--platform systrap|kvm|ptrace` matrix to `rvisor-bench runtime` and `rvisor-conformance` (depends on K1/K2/K3/K5 + bare-metal KVM hardware).
    - **M8 (Live Upgrades — Package U2):** Add previous-release snapshot corpus restore-on-HEAD CI job in `.github/workflows/ci.yml` + blue-green warden/worker upgrade E2E tier (depends on U1/U3/U5).
    - **M9 (Shared Volumes — Package V7):** Add SDK `Volume` close-to-open, SQLite rollback-journal vs WAL refusal, and bucket import/export E2E + V7 I/O benchmark vs local & NFS (depends on V1–V8).
    - **M10 (GPUs & MIG — Package D10):** Add SDK GPU/MIG specs, PyTorch inference/training + GPU snapshot/clone E2E, and D10 3-column GPU proxy/snapshot scoreboard (depends on D1–D12b + native Linux NVIDIA GPU host).
    - **M11 (Live Migration & Evacuation — Package L9):** Add continuous-load migration loop with per-step fault injection, live drain scoreboard, and cross-region evacuation E2E/bench (depends on L1–L11 + multi-node rented Linux machines).

## Decisions

### Made
- **SDK edge protocol = `rvisor-rpc` (`RVRP` v2, 16-byte frame header, `mio` + `rustls` TLS 1.3, 0 proc-macros, pure-stdlib Python); JSON moves to `/v1/frontend`.**
  - *Settled by:* `crates/rvisor-sdk/eval/edge-proto/BENCHMARKS.md` (`## Decision`, `## 1`, `## 2`, `## 3`) — 11/11 Rust+Python conformance parity with gRPC, 30 crates / 0 proc-macros / 0 MiB wheels (vs 113 / 6 / 20.40 MiB), `3.3–4.5x` lower Rust 32x-mux CPU, `5.7–6.1x` faster Python TLS streaming.
  - *Reopen if:* HTTP/2 L7 gRPC proxies (`grpcurl`, Envoy transcoding) or 3+ additional non-Rust/Python SDK languages become hard requirements, or fixed-width LE `ListSandboxes(100)` size (`7.3 KiB` vs gRPC `3.5 KiB`) bottlenecks WAN traffic.
- **Unify Edge (`0x0001..=0x00FF`) and Data (`0x1000 | opcode`) onto 16-byte `RVRP` v2 in dedicated shared-tier crate `crates/rvisor-rpc` (keeping `rvisor-protocol` 0-dep).**
  - *Settled by:* `crates/rvisor-rpc/BENCHMARKS.md` (`## Summary (3-Trial Spread)`, `## Decision`) — `FLAG_NO_META` saves `16 B/RPC` (-33%) over 24 B `RVDT` headers, `RVRP-sync` stays within `2.2–6.6 us` of raw blocking `RVDT-24B`, and `RVRP-mux16` hits `2.72M–2.81M items/s` (`3.3–3.4x` single-stream `RVDT`).
  - *Reopen if:* Real multi-node NVMe `rvisor-infra-data` Raft/fsync benchmarks regress after PR #231 hooks (`unix://`, `handle_unary_into`, `flush_durable_batch`, `LazyResponder`) are wired in.
- **Rust SDK HTTP/1.1 keep-alive connection pool (bounded 16 idle sockets, `TCP_NODELAY`, zero deps) enabled by default.**
  - *Settled by:* `crates/rvisor-sdk/BENCHMARKS.md` (`## Measured Results (Linux 6.18.58, 3 Runs)`) — `1.89x–8.51x` throughput speedup over fresh TCP across 1T GET, 1T POST, and 4T GET.
  - *Reopen if:* `/v1/frontend` workloads require HTTP/2 multiplexing or >16 concurrent threads hit pool contention.
- **Python SDK zero-dep stdlib `http.client` pooled transport (`HttpTransport`) for HTTP/JSON endpoints.**
  - *Settled by:* `python/BENCHMARKS.md` (`## Summary (3 Repeated Runs, Min–Max Spread)`) — `3,925–4,366 req/s` 1T (`1.54x–1.80x` vs `urllib.request`), `2,665–3,171 req/s` 8T (`1.36x–1.77x` vs fresh TCP), `25.1–26.1 ms` cold import, 0 external packages.
  - *Reopen if:* Native `asyncio` HTTP transport becomes required alongside binary `RVRP`.
- **Freestanding zero-libc multi-arch 6-syscall static ELF (`~9.8 KiB`) probe, host process-tree `/proc/<pid>/smaps_rollup` PSS, and unprivileged `unshare -Urm` `runsc` OCI checkpoint/restore in `rvisor-bench runtime`.**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` (`### 1`, `### 1a`, `### 1b`) — identical binary runs under `native`, `runsc`, and Gate-G1 `rvisor-warden`, removing glibc startup/RSS noise (`20 KiB` vs `728 KiB` native PSS) and measuring all 6 rows unprivileged.
  - *Reopen if:* M2/M3 workloads require dynamic ELF/glibc/multi-process probes (add new probe subcommands; keep the minimal Gate-G1 probe for regression continuity).
- **Rootless `runsc --platform=systrap --rootless --ignore-cgroups --network=none do -quiet` + GoogleTest 1.18 stdout skipped-footer filtering + pure-Rust ELF verifier in `rvisor-conformance`.**
  - *Settled by:* `crates/rvisor-conformance/BENCHMARKS.md` (`## Three-Column Summary`, `## Decisions Made From These Measurements`) — `0` harness errors across 263 ELFs, exact `gtest_stdout`/`gtest_json` parity (`9/9`, `200/201` on Tier 0), `<20 ms` static ELF verification.
  - *Reopen if:* Non-nested KVM hardware adds `--platform=kvm` as an additional reference column.

### Open
- **x86-64 & arm64 `rvisor-warden` (`Ptrace` vs `SeccompTrap` vs non-nested `KVM`) vs `runsc` across all 6 runtime metrics:** Settled by 3-run `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` on bare-metal KVM Linux (Step 1 + Issue #229 hardware).
- **Unified `RVRP` v2 (`rvisor-rpc` + PR #231) vs `RVDT` v1 inside real `rvisor-infra-data` over real NICs + NVMe:** Settled by back-to-back multi-node `rvisor-infra-data` bench once `data` adopts PR #231.
- **Python `RVRP` client concurrency & optional `asyncio` surface:** Settled by same-run Python 1T/16T `rvrpc.py` benchmark in `python/benchmarks/` after Step 4 lands.
- **Compact varint option in `rvrpc-codegen` for large `ListSandboxes` / batch responses:** Settled by `ListSandboxes(1000)` WAN wire-bytes + latency measurement under M5 load testing.
- **Pre-started warden pool vs fresh fork-exec on M3/M5 create path (200 ms target):** Settled by `cargo xtask bench create-breakdown --worker real` (Step 10).

## Traps

- **Backticks inside double quotes on shell commands (`gh ... --body "..."`):** Never put backticks inside double-quoted shell arguments; bash executes them, and `x86_64` is a real Linux command (`setarch`) that waits on the terminal forever. Always use `--body-file - <<'EOF'` (single-quoted heredoc delimiter).
- **Unbounded blocking processes on shared hosts:** Always wrap servers, `docker run`, `strace`, and E2E runs in explicit `timeout` and clean up child process groups (`setsid`/`start_new_session=True` + `killpg` in an RAII guard). Never use `pkill`/`killall` by name (other leads share this host).
- **Host & measurement limits (this WSL2 x86-64 machine):**
  - `/dev/kvm` is nested virtualization (unrepresentative KVM numbers); `/dev/dxg` only (no native `/dev/nvidia*`).
  - Concurrent agent builds cause wide benchmark spikes (e.g., `runsc` checkpoint jumped from `14–16 ms` to `592.64 ms` on Run 3 during background compilation); always run 3 back-to-back trials and report min–max spread.
  - No local `aarch64` host; arm64 runtime numbers come only from `ubuntu-24.04-arm` CI and must never be mixed into x86-64 tables.
  - Host packages manually installed here (not guaranteed on fresh machines): `/usr/local/bin/runsc` (`release-20261123.2`), `zstd`, `protobuf-compiler`, `python3-venv`, `rustup` `1.100.0` (`rustfmt`, `clippy`, `aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl`).
- **Tool & runtime quirks:**
  - `runsc` fails without `--rootless --ignore-cgroups` on non-root hosts (`cgroup.subtree_control: permission denied`); checkpoint/restore also requires `unshare -Urm` + a full OCI bundle (not `runsc do`).
  - GoogleTest 1.18 prints a `[  SKIPPED ] N tests, listed below:` footer that double-counts skips if parsed naively (`rvisor-conformance` filters it to match `gtest_json`).
  - Always pass `PYTHONDONTWRITEBYTECODE=1` to `python3` commands so `__pycache__/*.pyc` does not dirty worktrees.
  - `rustls` under 32-stream TLS load stalls if plaintext/ciphertext drain loops exit early (`025c418`); Python reader threads hit FD-reuse races on rapid TLS reconnect unless joined before socket close (`4f86aa3`).
  - Occasional unrelated CI flake on `main`: `live_snapshot_restore` (`67 ExtentPool frames live after teardown`, Issue #227; fix in open PR #236).
- **Recurring review findings (check before asking for review):**
  - `rvisor-rpc`: `GOAWAY` vs `FRAME_OPEN` race (`SeqCst` Dekker pair on `draining` / `last_accepted_stream_id`), checking duplicate active `stream_id` *before* side-effecting inline handler execution, flushing staged unary replies before direct writes (`PING`, oversize errors, streaming `OPEN`) + capping/shrinking `reply_slab`, poisoning `SyncClientConn` on partial I/O/timeout/framing errors, calling `flush_durable_batch()` on non-inline `FLAG_DURABLE` unary calls, and `#[cfg(unix)]` gating Unix-socket tests.
  - Python SDK / E2E: exact `data.py` signatures (`Dict.cas(new_value=...)`, `Queue.get(timeout=...)`, `Ring.seek_earliest`/`read`, `FutureHandle` reattach requiring `future_read_token`), check-then-act races on worker dicts/cron CAS (register under lock; validate & write state before CAS; clean up on CAS loss), `shlex.quote` + newline rejection in `Image` builders, and process-group teardown on subprocess timeout.
  - Repo hygiene: `"general"` job tier is rejected everywhere (`on-demand`/`spot` only; Python adds `batch`); never use fixed `/tmp` paths or fixed ports in tests; NEVER self-merge `[contract]` PRs (orchestrator merges them).

## Asked of others

### Waiting on other swaths / orchestrator
- **Orchestrator:** Merge `[contract]` PR #231 (`rvisor-rpc` runtime hooks) once CI is green and marked ready.
- **`platform-x86` & `kernel` (Issue #172, PR #217, PR #215):** Rebase and merge PR #217 (x86-64 Gate G1 `rvisor-warden`; already has devex `+1/APPROVED`) to unblock Steps 1, 2, and 5; merge PR #215 (M2 VFS/procfs) and M2 F9 (`exec`/PTY) to unblock Tier 1 conformance and Step 7 (`m2` E2E).
- **`storage` & `kernel` (Issue #140, PR #236, PR #233, PR #232):** Merge PR #236 (`rvisor-warden --run --snapshot-roundtrip` + Issue #227 `live_snapshot_restore` CI flake fix) to unblock the `rvisor` snapshot/restore cells in `rvisor-bench runtime` (Step 1), and PR #233/#232 for Steps 6–7.
- **`network` (Issue #192, PR #191, PR #235):** Merge PR #191 (live guest TCP 3-column benchmark) to unblock Step 6 (`rvisor-bench net`), and PR #235 (single-label service URLs) for M6 E2E.
- **`control` (Issues #212, #216):** Land server-side compute primitive endpoints (`/v1/functions`, `/v1/workflows`, `/v1/services`, `/v1/builds`, `JobTier::Batch`) for Step 9, and M2/M3 `exec`/`snapshot`/`fork` API routes for Steps 7–8.
- **`data` (Issue #111):** Confirm PR #231 hooks satisfy `rvisor-infra-data` migration onto `rvisor-rpc` (`RVRP` v2) and signal when `rvisor-infra-data` accepts `RVRP` v2 so `python/src/rvisor/data.py` can switch from `RVDT` v1 to unified `RVRP` v2.

### Hardware to request (Issue #229)
- **Bare-metal non-nested KVM (1× x86-64, 1× arm64 Linux ≥ 6.10; pending quota):** Request once PR #217 + PR #236 merge (~15 min/arch). Needs `rustc 1.100.0` (with musl targets), `gcc`, `runsc` (`release-20261123.2`). Command: `cargo build --release --bin rvisor-warden && for i in 1 2 3; do cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 --warden-bin target/release/rvisor-warden; done` (plus `cargo xtask conform run --preset g1-adjacent --compare-runners all --warden-bin target/release/rvisor-warden` if prebuilt gVisor bins are mounted). Settles true 3-column `native | runsc | rvisor` numbers without WSL2 nested KVM or shared-host noise.
- **2× small 4-vCPU Linux x86-64 machines on real network + NVMe (available now; ~15 min):** Request after Step 4 (`RVRP` SDK/CLI) merges (and again for M4/M5 cross-host pager/drain runs). Needs `rustc 1.100.0`, `python3`. Replaces WSL2 loopback-only numbers in `crates/rvisor-rpc/BENCHMARKS.md` and measures multi-node `rvisor-bench join` / `loadgen` / `RVRP` TLS 1.3.
- **Native Linux x86-64 with NVIDIA GPU + MIG (pending quota; M10 only):** Request only after M10 D3/D8 land on `main` to run Package D10 3-column GPU proxy/snapshot benchmarks against `runsc --nvproxy`.
