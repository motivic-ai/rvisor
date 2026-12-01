> Sanitized copy of the owner's design note as of 2026-11-30 (host, account, and fleet-operation details removed).

# Codebase organization for neon fan-out (draft 2)

2026-11-28. Premise: implementation is done by many gemini-4-neon agents in parallel through `agy`.
The work is cut into swaths, each owned by a lead neon that designs, implements, measures and reviews
its swath and starts its own agents; Claude orchestrates at the level of architecture and the shared
contracts (section "Swaths and leads"). The repo has to make it obvious when an agent is done and cheap
to merge what many agents wrote at once. Proposal only, except where marked as the owner's decision.

Owner, 2026-11-28: implementation is decided by benchmark performance and simplicity, not by these
documents ("simpler / fewer clock cycles almost always better unless there are glaring cases that a more
complex impl cover better"). A brief gives an agent the goal, the acceptance test and the known hazards;
it does not prescribe the mechanism.

Finding tags used below (triage notes): `A:` is `g1-m5.md`, `B:` is `m6-m9.md`, `O:` is
`object-model.md`, `S:` is `new-sketches.md`.

## Rules

1. A package of work is one crate or one module. A lead carves its swath into packages and hands them
   to its agents so that two are not given the same code. Nothing forbids an agent from editing outside
   its package or its swath; overlaps are resolved at merge.
2. Contracts land first, as code, in step 0: `rvisor-protocol` (wire types, record layouts, versions),
   `rvisor-kernel-abi`, `rvisor-kernel-arch` and `rvisor-kernel-core` (the traits and the plain types
   they mention) exist before the packages that use them. A change to them arrives in a pull request
   titled `[contract]`, and the orchestrator reviews and merges it.
3. A package starts from a brief (the crate's `AGENTS.md`, which agy loads hierarchically, or the one its
   lead writes) and an acceptance test that fails. Done means the acceptance test passes and lints are
   clean. Step 0's briefs and tests are starting points a lead may reshape. There is no list of paths an
   agent may touch.
4. Long tails are one file per item, and the module list and dispatch tables are generated from the
   directory at build time. Nobody edits a shared list, nothing registers at run time, and two files
   claiming one number fail to compile. Applies to syscalls, ioctls, proc files, socket options, table
   schemas and their upgrade steps, and built-in scheduler stages.
5. `unsafe` is allowed in `rvisor-kernel-table`, `rvisor-kernel-frames`, `rvisor-kernel-platform`,
   `rvisor-ring` and `rvisor-warden-gpuio`. Every other crate carries `#![forbid(unsafe_code)]`. That
   attribute does not stop a dependency's macro from carrying `unsafe` in (A:F19.2), so new macros and
   dependencies are what a reviewer actually checks.
6. Dependencies are declared in the workspace manifest. An agent that needs a new one adds it in its pull
   request, where the reviewer sees it.
7. Each agent works in its own git worktree and branch and opens a pull request on GitHub (owner's
   decision), titled with its swath. CI runs on arm64 and x86-64 Linux runners. An agent other than the
   author reviews it, and it merges when CI is green: by the lead when it touches only that lead's
   swath, by the orchestrator when it touches the shared contracts. Main stays green. The repo is
   public, so so is every branch.
8. One command per check, so briefs can name it: `cargo xtask check`, `cargo xtask test <crate>`,
   `cargo xtask linux-test <crate>` (runs inside the Linux dev container), `cargo xtask conform <test>`,
   `cargo xtask bench <name>`. When a compiler is killed for lack of memory, `xtask` says so plainly.
9. After G1 the conformance suite is the work queue: each failing gVisor syscall test is a unit of work.
10. A brief states the task and names its acceptance command. It carries no limiters (no caps on
    subagents, time, files read or output length) unless the owner asks for one (owner, 2026-11-28: "do
    not put any limiters or constraints unless i specifically ask for them"). Asked whether the
    one-writer rule and the path and dependency allowlists counted, the owner answered "Drop them too";
    rules 1, 2, 3 and 6 are worded accordingly. The cost is that overlapping edits and new dependencies
    are caught at review and merge instead of being prevented.
11. Tests share machines. A test takes a fresh temporary directory and no fixed port, and an agent never
    kills a process by name.

## Swaths and leads

Owner, 2026-11-28, on seeing one agent work through step 0 alone: "as orchestrator you could be spinning
up team-lead / middle-manager neons to think about implementation details / edge cases in their
respective areas of focus", and then "there are plenty of implementable parts in parallel, eg. the blob
store; the scheduler / autoscaler and those areas of backing infra; experimental drivers for gpu stuff
(even gvisor is moving off of nvproxy for instance!) your team lead neons should cover bigger
independent swaths like this so they themselves can coordinate amongst themselves and carve things out
naturally and spawn neon subagents themselves etc".

The cut below is the orchestrator's, not the owner's, except the last row: `data` is the owner's (2026-11-28:
"sure, i think at this point enough foundation exists for the `data` lead to dj freestyle all of this
stuff"). The first eight rows are also in
the repo's root `AGENTS.md`, which is what the leads read; the data lead adds its own row there.

| swath | crates | machine |
|---|---|---|
| kernel | `rvisor-kernel-table`, `-frames`, `-task`, `-mm`, `-fs`, `-sys`; `rvisor-warden`, `rvisor-warden-control`, `-guestfs`, `-snapshot`; spike 1 | the x86-64 dev host |
| platform-arm64 | arm64 side of `rvisor-kernel-arch` and `rvisor-kernel-platform` | the arm64 dev machine |
| platform-x86 | x86-64 side of the same two crates | the x86-64 dev host |
| storage | `rvisor-blob`, `rvisor-ring`, `rvisor-worker-pager`, `rvisor-infra-registry`, `rvisor-image`, `rvisor-warden-volume`, `rvisor-infra-volume` | the x86-64 dev host |
| control | `rvisor-protocol`, `rvisor-infra-log`, `-api`, `-membership`, `-scheduler`, `-autoscaler`, `-svid`, `-ami`, `rvisor-worker`; the local stack | the x86-64 dev host |
| network | `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge` | the x86-64 dev host |
| gpu | `rvisor-warden-gpu`, `rvisor-warden-gpuio`; research first | the x86-64 dev host |
| devex | Python SDK, the end-to-end suite, `rvisor-conformance`, `rvisor-bench`, the `rvisor` CLI, `rvisor-sdk`, `rvisor-guest`, `xtask`, CI, the dev container | the x86-64 dev host |
| data | the data primitives (Ring, Queue, Dict, Counter, Lock, RLock, Future) and the services behind them; crates named by the lead within the tier scheme (`primitives.md`) | the x86-64 dev host |

- A lead owns its swath end to end and takes it through the milestones, its part of G1 and of the local
  stack first. Mechanisms are the lead's, settled by benchmark and simplicity. The design documents are
  starting points.
- A lead starts further neon agents for the pieces of its swath, each in its own worktree and branch,
  and has an agent other than the author review each piece.
- Leads work with each other through GitHub: issues titled `[to:<swath>] ...`, and `docs/swaths/<swath>.md`
  in the repo, which each lead keeps current (status, decisions, measurements, what others can rely on).
  The swath that needs something first builds the smallest stand-in and opens an issue.
- The orchestrator merges `[contract]` pull requests, answers `[to:orchestrator]` issues, settles
  questions that cross swaths, and restarts a lead whose session has ended. Only a material constraint
  (hardware, a kernel, credentials, a decision that changes the product) goes to the owner.
- x86-64 has a lead from the start because most of the compute is an x86-64 machine. The owner had
  decided arm64 first and was never asked about bringing x86-64 forward; arm64 is still where the gate
  has to pass.
- The lead briefs are rendered from a template; the data lead's brief is written by hand, since the
  template's opening describes the first evening.

## Crate map (owner approved the tier naming, 2026-11-28)

Every crate takes the `rvisor-` prefix. The next token is the tier, so a name says where the code runs
and which of the owner's four groups it belongs to. Names are spelled out except for standard kernel
abbreviations (`fs`, `mm`, `net`, `abi`).

Four names were added after that and approved by the owner on 2026-11-28 ("Approve names"):
`rvisor-kernel-core`, `rvisor-kernel-sys`, `rvisor-infra-membership`, and the device broker's crate,
which the owner then renamed from `rvisor-warden-broker` to `rvisor-warden-gpuio` ("too non-specific").

### Kernel: runtime implementation, inside the warden process

Emulates Linux. Carries no product policy. Listed in dependency order: a crate may depend only on crates
above it. The roles as first written could not be linked in any order (three cycles; A:F3, O:D12.1,
B:F18.1); this order has none.

| crate | role | depends on | unsafe |
|---|---|---|---|
| `rvisor-kernel-abi` | Linux ABI structs and errno, per architecture where they differ | | no |
| `rvisor-kernel-arch` | everything architecture-specific: registers including the thread pointer, FP state, syscall numbers, signal frames, ELF constants. arm64 first | abi | no |
| `rvisor-kernel-core` | the `Host` and `Platform` traits and the plain types they mention (`ExtentRun`, `GuestRange`, `Prot`, `Exit`, `Regs`), a marker type per object kind, the lock-level order | abi, arch | no |
| `rvisor-kernel-table` | tables, handles, guards, containers, quiescence | core | yes |
| `rvisor-kernel-frames` | extents and their counts by range, copy at the extent level, the non-faulting load and compare-and-swap on guest memory | table | yes |
| `rvisor-kernel-task` | tasks, signal queues, time, credentials, the wait table and the wait interface | table | no |
| `rvisor-kernel-mm` | address spaces, mappings, CoW, guest copy by virtual address, file content as an object an inode refers to, futex | frames, task | no |
| `rvisor-kernel-fs` | VFS, attribute-file framework, extent filesystem, tmp, proc, sys, dev, pty | mm, task | no |
| `rvisor-kernel-net` | network stack and sockets; fills in the per-kind file operations and registers its own proc files | fs, mm, task | no |
| `rvisor-kernel-sys` | the `sys/` tree, the run loop, clone, exec and exit, the ELF loader, signal delivery to the guest | all of the above | no |
| `rvisor-kernel-platform` | backends only (ptrace, KVM, seccomp-trap) and the Linux implementation of `Host`; linked by `rvisor-warden` | core, arch | yes |

- Rule H1: the crates from abi to sys reach the host only through `Host`. There is no `no_std` mandate
  for the first wave (owner: "Drop it"). How a kernel crate reaches the implementation (a type parameter
  or one global set at start) is chosen once at step 0, because every signature above depends on it.
- Three seams cross the order upward, each by a known pattern: operations per file kind are a table that
  `-net` and the warden tier fill in; a lower crate holds a typed handle to a higher kind through the
  marker types and drops its count through a deferred list the top crate drains; `-fs` implements the
  file-content interface that `-mm` defines.
- The dozen agents writing syscalls work in `-sys`, one file each (rule 4).

### Warden: runtime features, inside the warden process

Turns the kernel into the sandbox runtime. Links into the same binary as the kernel crates.

| crate | role |
|---|---|
| `rvisor-warden` | the per-sandbox binary |
| `rvisor-warden-snapshot` | manifest, snapshot, passes, restore, clone, schema registry and upgrade steps |
| `rvisor-warden-volume` | client side of shared volumes: sessions, leases, publish |
| `rvisor-warden-gpu` | device proxying: ABI tables, filtering, the object tree |
| `rvisor-warden-guestfs` | the in-container interface under `/run/rvisor` |
| `rvisor-warden-control` | the warden's listening socket: spawn, exec and PTY attach, upgrade handover, lease deadline |
| `rvisor-warden-gpuio` | the device broker: a separate per-sandbox binary for GPU sandboxes that holds device descriptors, the stubs and the descriptor table they share across warden upgrades, and issues the ioctls the warden has validated. Its own crate, not part of `rvisor-warden-gpu`: it is the one binary that cannot be replaced freely, so it carries no driver ABI, and the ABI tables carry no `unsafe` |

### Worker: one per machine

Ships as one static bundle (`spot.md`): the three daemons below and the broker are personalities of one
executable, each its own process, with the current warden build embedded.

| crate | role |
|---|---|
| `rvisor-worker` | the per-machine supervisor: join, spawn, admission, two-level nested cgroups (`job-<id>/warden` vs `job-<id>/guest`), hardcoded per-job host dirs, hotpluggable OOM eviction & EQ peak-hold estimator, exposure accounting, drain, batched telemetry (`interval_peak_rss`, PSI), exit outbox, side-by-side live upgrade, signing for TLS handshakes; registers each sandbox with the switch and the pager |
| `rvisor-worker-pager` | blob cache daemon, and the relay that carries shared-volume calls to the volume service |
| `rvisor-worker-switch` | each warden's virtual NIC plugs into it; forwards between sandboxes on the machine, tunnels the rest, enforces egress rules, resolves names. Never has a public address |

### Infra: per region or global

| crate | role |
|---|---|
| `rvisor-infra-api` | public API, tenants, keys, quota limits per tier (usage is counted in the shards, where exits are seen), aliases, certificate keys |
| `rvisor-infra-log` | replicated log library; the request log; placement lookup by job id; egress block assignment for the addresses a shard owns |
| `rvisor-infra-membership` | worker membership and leases, the directory from replicated group to replica set, the group that owns tenant-reserved egress addresses |
| `rvisor-infra-scheduler` | scheduler host, built-in filter stages & post-guardrails, two-ledger bursting & NUMA `sensitive` pools, Netfilter-style hotpluggable Wasm hook chains (`ArcSwap`), twofold demand feed, deterministic DES backtester & shadow mode |
| `rvisor-infra-autoscaler` | per-region singleton (active-passive lease) autoscaler host, Netfilter-style hotpluggable hooks, hyperscaler adapters (startup cloud reconciliation, quotas-first EC2 `CreateFleet` instant mode with no ASGs, worker-pushed spot notices) & bare-metal 1:1 SSH daemon adapter, rollout controller, DES backtester |
| `rvisor-infra-svid` | per-connection mTLS 1.3 X.509-SVID issuance/verification for all internal links and cross-region traffic, per-hyperscaler `NodeAttestor`, two-loop zero-downtime key rotation |
| `rvisor-infra-ami` | minimal worker AMI build/hillclimbing ops & offline profiler populating the frozen Machine Registry (CPU/RAM/disk/GPU/caps/baseline `cpu_perf` scores per instance/machine type) |
| `rvisor-infra-edge` | regional fleet in front of everything: owns public addresses and routes client and return packets to the right worker with no per-flow state. Terminates no TLS; for shared IPv4 addresses on port 443 it runs a TCP proxy tier that reads the server name (`contracts.md` section 10) |
| `rvisor-infra-volume` | shared volume metadata service |
| `rvisor-infra-registry` | live manifests and blob garbage collection |

### Shared: linked into several tiers

| crate | role | unsafe |
|---|---|---|
| `rvisor-protocol` | wire types, record layouts, protocol versions | no |
| `rvisor-blob` | blob ids, hashing, the split rule, index envelope, store backends | no |
| `rvisor-ring` | shared-memory rings (pager, NIC, control, volume relay) | yes |

### Clients and tools: outside the fleet

| crate | role |
|---|---|
| `rvisor` | the CLI (the existing `crates/rvisor`) |
| `rvisor-sdk` | client library |
| `rvisor-guest` | optional helper for processes inside a sandbox |
| `rvisor-image` | OCI ingest and template builder |
| `rvisor-conformance`, `rvisor-bench` | conformance and benchmark harnesses, including the join and drain scoreboards |
| `xtask` | repo commands |

## Hot-path wire format

Fixed-layout binary structs for log records, spawn batches and rings. The public API is separate and can
be ordinary HTTP.

## Capacity

- A package is sized to one neon session with one acceptance demo. A swath is as many packages as its
  lead cuts.
- Owner's decision: everything runs at once with nothing throttled ("just do all 8 at once and let the
  mac scheduler sort things out", said of the first wave of packages). The first eight leads started together
  and each starts as many agents as it wants; the ninth joins unthrottled as well.
- Two machines. The arm64 dev machine (macOS + Linux container; M3 Pro, 11 cores, 18 GiB) runs the
  arm64 platform lead, whose Linux tests need the arm64 dev container. The x86-64 dev host (WSL2, nested
  AMD-V /dev/kvm; 16 cores and 32 threads, 80 GB given to Linux) runs the other seven leads.
- The arm64 dev machine's Docker VM has 7.7 GiB and 1 GiB of swap. Giving it more is not a throttle and is worth
  doing. The container needs no special flags for G1: ptrace works under
  Docker's defaults (tested, A:F20.2). Its default profile blocks `userfaultfd` and `unshare`, and its
  kernel has no userfaultfd at all, so M3's dirty-page work cannot be measured there.
- Linux-only code is checked from macOS by cross-checking and tested inside the dev container.
- Spike 1's scaling numbers and the dirty-page mechanism are measured on Linux with enough cores and a
  recent kernel, not on the arm64 dev machine (O:D12.4). The x86-64 dev host covers x86-64 up to 32 threads, so the spike's
  64-thread point waits for a larger machine or is read at 32. An arm64 Linux machine with a kernel of
  at least 6.10 is still needed.
