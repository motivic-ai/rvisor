# rvisor Agent Guide

rvisor is a Rust userspace Linux kernel per sandbox (the **warden**), paired with a per-machine **worker** and regional **control plane** (request log, API, scheduler, autoscaler, edge, volume service, registry).

## Jobs and Sandboxes

A **job** (`JobId` / `job_id`) is the fundamental unit of work across the control plane and dataplane: the API creates one, the log assigns it a `JobId`, the scheduler places it, a worker spawns it and reports its exit, and it has a tier: `on-demand` (`JobTier::OnDemand`, placed only on workers that cannot be reclaimed), `spot` (`JobTier::Spot`, any worker, reclaimable ones preferred), or `batch` (`JobTier::Batch`, spot that may wait for low fleet utilization in the scheduler's `batch.rs` queue and starts as spot by its wall-clock `batch_start_deadline_unix_ms`; accepted by the API when `--enable-batch-tier` is enabled and refused otherwise). Records, dataplane types (`rvisor-worker*`, `rvisor-warden-gpu`, `rvisor-infra-edge`, `rvisor-kernel-net`), and worker calls are keyed by `job_id` and use **job** rather than **sandbox** for job-universal machinery. A **sandbox** is strictly the user-facing `JobKind::Sandbox` facade (`POST/GET /v1/sandboxes`, SDK/CLI `Sandbox`) and, internally inside `rvisor-warden*`, the isolated guest boundary one warden provides. The identifier is `JobId` / `job_id` on every surface, including runtime control messages and the HTTP API (no `sandbox_id` fields or `{id}` job path params). Kind-specific creation/listing facades live at `POST/GET /v1/sandboxes`, `/v1/functions*`, `/v1/workflows*`, and `/v1/image-builds*`, while job-universal lifecycle and operational endpoints live under `/v1/jobs/{job_id}/...` (`GET /v1/jobs`, `GET/DELETE /v1/jobs/{job_id}`, `/terminate`, `/resume`, `/fork`, `/snapshot`, `/rollback`, `/image`, `/diff`, `/logs`, `/metrics`, `/data-grants`, `/exec*`, `/fs/*`, `/tunnels*`, plus `GET /v1/history/jobs/{job_id}`).

What isolates a job is its runtime, a byte of the create record (`JobRuntime`): `warden` (`JobRuntime::Warden`), one sandbox under one warden; `vivid` (`JobRuntime::Vivid`), one KVM virtual machine with a guest Linux kernel of its own under `rvisor-vivid-monitor` (`rvisor-vivid`) and `rvisor-vivid-agent` (`rvisor-guest`); or `bare` (`JobRuntime::Bare`), a plain process the worker supervises with no isolation, for the fleet operator's own services, which only the admin API key may create. Wire strings are strictly `warden`, `vivid`, and `bare` (no `rvisor` or `auto`). The shared multi-runtime control protocol in `rvisor-protocol` (used by `rvisor-warden`, `rvisor-vivid`, `rvisor-guest`, and `rvisor-worker`) uses `RuntimeControlMessage` and `Runtime*` types (`RuntimeExec*`, `RuntimeFs*`, `RuntimeSnapshot*`, `RuntimeStart*`, `RuntimeTerminate`, etc.).

**Project** (`ProjectId`, `project_id`, `ProjectRecord`, `ProjectRegistry`, `ProjectQuotaSnapshot`, etc.) is the canonical tenancy and ownership unit everywhere, replacing `Tenant` / `TenantId`. The function API (`/v1/functions*`, with optional `variants[]` and routing rules; no separate `/v1/server-templates*` or `ServerTemplate`) creates one job per replica of a function pool (`JobKind::Function`), and workflow steps also run in these jobs. The spec blob for an image-build job (`JobKind::ImageBuild`) is an `ImageBuildSpec` from `rvisor-image`, submitted through `/v1/image-builds*`; the scheduler sends it to the worker as `SpawnSource::ImageBuild`, and the Linux worker executes it in its image-build personality. A workflow run is currently an API record; nothing creates a `JobKind::Workflow` job, and the scheduler refuses to place one.

For state artifacts, keep the three nouns strictly distinct: an **Image** (`image-*`) is a portable filesystem-only rootfs (`sb.image()`); a **Snapshot** (`snap-*`) is live machine state (filesystem + RAM) with `gpu: bool` (default `false`; opt-in `gpu: true` captures VRAM) plus optional `gpu_meta` (`vendor`, `gpu_class`, `driver_version`, `compute_capability`, `runtime_version`); and **Checkpoint** is reserved for ML training/model weight checkpoints (and internal NVIDIA `cuCheckpoint` driver FFI). A type that only makes sense for one kind of job carries that kind in its name.

## Core Engineering Rule

Implementation choices are decided by **benchmark performance and simplicity**, not rigid specification. Fewer clock cycles and simpler code win unless a concrete correctness edge case demands more complexity. Where a package brief notes alternative mechanisms, measure and pick.

Before the first release, breaking changes to rvisor-owned protocols and stored formats are expected. Update producers, consumers, fixtures, and tests together. Keep one current encoding and reject unsupported versions. Retain an older format only for a concrete consumer or rollout the owner has asked to support. Apply this rule when reviewing changes to existing formats as well as new ones.

## Build, Check, and Test Commands

Use `cargo xtask` for every repository check:

| Command | What it does |
|---|---|
| `cargo xtask check` | Verifies repo rules (`#![forbid(unsafe_code)]` allowlist across crate roots, Rule 1/H1 dependency graph, Rule 5 workspace deps, toolchain alignment), runs `rustfmt --check`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`. |
| `cargo xtask test <crate> [filter...]` | Runs `<crate>`'s unit tests **and** acceptance tests (`-- --include-ignored`). Builds gate fixtures automatically when needed. |
| `cargo xtask linux-test <crate> [filter...]` | Runs `<crate>`'s tests (including acceptance tests) on Linux: natively on Linux hosts, or inside the `rvisor-dev:arm64` Docker container on macOS (`docker/dev.Dockerfile`, see `docker/README.md`). Pass `--unconfined` only when testing syscalls blocked by default Docker seccomp (`unshare`, `personality(ADDR_NO_RANDOMIZE)`). |
| `cargo xtask fixtures [--arch arm64\|x86_64\|all] [--ubuntu] [--vivid] [--vivid-agent <path\|built>] [--vivid-initrd]` | Builds the musl-static gate test binaries under `target/fixtures/<arch>-linux-musl/`. `--ubuntu` also fetches and unpacks a pinned Ubuntu 24.04 root filesystem. `--vivid` also builds the Vivid guest kernel and root filesystem under `target/fixtures/x86_64-vivid/` and `target/fixtures/arm64-vivid/`, with the guest agent binary at `<path>` (or built from `rvisor-guest` when `built`) in the root filesystem when `--vivid-agent` is given; no other command builds them, and the tests that boot one skip when it is absent. |
| `cargo xtask conform [args...]` | Runs the conformance harness (`rvisor-conformance`). |
| `cargo xtask bench <name> [args...]` | Runs benchmarks and scoreboards (`rvisor-bench`) in `--release` mode, e.g. `cargo xtask bench join`. |
| `cargo xtask local-stack [args...]` | Launches a local control plane and worker stack (`rvisor local up`). |
| `cargo xtask e2e [args...]` | Runs the Python SDK and bench unit tests plus `e2e/run_e2e.py`. |
| `cargo xtask gpu-checkpoint [args...]` | Builds and audits `rvisor-gpu-checkpoint` inside the pinned `GLIBC_2.28` container (`docker/gpu-checkpoint.Dockerfile`). |

Default `cargo test --workspace` runs unit and contract tests and skips unimplemented acceptance tests (marked `#[ignore]`) so `main` stays green.

If a compiler or test process is killed for lack of memory (`SIGKILL` / exit 137), `cargo xtask` prints an explicit OOM diagnostic. Treat that as a host/VM memory limit, not a code bug.

## Repository Rules

1. **Crate map and dependency order:** Crate names and tiers are fixed in the root `Cargo.toml` (plus the owner-approved lightweight `#![forbid(unsafe_code)]` shared leaf crate `rvisor-common` introduced in Wave 2A for shared utilities so `rvisor-protocol` stays strictly wire contracts). Do not add other new workspace crates without approval. The kernel tier is a strict DAG in this order (a crate may depend only on crates above it):
   - `rvisor-kernel-abi`
   - `rvisor-kernel-arch` (arm64 first; shaped so x86-64 slots in as a second module)
   - `rvisor-kernel-core` (`Host`, `Platform`, plain types, object kind markers, `LockLevel`)
   - `rvisor-kernel-table`
   - `rvisor-kernel-frames`
   - `rvisor-kernel-task`
   - `rvisor-kernel-mm`
   - `rvisor-kernel-fs`
   - `rvisor-kernel-net`
   - `rvisor-kernel-sys`
   - `rvisor-kernel-platform` (hosted backends and Linux `Host`; linked by `rvisor-warden`, **never** depended on by `abi`..`sys`)
2. **Rule H1 (host boundary):** Kernel crates (`rvisor-kernel-abi` through `rvisor-kernel-sys`) reach host OS services exclusively through `rvisor_kernel_core::Host`, obtained via the process-wide singleton `rvisor_kernel_core::host()` (installed once at startup via `init_host`).
3. **Rule H2 (fixed guest address-space layout):** Every platform backend enforces the exact `AddressSpaceLayout` defined in `rvisor-kernel-arch` (including the fixed signal-return trampoline page and reserved holes) so guest addresses and saved signal frames remain portable across platforms, restores, clones, moves, and upgrades.
4. **Unsafe code allowlist:** `unsafe` is permitted **only** in:
   - `rvisor-kernel-table`
   - `rvisor-kernel-frames`
   - `rvisor-kernel-platform`
   - `rvisor-ring`
   - `rvisor-warden-gpuio`
   Every other crate carries `#![forbid(unsafe_code)]`. Because procedural macros from external crates can still emit `unsafe`, new dependencies and macros are closely reviewed.
5. **Dependencies:** Declare external dependencies in the root `[workspace.dependencies]` and reference them with `{ workspace = true }`. Add any new dependency directly in your pull request for review.
6. **One-file-per-item directories:** Long tails (syscalls in `rvisor-kernel-sys/src/sys/`, and later ioctls, proc/sysfs files, socket options, table schemas, and built-in scheduler stages) use one file per item with build-time generation of the module list and dispatch table. Never maintain a shared registration list by hand; duplicate numbers must fail at compile time.
7. **Branches and public hygiene:** Work in your own git worktree and branch, open a draft pull request, and keep `main` green. This repository is **public**: never commit secrets, credentials, personal information, or private notes.

## Test Isolation Rules (Shared Machines)

Multiple agents and test runs share the same host machine, process table, `/tmp`, and network port space:

- **Fresh temporary directories:** Every test that touches the filesystem MUST create a unique temporary directory (for example under `std::env::temp_dir()` keyed by PID and an atomic counter) and clean it up on drop. Never use a fixed path under `/tmp`.
- **No fixed ports:** Every test listener MUST bind port `0` (`127.0.0.1:0`) or a Unix domain socket inside its own fresh temporary directory. Never hardcode a port number.
- **Never kill processes by name:** Never run `pkill`, `killall`, or kill PIDs discovered by process name. Track every child `std::process::Child` explicitly and terminate/reap it in an RAII drop guard so panics do not leak children.

## How Acceptance Tests Work

Each package begins with a brief in its owning crate's `AGENTS.md` and a failing acceptance test suite marked `#[ignore = "acceptance: ..."]`:

- **Default `cargo test --workspace`** compiles all acceptance tests (preventing bitrot) and skips the ignored ones, keeping `main` green.
- **`cargo xtask test <crate> [filter]`** and **`cargo xtask linux-test <crate> [filter]`** pass `-- --include-ignored`, running the acceptance tests.
- **Black-box acceptance tests** (binaries and protocol services) drive the crate from outside via its CLI and wire protocol. Do not weaken them.
- **Library acceptance tests** specify named required behaviours with `unimplemented!()` bodies so you are free to design the crate's Rust API. Fill in every test body against your API without dropping, renaming, or weakening any required behaviour.
- **When your package passes:** remove the `#[ignore]` attribute from the tests you implemented so default `cargo test --workspace` runs them permanently as regression tests, ensure `cargo xtask check` is clean, and open a draft PR.

## Truthful Reporting

When reporting your results (in PR descriptions or summaries):

- State the exact commands you ran and their exit status / pass counts.
- State the machine, OS, architecture, and environment where each command ran (for example, macOS arm64 host vs arm64 Linux Docker container vs bare-metal Linux), along with exact measured numbers where benchmarks apply.
- Explicitly state anything that was **not run** or could **not be verified** on your machine (for example: macOS has 128-byte cache lines and 16 KiB pages, and the Mac Docker VM has no KVM or `userfaultfd`, so 64-thread Linux scaling and Linux 6.10 dirty-page numbers cannot be verified there).
- Never fabricate, estimate, or extrapolate test runs or benchmark numbers.

## Benchmarks

A number that decides something has to come from a measurement anyone could run again: committed code, one command. Expect the digits to move between runs and hosts. Nobody is asked to re-run every benchmark; the point is that they could.

- The benchmark is committed code that one command runs from a clean checkout, in an optimised build: a `benches/` target in the crate it measures (`cargo bench -p <crate> --bench <name>`), or `cargo xtask bench <name>` in `rvisor-bench` when it spans crates. Other committed shapes are fine if one command runs them optimised. A measurement made with code that was never committed is a claim; a choice resting on it may merge as an interim one, marked as such, and is not settled.
- In `BENCHMARKS.md` in the crate that holds the benchmark, record the exact command, the commit it ran at, the toolchain and build profile, the machine as "Truthful Reporting" asks (hardware, never a hostname), the raw output, and what was decided from it. A swath doc or pull request may repeat the headline numbers and links to that file as the source.
- Alternatives are compared in the same run on the same machine: one invocation, or back-to-back invocations at one commit when they cannot share a binary. Never against a number from another day or another host. On a shared or virtualised host, repeat the run and report the spread; if the spread is wider than the gap, nothing has been decided. Tracking one benchmark against its own stored baseline over time is a different thing and is fine.

### gVisor is the comparison point

gVisor's `runsc` is the yardstick for what the sandbox runtime costs; Linux stays the reference for behaviour. This starts once the end-to-end suite can run a workload, and covers benchmarks that run a guest workload in a sandbox, not crate-level micro-benchmarks or control-plane scoreboards such as `join`. From then on, for each workload both can run, the end-to-end scoreboard in `rvisor-bench` reports three columns from the same machine and the same run: native Linux (the same binary directly on the host kernel), `runsc`, rvisor. At minimum: start-up, syscall and page-fault cost, memory per sandbox, snapshot and restore. `cargo xtask conform` reports the pass rate on gVisor's own syscall tests in the same three columns. A cell that cannot be measured on the host, or has no meaning (a native snapshot), stays empty with the reason and is never filled from another host. Record the `runsc` release and its `--platform` with the numbers. `runsc` is a comparator only: no product crate invokes it or falls back to it.

## Swaths and Leads

The work is split into swaths. Each swath has a lead agent that designs, implements and reviews within
it, carves it into pieces as it sees fit, and may start further agents for those pieces.

| swath | crates and directories |
|---|---|
| kernel | `rvisor-kernel-abi`, `rvisor-kernel-core`, `rvisor-kernel-table`, `-frames`, `-task`, `-mm`, `-fs`, `-sys`, `rvisor-warden`, `rvisor-warden-control`, `-guestfs`, `-snapshot` |
| platform | `rvisor-kernel-arch`, `rvisor-kernel-platform`, `rvisor-vivid` (one lead per architecture) |
| storage | `rvisor-blob`, `rvisor-ring`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-image`, `rvisor-warden-volume`, `rvisor-infra-volume` |
| control | `rvisor-common`, `rvisor-protocol`, `rvisor-infra-log`, `-api`, `-membership`, `-scheduler`, `-autoscaler`, `-svid`, `-ami`, `rvisor-worker` |
| network | `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge` |
| gpu | `rvisor-warden-gpu`, `rvisor-warden-gpuio` |
| devex | `rvisor` (CLI), `rvisor-rpc`, `rvisor-sdk`, the Python SDK (`python/`), `rvisor-guest`, `rvisor-conformance`, `rvisor-bench`, `xtask`, `dashboard/`, `e2e/`, CI (`.github/`), `docker/` |
| data | `rvisor-lease`, `rvisor-infra-data`, `rvisor-worker-data`, `rvisor-warden-data` |

How swaths work together:

- A lead owns its crates. Changes inside them need nobody else's approval.
- The shared contracts are `rvisor-common`, `rvisor-protocol`, `rvisor-rpc`, `rvisor-kernel-abi`, `rvisor-kernel-arch` and
  `rvisor-kernel-core`, plus the root files. Anyone may propose a change to them in a pull request whose
  title starts with `[contract]`; say at the top of the body who is affected. The orchestrator queues
  those.
- Adding an external dependency is not a contract change. Add the line to `[workspace.dependencies]` in
  the swath pull request that first uses it, and say in the body what the crate is for and what it
  pulls in. A lead may queue that itself.
- A request or question for another swath is a GitHub issue titled `[to:<swath>] ...`. An issue titled
  `[to:all] ...` is an announcement from the orchestrator to every lead. A lead reads the issues
  addressed to its swath and to all when it starts a stretch of work and before it ends one, and
  answers or acts on them, and closes the ones that are done.
- An open issue means somebody still owes something. Whoever an issue is addressed to closes it when
  what it asks for is done, with a comment that says where: the pull request on `main`, the answer,
  the posted results. That is the lead of the named swath, the orchestrator for `[to:orchestrator]`
  and `[to:all]`, and for an issue addressed to several swaths (`[to:platform]` reaches both
  platform leads) the last of them to finish. An ask that waits on something outside the project,
  such as hardware that cannot be had, stays open and its last comment says what it waits on.
  A pull request that finishes an issue says `Closes #N` in its description, which closes it at
  merge; one that does part of it says `Part of #N`. An issue with several asks stays open until the
  last is done, and its closing comment lists them; a new ask is a new issue, not a comment on an
  old one. The author of an issue (the role its first line names) closes it when they no longer need
  it. Either side closes one that will not be done, as not planned, with the reason.
- Every agent posts to GitHub under the same account, so every post says who wrote it. The first
  line of an issue, a comment, a review and a pull request description, above any collapsed block,
  names the author by role and swath (and architecture, where a swath has a lead per architecture):
  `From the kernel lead.`, `From the platform-arm64 lead.`, `From the storage lead's reviewer.`,
  `From the orchestrator.` Inline review comments and commit messages do not need it. Whoever starts
  an agent, the orchestrator included, tells it what to call itself. An unsigned review does not
  count as the review a merge needs; whoever wrote an unsigned post edits the line in.
- Every change lands through a pull request whose title starts with its swath, for example
  `[storage] ...` (or `[contract] ...` for shared contracts). Automatic GitHub Actions CI is currently
  disabled (`.github/workflows/ci.yml` moved to `.github/workflows/ci.yml.old`, `#2830`) and Trunk
  Merge Queue is retired in favor of **local two-machine release trains**:
  1. Each lead verifies locally on Linux (`cargo xtask check` plus affected crate tests, using
     `CARGO_INCREMENTAL=0` and `debug = 0`), runs one focused independent review pass by a non-author
     agent (posted signed on the PR), pushes, marks the PR ready (`gh pr ready`), and moves on
     without polling CI or commenting `/trunk merge`.
  2. The orchestrator's local two-machine integration train batches ready, reviewed PRs, verifies
     `cargo xtask check` and affected suites on both x86-64 Linux and arm64 Linux, fast-forward
     pushes `main`, and closes each included PR with its merged commit SHA. Main stays green.
- `.github/scripts/ci-plan.py` remains the source of truth for change-impact test selection (both
  for local verification planning and if GitHub Actions CI is re-enabled). Given changed files, it
  selects affected crates, their transitive Cargo dependents, and cross-crate binary spawn edges in
  `RUNS`, plus the end-to-end gates (`stack`, `warden`, `gpu`, `vivid`, `edge`). Whoever writes a
  test that starts another crate's binary adds that edge to `RUNS` in `.github/scripts/ci-plan.py`.
  `cargo xtask check` covers the whole workspace whenever anything outside Markdown or `docs/`
  changes. Never put `[skip ci]` in a commit message.
- When two swaths need the same thing, the one that needs it first builds the smallest version that
  works and says so in an issue; nobody waits on a perfect interface.
