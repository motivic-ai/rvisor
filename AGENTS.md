# rvisor Agent Guide

rvisor is a Rust userspace Linux kernel per sandbox (the **warden**), paired with a per-machine **worker** and regional **control plane** (request log, API, scheduler, autoscaler, edge, volume service, registry).

## Jobs and Sandboxes

A **job** is the unit the control plane deals in: the API creates one, the log assigns it a `JobId`, the scheduler places it, a worker spawns it and reports its exit, and it has a tier. Records and worker calls are keyed by `job_id` and are the same for every kind of job (`JobKind`). A **sandbox** is the isolation boundary one warden provides, and the first kind of job; every job runs as one sandbox. Use "sandbox" for the runtime and for what a user of the SDK holds, and "job" in the log, the scheduler, the autoscaler and the worker protocol. The identifier is `JobId` / `job_id` on every surface, including the warden control messages and the HTTP API; only the noun varies. A type that only makes sense for one kind of job carries that kind in its name.

## Core Engineering Rule

Implementation choices are decided by **benchmark performance and simplicity**, not rigid specification. Fewer clock cycles and simpler code win unless a concrete correctness edge case demands more complexity. Where a package brief notes alternative mechanisms, measure and pick.

## Build, Check, and Test Commands

Use `cargo xtask` for every repository check:

| Command | What it does |
|---|---|
| `cargo xtask check` | Verifies repo rules (`#![forbid(unsafe_code)]` allowlist, Rule H1 dependency graph), runs `rustfmt --check`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`. |
| `cargo xtask test <crate> [filter...]` | Runs `<crate>`'s unit tests **and** acceptance tests (`-- --include-ignored`). Builds gate fixtures automatically when needed. |
| `cargo xtask linux-test <crate> [filter...]` | Runs `<crate>`'s tests (including acceptance tests) on Linux: natively on Linux hosts, or inside the `rvisor-dev:arm64` Docker container on macOS (`docker/dev.Dockerfile`, see `docker/README.md`). Pass `--unconfined` only when testing syscalls blocked by default Docker seccomp (`unshare`, `personality(ADDR_NO_RANDOMIZE)`). |
| `cargo xtask fixtures` | Builds the musl-static arm64 gate test binaries under `target/fixtures/aarch64-linux-musl/`. |
| `cargo xtask conform [test]` | Runs the conformance harness (`rvisor-conformance`). |
| `cargo xtask bench <name> [args...]` | Runs benchmarks and scoreboards (`rvisor-bench`), e.g. `cargo xtask bench join`. |

Default `cargo test --workspace` runs unit and contract tests and skips unimplemented acceptance tests (marked `#[ignore]`) so `main` stays green.

If a compiler or test process is killed for lack of memory (`SIGKILL` / exit 137), `cargo xtask` prints an explicit OOM diagnostic. Treat that as a host/VM memory limit, not a code bug.

## Repository Rules

1. **Crate map and dependency order:** Crate names and tiers are fixed in the root `Cargo.toml`. Do not add new workspace crates without approval. The kernel tier is a strict DAG in this order (a crate may depend only on crates above it):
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

A number that decides something has to be one anyone can get again.

- The benchmark lives in the repo: a `benches/` target, a test, or a `cargo xtask bench <name>`. A measurement made with code that was never committed is a claim, and a decision resting on it is not settled.
- Beside the code (`BENCHMARKS.md` in the crate), record the command, the commit it ran at, the machine (CPU, cores, memory, kernel, whether virtualised), the raw output, and what was decided from it. Tables in a swath doc or a pull request point there.
- Alternatives are compared in the same run on the same machine, never against a number remembered from another day or another host.
- A reviewer re-runs the command instead of reading the table, and says so.

### gVisor is the reference

gVisor's `runsc` is the yardstick for the runtime. Wherever rvisor can run a workload that `runsc` can, the benchmark and the end-to-end scoreboard report three columns from the same machine and the same run: native Linux, `runsc`, rvisor. That covers start-up, syscall and page-fault cost, memory per sandbox, snapshot and restore, and the pass rate on gVisor's own syscall tests. Record the `runsc` version and platform with the numbers. `runsc` is a comparator only: nothing in rvisor runs on it or falls back to it.

## Swaths and Leads

The work is split into swaths. Each swath has a lead agent that designs, implements and reviews within
it, carves it into pieces as it sees fit, and may start further agents for those pieces.

| swath | crates and directories |
|---|---|
| kernel | `rvisor-kernel-table`, `-frames`, `-task`, `-mm`, `-fs`, `-sys`, `rvisor-warden`, `rvisor-warden-control`, `-guestfs`, `-snapshot` |
| platform | `rvisor-kernel-arch`, `rvisor-kernel-platform` (one lead per architecture) |
| storage | `rvisor-blob`, `rvisor-ring`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-image`, `rvisor-warden-volume`, `rvisor-infra-volume` |
| control | `rvisor-protocol`, `rvisor-infra-log`, `-api`, `-membership`, `-scheduler`, `-autoscaler`, `rvisor-worker` |
| network | `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge` |
| gpu | `rvisor-warden-gpu`, `rvisor-warden-gpuio` |
| devex | `rvisor` (CLI), `rvisor-sdk`, the Python SDK, `rvisor-guest`, `rvisor-conformance`, `rvisor-bench`, `xtask`, CI, `docker` |

How swaths work together:

- A lead owns its crates. Changes inside them need nobody else's approval.
- The shared contracts are `rvisor-protocol`, `rvisor-kernel-abi`, `rvisor-kernel-arch` and
  `rvisor-kernel-core`, plus the root files. Anyone may propose a change to them in a pull request whose
  title starts with `[contract]`; say at the top of the body who is affected. The orchestrator merges
  those.
- Adding an external dependency is not a contract change. Add the line to `[workspace.dependencies]` in
  the swath pull request that first uses it, and say in the body what the crate is for and what it
  pulls in. A lead may merge that itself.
- A request or question for another swath is a GitHub issue titled `[to:<swath>] ...`. An issue titled
  `[to:all] ...` is an announcement from the orchestrator to every lead. A lead reads the issues
  addressed to its swath and to all when it starts a stretch of work and before it ends one, and
  answers or acts on them.
- Every change lands through a pull request whose title starts with its swath, for example
  `[storage] ...`. It is merged when CI is green and an agent other than its author has reviewed it.
  A lead may merge pull requests that touch only its own swath. Main stays green.
- When two swaths need the same thing, the one that needs it first builds the smallest version that
  works and says so in an issue; nobody waits on a perfect interface.
