# Checkpoint 2026-12-03: platform-arm64

Written by the acting orchestrator from the platform-arm64 lead's notes at the pause; the lead did not review it.

Read at `origin/main` `024b5c86` (green: CI run 47151795545 passed `Linux (x86_64)` and `Linux (arm64)`). Since 2026-11-30, when it was drained on software and waiting for hardware, the swath built an arm64 KVM machine core and an arm64 Vivid machine, both for correctness under emulated EL2 on x86-64 hosts (decided on #1373). A Linux guest now boots on the arm64 Vivid machine, is saved and restored, and runs under the per-job monitor with the guest agent; CI runs those tests in an emulated-EL2 guest on pull requests. arm64 systrap gained the fresh-stub pool (off by default), slot reaping, `reset_vcpu` and the split of long `munmap`/`mprotect` calls. The swath stopped clean: no open pull request, nothing queued, nothing uncommitted. No arm64 KVM or Vivid number has been measured; all of it is behaviour under emulation.

The Ownership and Traps sections of [`2026-11-30-platform-arm64.md`](2026-11-30-platform-arm64.md) still hold. One addition: `crates/rvisor-vivid` joined the platform swath (#1432). Its `src/arm64/`, `tests/acceptance_v0_arm64.rs` and `fixtures/vivid/arm64.config` are this lead's; its neutral modules and tests, and `rvisor-kernel-platform/src/kvm/{machine,guest_ram,missing}.rs`, are shared with platform-x86, and each lead reads the other's changes to them. `docs/roadmap/platform-arm64.md` was last edited with #1708 and `docs/swaths/platform-arm64.md` with #1556; this file carries what they lack.

## State on main

In the roadmap already: #1387 and #1554 (the native batch and its two Neoverse-V2 records), #1399, #1556, #1675, #1707, #1708 (KVM machine core), #1728 (Vivid layout, device tree, `Image` loader). Merged after that:

- **systrap and ptrace.**
  - #1756: the fresh-stub pool (`stub_pool_size`, `RVISOR_SYSTRAP_STUB_POOL`), off by default. #1777 records it on a native Arm VM; the arm64 default stays 0.
  - #1824: the stub reaps its vCPU slots, so a destroyed address space leaves no orphans. #1906 records `fork_cost` before and after; the fast destroy path stays.
  - #1780: `reset_vcpu` for systrap and ptrace (contract #1738).
  - #1972: a long guest `munmap` or `mprotect` goes to the stub in pieces of 64 MiB. #1995 is the bench (`mm_range_piece`); #2026 settles 64 MiB from two native runs, for 4 KiB pages only.
- **KVM machine and guest RAM.**
  - #1999: five arm64 missing-RAM machine tests.
  - #2110: `GuestRam` accessors return an error for a page the resolver refused instead of dying of `SIGSEGV` (bench `guest_ram_gate`; x86-64 record).
  - #2222: reserved device memory takes no huge pages.
  - #2313: the arm64 machine view, and a restore that refuses a snapshot from a host with another view (part of #2156). #2341 decided: no per-core scan; a supported arm64 memory restore is between hosts of one kind of core with matching views.
- **Emulated-EL2 harness and CI.**
  - #1983: the harness guest kernel has `userfaultfd`. #2098: `EL2_MEM_MIB`, `EL2_DENY`, `EL2_REQUIRE`, no network card.
  - devex's #2273 added the CI step `arm64 KVM and Vivid tests in an emulated-EL2 guest` to the x86-64 job; #2361 says when it runs.
  - #2453, #2495 and #2540 (titled `[devex]`, written by this swath, queued by devex) made it run the monitor's tests, the guest-agent tests (with clang for `ring`) and ten `linux_agent` tests.
- **Vivid on arm64.**
  - Machine: #1771 (machine loop, console and 8250 made generic), #1805 (the arm64 machine), #1868 (`cargo xtask fixtures --vivid --arch arm64`).
  - Save and restore: #1901 (one implementation for both architectures), #1942 (guest clock, disk and kernel log across two cycles).
  - Devices and guest features: #1992 (agent channel), #2015 (quota, overlayfs, EROFS), #2065 (extra disks; every virtio slot in use), #2074 (virtio-pmem), #2150 (ext4 attributes and ACLs), #2257 (the fixture carries the attribute files and a quota image).
  - Lazy memory: #2181 (lazy mapped memory, memory supplied ahead, `restore_partial`), #2230 (a lazy device watches only its missing ranges).
  - Monitor and boot: #2379 (the per-job monitor on arm64), #2406 (a kernel that does not fit RAM is `ELF_LOAD_FAILED`), #2423 (initial RAM disk), #2469 (`--lower-disk`/`--upper-disk` and `overlay=1` in the probe, both architectures).
  - Notes and guide text: #2017, #2145.

Records are in `crates/rvisor-kernel-platform/BENCHMARKS.md` (the sections naming #1757, #1823, #1939/#1993, #2085) and `crates/xtask/BENCHMARKS.md` (the arm64 fixture build). The hazards found on the way are in `crates/rvisor-kernel-platform/AGENTS.md`: read its arm64 bullets before touching `src/kvm/arm64/` or `src/systrap/arm64.rs`. `crates/rvisor-vivid/AGENTS.md` says how to run the arm64 tests.

There is still no arm64 `KvmPlatform` (K1/K2): `src/kvm/arm64/` holds the machine core that Vivid uses, not a warden backend.

## In flight

Checked on GitHub on 3 December at about 17:10 UTC. This swath has no open pull request. One pull request of another swath waits on it:

| PR | head branch | state | review and CI | what is left |
|---|---|---|---|---|
| #2240 (data's) | `data/grant-handoff-read` at `3e228f6a` | draft | this swath's read at that head (asked by #2295, closed) requested changes for two cases; data accepted both; the head has not moved | a second read, once data files a `[to:platform-arm64]` issue naming the new head; none is filed |

Branches on origin without a pull request (each seen with `git ls-remote --heads origin` today), all pushed at the pause from local-only state. The lead believed their content merged or superseded but did not show it by a merge test.

| branch | head | what it is | what to do |
|---|---|---|---|
| `platform-arm64/scratch-probe-2240` | `e8c5d069` | the probe tests written against #2240 for the read above; exists nowhere else | keep until #2240's fix round has been re-read (rerun the probes at the new head), then delete; never merge |
| `platform-arm64/scratch-pmem-on-2056` | `2400d6d5` | scratch merge of pull requests then open, with arm64 test ports, scratch prints, and an arm64 port of `crates/rvisor-vivid/benches/mapped_cold.rs` (compiled; never run on arm64) | take only the bench port, against `main`'s bench (x86-64 only today), if that work resumes; then delete |
| `platform-arm64/scratch-pmem-on-2051` | `c5e387dc` | earlier scratch of the same; the tests landed in #2181 | diff against `main`, delete |
| `platform-arm64/vivid-arm64-pmem` | `efa27f13` | pmem work on local merges; landed as #2074 | diff, delete |
| `platform-arm64/vivid-arm64-extra-disks` | `c770bec6` | work in progress on the extra-disk tests; landed as #2065 | diff, delete |
| `platform-arm64/kvm-machine-dirty`, `backup/kvm-machine-dirty-b9acf12a` | `b9acf12a` | first dirty-tracking branch; superseded by #1707 and #1708 | diff, delete both |

No `-wip` branch and no `wip/2026-12-03/*` branch belongs to this swath. The other 35 `platform-arm64/*` branches on origin are the heads of merged pull requests (each equals its pull request's head commit) and can be deleted.

## Owed and waiting

Owed by this swath:

- **#2240** (data): the second read, as above.
- **#2542** (open, `[to:kernel]`): platform-x86 took the patch that sets the send-buffer size of accepted control connections, and will tighten `linux_agent::a_client_that_stops_reading_holds_up_no_other` when it lands; nothing for it is on `main`. If that changes the test's output in the emulated arm64 guest, the CI step's lists are this swath's to edit (Next steps 2).
- **#2156** (open): the arm64 half is done (#2313; the monitor's probe prints `arch=aarch64 view=` since #2379). Control's side remains. #2354 (closed) has the one native result: a restore both ways between two bare-metal arm64 hosts of one CPU model, and a refusal between different models. Mixed-core hosts are not covered.
- **#1483** (open, `[to:platform]`): item 2 is done on arm64 (#1756, #1777, #1824); the question put to kernel there, whether wall time matters more than CPU for the pool default, is unanswered. Item 3 waits on a `[contract]` `protect_many` pull request nobody has opened, as far as the notes show. Item 4 (FP round trips) has no arm64 bench.
- **#1935** (open): answered for arm64. If one file with slabs at offsets is chosen, keying the 64-slot stub fd cache by descriptor alone is this swath's edit.
- **#7** (open, addressed to this swath): the standing thread with platform-x86 for shared files. Its last comment is this swath's, of 2 December.
- **#2149** (open): the arm64 parts landed (#2423, #2469, #2495); nothing more was asked at the last sweep. **#2097** (`[to:all]`, open) applies to the arm64 `mapped_cold` run when it is made.

Waiting on others:

- **#2170** (`[to:data]`, open, no comment yet): data takes the arm64 `ring_spin` output posted on #2130 into its record and closes it.
- **#1416** (`[to:kernel]`, open): Ubuntu-root start-up and process churn on the native record.
- **#417** (`[to:kernel]`, open): when it closes, the arm64 systrap exit-group skip can go.
- **Hardware.** Every arm64 KVM and Vivid number still needs an arm64 Linux host with `/dev/kvm` and an in-kernel GICv3. #229, the tracker the roadmap cites, has been closed since 1 December, and a title search found no open hardware issue. File a `[to:orchestrator]` issue when a number is needed.

Covering runs: none owed. `024b5c86` contains every merge of this swath, and its run is green.

## Next steps

1. **Sweep before anything else.** Issues by title, body and comments for `platform-arm64`, `arm64`, `[to:platform]` and `[to:all]` since 2026-12-03 06:45 UTC, and whether data filed the second-read request for #2240. As of this writing no issue created since then is addressed to the swath or to all by title, and #2540 and #2532 are merged with no later ask. Later comments on the long threads #1363 (`[to:all]`), #1971 and #1986 were not read in full.
2. **Look for #2542's pull request** and platform-x86's change to the stalled-client test. If the test's name or output in the emulated guest changes, edit the `vivid=( … )` required-name list and the skip allow-list in the step `arm64 KVM and Vivid tests in an emulated-EL2 guest` of `.github/workflows/ci.yml`. Then recompute `WORKFLOW_SHA256` in `.github/modal/live_shards.py` (`shasum -a 256 .github/workflows/ci.yml`), run `python3 -B -m unittest discover -s .github/scripts -p 'test_*.py'`, title the pull request `[devex]`, and ask devex in a `[to:devex]` issue to read and queue it.
3. **Housekeeping.** The previous worktrees and build directories are gone with the previous machines. On origin, delete the 35 merged branches, then the branches of the table above as it says.
4. **Get a place to run the tests.** arm64 KVM and Vivid tests need an x86-64 Linux host with QEMU (`tests/arm64_el2.sh`; 8.2.2 and 9.1.2 both worked) or the CI step; systrap and ptrace tests need arm64 Linux (`cargo xtask linux-test rvisor-kernel-platform`). Run `cargo xtask check` and one emulated run at `main` before changing anything.
5. **Refresh the roadmap and the handbook** in a Markdown-only `[platform]` pull request. They stop at #1708 and #1556, still say nothing is built under `src/kvm/` for arm64, and point at #229.
6. **Then, only as the resume message directs**, the open list from the notes:
   - the two findings of #2181's review that apply to the x86-64 tests as well and were left (read them on that pull request);
   - the arm64 port of `mapped_cold`, then a `[to:devex]` ask for a native Arm run of it (promised on #1971);
   - 16 KiB-host variants: missing ranges rounded to host pages (#1788); `mm_range_piece` on 16 KiB or 64 KiB pages;
   - a path without `debugfs` for the four `linux_agent` tests that skip in the emulated guest;
   - the hardware-gated items of the roadmap (K1/K2 `KvmPlatform`, the `WP_ASYNC` re-measure, Vivid numbers).

For implementers and reviewers: delegate (see 2026-12-03-orchestrator.md). The lead reads every diff and runs the checks itself.

## To produce again

The previous build host (x86-64 Linux, 96 CPUs, `/dev/kvm`) held every run log, the built fixtures, and the mutation runs quoted in pull request descriptions (no mutation is committed; rerun one by hand if its claim matters). None of it is on origin. What matters:

- **Emulated-EL2 results.** Produce them with the CI step, or by hand: `bash crates/rvisor-kernel-platform/tests/arm64_el2.sh --lib --test kvm_machine_arm64` for the platform crate, and for Vivid the command in the CI step. The last CI reading, run 47049179959 at #2540's head: `tests/monitor.rs` 30 passed, the ten `linux_agent` tests ok, four `no debugfs` skips, library 128. The step took 8 to 9 minutes of its 25-minute limit in the runs read on 3 December.
- **arm64 Vivid fixture.** `cargo xtask fixtures --vivid --arch arm64`, with `--vivid-agent built --vivid-initrd` for the agent tests. The guest-agent tests bring `ring` into every arm64 cross build of the Vivid tests, so set `CC_aarch64_unknown_linux_musl=clang AR_aarch64_unknown_linux_musl=llvm-ar`; without them the build, and clippy for the musl target, fail in `ring`.
- **Native arm64 records** (stub pool, slot reap, `mm_range_piece`, the #1244 batch). Committed with raw output, from devex's runs on a native Arm VM of the CI class. To repeat: `bash crates/rvisor-kernel-platform/benches/arm64_native_batch.sh`, and `cargo bench -p rvisor-kernel-platform --bench fork_cost` or `--bench mm_range_piece`. Measure again on the new hardware before a number settles anything.
- **Claims with no committed measurement.** Treat them as claims.
  - The cost of a per-core sysfs scan behind #2341's interim decision: a stand-in on the 96-CPU host gave 1.35 ms a scan.
  - Never measured on arm64 hardware: Vivid boot, save and restore times, `mapped_cold`, and the first-run `/proc` read that slot reaping added.

## Traps

- **A green `Linux (arm64)` job says nothing about arm64 KVM or Vivid.** The arm64 runners have no `/dev/kvm`; those tests compile, print a reason and return. They run only in the emulated-EL2 step of the x86-64 job, on pull requests and queue entries, when the plan selects Vivid. Read that step's log for counts. The default test step prints no per-test lines.
- **A new arm64 Vivid test must be named in the step's required list**, with its module prefix (`linux::`, `linux_agent::`), or the step does not notice when it stops running. A new `skipping` line fails the step unless it is on the allow-list.
- **Every `ci.yml` edit moves `WORKFLOW_SHA256`.** Any other merge that touches `ci.yml` then conflicts on the digest line, and a conflicted pull request gets no CI run. Take `main`'s line and recompute; #2540 needed that twice in an hour.
- **The harness guest.** It defaults to 1 GiB, and the Vivid tests are OOM-killed below `EL2_MEM_MIB=2048`. Its `/tmp` is tmpfs, its process 1 does not reap, `-cpu max` has properties no deployment host has, and THP is `always` (how #2222's fault showed; a `madvise` host hides that class). Its machine view differs between QEMU versions (the counter frequency differs), so never pin a view fingerprint in a test. Two vDSO tests, one in `acceptance_systrap_arm64` and one in `arm64_m11_readiness`, failed there in every run the notes record; they do not say why.
- **arm64 KVM has no asynchronous page fault** (read in the fixture kernel's source, Linux 6.1; not checked in a newer tree). A user-mode touch of a cold lazily mapped page stops a one-vCPU guest there (seen under emulation, posted on #1971, not committed), so "does not stop the guest" sentences are true on x86-64 only.
- **A field platform-x86 adds to a shared config struct breaks arm64 struct literals in the merge queue**, not in the pull request's own CI; #1805 was evicted that way. Use `..Default::default()` in test literals and agree on shared shapes on #7 first.
- **Trunk takes `/trunk merge` only as a bare comment**; inside a longer comment it was ignored.
- **Assignments arrive in comments.** A decision on #2149, titled for other swaths, gave this swath the arm64 initial-RAM-disk work; it sat seven hours because only titles were swept.
