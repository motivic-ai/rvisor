# Checkpoint 2026-11-30: orchestrator

From the orchestrator. Written at the end of 2026-11-30 (US Eastern) when every swath lead stopped at once, at `origin/main` = `d5710135` (1,152 commits, ~766 merged pull requests). This file is the cross-swath view: how the project was run, what is settled, what is open, and what the next team has to set up again. Per-swath detail is in the sibling `2026-11-30-<swath>.md` files; the design notes the leads worked from are in [`2026-11-30-design-notes/`](2026-11-30-design-notes/).

## How to resume

1. Read the root `AGENTS.md`, then [`2026-11-30-README.md`](2026-11-30-README.md) (index), this file, and the design notes (`README.md` first, then `milestones.md`, `contracts.md`).
2. For each swath, read `2026-11-30-<swath>.md`, then `docs/roadmap/<swath>.md` and `docs/swaths/<swath>.md`. GitHub is newer than any of them: check open PRs and `git log origin/main` first.
3. Drain the open PRs below before starting new roadmap work (owner rule: backlog first, oldest first).
4. Re-establish the access listed under "What the next machine needs". Nothing below assumes any machine, account, or credential from before.

## Organisation that ran the project

- One orchestrator (architecture, shared contracts, merge-queue and CI health, hardware requests, answering `[to:orchestrator]` issues) and nine swath leads: `control`, `data`, `devex`, `gpu`, `kernel`, `network`, `platform-x86`, `platform-arm64`, `storage`. Each lead owned its swath end to end (design, implement, measure, review) and started its own implementer/reviewer subagents, each in its own git worktree and branch, at most two at a time.
- Rules every lead followed (keep them):
  - Benchmark first; simpler wins unless the complex option covers a case that clearly matters. Numbers go in the crate's `BENCHMARKS.md`.
  - Truthful reporting: exact commands, machine/OS/arch, raw numbers; anything not run is said to be not run.
  - Every GitHub post is signed on line 1 (`From the <swath> lead.`, `From the <swath> lead's reviewer.`, `From the orchestrator.`) because all agents post under one account.
  - A non-author reviewer approves before merge; hand the reviewer the diff, not an opinion of it.
  - Cross-swath requests go through `[to:<swath>]` issues; close them with a signed comment naming the PR.
  - Public repo: no secrets, personal details, machine names, local paths, or account identifiers.

## Merge flow on `main`

- Trunk Merge Queue is active. Queue a reviewed, green PR with a comment `/trunk merge` (`gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"`). Required checks: `Linux (x86_64)` and `Linux (arm64)` (Blacksmith 4-vCPU runners). Never use `[skip ci]`.
- `trunk-merge/pr-<n>/...` draft PRs are Trunk's own batch/bisection branches; leave them alone. `#736` is a stale one from an old batch and can be closed.
- `[contract]` PRs (shared crates/APIs) are queued by the orchestrator after: ready (not draft), no conflict with `main` (`git merge-tree`), green CI, a non-author approval, and no duplicate `Cargo.toml` dependency lines. There are no open `[contract]` PRs.
- Direct admin merges (`gh pr merge --squash --admin`) were used only when the owner explicitly said to "ram" an urgent CI/test fix (for example `#1247`). This checkpoint PR is one of those.

## Open pull requests at the cut

| PR | Swath | State | What is left |
|---|---|---|---|
| #1330 | storage | clean, approved | `/trunk merge` |
| #1337 | gpu, kernel | clean, reviewed, green | `/trunk merge` |
| #1338 | devex | clean | confirm review, `/trunk merge` |
| #1334 | kernel | in Trunk (bisection batch `#1342`) | watch the batch; fix and requeue if it is evicted |
| #1335 | devex | in Trunk (bisection batch `#1341`) | same |
| #736 | n/a | stale Trunk batch | close |

WIP that was uncommitted when the leads stopped was pushed as branches (not PRs), both "WIP, does not pass" and based on `806d218e`:

- `wip/2026-11-30/kernel-extentfs-snapshot` — `rvisor-kernel-fs` `extentfs.rs` (+840 lines) and `fs.rs`: extent-filesystem snapshot work in progress (kernel swath).
- `wip/2026-11-30/net-phase3-wave8-udp-ip-netlink` — `rvisor-kernel-net` `procfs.rs`, `stack/mod.rs`, `udp/mod.rs`, `vfs_seam.rs`: Phase 3 Wave 8 UDP/IP/netlink conformance work in progress (network swath).

## Project target and status

- Issue `#356`: an interactive shell in a stock Ubuntu image, in an ephemeral sandbox, started from a second machine with one command. Every PR on its path is merged (`#380`, `#396`, `#409`, `#422`, `#430`, `#587`, `#589`, `#848`, `#902`, `#1104`). It has not yet been run end to end by a person from a second machine. The invocation:
  - On the Linux host running the stack (after `cargo build` of the stack binaries and `cargo xtask fixtures --ubuntu`): `rvisor local up --mode real --worker real --shell --listen <IP:PORT> --api-key-file <PATH> --client-env client.env --bin-dir target/debug` (flags per `rvisor local up --help`; `--client-env` writes the one file a remote client needs: `RVISOR_API_URL`, `RVISOR_RPC_URL`, `RVISOR_API_KEY`, `RVISOR_SPEC_DIGEST`, mode 0600).
  - On the second machine: copy `client.env`, then `source client.env && rvisor shell --image ubuntu` (equivalently `RVISOR_API_URL=http://<host>:<port> rvisor shell --image ubuntu` with the key in the environment). Verify the exact flags against `--help` before relying on this line.
  - Done when a person gets a working bash prompt with resize and exit codes, then close `#356`.
- All Phase 2 software milestones for `platform-x86` and `platform-arm64` are on `main`; both had zero open PRs and are blocked only on hardware runs (below).

## CI state and the next CI fix

- `.config/nextest.toml`: `retries = 1` (fixed 1 s backoff) and `threads-required = 2` for `rvisor-kernel-platform` integration tests. `CARGO_BUILD_JOBS=2` job-wide on 4-vCPU runners (OOM guard), `ld.lld` host linker, `CARGO_INCREMENTAL=0`, debuginfo off.
- `.github/scripts/ci-plan.py` decides per-change what runs; tests always build `--workspace` and filter with `nextest -E 'package(...) | ...'` so partial `-p` builds never invalidate the shared cache.
- `#1247` made the "Build local stack binaries" and "Run GPU E2E" steps reuse the binaries Step 15 already built (they now take ~0 s).
- Next CI fix (not done): the "Verify local stack smoke" step still recompiles `ring` plus ~31 crates (~3 min per leg) because four tests that run inside Step 15 invoke a nested `cargo` into the shared `target/`, which dirties fingerprints:
  1. `crates/rvisor-infra-edge/tests/live_api_service_auth.rs` — unconditional `cargo build -p rvisor-infra-api` (should reuse an existing `target/<profile>/rvisor-infra-api` like `replicated_egress_and_live_api.rs` does).
  2. `crates/rvisor-infra-edge/tests/live_service_router_e2e.rs` — same.
  3. `crates/rvisor-warden-gpuio/tests/native_probe_selftest.rs` — `cargo run --example native_gpu_probe` into the shared target.
  4. `crates/rvisor-warden-gpuio/tests/nv_interpose.rs` — `cargo build --example nv_interpose` into the shared target.
  Fix: reuse existing binaries, give the example builds their own `CARGO_TARGET_DIR`, and/or archive Step 15's build (`cargo nextest archive`) and run later steps from the archive so `cargo` is never re-invoked.
- `crates/rvisor-warden-gpu/tests/native_trace_selftest.rs` is the slowest test (~64–71 s; it does a nested `cargo build --release` of two examples).

## Hardware runs

Runs were done on short-lived rented cloud machines and posted verbatim to their issues. Completed and closed: `#533` (in-region S3 GC), `#710` and `#972` (NVMe Raft vs NATS JetStream; Ring append ~795–824k msgs/s vs NATS ~6.3–6.6k), `#828` (NVMe put floor, Graviton3 SHA-256), `#859` (two-VM remote tier), `#930` / `#931` (real-NIC guest TCP, Raft port-block failover), `#969` (arm64 UDP GSO/GRO tunnel), `#970` (remote signer), `#1041` (live EC2 `CreateFleet` + IMDSv2 + AMI CPU caps; found three `ec2_fleet.rs` wire bugs and a missing CMS `SignedData` parse in `AwsIidAttestor`), `#1048` (Graviton3 three-column scoreboards: startup ~5.5 ms vs `runsc` ~27 ms, PSS 8.45 MiB vs 43.1 MiB), `#1059` (nested-virt `/dev/kvm` on a Granite Rapids instance), `#1068` (S3 cross-host prefetch 3.98×). Results are in the issues and the swaths' `BENCHMARKS.md`.

Lessons for whoever runs the next ones: instances with nested virtualisation enabled (`--cpu-options NestedVirtualization=enabled` on recent Intel instance types) give a cheap real `/dev/kvm`; small accounts have a low concurrent spot vCPU limit, so mix spot and on-demand; always terminate instances and delete temporary roles/objects, and verify zero are left.

Open hardware asks:
- `#1244` (platform-arm64): one native Neoverse-V1 VM (`c7g.xlarge`-class, Ubuntu 24.04 arm64, `runsc`, not in a container) to run `arm64_cpu_state`, 3× `trap_cost` + `runsc_scoreboard`, 3× `live_handover`, 3× `dirty_pages`, and 3× `cargo xtask bench workloads --iters 5`. The exact script is in the issue. It was ready to launch when cloud access lapsed.
- `#261` (platform-x86): a bare-metal x86-64 KVM host (~15 min) for `cargo bench -p rvisor-kernel-platform --bench k2_ring0` to settle K2 arrangement (a) vs (b); nested AMD-V inflates VMEXITs 7–15×.
- `#134` (gpu): a native Linux host with a real NVIDIA GPU (device nodes, `cuda-checkpoint`, ideally MIG). The earlier GPU host is gone; all GPU hardware steps wait on this.
- `#139` (storage, umbrella): real cloud object store, bare-metal NVMe, multi-node network, arm64; most items were covered by the runs above, the rest are listed in the storage checkpoint.
- `#229` describes what hardware may be requested; update it for the new setup.

## Settled direction not yet built: observability

Agreed with the owner on 2026-11-30, to be benchmarked after `#356` is tested end to end:
- Plane 1: a tiny dependency-free OpenMetrics `/metrics` endpoint per daemon (`AtomicU64` counters and fixed power-of-two histograms, low-cardinality labels only).
- Plane 2: events into a binary lock-free ring with one background flusher thread (no JSONL on the hot path); dumping to a local file is a first-class mode for development.
- Plane 3: per-job time series in an in-RAM struct-of-arrays ring, flushed to standard Parquet (`DELTA_BINARY_PACKED` + LZ4/Zstd) for cross-job queries and billing, so no custom transcoder is needed.
- Before locking contracts, measure: (1) SoA→Parquet vs custom delta-of-delta encoding plus a transcode step plus OpenMetrics scrape cost; (2) the flusher's effect on `rvisor-warden` / `rvisor-worker` hot-path p50/p99.

## Recurring traps (all swaths)

- Never put backticks inside a double-quoted shell string (`gh ... --body "..."`): the shell runs them and `x86_64` is a real command that waits on stdin forever. Use `--body-file` or a single-quoted heredoc.
- Put a timeout on everything that can wait (`gh pr checks --watch`, `docker run`, `runsc`, benchmarks, servers).
- nextest runs each test in its own process: tests that relied on a process-global (for example the router host singleton) or on ordering broke when moved to nextest (`#773`). Initialise globals per test.
- Strict base64url decoders reject non-zero trailing bits; when tampering a token in a test, flip a non-final character (`#1238`).
- Trunk batches: avoid queuing two PRs that both append to the end of the same `BENCHMARKS.md` or add fields to the same struct; let one drain first.
- GitHub secondary write limits: fall back to REST (`gh api -X POST repos/motivic-ai/rvisor/issues/<n>/comments -F body=@file`).
- Shared hosts: fresh temp dirs, port `0`, never kill by process name (root `AGENTS.md`).
- On macOS with Docker, the Docker VM can hold tens of thousands of host file handles through its dentry cache; dropping the VM's caches (`echo 2 > /proc/sys/vm/drop_caches` in a privileged container) releases them.

## What the next machine needs

- GitHub write access to `motivic-ai/rvisor` (PRs, issues, Trunk `/trunk merge` comments; admin only if the owner wants direct merges).
- A Linux x86-64 host with Docker, `runsc`, and `/dev/kvm` (bare metal preferred; nested works for function but not timing). Re-measure any number recorded on the previous nested-virt host before relying on it.
- arm64 Linux: either native, or the `rvisor-dev:arm64` container from `docker/dev.Dockerfile` on an Apple-silicon Mac (`cargo xtask linux-test`).
- A cloud account for the open hardware runs (`#1244`, `#261`, `#139`), handled by the orchestrator only; never give credentials to agents.
- A native NVIDIA GPU host for the gpu swath (`#134`).
- A reference checkout of gVisor (`https://github.com/google/gvisor`) for the kernel/network/platform swaths.
