> Sanitized copy of the owner's design note as of 2026-11-30 (host, account, and fleet-operation details removed).

# Spot capacity and job tiers (draft 1)

2026-11-28. My sketch from the owner's two messages below. Nothing here is owner-approved beyond the
quotes. Like the other design documents it is a starting point: implementation is decided by benchmark
and simplicity.

Owner, 2026-11-28:

> hyperscalers like aws usually have a spot tier for their elastic compute (eg. EC2 spot) that is an
> order of magnitude cheaper but can get randomly preempted. it would be good to foresee this and
> aggressively draft the following things in advance:
>
> * dynamic binary upgrades
> * versioned upgrades
> * bundled `rvisor-worker` stuff
> * hill-climbing "getting spot worker ssh access" to "time to first job accept" to something like <1s
>   plus download time
> * hill climbing how fast / effectively we can migrate or snapshot jobs on spot workers
>   * metric is really completeness first and speed second; losing jobs at all due to spot preemption
>     would be really stupid

> im not saying that im gonna use exclusively spot but that spot capacity will be important to utilize
> since it's more likely what people have access to so there's no reason why we don't just hillclimb it
> for free (as a side effect, rolling upgrades and boot times for on-demand workers get faster for free)
>
> we should also preemptively carve out job tiers (spot, general) for this (i guess this would fold into
> scheduler design) so users can specify what tier of job they want and whether they're fine with
> preemption or not

So the fleet is mixed. Spot is a capacity type the system must use well, not the only one. The drain,
join and upgrade paths are built once and tuned on spot, where they run constantly, and on-demand workers
inherit the result.

## What the clouds give

Read from the providers' documentation on 2026-11-28.

| cloud | notice | how it arrives | guarantees |
|---|---|---|---|
| AWS | 2 minutes | instance metadata item `spot/instance-action` (AWS suggests polling every 5 s) and an EventBridge event | "emitted on a best effort basis" |
| AWS, early signal | rebalance recommendation, can come before the notice | metadata item `events/recommendations/rebalance`, EventBridge | may arrive together with the notice |
| Google Cloud | 120 s or 0 s (the default), chosen when the VM is created; then up to 30 s of shutdown, best effort | metadata value `preempted`, then an ACPI soft-off | best effort |
| Azure | 30 s | Scheduled Events, opt-in | best effort |

- AWS's default on interruption is to terminate the instance.
- AWS Fault Injection Service has an action that sends a real interruption notice to chosen instances
  (`aws:ec2:send-spot-instance-interruptions`, 2 to 15 minutes before interrupting). That is the test rig.
- Not stated on the pages read: what happens to instance-store and EBS volumes on termination. Assume
  nothing on a spot worker's disk survives.

Two consequences. The budget is 120 s at best and 30 s on some clouds. And because every notice is best
effort, a worker that vanishes with no notice is a designed case, not an accident.

## Job tiers

A create request names a tier. Two to start, in a one-byte field so more can follow. The owner first
called the non-reclaimable tier `general` and renamed it the same day: "i approve renaming `general`
scheduling tier to `on-demand`". Quotes from before the rename keep their wording.

| tier | runs on | what the user accepts |
|---|---|---|
| `on-demand` | workers that cannot be reclaimed | a brief pause when we move it (host maintenance, upgrades). Never rolled back or ended by us |
| `spot` | any worker, reclaimable ones preferred | the same pause, plus the preemption outcome it chose below |

A spot-tier request also says what should happen when its worker is reclaimed or its capacity is wanted
for the on-demand tier:

- `move` (default): keep it running elsewhere. Falls back to the stop outcome when nowhere has room, and
  to the last pass (below) when the bytes cannot leave in time.
- `stop`: snapshot it and stop; it resumes when asked or when capacity returns.
- `terminate`: end it at the deadline. Costs nothing in steady state, since no passes are needed.

Where it lands in the design:

- Request record (`contracts.md` section 6): tier and preemption outcome fit in the existing flags field.
- Worker table (section 7): two columns, whether a worker is reclaimable and its notice in milliseconds.
- Built-in filter stage: on-demand-tier requests see only non-reclaimable workers. Not swappable, like the
  other built-in stages. Preference between spot and on-demand workers for spot-tier requests is the
  `place` plugin's business.
- The tier is also a priority. When on-demand-tier demand has no room, the scheduler may preempt spot-tier
  sandboxes on any worker, through the same drain path a cloud reclaim uses. One mechanism, two triggers.
- Quotas and metering are per tenant and tier.
- The guest reads its tier under `meta/` and gets the deadline on the `maintenance` line as today.

On-demand-tier sandboxes stay off reclaimable workers even though a full notice would let us move them,
because a missing notice would mean a rollback, which that tier does not accept.

## The rule for reclaimable workers

A reclaimable worker never holds the only copy of more than it can ship within its notice.

- Exposure of a worker: the bytes that exist nowhere else. Guest memory, table pages and file data
  dirtied since each sandbox's last manifest that left the machine; snapshots hashed but not yet
  uploaded; unpublished shared-volume data held under a lease; ranges it still serves as the source of an
  earlier move; GPU memory of its GPU sandboxes; undelivered exit records.
- Drain rate: bytes per second the worker can push out, measured, not assumed.
- Invariant: exposure is at most drain rate times (notice minus a reserve). The worker tracks it and is
  the authority, as it is for admission.

Kept true by passes. A pass is the M3 snapshot run on a timer or a threshold: pause at safe points, copy
dirty table pages, write-protect, resume, upload in the background, commit a manifest. Its pause has
two terms: the dirty table pages it copies, and the write-protect walk over mapped memory (measured on
the arm64 dev machine (macOS + Linux container) at 0.1 to 0.3 s per 64 GiB per address space, single thread; A:F9.1). Passes pay both on a
timer, so the interval sweep reports both. Each committed pass is also a restart point.

- A sandbox that dirties memory faster than passes can ship it does not fit on that worker. It is moved
  to a worker with a longer notice or none. Throttling it is the alternative; measure before choosing.
- Sandboxes whose outcome is `terminate` are outside the accounting.
- Passes go to the durable tier first, because that needs only M3 and M4 and it survives a worker that
  vanishes. Passes to a peer worker are the M11 improvement.

Never on reclaimable machines: control-plane groups, the volume service, and the edge's shared-address
proxy tier, whose client connections die with the node.

## When a worker is reclaimed

With a notice:

1. Detect. Worker-local metadata adapters behind a generic per-hyperscaler interface poll the local
   metadata endpoint (e.g., AWS IMDSv2 `spot/instance-action`, GCP `preempted`, Azure Scheduled Events)
   and push preemption notices directly over the worker→control channel; a cloud-side event stream
   (e.g., EventBridge+SQS) is an optional secondary adapter, not a day-1 dependency. A rebalance
   recommendation cordons the worker and tightens passes without draining.
2. Cordon / Drain. The worker enters `Draining(reason, deadline)` (distinct from ops-only `Cordoned`,
   where new placements stop while existing jobs run undisturbed and the autoscaler does not terminate
   the host), refuses new spawns, flushes its exit outbox, publishes or hands back volume data it holds,
   and reports `Draining(reason, deadline)` to membership.
3. Place. The scheduler places every sandbox on the worker as one batch of moves, nearest first (VPC,
   then AZ, then region, the owner's ranking).
4. Move, smallest residue first, so that if the invariant was somehow violated the most sandboxes still
   get out. Per sandbox: final pass, freeze, ship the residue, commit the placement, resume on the
   target. Before M11 this is a stop snapshot and a Resume elsewhere; with M11 it is a live move.
5. No compute to land on is not a loss: the sandbox is stopped with its snapshot and resumes when
   capacity appears. Completeness needs upload capacity, not spare machines.
6. At the deadline minus the reserve, anything whose residue has not left falls back to its last
   committed pass.

Without a notice: the worker's lease lapses, or the cloud reports the instance terminated, which is
faster and is proof that it cannot still be running. Each `move` or `stop` sandbox restarts from its last
committed pass.

A restart from a pass is a rollback, at most one pass interval old. It is the Resume of a durable
manifest: same job id and address, connections reset, `resumed` bumped, volume leases lost. It is
visible to the guest, so it is an outcome only the spot tier accepts.

GPU sandboxes: GPU memory is exposure and the checkpoint takes time out of the notice. One card inside
120 s is plausible; a multi-card host is not, unless passes keep a recent GPU checkpoint, and each of
those pauses the CUDA processes. State that cannot be checkpointed (a MIG slice, unified memory, a
graphics context) can only take the `terminate` outcome on a reclaimable worker.

## Bundle and join

Owner's target: from shell access on a fresh machine to the first job accepted in under 1 s, plus
download time.

The bundle is one static executable with no runtime dependencies. It contains the worker, the pager, the
switch and the device broker as personalities of one binary, and embeds the current warden build. It is
content-addressed and signed, and it starts from one command over one SSH session on a stock cloud image:
no packages, no configuration files, no local database. It sets up what it needs on the host itself.
Each daemon is still its own process, so each can be replaced under live sandboxes as M8 requires.
Splitting the bundle into separately fetched blobs is worth doing only if download time shows it.

The join path, with nothing else on it (hillclimbed in `rvisor-infra-ami`, under the `control` swath):

1. Start from the minimal `rvisor-infra-ami` image and collect fast hardware facts (sysfs/CPUID/PCI —
   no boot-time benchmarking; CPU/RAM/disk/GPU/caps and baseline `cpu_perf` scores come from the offline
   frozen Machine Registry populated by `rvisor-infra-ami`, verified against the worker's `Hello` facts).
2. Attest (`Provisioning → Attesting → Joining`) via `rvisor-infra-svid` (`NodeAttestor`) to obtain a
   short-lived mTLS 1.3 X.509-SVID, and receive in one round trip a worker id, a lease, tunnel keys and
   the fleet's current configuration.
3. Membership commits the worker (`Active`).
4. Membership pushes the new worker to the scheduler shards; it does not wait for a telemetry interval.
5. The first spawn push arrives and the worker answers `accepted`.

Autoscaler launch mechanics (owner, 2026-11-29): EC2 `CreateFleet` in instant mode (no ASGs), behind
generic hyperscaler adapters for cloud-side startup reconciliation, spawnable instance catalogs/quotas,
and launching; bare-metal/fixed reservations use a dedicated 1:1 SSH bare-metal daemon adapter. Spot vs
on-demand launch choice is driven by **quotas first, then type of demand**.

Cache warm-up, pre-started wardens and huge-page set-up run beside this and never gate it.

The metric has three numbers, reported separately: download time; shell to first accept (the owner's
number); shell to first sandbox interactive, because an accept on a cold cache says little.

Hazards, each of which alone can cost the second:

- waiting for clock synchronisation (leases must be durations on a monotonic clock);
- name lookups and cold TLS handshakes on the join path;
- anything that needs a reboot or a kernel module that is not loaded;
- a membership leader in another region;
- a scheduler that learns of workers only from periodic telemetry;
- an image-baked bundle that is too old to join and must first replace itself;
- many workers joining at once after a reclaim wave, if joins are not batched.

## Upgrades on a fleet that churns

Reclaimable machines boot from images baked earlier and live for hours, so the fleet is always mixed.

- Everything is versioned already: wire protocols accept N and N-1, table schemas carry versions and
  upgrade steps, builds are content-addressed.
- Boot-time update: a bundle older than N-1 fetches the current one before joining (download time). One
  within N-1 joins at once and is replaced in place later.
- Upgrade by turnover: on reclaimable pools the cheapest worker upgrade is none. New machines start on
  the current bundle and old ones drain or are reclaimed. In-place replacement stays for long-lived
  workers and urgent fixes.
- A drain is the Resume path, which is also the warden upgrade path. The target must hold the source's
  warden build before the freeze, so targets are chosen among workers that hold it, or it is fetched at
  cordon. Landing on a newer build during a notice is possible and off by default: no second risk on a
  deadline.
- No upgrade starts on a worker that has a notice. One in flight finishes or aborts by its commit rule.
- The rollout controller does not read reclaimed workers as failures of the build being rolled out.

## Hill-climbing

Two scoreboards, kept with the benchmark suite (M7 K7) and reported on every run.

Join: the three numbers above with a per-phase breakdown from the worker's own trace. One command takes
an SSH target, streams the bundle, starts it and waits for the first accept. Run against a local control
plane from G1 on, and on real spot machines of both architectures once M5 exists.

Drain, in the owner's order:

1. Completeness. Of the sandboxes on a reclaimed worker: continued without rollback, continued after a
   rollback (with its age), stopped with a snapshot, lost. With a notice the target is none rolled back
   and none lost. Without one, none lost and rollback age within one pass interval.
2. Speed. Notice to worker empty, pause per sandbox, and the steady-state price of passes (pause per
   pass, write faults after each, bytes uploaded, short-lived blobs for garbage collection to remove).

Rig: a fake metadata endpoint and a hard kill locally; the AWS fault-injection action in the cloud; and
a small canary fleet that lives on spot, where every real reclaim is a test run. Sandbox sizes 256 MiB,
4 GiB and 64 GiB; idle, moderate and hostile dirty rates; GPU cases.

Parameters to sweep: pass interval or threshold, pass destination (durable tier or peer), background
passes before the freeze, move order, concurrency, bandwidth.

## Where the work lands

| milestone | addition |
|---|---|
| G1 | the worker ships as the single static bundle and joins in one round trip; the join scoreboard exists from the first run |
| M3 | passes: the snapshot on a timer or threshold, with exposure accounting in the worker (package S9) |
| M4 | short-lived pass manifests and the garbage they leave |
| M5 | tiers in the request, the filter stage and the quotas; reclaimable workers in the worker table; notices, cordon and cloud-confirmed termination in the autoscaler; membership pushed to the scheduler on join; a new demo: reclaim a worker, with and without notice, and lose nothing |
| M8 | boot-time update, upgrade by turnover, the rollout controller's treatment of reclaimed workers |
| M11 | live moves replace stop-and-resume in the drain; passes to a peer; the drain scoreboard takes over from demo 3 |

Completeness arrives with M5, not M11. M11 buys speed.

## Hibernate in place (owner's idea, 2026-11-28; a candidate, not designed)

Owner: "suppose we wanted to do transparent hibernate / pageout for `general` tier jobs. in this case,
there is some incentive to Not upload the snapshot immediately in anticipation that a resume will land
on the exact same worker. a hibernation therefore could be as simple as paging out to compressed
zram/zswap (much faster than to disk! and restores would be faster too); but hugepages compatibility
wasn't added until like 6.15+ or something which is a bit of a drag (since otherwise the hugepage will
splinter into 4 kib pages again and then you'd have to probably reimplement some sort of preload / eager
faulting to get all the pages back in etc..." It was given as an example of what an old kernel rules
out, not as a requirement.

What it would be: an idle on-demand-tier job stays on its worker with its warden alive and stopped, and
the kernel reclaims its guest memory into compressed swap. Nothing is uploaded until the worker needs
the job gone or the job has stayed idle long enough; a resume on the same worker faults the memory
back. It sits between "running" and "stopped, with a manifest in the blob store" and costs no snapshot.

What it asks of the rest of the design:

- Guest memory has to stay swappable. Explicit huge pages (hugetlbfs) never swap, so large pages for
  guest memory would have to be transparent ones, on whichever backing the platform leads settle
  (shared memory files or anonymous memory). Worth knowing before that choice hardens.
- One memory cgroup per warden, so the worker can reclaim exactly one job's memory.
- Until something is uploaded there is no second copy. That is the exposure rule above applied to a
  non-reclaimable worker: a host failure loses the hibernated job unless a pass has run.
- The eager fault-in the owner mentions is not new work either way: restore already needs a
  working-set list to prefetch (M4), and the same list serves a hibernated job on a kernel that swaps
  in one small page at a time.

Kernel pieces, from Claude's memory and not checked against the kernel's history: reclaim on request
through the memory cgroup, 5.19; collapsing a range back into huge pages on request, 6.1; write-protect
dirty tracking without a fault handler, 6.7 (6.10 on arm64); huge pages of intermediate sizes, 6.8;
swapping those out whole, 6.10; swapping them in whole from a memory-backed swap device, 6.12;
compressed-cache storage of whole large pages, 6.13. The owner's figure is 6.15 or later. Kernel 6.18
covers all of it on either account.

What the x86-64 dev host (WSL2, nested AMD-V /dev/kvm) has (checked 2026-11-28 after the owner's update to WSL 3.0.5): Linux 6.18.58,
transparent huge pages in nine sizes in `madvise` mode, the compressed RAM block device as a module, no
compressed swap cache, cgroup v2 with reclaim on request. So both the small-page and the large-page
version of this can be measured there through the RAM block device. Before 22:13 that day it ran 6.6.87,
with one huge-page size and no whole-large-page swap.

## Open for the owner

1. Rollback as the spot tier's outcome when the notice does not come or the bytes cannot leave in time.
   The alternative is to lose the sandbox, so I have assumed yes.
2. Whether the default spot-tier outcome is `move`, and whether `stop` and `terminate` are wanted.
3. Whether the scheduler may preempt spot-tier sandboxes to make room for the on-demand tier.
4. Clouds with a 30 s notice (Azure, Google Cloud by default): in scope from the start, or AWS and
   120 s first.
5. Tier names (settled 2026-11-29): three tiers — `on-demand`, `spot`, and `batch` (scheduled opportunistically
   and eligible for cross-region reschedule on blackout). OOM eviction ordering across tiers is a
   hotpluggable policy hook (e.g., tier-weighted `excess_over_requested` with a non-overridable guardrail
   protecting non-bursting `on-demand`), not a hardcoded "spot first" rule (`contracts.md` section 7).
