# Checkpoint 2026-12-03: orchestrator

From the acting orchestrator. Written on 2026-12-03 at about 17:00 UTC, after the owner stopped all agent work at about 08:24 UTC that day. Two things led to the pause: the command-line tool the delegates ran through stopped accepting work that morning, and the owner is moving the project to another computer and other models. A session that could still run acted as orchestrator and wrote these files; the leads did not review them. `origin/main` is `024b5c86` and green: CI run 47151795545 passed `Linux (x86_64)` and `Linux (arm64)`. It has 1,695 commits (`git rev-list --count origin/main`), 543 more than the 2026-11-30 head `d5710135`. GitHub lists 577 pull requests merged on or after 1 December UTC (`gh pr list --state merged --search "merged:>=2026-12-01" -L 1000 --json number --jq length`); 34 of them merged before that head. Per-swath detail is in `2026-12-03-<swath>.md`. The rules, merge flow and traps in [`2026-11-30-orchestrator.md`](2026-11-30-orchestrator.md) still hold and are not repeated; its open pull requests and hardware asks are superseded here.

## How to resume

1. Read the root `AGENTS.md`, [`2026-12-03-README.md`](2026-12-03-README.md), this file, and `2026-11-30-orchestrator.md` for the rules; per swath, `2026-12-03-<swath>.md`, then `docs/roadmap/<swath>.md` and `docs/swaths/<swath>.md`. GitHub and `origin/main` are newer than all of them.
2. Re-establish the access under "What the next machine needs". Confirm the account in use can push and comment and that Trunk accepts its `/trunk merge`.
3. Read the newest CI run on `main`. Once the previous machine is off, the coordinator's heartbeat is stale and runs go to hosted runners by themselves. If a run sits queued instead, follow the "lasting outage" paragraph of `.github/modal/coordinator.md`.
4. Start the leads with the launcher in [`2026-12-03-launcher/`](2026-12-03-launcher/README.md) (`leads.py`, `delegates.py`, `resume-message.txt`). It has run only against a stub of the `agent` tool, never with a real model turn: start one lead, read its output, then the others. A lead starts with no memory; its briefing points it at its `2026-12-03-<swath>.md`.
5. Orchestrator's first sweep: the eighteen `[to:orchestrator]` issues below. Answer and close #2620, #2621 and #2623 once delegates start; say in a `[to:all]` issue that the delegate rule of #2144 is replaced; close Trunk's stale batches #736 and #1518.
6. Each lead's first round: sweep issues, reviews, the queue and `main`'s runs since 08:00 UTC on 3 December; post the covering-run notes owed; move each `-wip` branch onto its real branch.
7. Drain the open pull requests, oldest first, before new roadmap work.

## How this stretch was run

Changes since 2026-11-30:

- **Roadmap.** A scrum of the nine leads on 1 December (#1362) set six workstreams: SDK compute and data parity, runtime and SDK performance, staged images and Volume, network with releases and identity, Vivid (a virtual-machine runtime, crate `rvisor-vivid`) and the dashboard. #1363 indexes the owner's decisions.
- **Sessions.** One orchestrator and nine leads. Each lead was a long-running headless agent session started and resumed by a launcher script, in its own git worktree, with at most two delegates (implementer or reviewer) at a time. Requests between swaths went through `[to:<swath>]` issues; an issue indexer and a 30-minute inbox sweep fed the orchestrator.
- **Delegates.** From 2 December (#2144) delegates ran through a different command-line tool. While it was unavailable (part of 2 December; from 07:49 UTC on 3 December) leads reviewed each other's pull requests; the asks are on #1986.
- **Next team (owner's direction).** Leads run as `gemini-4-neon-high` agents and their delegates as `gemini-4-neon-medium`, both through the `agent` command-line tool. "Delegate (see 2026-12-03-orchestrator.md)" in a swath file means such a run, started as the launcher's README says.
- **CI.** The required Linux jobs moved to single-use VMs started by a coordinator, with full runs sharded across restored VMs (#1357 to #1361 and later devex work). The coordinator ran on the previous machine; when its heartbeat is over three minutes old, `.github/workflows/ci-coordinator.yml` sends runs to hosted runners. `.github/modal/` holds the coordinator (`runners.py`), snapshot preparation (`warm.py`), sharding (`live_shards.py`) and the operating notes (`README.md`, `coordinator.md`). The snapshot manifests are not committed and must be prepared again. Bringing the coordinator back is a devex task.
- **Decisions.** Before the first release rvisor-owned wire and persisted formats may break and use one current encoding (#1430). Egress defaults to the public internet when a job declares no policy (#1376). Organisation, project and environment replace "tenant" (#1379). Volume publishes shared writes live (#1380). The GPU request travels in the create record and `SpawnItem` (#2608). Twenty-five `[contract]` pull requests merged, among them the `job-…` and `worker-…` id text (#1930), job records version 2 (#1921), protocol 6 (#2117) and the data grant (#1844). None is open.
- **Hardware.** Of the 2026-11-30 asks, #1244, #134, #139 and #229 are closed, as is the target issue #356; #261 is open and GPU hardware is now #1383, where the MIG test still waits for a card. Results of this stretch's runs are on #1941 (three-host Raft comparisons), #1978 (GPU checkpoint and restore on one L40S) and #2354 (a Vivid snapshot restored between two bare-metal arm64 hosts of one CPU model).

## State at the cut

- **`main`**: `024b5c86`, green. After the leads stopped, Trunk merged #2578 (devex), #2565 (storage) and #2612 (kernel) by itself between 08:37 and 08:49 UTC. #2627 (data, the `python_workloads` single-node fixture wait) was reviewed and queued by the acting orchestrator, merged at 16:32 UTC and closed #2624. Nobody owes a review or a note for #2627 or #2624.
- **Merge queue**: empty. Checked today: no open pull request has a pending check, and the two that are not drafts (#1937, #1963) conflict with `main`.
- **Open pull requests**: 35. Two are Trunk's stale batches; the other 33 have both Linux jobs green at their heads (GitHub, today). None is `[contract]`.
- **Open issues**: 182 (`gh issue list --state open -L 500 --json number --jq length`). By address in the title: control 66, data 42, devex 29, storage 28, kernel 27, orchestrator 18, network 12, platform (either or both) 11, gpu 5, all 2 (#1363, #2097).
- **Hosts**: stale processes on the previous build host were stopped. The leads reported no instance, GPU hold or cloud application left running; the acting orchestrator checked processes only.
- **Did not come along**: the leads' private notebooks, logs, result files and session transcripts, the build directories on the previous build hosts, and a few local-only branches whose content is merged or superseded. The owner holds a private archive; nothing in the repository depends on it.

| Swath | Where it stopped |
|---|---|
| control | Four pull requests in review rounds, six held. Owes the `[contract]` pull request for the GPU request (#2306); `control/gpu-request` was cut off mid-implementation and never built. |
| data | Pipelined durable writes merged (#2035). Two pull requests are one look from the queue; the grant stack waits on #2133. |
| devex | `local up --edge` merged (#2578); #2581 stacks on it. The #2616 work is a branch without a pull request. Owns the CI coordinator. |
| gpu | One draft, #2629. Work on a card waits for a GPU host and #1383. |
| kernel | #2612 merged. #2613 is in a fix round; the #2556 work is a branch without a pull request. |
| network | Three new drafts, unreviewed; two questions open with control. |
| platform-arm64 | Nothing open; its last work (#2540) is on `main`. |
| platform-x86 | Nothing open. Owes the pull request for #2542 and, for #2561, the lazy arms and the 2,000,000-file sittings. |
| storage | #2565 merged. The #2347 fix is on a branch, checks not run; the group-floor result for #1804 was never posted. |

### Open pull requests

"Conflicts" is GitHub's reading today.

| PR | Swath | State | What is left |
|---|---|---|---|
| #2618 | control | draft | the gpu lead's review says merge; ready, queue |
| #2548 | control | draft | round five is on its `-wip` branch; then a fifth pass (gpu offered) |
| #2493 | control | draft | fifth-pass review |
| #2488 | control | draft | round six on its `-wip` branch, unverified; 14 of 18 fence sites untested |
| #2241 | control | draft, conflicts | held; follows #2493 |
| #2103 | control | draft, conflicts | data approved `d18ea398`; its word on the one commit since |
| #1994 | control | draft | platform-x86's review asked for changes on 2 December; devex has read its two files |
| #1869 | control | draft, conflicts | kernel's sign-off (#1870) predates the later warden commits |
| #1659, #1616 | control | draft, conflicts | approved; held for #1366 and #1478 |
| #2592, #2258 | data | draft | one more look each (the fifth, the eleventh), then queue |
| #2267, #2133 | data | draft, conflicts | a third round; a fix round (#2133 is the base of the grant stack) |
| #2148, #2166, #2224, #2240 | data | draft | restack on #2133; #2240 has a round of its own |
| #2087 | data | draft | kernel approved `f0dc98f0` (#2539, closed) with one test note; ready, queue |
| #2070 | data | draft, conflicts | item 1 (#2186), then a third kernel read |
| #1937 | data | ready, conflicts | merge `main`, then one more look by control |
| #1963 | data's branch, titled `[kernel]` | ready, conflicts | a reader other than kernel, then kernel queues |
| #2581 | devex | draft | merge `main` (#2578 is in), first review; then close #2367 |
| #2071 | devex | draft | control's review of its API files, asked on 3 December |
| #1672, #1646 | devex | draft, conflicts | approved; held for #1616 and for control's metrics read route |
| #2629 | gpu | draft | first review; then the result on #1457 |
| #2613 | kernel | draft | changes requested; fix on its `-wip` branch; one mutant hangs for 900 s where it should fail |
| #2604 | kernel | draft | approved; waits on platform-x86, then the orchestrator queues |
| #2630, #2631, #2633 | network | draft | first reviews; control's answers (#2632, #2634); #2633 stacks on #2631 |
| #1953 | orchestrator's, titled `[data]` | draft | part of #1941; ask data whether it is still wanted after #2035 |
| #1518, #736 | Trunk | draft | stale batches; close |

### `[to:orchestrator]` issues (18)

Titles shortened; "+" names the other addressees.

- #2623, #2621, #2620: data, devex and kernel have no delegates; #2620 asks who reads #2613 and #2556.
- #2306 (+control): a worker on a host with a card cannot start a GPU job.
- #2149 (+storage, devex, platform): where the init that assembles the Vivid overlay root lives.
- #2116 (+control): the data grant names its worker by number.
- #1986 (+storage, gpu): independent reviews from another swath.
- #1978 (+gpu, devex, kernel): match gVisor's GPU checkpoint and restore latency on one card.
- #1971 (+storage, platform-x86, devex): Vivid root-disk layouts and guest benchmarks through 2,000,000 files.
- #1636, #1555 (+data): exited jobs leave the shard state machine; where the API's own records live.
- #1457; #1456 (+kernel, gpu, devex): live GPU snapshot in `rvisor-warden`; one layout for the worker and warden frame codec.
- #1383, #261: GPU hardware after the L40S; one bare-metal x86-64 KVM run to settle K2.
- #1380, #1379, #1366: Volume visibility across writers; project access; image build admission.

### Covering-run notes owed

The leads stopped before posting these. Run 47060478865 (`002b1831`, green) covers #2516 (control) and #2597 (kernel). Run 47062390477 (`878e42b9`) failed on x86-64 with the #2624 race; the next, 47063586916 (`db63743d`, green), covers #2035 (data, also on #1941), #2600 (storage, on #2561), #2605 (platform-x86), #2593 and #2580 (network), and #2598 (devex, on #2601, which devex then closes). Run 47068221919 (`21d60b6e`, green) covers #2578; 47070067736 (`1a4f2230`, green) covers #2565 and #2612. Storage owes one line on #2426 for #2503.

### Results that must be produced again

These existed only on the previous hosts or in private notes.

- platform-x86: the 2,000,000-file `root_layouts` sittings for #2561 and #1971 (tmpfs stopped in round 4 of 5 and must run whole; XFS and ext4 never started).
- storage: the `context_layout` group-floor benchmark at `storage/context-group-floor` (#1804), run once, never recorded; the checks for #2347 never ran.
- control: its verification of #2548 round five; the runs, bench sittings and fence sweep of #2488 round six.
- kernel: the runs behind #2613's fix and the #2556 branch (x86-64 only; the last `-wip` commit itself was not run).
- devex: the `future_wakeup` driver runs for #2616. gpu: the raw output of the worker-level stop and resume on a card, for #1457.

## Who waits on whom

| Waiting | On | For |
|---|---|---|
| every draft marked "review" or "look" above; kernel's #2556 | a reviewer | each lead's own delegates again, or another lead through #1986 |
| network #2631, #2633 | control | #2632 (two worker hunks) and #2634 (attaches between prepare and commit) |
| kernel #2604 | platform-x86, then the orchestrator | a word on its two `rvisor-vivid` lines; it touches three swaths |
| kernel (sign-off) | platform-x86 | the pull request for #2542, not opened |
| gpu (harness change and card run, #2306) | control | the `[contract]` pull request; it removes `--gpu-every-job`, which `native_gpu_scrub_worker.sh` on `main` passes |
| data #1937 | data, then control | the merge with `main`; a look asked in a new `[to:control]` issue |
| data #2240 | data, then platform-arm64 | the fix round; a new issue naming the head |
| devex (#2616) | devex, then data | the pull request; `crates/rvisor-infra-data/workloads/README.md` still says "pending devex confirmation" |
| storage (#2561 fetch variants) | platform-x86 | the `LazyJobDisk` arms and the sittings |
| platform-x86 | orchestrator | its request on #1971 |

No longer waiting: anything on #2627, and data's #2087 on kernel.

## Waiting on the owner

All verified open today.

- Who orchestrates on resume, and which account queues and closes (no issue).
- #1379: the scoped grant proposal (per user, environment, resource, action) the owner asked control to bring back.
- #1380: live shared writes are approved; throughput with many peers waits on storage's curve.
- #1366: the build-submit and context-upload route; the cold-upload default waits on devex's comparison (#1581).
- #1478: the route shape of job-scoped tunnels.
- #1555, #1636: design proposals for review (for #1636 the admission policy is chosen).
- #2116: whether grant-authorised cross-region writes ship with the first grant issuance. Until then data refuses them at the source.
- #2149: where the Vivid overlay root's init lives.
- #1779, #1778: the guest glibc floor for the GPU checkpoint helper; GPU snapshots across a driver upgrade.
- #1383, #261: a MIG-capable card, a matched pair, a host with KVM and a GPU; one bare-metal x86-64 KVM run.
- #1581: devex's two-machine run needs an interactive access check only the owner can complete.
- #2472: whether to report the zero-filled checked-out file to the CI runner platform's vendor.

## Branches worth knowing

- **`<branch>-wip`**: an unreviewed round parked beside its pull request so the reviewed head did not move. On resume it goes onto the real branch as a proper commit and the `-wip` branch is deleted. Three: `control/gpu-slots-driver-query-wip` (`0e8c2b1b`, #2548), `control/scheduler-exit-batch-wip` (`324217b4`, #2488), `kernel/rvpt-wait-events-wip` (`e2be156e`, #2613). `data/pipelined-writes-wip` is a first revision from 2 December that #2035 superseded.
- **`wip/2026-12-03/*`**: detached worktree heads pushed at the pause. None has a pull request; none was read commit by commit.
  - `review-2160`: a reviewer's tree for #2160 (merged). Its top commit rejects incompatible home networks during handover; check that it reached `main`.
  - `review-1963`: #1963's head merged with `main` on 2 December.
  - `review-1909`: five `[devex]` and two `[control]` commits on which jobs may resume; believed merged squashed, not verified.
  - `network-wmac-review`: a local merge check for #2321 (merged).
  - `raft-wal-pair-base-src`, `raft-wal-pair-pipeline-src`: source trees of the paired Raft WAL growth comparison (merged as #2025).
  - `runtime-perf-checkpoint-integration`: a 1 December integration of runtime-performance and checkpoint branches (19 commits); not checked against `main`.
  - `sdk-lifecycle-integration`, `-integration2`, `-final-integration`, `-measured-integration`, `-release-integration`: 1 December integrations of the shell-upgrade, live-exec and image-snapshot-restore branches (merged as #1348, #1350, #1351).
- **Work without a pull request**: `control/gpu-request`, `control/vivid-agent`, `kernel/inflight-refusal-every-kind` (#2556), `devex/parity-future-wakeup` (#2616), `storage/pager-framed-header-probe` (#2347), `storage/context-group-floor` (#1804).
- **Backups**, reference only: fifteen `gpu/*` branches of earlier rounds (suffixes `-pre-reword`, `-orig`, `-v1`, `-r1` to `-r5`, and `gpu/checkpoint-caller-live`); six `platform-arm64/*` (`scratch-probe-2240` holds probes against #2240 kept nowhere else) and `backup/kvm-machine-dirty-b9acf12a`; `storage/context-layout-pager-arm`, `storage/pager-fill-unit`; `data/pair-queue-round`, `data/pair-sweep-round`, `data/ring-spin`; `devex/arm64-kvm-probe`, `devex/modal-ci-coordinator-health`; `scratch/digest-old` (platform-x86). The two `wip/2026-11-30/*` branches also remain.

## What the next machine needs

- GitHub write access for the shared agent account: branches, pull requests, issues, `/trunk merge`. A second, maintainer credential did what that account could not (opening some pull requests, queueing, closing issues); decide whether to keep the split.
- The `agent` command-line tool, logged in, with both model tiers.
- Linux x86-64 build hosts with `/dev/kvm`, Docker and `runsc`. The leads built on shared KVM virtual machines, one build directory per tree. The new leads have no build host yet. Budget disk: the machine the lead sessions shared with the coordinator nearly ran out once (#1475).
- arm64: CI runs the arm64 job natively and Vivid's arm64 tests in an emulated guest. Native arm64 KVM hardware for timing is still an ask.
- A host with an NVIDIA card (the stretch used one L40S, driver 615.71.09), and the hardware of #1383.
- A cloud account for rented hardware and an object store, used by the orchestrator only.
- For the CI coordinator: an always-on trusted host, an account with the VM provider, GitHub runner administration and Actions-variable write (`.github/modal/coordinator.md`). Memory snapshots expire after seven days, filesystem snapshots after thirty.
- A gVisor checkout for reference.

## Traps

- **A queued pull request survives a push.** Trunk keeps the entry when the head moves, and anyone may have queued it. Read the comments and the queue check before every push and dequeue first, or the unreviewed head merges.
- **A red `main` may cover several merges.** Pushes to `main` run one at a time with only the newest waiting, so runs are cancelled (two of the last six). Find the covering run by ancestry.
- **One flaky fixture evicts unrelated entries.** The #2624 race evicted #2578 and #2565 once each and turned a covering run red. Fix the flake before requeueing the rest.
- **Docs-only pushes start no run on `main`.** A Markdown-only merge is covered by the next run that starts.
- **Nine agents share one account** and its REST limit of 5,000 calls an hour; the coordinator spends from the quota of the session that runs it. Read CI through `gh pr view` and `gh pr checks`, keep REST out of loops, and edit a comment by its id, never "the last one".
- **A merge that changes `ci.yml` turns sharding off** until `WORKFLOW_SHA256` in `.github/modal/live_shards.py` matches and the coordinator is refreshed. Recompute it in the same pull request and tell devex.
- **A check run can be missing or late.** A `workflow_dispatch` run does not satisfy a required check; close and reopen the pull request. On 2 December a batch's run started eight minutes late and a late-delivered older push cancelled a merge's run (the orchestrator's notes). Re-run on the exact commit; do not bypass the queue.
- **A lead's session is not durable.** Sessions ended without warning on 30 November, on 1 December (most of them) and on 3 December. Push at every stopping point, park unreviewed rounds on `-wip`, and remember that `cargo clean` deletes working notes kept under `target/`.
- **A message to a running headless lead does not arrive.** Stop it and resume it with the message, as the launcher's README says.
