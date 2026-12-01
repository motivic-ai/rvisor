> Sanitized copy of the owner's design note as of 2026-11-30 (host, account, and fleet-operation details removed).

# rvisor planning checkpoint

Last updated 2026-11-28. Building has started: the workspace skeleton is pull request 1 on
`motivic-ai/rvisor` and eight swath leads are working from it; a ninth, `data`, starts on 2026-11-29.

## Status

- Product vision stated by the owner (control plane + runtime).
- gVisor is reference material ("what has been done"), free to gut.
- Ownership audit of gVisor done: 341 findings across four subsystems.
- Verdict table below is a proposal, nothing is decided.
- Design docs: `object-model.md` (draft 3), `contracts.md` (draft 4), `fanout.md` (draft 2; crate map and rules for
  neon fan-out), `milestones.md`, `egress-survey.md`, `spot.md` (spot capacity, job tiers, bundle and
  join, drain; draft 1, unreviewed), `primitives.md` (the owner's compute and data primitives: functions,
  workflows, cron, a batch tier; Ring, Queue, Dict, Counter, Lock, Future; decisions and open
  questions; 2026-11-28).
- All milestones are drilled down in `milestones.md`: G1, then M2 to M11 (ubuntu-slim, snapshot and
  clone, pager, control plane, network, fast platforms, upgrades, shared volumes, GPUs, live migration).
- Building started on 2026-11-28 evening (owner: "Start step 0", then the goal quoted under Decided:
  take the plan as far as possible with Claude orchestrating and neon implementing and critiquing).
- Before that, the planning batch: triage of the 66 findings from the four reviews of that day (in
  `triage/`), an in-place redraft of every design doc from the triage (contracts draft 4, fanout
  draft 2, object model draft 3, all of `milestones.md`; not reviewed again, and longer than before
  because every milestone and section now carries a hazards list), the spot and job-tier sketch
  (`spot.md`), and the readiness list in the next section.
- First half hour of the build (21:11 to 21:37 on 2026-11-28): the leads opened 34 issues and pull
  requests between them, merged the skeleton fixes, the job naming and the first swath work. The
  repo's `docs/swaths/` says where each swath stands.
- By 23:31 on 2026-11-28: 59 pull requests merged, 233 commits on main, main
  green. 19 of the 67 gate acceptance tests were still ignored then (the kernel's syscall layer 15, the
  warden binary 2, conformance 2). The storage swath's seven crates were all on main and its lead on a
  second pass. The owner's compute and data primitives are in `primitives.md`.
- Between 02:56 and 04:38 on 2026-11-29 (state at 04:30): 111 pull requests merged,
  413 commits on main. Four gate acceptance tests were still ignored (the warden binary 2,
  conformance 2); the kernel's syscall layer was on main. Three swaths had finished everything their
  crates and the x86-64 host allow: gpu (parked on hardware, issue 134), network and storage (both
  resumed to build their seams into the warden), and platform-x86 (resumed for the gate on its faster
  platforms). Measured in it: the proxy tier (issue 101), delta snapshots and fork-tree collection
  (issue 100), the staging tier (issue 62), the SDK edge's protocol (issue 98); `contracts.md`
  sections 3 and 10 and `primitives.md` carry the results.
- Gate G1 passed on arm64 on 2026-11-29 (`milestones.md`, G1): its four acceptance tests run
  un-ignored and pass on arm64 Linux in CI, with the scheduler, API, worker and warden as real
  processes. The x86-64 gate through the warden is not there yet. Issue 210 announced it and opened
  the compute primitives to the control and devex swaths.
- From 07:56 on 2026-11-29 (state at 10:15): 141 pull requests merged, 491
  commits on main. `RVRP` is in the shared tier as `rvisor-rpc`; the snapshot parts byte is on the
  wire; `JobKind::ImageBuild` is accepted and nothing executes one. Network, storage and platform-x86
  finished another pass each and were resumed for the next (10:12 and 10:31). What
  they built into the kernel's crates: a live guest snapshotted and restored in the warden (pull
  request 187, merged by the kernel lead at 10:29), and socket system calls with a live guest doing
  TCP (183, in review with two blocking findings). By about 10:30 the kernel lead had opened the
  gate on x86-64 (217) and M2's extent filesystem (215).
  First numbers against `runsc` (release-20261123.2) on the x86-64 dev host (WSL2, nested AMD-V
  /dev/kvm), each from its own
  committed harness, the leads' reports, and none of them through the full warden yet: a system call
  1.51 us on the seccomp-trap platform against 2.11 us on `runsc` systrap (native 0.08 us), and 7.97
  us on KVM against 0.69 us for `runsc` on KVM, both nested; a 64-byte TCP round trip on loopback
  inside the sandbox 23 us against 151 us (native 11 us); cold start with a 4 MiB init 24.7 ms on KVM
  against 35.4 ms (native 1.6 ms).
- Owner decisions still outstanding are collected under "Open decisions" at the end of this file.

## How the build is organized

G1 is the spinloop end to end (`contracts.md`, gate; `milestones.md` G1). The owner said go ("Start
step 0") and then asked for lead agents over big independent swaths instead of one agent per package
(quotes under Decided; the cut is in `fanout.md`, "Swaths and leads").

- Step 0 is one neon agent building the skeleton and the shared contracts, on branch `step-0`, pull
  request 1. The leads were cut from that branch before it merged so nobody waited on it.
- Eight leads, one per swath: kernel, platform-arm64, platform-x86, storage, control, network, gpu,
  devex. A ninth, `data`, was added by the owner late on 2026-11-28 for the data primitives
  (`primitives.md`) and starts on 2026-11-29. Each designs, implements, measures and reviews its swath, starts its own neon agents, and
  takes its part of G1 and of the local stack first, then the later milestones.
- Claude orchestrates: merges changes to the shared contracts, answers issues addressed to the
  orchestrator, settles what crosses swaths. Only material
  constraints go to the owner.
- Work was carried out by per-swath lead agents coordinated by an orchestrator; on 2026-11-29 the
  lead agents were replaced and each swath carried on from its roadmap. Before that, every lead
  pushed its work in progress and wrote `docs/roadmap/<swath>.md` in the repo, compact and with a
  verifying command per step (issue 238); all nine roadmaps were merged by 11:28 on 2026-11-29.
  Every agent posts under the owner's GitHub account, so the owner asked at about 12:14 that leads
  "always" identify themselves: the first line of every issue, comment, review and pull request
  description says who wrote it (`AGENTS.md` through PR 304). The count and the swath cut were
  carried over, not decided by the owner.
- x86-64 has a lead from the start, which the owner was not asked about (arm64 first was the decision;
  the gate still has to pass on arm64). Reason: the larger dev host is x86-64.

Step 0's contents:

- The workspace with every crate of `fanout.md` stubbed, building, and in the dependency order given
  there.
- `rvisor-kernel-core`: the `Host` and `Platform` traits with the wider `Exit`, the plain types, kind
  markers, lock levels, and the one choice of how kernel crates reach `Host`.
- `rvisor-kernel-arch` skeleton for arm64: registers including the thread pointer, FP state, syscall
  numbers.
- The wait interface with its two kinds of wait and the restart record, stubbed in `rvisor-kernel-task`.
- The address-space layout (rule H2), including the signal-return trampoline page.
- Build-time generation of module lists and dispatch tables.
- `rvisor-protocol`: the create record with mode, resume target and tier; placement and exit records;
  the worker calls (`join`, `spawn`, `cancel`, ready, `terminate`, `drain`).
- `xtask` with the commands rule 8 names; the Linux dev container; the test rules in the root
  `AGENTS.md`.
- CI on arm64 and x86-64 Linux runners.
- For each G1 package: a brief in its crate's `AGENTS.md` and an acceptance test that fails. Leads may
  reshape both.

The G1 packages (ids as in `milestones.md` G1) are now cut by the leads, not handed out one by one. The
critical path is unchanged: step 0, R1, R2, R5, R6, R7c, R8, I1, all but the first inside the kernel
swath.

Machines:

- The arm64 dev machine (macOS + Linux container): the step 0 agent and the platform-arm64 lead,
  tested in the arm64 Linux container. The Docker VM has 7.7 GiB.
- The x86-64 dev host (WSL2, nested AMD-V /dev/kvm; 32 threads, 80 GB, Linux 6.18 since 22:13 on
  2026-11-28): the other seven leads. Checked 2026-11-28: GitHub access with admin on the repo, Rust,
  Docker, KVM, passwordless sudo.
- Not here, and needed: an arm64 Linux machine with KVM and a kernel of at least 6.10 (M3's dirty-page
  work, KVM on arm64); native Linux with the NVIDIA driver (proxying the real GPU device nodes); more
  than 32 threads (spike 1's top scaling point).

Known and accepted going in:

- The redrafted documents have not been reviewed again. The step 0 pull request is where the shared
  interfaces get their next review, as code.
- `spot.md` is unreviewed. Of it, G1 takes only the single static worker bundle, the one-round-trip
  join and the join scoreboard.

## Evidence

- Reference checkout: gVisor, commit `bed29d1f9a74a74d98c112c3f0308177a522621c`.
- Raw audit reports: `gvisor-ownership-audit/{vfs,kernel,mm,net}.md`, produced by gemini-4-neon xhigh
  with `prompt.md` / `launch.sh`. `index.py` tallies them.
- The reports are model output. Hand-checked against source: dentry refcount states and intrusive
  lists (kernfs, gofer), `vfs.Dentry.impl`, Task field domains, mount table seqcount,
  `Mappable`/`MappingSpace` calls, waiter entries, unix peer queues, `tg.signalHandlers` atomic swap,
  32:32 speculative `TryIncRef`, FD table atomic levels, Landlock presence. Everything else is unverified.

- `contracts.md` is at draft 4. Neon's first adversarial review (`contracts-review-neon-1.md`) found ten
  holes; all ten had substance and are folded in, except that guest memory access stays out of the
  platform trait. Its second review (`contracts-review-neon-2.md`) found six more, all folded in.
  Sections 10 (dataplane) and 11 (guest interface) were then reviewed twice with M10 and M11 (below).
  Draft 4 has no corrections appendix: each section states what packages must agree on and ends with a
  short list of hazards, each tagged with the triage finding that carries the argument.
- Four more neon reviews on 2026-11-28 (`object-model-review-neon-2.md`, `milestones-review-neon-3-g1-m5.md`,
  `-4-m6-m9.md`, `-5-new-sketches.md`; 66 findings) were each triaged against sources by a subagent:
  `triage/object-model.md`, `triage/g1-m5.md`, `triage/m6-m9.md`, `triage/new-sketches.md`. Every finding
  has a verdict, what was checked and the change needed, with neon's proposed fix judged separately.
  Neon was mostly right; each review also had about a dozen wrong or overstated sub-claims, and several
  of its fixes were heavier than needed or collided with each other. Checked by me after the triage:
  gVisor's KVM platform runs its hosted binary in ring 0 (`bluepill_amd64.go:113-132`), and the mapping
  comment at `nvproxy/frontend_mmap.go:67-69`.
- GPU evidence (gVisor's NVIDIA proxy read by me; NVIDIA's checkpoint docs through a fetch subagent) is
  recorded at the top of M10 in `milestones.md`.
- Neon reviewed M10, M11 and `contracts.md` sections 10 and 11 (`milestones-review-neon-1.md`, 14 minutes,
  under read and word caps the owner has since banned): ten findings and five disputed statements, all
  acted on. Checked by me: gVisor does pin application pages for the driver and does use a
  precise-offset mmap for unified memory. Accepted on reasoning alone: SNI cannot be read from a SYN;
  kernfs keeps a per-open-file event count; the commit-order, orphaned-blob, stale-peer-key and
  acknowledgement-barrier defects. Taken on neon's word: its claims about NVIDIA driver internals.
- `object-model.md` is at draft 3. Draft 2 followed neon's first review
  (`object-model-review-neon-1.md`, eight findings, all with substance). Draft 3 follows its second
  (`object-model-review-neon-2.md`, twelve findings) as triaged in `triage/object-model.md`: wrong
  sentences corrected in place, 22 hazards written as tests an implementation must pass, and mechanisms
  marked as candidates where the choice is left to spike 1 or the building package. It was written by
  the agent that did the triage and has not been reviewed again. The triage reports cite line numbers
  of the documents as they were before the redraft; copies of two of those are in `triage/before/`.
- The arm64 dev machine (macOS + Linux container) is an M3 Pro with 18 GiB and Docker; the ptrace
  bring-up platform can run in a Linux arm64 container there. KVM and the 64 GiB benchmarks need other hardware.

Findings by hardness class (a finding can carry several):

| class | vfs | kernel | mm | net | total |
|---|---|---|---|---|---|
| findings | 135 | 62 | 77 | 67 | 341 |
| lock discipline | 72 | 60 | 46 | 57 | 235 |
| cycles / back-pointers | 41 | 34 | 23 | 30 | 128 |
| impl embedding / identity | 43 | 38 | 15 | 21 | 117 |
| teardown / zombies | 33 | 36 | 24 | 15 | 108 |
| callbacks / observers | 30 | 29 | 23 | 24 | 106 |
| non-plain refcounting | 49 | 24 | 15 | 15 | 103 |
| raw / aliasing | 22 | 27 | 32 | 19 | 100 |
| GC-reliant lockless reads | 19 | 32 | 12 | 18 | 81 |
| multi-owner / multi-list | 14 | 33 | 3 | 14 | 64 |
| pinned nodes | 8 | 11 | 4 | 3 | 26 |

Hot path: 160 per-syscall, 62 per-fault, 49 per-packet, 63 cold, 7 other.

## Root causes and proposed verdicts

Written before the object model was drafted. "Arena" here is what `object-model.md` calls a table, and
the netstack row has since been settled by the owner: our own stack inside the warden, first.

| gVisor choice | Findings it explains | Verdict | Proposed replacement |
|---|---|---|---|
| Pointer graph with the GC as safety net | cycles, identity, zombies, multi-owner | gut | Typed arenas per sandbox, generational handles, relationships stored as ids |
| Lockless readers kept safe by the GC | GC-reliant reads | rethink | Type-stable slots plus generation check; quiescence at syscall boundaries for the rest |
| One lock per object, Linux-style ordering | lock discipline | gut | Locks own arenas, not fields; task-local state is `&mut` on the task thread; start coarse, split on profile |
| `DecRef(ctx)` with blocking destructors | non-plain refcounting, teardown | rethink | Counts only for truly shared things (open files, frames, mounts); explicit `release(ctx)`; I/O deferred to syscall exit |
| Callbacks fired under the subject's lock | observers, pinned nodes | gut | Wait entries live in an arena; notify pushes wake tokens, runs no foreign code |
| Interface impl embedding both ways | impl / identity | gut | Enum dispatch over a closed set of object kinds, header in the slot |
| `pkg/state` object-graph walk | checkpoint | gut | Arenas are the checkpoint format |
| Mappable zoo (gofer, overlay, tmpfs, MemoryFile) | mm↔file sandwich, overlay copy-up | gut | One CoW extent store over content-addressed blobs; one pager |
| netstack port | per-packet findings | open | Host-backed sockets first, or own stack; depends on migration requirements |
| Guest memory, safecopy, KVM ring0, systrap | raw / aliasing | keep | Small unsafe core crate; never a `&[u8]` over guest memory |

Hardest items per subsystem are in section 2 of each report.

## Product-driven consequences

- Create, restore, fork, snapshot and migrate should be one operation over the same CoW structures.
- <200ms warm start means create is a restore from a template snapshot; cold boot stays off the path.
- 1M creations/s is an admission and placement throughput target; it forces fixed-size request
  records, batched consensus, sharding, and batch-oriented scheduler stages.

## Decided

- 2026-11-28: rvisor only. No runsc or other fallback runtime backend. runsc may still be used as a
  benchmark comparator.
- 2026-11-28, owner: "you may use standard gvisor `runsc` as benchmark". Benchmarks compare native Linux,
  runsc and rvisor on the same workloads.
- 2026-11-28, owner: "rvisor's sentry shall be called `rvisor-warden`". These docs say "warden" for our
  per-sandbox userspace kernel and keep "sentry" only for gVisor's.
- 2026-11-28, owner: every crate takes the `rvisor-` prefix ("rvisor- everywhere").
- 2026-11-28, owner's answers:
  - Live migration is fully transparent to the container; the only visible cost is a brief pause.
  - Scheduler and autoscaler modules are runtime-loaded plugins.
  - Benchmark at all sandbox sizes (256 MiB, 4 GiB, 64 GiB); the owner can provide a large box.
  - Networking: a netstack equivalent inside the warden, immediately.
  - Blob dedupe is global; existence leaks are acceptable.
  - Runtime and non-runtime parts are built in parallel. The end-to-end gate is a busybox or spinloop
    that runs and shuts down gracefully; everything after that fans out to independent subagents.

- 2026-11-28, owner, later the same day:
  - Egress identity: "Yes, port blocks".
  - Migration scope: "cross-region too but this should rarely happen (because not being in same vpc / az /
    region (in that order) really kills what 'transparent' feels like)".
  - Cross-region moves cover evacuating a region: "Evacuation too".
  - Briefs for neon and other subagents: "in the future please do not put any limiters or constraints
    unless i specifically ask for them".
  - GPU snapshot pauses the container: "standard procedure is to pause the container while copying over
    gpu stuff".
  - Moves: "not split brain and not double process packets".
  - GPU checkpoint memory: "should be allowlisted or something; either that or we should retrofit
    `cuda-checkpoint` to write into our own channels directly instead of going through one layer of
    caching".
  - GPU platform: a dedicated backend for GPU sandboxes is on the table; "we'll have to see what custom
    witchcraft we can cook to make this happen". Spike D11 in M10.
  - Evacuation: "yep there's stuff to think about there". The section 12 sketch is a first pass only.
  - Fan-out rules: "Drop them too". No path or dependency allowlists and no one-writer rule for build
    agents.
  - Specs versus implementation: "we shouldn't be overly rigid with protocols, specs, and whatnot - impl
    should ultimately be determined by benchmark performance and simplicity of implementation (i.e.
    simpler / fewer clock cycles almost always better unless there are glaring cases that a more complex
    impl cover better)". The design docs are starting points; a simpler or faster implementation wins.
  - Rule H1: asked whether to drop the `no_std` mandate for the first wave, "Drop it". The reason first
    given for the mandate (warden in ring 0 is impossible without it) was wrong: gVisor's KVM platform
    runs its ordinary hosted binary in ring 0 (`pkg/sentry/platform/kvm/bluepill_amd64.go:113-132`).
    The other half of H1, kernel crates reach the host through one trait, stays as a default the owner
    has not been asked about separately.
  - Spot capacity is a first-class constraint, in a mixed fleet ("im not saying that im gonna use
    exclusively spot but that spot capacity will be important to utilize"). To draft in advance: dynamic
    and versioned upgrades, a bundled `rvisor-worker`, shell access to first job accepted in "<1s plus
    download time", and draining spot workers with "completeness first and speed second; losing jobs at
    all due to spot preemption would be really stupid".
  - Job tiers: "we should also preemptively carve out job tiers (spot, general) for this (i guess this
    would fold into scheduler design) so users can specify what tier of job they want and whether they're
    fine with preemption or not". Sketch for both in `spot.md`. The `general` tier is named `on-demand`:
    "i approve renaming `general` scheduling tier to `on-demand`" (2026-11-28; on main since pull
    request 93, 2026-11-29).
  - Crate names `rvisor-kernel-core`, `rvisor-kernel-sys`, `rvisor-infra-membership` and the device
    broker's crate: "Approve names". Then, on the broker's crate: "`rvisor-warden-broker` is too
    non-specific, why not `rvisor-warden-gpuio` or something like this or even just rolling it into
    `rvisor-warden-gpu`". It is `rvisor-warden-gpuio`, kept as its own crate (my call, reasons in the
    crate map in `fanout.md`).
  - "Start step 0", with: "you can generally trust that your subagents are smart enough to benchmark and
    find locally optimal implementations themselves. what you and i are responsible for are
    larger-picture architecture work". Then the session goal: "take the plan as far as possible with you
    as orchestrator and neon as impl / critic; choices should be settled by truthful / realistic
    benchmark first and should only block if there is a material constraint (aka. needs more hardware
    or something)".
  - A user-facing Python SDK shaped after Modal's, and "as part of an intermediate goal, you'll want to
    be able to stand up the entire e2e stack locally (either on [the arm64 dev machine] or on [the x86-64 dev host])". The sketch is
    quoted in `contracts.md` section 13; packages I2 and I3 in `milestones.md` G1. The sketch is
    flavour only ("you shouldn't use my limited example as exact compass"), and the entry point is
    `from rvisor import rvisor` with `rvisor.App()` ("it's kind of boring but boring is good").
  - The end-to-end suite: "the eventual e2e should test *everything* (eh, maybe incrementally, i.e.
    first e2e just tests that you can do things e2e, then future e2es can go for snapshots, gpus,
    forking, execs, perf hill climbing, whatever else, etc)". One suite, driven through the SDK against
    the local stack; each milestone's demos land in it.
  - Leads over swaths. Seeing one agent on step 0: "is this a good use of time? as orchestrator you
    could be spinning up team-lead / middle-manager neons to think about implementation details / edge
    cases in their respective areas of focus maybe". Then: "there are plenty of implementable parts in
    parallel, eg. the blob store; the scheduler / autoscaler and those areas of backing infra;
    experimental drivers for gpu stuff (even gvisor is moving off of nvproxy for instance!) your team
    lead neons should cover bigger independent swaths like this so they themselves can coordinate
    amongst themselves and carve things out naturally and spawn neon subagents themselves etc". The cut
    into eight swaths is Claude's (`fanout.md`, "Swaths and leads"). A ninth swath, `data`, is the
    owner's: "sure, i think at this point enough foundation exists for the `data` lead to dj freestyle
    all of this stuff" (the data primitives; `primitives.md` has the owner's list and decisions).
  - Jobs, not only sandboxes, on reading step 0: "backend structs are too obviated with assuming that
    the only entity is a Sandbox. for example, TerminateRequest struct internally refers to a
    sandbox_id which... doesn't quite feel right / it is much better to explicitly do
    SandboxTerminateRequest, or the alternative of a plain `job_id` with the underlying assumption that
    Sandbox is one type of job and that terminations and snapshotting and resumption so forth might
    work similarly (this is compared to, say, a serverless Function job)". Of the two shapes Claude
    proposed the second and the owner confirmed it ("Keep job_id"): job id everywhere in the control
    plane, a kind byte in the create record, "sandbox" kept for the runtime and the SDK object.
    `contracts.md` section 5. Other job kinds are not designed; a kind for image builds and a runtime
    byte (`rvisor` today; `vm` and `bare` on the owner's roadmap) are reserved in the create record
    (2026-11-29, pull request 97).
  - Compute and data primitives (functions, workflows, cron, a `batch` tier; Ring, Queue, Dict,
    Counter, Lock, Future; later a `BlobProfile` beside images and a long-lived service): the owner's
    list and ten rounds of answers are in `primitives.md`. The
    ones that reach beyond it: unnamed objects are ephemeral and a named `rvisor.App` is what gets
    deployed; the cross-region knob is `consistency='regional'` or `'global'`; a batch job starts as
    spot when its `within` runs out; the SDKs and the services speak binary and JSON is confined to
    `/v1/frontend/*` for display ("hoo eww json kinda smells when it's just between backend services
    and themselves and the SDK"), with the binary protocol settled by the benchmark in issue 98 as the
    project's own frames (`RVRP`; it passes the same eleven-property suite as gRPC and costs less); first-party data services run as `bare` jobs, not in sandboxes.
  - Shepherding, benchmarks and the yardstick, asked how the pace was and told the gate's chain lagged:
    "no worry, just shepherd 'em along. the important parts are continuing to benchmark in a verifiable
    way to inform local decisions and continuing to use gvisor as a standard candle (at least when the
    swarm gets to the point of e2e tests)". Claude then started an agent to re-run every cited
    benchmark; the owner: "oh well you don't have to rerun the benchmarks per se". So: the orchestrator
    does not steer a lead's carve-up; a benchmark that decides something is committed with its command,
    machine and raw output so it could be re-run, and nobody runs a re-verification pass; and the
    end-to-end scoreboards report native Linux, `runsc` and rvisor side by side (root `AGENTS.md`,
    "Benchmarks"; the comparator harness is the devex swath's).
  - Control-plane, infra, upgrades, bursting & backtester architecture (owner, 2026-11-29/30; folded
    in-place into `contracts.md`, `fanout.md`, `spot.md`, and `milestones.md`):
    - **New crates (under `control` swath):** `rvisor-infra-svid` (per-connection mTLS 1.3 X.509-SVIDs
      for all internal & cross-region links, per-hyperscaler `NodeAttestor`, two-loop zero-downtime key
      rotation) and `rvisor-infra-ami` (minimal worker AMI hillclimbing + offline profiler populating the
      frozen Machine Registry — no boot-time worker benchmarking; `Hello` verifies fast sysfs/CPUID/PCI
      facts against the registry).
    - **Autoscaler & hyperscalers:** per-region singleton (active-passive lease); generic per-hyperscaler
      adapters (startup cloud-side reconciliation, spawnable catalogs/quotas, EC2 `CreateFleet` instant
      mode with NO ASGs, worker-local metadata spot-notice adapters pushed over worker→control channel)
      plus a 1:1 SSH bare-metal daemon adapter; launch choice driven by **quotas first, then demand
      type**; twofold scheduler demand feed (passive live demand + pending unplaceable demand); live AWS
      smoke tests using tiny instances (`t4g.nano`/`t3.nano`).
    - **Multi-region cells, blackout & blob replication groups:** autonomous per-region cells (`JobId`
      embeds `region_id` bits) + thin global store/outbox (metrics, logs, billing, blackout status);
      confirmed region blackout marks jobs `region_blackout`/`missing` and reschedules eligible
      `spot`/`batch` jobs from replication-group peers with epoch fencing; cross-region blobstore uses
      **replication groups** (background async replication inside a group e.g. `us-west`↔`us-east`,
      eager-fetch-only outside e.g. `eu-west`).
    - **Direct interactive attach:** short-lived signed attach tickets let `rvisor shell` clients connect
      directly to the worker/warden (or edge), bypassing the control plane on the byte stream.
    - **Job scheduling constraints & defaults:** `tier` (`on-demand`/`spot`/`batch`), `runtime`
      (`rvisor`/`rustvm`/`bare`), `cpu_caps`, `arch`, `os`, `cpu_perf` (Machine Registry baseline score),
      `gpu` kind + qty, logical `region` (`us-west`, `latam`, `eu-west`, `jp-east`), `vcpus` requested/
      limit (min & default `0.125`), `ram` requested/limit (min & default `256 MiB`), `disk` (min &
      default `10 GiB`), and `sensitive` (non-bursting, isolated NUMA/chiplet-sliced worker pool with
      predefined `cpu:ram` ratios).
    - **Explicit state machines, nested cgroups & two-ledger bursting:** explicit Worker (`Provisioning →
      Attesting → Joining → Active ↔ Upgrading → {Cordoned, Draining(reason, deadline)} → Drained →
      Terminating → Terminated | Lost`), Job, Attach, and Region state machines; two-level nested per-job
      cgroups (`job-<id>/warden` vs `job-<id>/guest`) with separate warden memory reservation tuning;
      `guaranteed_free` vs `effective_free` ledgers; EQ peak-hold decaying memory estimator as a
      hotpluggable `usage_estimator` hook; hotpluggable OOM eviction policy (e.g., tier-weighted
      `excess_over_requested` with non-overridable guardrail protecting non-bursting `on-demand`).
    - **Binary versioning & live worker/warden upgrades:** exact monotonic integer `vN` on all binaries;
      hardcoded per-job host directory paths (warden listening socket, staging/mounts); **side-by-side
      spawn + `AF_UNIX` (`SCM_RIGHTS`)** worker upgrade with warden reattach (benchmarked hermetically
      against `systemd FDSTORE` and `execve` + `memfd`); instant CD pickup of new `rvisor-warden` `vN`
      for newly spawned jobs.
    - **Netfilter-style hotpluggable hook chains & DES backtester:** narrowing `match_predicate -> action
      | Continue` Wasm hook chains across scheduler, OOM, estimator, and autoscaler backed by immutable
      `ArcSwap<HookChain>` whole-chain CAS swaps, non-deletable built-in fallbacks + post-guardrails, and
      core raw observation ring buffers (benchmarked for hook-count scaling & per-check overhead);
      deterministic discrete-event simulator (DES) + live shadow mode running the exact same sans-I/O
      cores and hook chains at job + worker batched-heartbeat granularity (with `interval_peak_rss` and
      PSI counters).

Consequences (my reading, not owner-approved):

- Transparent migration means TCP state lives in the warden, each sandbox has a virtual IP on an overlay,
  ingress and egress go through the regional edge, and no per-sandbox state lives in the host
  kernel (no host netns, veth or mounts). CPU features are masked to a baseline per scheduling class.
- Large sandboxes mean lock domains must scale with vCPU count; spike 1 runs across thread counts.

## Roadmap draft (superseded, kept as history)

Superseded by `milestones.md` and `fanout.md`. The milestone numbers here are an older scheme and do
not match `milestones.md`; "worker agent", "gateway", "host cache daemon" and "arena" are the old words
for worker, edge, pager and table.

Tracks: A warden (long pole), B storage, C control plane, D conformance and benchmarks.

Contracts to fix first so B and C can run in parallel with A:

1. Object model: arenas, handles, lock domains (everything in A depends on it).
2. Snapshot format: arenas + extent maps + frame references (A/B).
3. Pager protocol: warden to host cache daemon, fault returns fd + offset (A/B).
4. Worker API: create-from-snapshot, snapshot, exec, kill, batched telemetry (A/C). A null worker
   implements it for control-plane load tests.
5. `JobCreateRequest`: fixed-size record with idempotency key (C).

Milestones:

- M0 object-model spike: dentry tree, FD table, task table in the arena model, microbenchmarked.
- M1 static ELF hello on a ptrace platform.
- M2 busybox shell: fork/exec/wait, signals, pipes, tty, in-memory rootfs.
- M3 ubuntu-slim: extent FS over an ingested OCI image, dynamic linking, threads, epoll, sockets; python3 runs.
- M4 snapshot = fork = restore on one host; create by restoring a template; first local start-time number.
- M5 host cache daemon, lazy fault-fetch from object storage, cross-host restore.
- M6 control plane end to end; null-worker creation-rate benchmark; real end-to-end start-time benchmark.
- M7 fast platforms (KVM, and a non-KVM trap platform); performance against native.
- M8 GPU proxying, MIG, GPU snapshot; display and audio devices.
- M9 live migration, volume backends, bring-your-own buckets.

Second opinion: `roadmap-neon.md` is gemini-4-neon's decomposition from the vision alone (it did not
see this draft). Adopted from it:

- Sixth contract: `Platform` trait (address spaces, map, write-protect, run vcpu until trap, dirty pages),
  so the ptrace bring-up platform is swappable for KVM and a seccomp-trap platform.
- Track E, edge: data-path gateway, template builder (image to warm snapshot), CLI and SDK.
- Risk spikes, each ending in numbers:
  1. Object model: arena tables vs `Arc<Mutex>` baseline on path walk, FD lookup, fork of a task tree. (Mac)
  2. ABI tail: about 80 syscalls on ptrace, run ubuntu-slim tools, count what is missing. (Linux VM)
  3. Trap cost: syscall loop on KVM vs seccomp-trap vs native. (Linux, KVM for half)
  4. Request log: sharded group-commit log pushing fixed-size records to null workers, with leader kills. (Mac, indicative)
  5. Non-stopping fork: write-protect and CoW a multi-GB mutating process, measure parent pause. (Linux)
  6. GPU: proxy the NVIDIA device ioctls for a small workload, time a CUDA checkpoint and restore. (NVIDIA box)
- Production backlog: outer jail around each warden (seccomp, Landlock), default-deny egress including
  the cloud metadata address, cgroup and copy-up disk quotas, blob garbage collection over snapshot
  DAGs, per-sandbox auth, PTY and port multiplexing, idle hibernate, metering, warden crash dumps and
  canary rollouts.
- Deferrals: zero-pause GPU fork (stop-the-world GPU checkpoint first); display and audio as kernel
  devices (userspace display and audio servers inside the sandbox cover it).

Not adopted: starting on KVM with about 120 syscalls as the first milestone (too fat for a first slice,
and needs a KVM box on day one); scheduler plugins as shared libraries (Rust has no stable ABI; still
the owner's call). Numbers quoted in neon's text are its own and unverified.

New design questions this raised:

- Snapshot compatibility across warden versions. If arenas are the checkpoint format, a warden upgrade
  can orphan stored snapshots. Options: version the layouts with an upgrade path, or pin each snapshot
  to the content-addressed warden build that wrote it.
- With a GPU attached, "keeps running after snapshot" means a short pause, not zero pause.

Conformance oracle: gVisor's `test/syscalls/linux` (305 sources, Apache-2.0) run against native Linux and rvisor.

The four assumptions this draft originally carried are superseded by the owner's answers under Decided.
The milestone list above predates them; the structure below replaces its ordering.

### Revised structure (proposal)

- G0: the six contracts drafted well enough to mock.
- G1, the only serial gate: a static spinloop or busybox boots under the worker agent, receives a
  termination signal, exits cleanly, and its status flows back through the control plane.
  Runtime side: ptrace platform, ELF loader, minimal memory manager, a couple of dozen syscalls,
  signal delivery, exit. Non-runtime side: API, request log, scheduler, worker agent, null telemetry.
- After G1, independent packages, each with its own demo:
  - Runtime: process model; memory manager with CoW; VFS and extent filesystem; network stack;
    snapshot/fork/restore; KVM and seccomp-trap platforms; proc/sys/dev; conformance harness; GPU proxy.
  - Node and storage: blob store and chunking; OCI ingest and template builder; host cache daemon and
    pager; overlay dataplane (worker switch plus gateways).
  - Control: request log; scheduler pipeline and plugin host; autoscaler; worker agent; telemetry; API,
    gateway and SDK.

## Open decisions (owner)

1. Hash: working default is SHA-256 using the owner's `rotary-sha256` crate (crates.io, v0.1.0, repo
   motivic-ai/rotary-sha256), with an algorithm tag in the blob id. A blob's id is a hash over the
   digests of its verification leaves, so a ranged read can be checked on its own; the leaf size becomes
   part of the format and is still to be measured (`contracts.md` section 3). Not explicitly confirmed
   by the owner as final. Measured on the arm64 dev machine (M3 Pro, one thread, `neon-sha2-x4` kernel, 256 MiB per
   run, best of 5): 2.21 GiB/s at 4 KiB shards, 2.36 at 64 KiB, 2.37 at 2 MiB, 2.43 at 8 MiB, against
   1.62 GiB/s for the `sha2` crate hashing the same shards one at a time. Digests matched. No x86 numbers
   and no BLAKE3 comparison were run. Blob cap and fetch unit are still open, by benchmark.
2. (resolved 2026-11-28) Plugin runtime: WebAssembly modules with a batch interface; owner: "seems ok".
3. Volumes: the owner decided on 2026-11-28 that concurrently running sandboxes must be able to share one
   writable volume, with close-to-open consistency (decided the same day). Contract sketches are in
   `contracts.md`. Proposal: a native shared volume using the same extents and blobs as every other volume, with the
   tree root held by a per-volume metadata service that grants write leases keyed by job id; an
   in-warden NFS client comes later as a compatibility backend. The metadata service and the request
   log should share one replicated-log library. New packages: replicated-log library, volume metadata
   service, lease protocol in the warden filesystem.
4. (resolved 2026-11-28) Migration scope. Owner: "cross-region too but this should rarely happen (because
   not being in same vpc / az / region (in that order) really kills what 'transparent' feels like)". So
   moves are transparent across regions, old flows hairpin through the origin region's edge, and targets
   are ranked same VPC, then AZ, then region. Mechanism sketch in `milestones.md` M11 decision 1.
5. (resolved 2026-11-28) Snapshot compatibility: the owner requires every component, including the
   runtime binary, to be upgradable under live sandboxes, with no binary left stale because a sandbox has
   not exited. Pinning a warden build per snapshot is therefore out; tables get versioned schemas with
   chained upgrade steps. See `contracts.md` section 9.

### Ledger as of the end of the milestone drill-down (2026-11-28)

Put to the owner and unanswered; the default named is what the docs assume:

- What `fsync` on a shared volume waits for, which is also which tier makes a manifest commit durable.
  Default: remote durable storage, with local-only as a per-volume option.

Neon's second, uncapped review (`milestones-review-neon-2.md`, 18 minutes, about 9,200 words): 20
findings, and it judged that none of the ten fixes from the first review held cleanly. All were folded
into `contracts.md` and `milestones.md`; the later triage (`triage/new-sketches.md`) found that five of
those fixes had to be replaced in turn. Checked by me in
gVisor: the multi-process flag for unified memory, parking of faulting threads during a CUDA checkpoint,
edge-triggered driver poll, no CPU-identification trapping on arm64, and
that only `cudaMallocManaged` is flaky on its KVM platform. I had also listed "one-shot mapping contexts"
as checked; that was an over-reading. The gVisor comment says only that restored descriptors have no
mapping context because the map ioctl is not run again. Checked through a fetch subagent: NVIDIA's
checkpoint does not support MIG (issue 42), and custom storage maps into the caller's own context.
Taken on neon's word: kernel version numbers for arm64 dirty tracking and AMD CPUID faulting, AWS
instance families with nested virtualisation, GPU memory scrubbing behaviour, rustls internals.

Raised by the triage of 2026-11-28, open for the owner. Each names the default the docs now assume:

- The other half of rule H1 (kernel crates reach the host through one trait). Default: kept.
- The gate. G1 is the spinloop (G1a); busybox becomes M2's first acceptance, built on the real file
  tables, so nothing is thrown away (A:F21). This stays inside the owner's "a busybox or spinloop".
- Blocked syscalls across a snapshot or move. Default: a small restart record per task so the guest
  sees only a pause, which is what the transparency requirement asks. gVisor's simpler behaviour
  returns short counts with no signal (O:D5, A:F2).
- Image format. Default changed to image-local ids materialised on lookup, so a stored image does not
  depend on table layout; in memory each mounted filesystem has its own table set, so several images
  mount side by side (A:F7, O:D10).
- How fast a fork's child must start; as designed it waits for the parent's dirty memory to be hashed
  (A:F9.2).
- Lazy range verification stays a benchmark arm; a late mismatch kills every sandbox that mapped the
  range (A:F11).
- GPU snapshot. "Pause the container while copying over gpu stuff" cannot be total for the CUDA
  processes themselves: NVIDIA's procedure locks and checkpoints them while they run. Default: every
  other process is paused for the copy, CUDA threads stay runnable but blocked by the driver's lock,
  then a full stop (S:D6.1).
- GPU checkpoint memory has to be able to spill to disk; some GPU hosts have less RAM than GPU memory
  (S:D6.3).
- Evacuation. A sandbox whose GPU state cannot be checkpointed can only be ended at a deadline. On AWS
  no flow on a public address survives an evacuation, and flows through shared-address ingress never
  do (S:D2.5, S:D3).
- Sandbox-to-sandbox traffic is IPv6 and names only; programs that speak only IPv4 to their peers do
  not work between sandboxes. Per-network IPv4 is the alternative (B:F3.3).
- Close-to-open in practice: SQLite in write-ahead-log mode cannot be shared between sandboxes; a file
  created under a directory lease is visible at close; durability is at `fsync` (B:F14, B:F15).
- Shared-address ingress on port 443 also needs a flow-sticky balancer in front of the proxy tier
  (B:F4.1). Wanted (owner, 2026-11-29); issue 101.
- The syscall-rewriting platform (K4) puts guest and warden in one trust domain (B:F7). Never put to
  the owner; kept as an experiment.
- Hardware: an arm64 Linux machine with KVM and a kernel of at least 6.10 for dirty-page measurements,
  and more than 32 threads for spike 1's scaling criteria (O:D12.4).
- x86-64 runtime work started alongside arm64 (a platform-x86 lead on the x86-64 dev host). Claude's call,
  not asked; the owner can stop it.
- Native Linux with the NVIDIA driver, for proxying the real GPU device nodes. The x86-64 dev host
  under WSL2 exposes its RTX 5090 only as `/dev/dxg`. The gpu lead also reports CUDA's checkpoint lock returning
  "not supported" there (its claim, in the repo's `docs/research/gpu-landscape.md`; not checked), and
  that the paravirtual device binds compute to the calling process's address space, so a broker in
  another process cannot carry CUDA compute there at all (its reading of the WSL kernel source; issue
  134). The gpu swath finished what that host allows at 03:38 on 2026-11-29 (seven pull requests
  merged). Since 14:08 on 2026-11-29 the hardware exists: the owner rented a Linux host with one
  NVIDIA GPU (a KVM virtual machine with one RTX 5090 passed through; Ubuntu 22.04, kernel 6.8,
  NVIDIA open kernel module 580.95.05, `/dev/kvm` inside). The gpu
  lead's native probe ran there at 14:22, exit 0, raw output on issue 134; the lead drives the machine itself from 14:26 (an ioctl trace with a
  proxy audit, then a proxied CUDA run). Still open on it: the Custom Storage checkpoint rows, which
  need driver 615.78.08 and a 13.4 toolkit (the lead's call to install). The machine stays for days
  (owner, 14:29). A MIG-capable GPU is a later story.
- Storage (issue 139, 2026-11-29): server-side copy was since measured on a real S3 implementation
  run locally (RustFS 1.0.7), and the staging-tier verdict stands. The owner has an AWS account for
  this (2026-11-29). Owner decisions on it: a 25 dollar cap for the object-store runs ("25 dollar
  cap seems correct"), and "use the account for ec2 as well". A real-S3 column (us-east-1) covers
  WAN tails, price per request, lifecycle over a real day and 10^6 objects and up.
- Cloud machines (2026-11-29). The AWS account serves small machines and no GPU: a real NVMe disk
  (instance types ending in `d`), native arm64 Linux (Graviton; the owner at about 12:05: "you can
  rent graviton sure why not"), three machines on a network at 4 vCPUs each, nested KVM on some
  x86-64 types; spot as well as on-demand (the owner at about 12:00: "try spot out in addition to
  on-demand", and spot is about a third of the price). Bare metal with KVM and a GPU on native Linux
  are not to be had from it. The owner: "i will give you access to more hardware soon, but you'll
  have to make do for now", and for arm64 "offer an arm64 run on [the arm64 dev machine] instead".
  The owner set a standing cap of 100 dollars for EC2 at 10:53 on 2026-11-29 ("Yes, $100", to "Set a
  standing EC2 cap of $100, with every launch reported to you?"): launches inside it need no further
  asking, each one is reported, and a GPU machine kept up for days is asked for separately. Nine
  launches by 12:21 on 2026-11-29, each minutes long, none running, about 25 cents in all: the data
  NVMe bench of issue 255, the arm64 runs of issues 14 and 252, the three-machine Raft run of issue
  267 launched twice because of an orchestrator scripting mistake, and the devex scoreboard of issue
  272. A rented machine gets no key, no inbound port and no role: the request runs unattended from
  user data and the result comes back over the serial console. The arm64 dev machine's Linux is the
  Docker VM, whose kernel has no userfaultfd, so the two arm64 requests that need it (issues 14 and
  252) ran on a rented 4-vCPU Graviton machine at 12:06 (kernel 7.0: `UFFD_FEATURE_WP_ASYNC` is
  supported on arm64 there). What a native Linux boot of the x86-64 dev host was asked for (NVIDIA,
  real KVM) is open again.
- Build disk (2026-11-29). The x86-64 dev host's disk filled with the build output of many parallel
  worktrees (issues 284, 286, 293). Incremental compilation was switched off for all worktrees
  (`.cargo/config.toml` above them); the switch changed cargo's hash for workspace crates, so every
  worktree rebuilt them beside dead copies until those were removed, and build output of idle
  worktrees is evicted when free space runs low. On the arm64 dev machine the Docker VM held about
  42,000 open files under the worktrees' build output against a system-wide limit of 50,000.
- CI (2026-11-29). The owner at 12:48: "let's just clean up main branch so fewer ci jobs run, and
  fewer tests run per ci thing", then "do we not have incremental compile cache and scoped tests?
  this seems somewhat stupid" and "this is blocking, please hurry". Measured over 300 runs: 153
  superseded before finishing, 82 of 247 pull-request runs on docs-only pull requests, a job about
  410 s of which about 230 s compiling. On `main` since 13:51 (devex's PR 251 and the
  orchestrator's PR 328, `451dc65`): docs-only changes start no run; a new push cancels the pull
  request's previous run; pushes to `main` run one at a time with only the newest waiting (kept
  against the reviewer's advice; a red `main` may cover several merges);
  `.github/scripts/ci-plan.py` scopes the test step to the changed crates and their dependents
  and gates the end-to-end steps; registry dependencies are cached (gain not yet measured; devex's
  PR 330 measures it). Measured after: a leaf-crate change 121 to 132 s a job, a `rvisor-kernel-mm`
  change 257 to 348 s, everything 412 to 426 s. Checked first on rented machines: all 44 crates'
  tests pass alone from a clean build directory. The owner approved cancelling 26 stale queued
  runs at 13:13. The shared GitHub account refuses writes when fifty agents post at once (13:17);
  REST calls got through. The organisation is on GitHub's free plan (20 jobs at once); the
  question of a paid plan was put to the owner at 12:31 and not answered.
- Bare-metal KVM (2026-11-29). On the x86-64 machine KVM is nested under Hyper-V, so every KVM number
  there is unrealistic, for rvisor and for `runsc` alike. The one that matters: a system call costs
  rvisor's KVM platform 7.97 us against `runsc`'s 0.69 us, because gVisor handles it in guest ring 0
  and rvisor exits to the warden on the host. That is package K2 of M7 (`milestones.md`: the warden
  in guest ring 0, two arrangements to be chosen by measurement); the x86-64 platform lead has it
  from 10:12 on 2026-11-29, and a choice made on nested numbers stays provisional. Meanwhile the
  seccomp-trap platform is the fastest rvisor has there.
- The x86-64 machine's kernel: resolved 2026-11-28. WSL2 there ran 6.6.87 (owner: "my wsl2 version is
  linux 6.6 which is quite... old. there are various neat features that probably won't be possible
  unless my wsl2 gets upgraded to 6.18"). The owner updated to WSL 3.0.5 at 22:13 and it now runs
  6.18.58, with `/dev/kvm` and `/dev/dxg` still present, transparent huge pages in nine sizes, and
  write-protect dirty tracking without a fault handler. Still not there: the compressed swap cache
  (not built; the compressed RAM block device is a module), and KVM is still nested. Measurements
  taken before 22:13 are from 6.6.
- Agent capacity: no limiter is applied to the fan-out unasked.
- The five questions at the end of `spot.md` (rollback as the spot tier's last resort, default
  outcome, scheduler preemption for the on-demand tier, 30 s clouds, a third tier name).

Raised by neon's second review, for the owner:

- (decided 2026-11-28) GPU sandboxes cannot take a blue-green warden upgrade as designed. Owner:
  "Device broker process": a per-sandbox device-holding process that outlives wardens (M10 decision 13,
  package D12). Consequences in my sketch: the broker is the one binary that can go stale, and GPU
  sandboxes default to the stub-process platform, where the broker costs nothing per syscall.
- MIG slices cannot be snapshotted, moved or (by checkpoint) upgraded until NVIDIA ships support.
- (decided 2026-11-29) Shared-address ingress is a TCP proxy at the edge, so those client connections
  die with their edge node. An address per sandbox stays fully transparent. Owner: both ("will
  definitely need a proxy as something that the networking folks build"); issue 101.
- Moves between KVM and non-KVM workers are far narrower than sketched, and on AWS arm64 KVM is said
  to be bare-metal only, which would make the non-KVM platform the common case for the first
  architecture. Unverified.

Raised by neon's first review and not yet put to the owner:

- (decided 2026-11-28) What cross-region moves are for. Owner: "Evacuation too". A region can be emptied
  and switched off under running sandboxes. Sketch in `milestones.md` M11 decision 9 and `contracts.md`
  section 12: consensus groups relocate by membership change, live blobs are replicated out, addresses
  are portable or retired at a deadline. Unreviewed.
- Address pools: cloud-owned first (evacuation resets old flows at a deadline) with operator-owned
  portable prefixes as the transparent option (M11 decision 10). Default: that.
- (decided 2026-11-29) A region lost without warning: autonomous per-region cells + thin global store;
  confirmed blackout marks jobs `region_blackout`/`missing` and reschedules eligible `spot`/`batch` jobs
  from blob replication-group peers with epoch fencing (`contracts.md` sections 3 & 12).
- (decided 2026-11-29) Shared-address ingress on IPv4 port 443, which forces the edge to complete TCP
  handshakes and keep a flow table, against an address per sandbox only (M6). Owner: both; the network
  swath builds the proxy tier, and exposure is a setting (shared URL, public IPv6, dedicated URL).

Never put to the owner; my defaults, by milestone (details under each milestone's Decisions):

- M2: gVisor's syscall tests first; no vDSO until M7 beyond the signal-return trampoline page, which
  exists from G1. (The image format moved to the triage list above.)
- M3: wall clock jumps and monotonic continues on restore; vDSO generation bump and `boot_id` change on
  clone (proposed); who defines a template's warm-up and snapshot point.
- M6: private IPv4 for programs that cannot use IPv6; how a shared-address ingress flow survives an edge
  node failing (no design yet).
- M7: whether the syscall-rewriting platform goes beyond an experiment; which AWS host types are the target.
- M8: stored snapshots load forever through the upgrade chain; warden builds are signed; rollout policy
  is built in before it becomes a plugin.
- M9: volumes are regional.
- M10: GPU snapshots are tied to a driver version (rebuild templates, keep an old-driver pool); whole
  cards and MIG slices only; MIG geometry fixed per worker class; compute and utility first; NVIDIA
  only; generated ABI tables; GPU hardware.
- M11: background pre-copy passes (benchmark); source lost after commit; who may trigger a move; hold
  limit; KVM to non-KVM moves; CPU baseline per shape class; region pinning for data residency; a
  cross-region move keeps control in the origin shard and relays old flows through the origin edge.
- (decided 2026-11-29) Default/min job resources: vCPUs requested/limit min & default `0.125`, RAM min &
  default `256 MiB`, disk min & default `10 GiB` (`contracts.md` section 6).

Settled by measurement, not by decision: task model, network stack source, blob cap, fetch unit,
compression, range-verification eagerness, blob cap and fetch unit for memory versus files, warden pool versus fresh
process, refusal rate under shared placement, migration rounds, upgrade and migration pauses.

Facts the docs lean on that nobody has verified: the TLS library hands over session secrets after the
handshake; which AWS host types expose KVM; GPU fleets are mostly x86-64; which platforms can mask CPU
feature discovery; NVIDIA's checkpoint details (read by a subagent only); that ABI tables can be
generated from NVIDIA's open headers; that GPU memory is cleared between tenants.

Decided against, with a review owed: no zeroing of wipe-on-fork memory in clones (security review TODO).
