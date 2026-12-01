> Sanitized copy of the owner's design note as of 2026-11-30 (host, account, and fleet-operation details removed).

# Milestone drill-down (draft)

2026-11-28. One section per milestone: packages, order, what can run in parallel, decisions. Filled in
one milestone at a time with the owner. Proposal until a decision is marked decided.

"Needs" in a package table means merged before the package can pass its acceptance test. Most packages
can start earlier against the step 0 stubs. Each milestone ends with a hazards list: one line per
hazard, the triage finding that carries the argument, and the demo or test that would catch it. Tags:
`A:` is `triage/g1-m5.md`, `B:` is `triage/m6-m9.md`, `S:` is `triage/new-sketches.md`, `O:` is
`triage/object-model.md`.

End to end (owner, 2026-11-28): "the eventual e2e should test *everything*", built up incrementally:
"first e2e just tests that you can do things e2e, then future e2es can go for snapshots, gpus, forking,
execs, perf hill climbing, whatever else". So there is one end-to-end suite. It drives the local stack
the way a user does, through the SDK. It starts in G1 as I1 to I3, and every later milestone's demos
land in it as tests, the performance ones as scoreboards that are tracked from run to run.

## G1: spinloop end to end

Gate definition is in `contracts.md`: a static musl spinloop on arm64 that handles SIGTERM and exits 0,
driven end to end through the control plane.

Passed on 2026-11-29. The four gate acceptance tests (R8's two in `rvisor-warden`, I1's two in
`rvisor-conformance`) carry no `#[ignore]` and pass in the default workspace tests on arm64 Linux in
CI (run 46275590769 at `278e32c`, GitHub's hosted runner; checked in the job log). I1 starts the
scheduler, the API, the worker and the warden as real processes. Not covered: the same tests on
x86-64, where both files are still compiled for `aarch64` only (the x86-64 spinloop runs on all three
platforms below the warden, issue 172); and which platform the arm64 run used, which the kernel lead
was asked to state.

### Packages

Step 0, one agent ahead of the rest: workspace, lints, `xtask`, the Linux dev container with its run
flags written down, root `AGENTS.md`, a failing acceptance test for every package below, and the
contracts as code:

- `rvisor-protocol`: the create record with its create-or-resume field, and the worker calls `join`,
  `spawn` with its two answers, `cancel`, `terminate` and `drain` (`contracts.md` sections 5 and 6).
- `rvisor-kernel-abi` and the `rvisor-kernel-arch` skeleton: registers including the thread pointer,
  the FP state container, syscall numbers.
- `rvisor-kernel-core`: `Host`, `Platform` and the plain types they mention, a marker type per object
  kind, the lock-level order. How kernel crates reach `Host` is chosen here.
- A stub of every kernel crate in the order `fanout.md` gives, so the workspace links from the first day.
- The generator that turns a directory of one-file items into a module list and a dispatch table at
  build time (`fanout.md` rule 4).
- Rule H2: the guest's address-space layout (size, reserved holes, the signal-return trampoline page)
  is the same on every platform from the start. A stub-process platform reserves addresses a KVM
  platform does not, and a layout chosen on one cannot be rebuilt on the other.

Runtime side:

| id | package | needs |
|---|---|---|
| A1 | `rvisor-kernel-arch` for arm64: signal frame build and parse with FP records, ELF and auxv constants, the trampoline bytes | step 0 |
| R1 | `rvisor-kernel-table` v0: tables and handles with generation parity and retirement, the four column kinds, the three guard forms, the seqlock helpers, the chunk directory, list and map containers, the deferred-list container, quiescence and thread parking; ships the spike-1 benchmarks | step 0 |
| R2 | `rvisor-kernel-frames` v0: extent allocator over memory from `Host`, counts by range, copy at the extent level, the non-faulting load, compare-and-swap and copy, the software dirty set | R1 |
| R3 | ptrace backend and the Linux `Host` in `rvisor-kernel-platform` | step 0; A1 for FP state |
| R4 | `rvisor-kernel-task` v0: task tables with the ownership word and the restart-record column, clocks and sleep, the wait table, and the wait interface with its two kinds of wait (the rule under M3) | R1 |
| R5 | `rvisor-kernel-mm` v0: address-space and mapping tables with the active lock, the fault path, guest copy by virtual address (translate, break sharing, then R2's copy), `brk` and anonymous `mmap`, the trampoline mapping | R1, R2, R4; R3 for the Linux test |
| R6 | signals: queues, masks and handler sets in `rvisor-kernel-task`; delivery in `rvisor-kernel-sys` (handler frames through A1, sigreturn, the restart machinery a stop reuses) | R4, R5, A1; R3 for the Linux test |
| R7a | `rvisor-kernel-sys` v0: the run loop, dispatch over the generated table, static ELF load, and `getpid`, `set_tid_address`, `exit`, `exit_group` | R4, R5, A1; R3 for the Linux test |
| R7b | `brk`, `mmap`, `munmap`, `mprotect` | R4, R5 |
| R7c | `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn` | R4, R6 |
| R7d | `write` to a console sink, `clock_gettime`, `nanosleep` | R4, R5 |
| R8 | `rvisor-warden` binary: control socket, cold boot from the blob directory, terminate, exit journal | R3 to R7d, B0 |

Non-runtime side, all parallel against mocks:

| id | package | needs |
|---|---|---|
| B0 | `rvisor-blob` v0: ids, a local directory of files named by digest, the index envelope (the spec blob is an index blob) | step 0 |
| N1 | `rvisor-infra-log`, single node: create, placement and exit records, leader terms, placement lookup by job id | step 0 |
| N2 | `rvisor-infra-api` ingest: accept a create, append, return the id the log assigned; `terminate`, routed by the lookup | step 0; N1 for the test |
| N3 | `rvisor-infra-scheduler` host with one built-in placement stage (plugins later). It appends the placement and pushes `spawn`, and until C0 exists it answers `join` and keeps the worker table | step 0 |
| N4 | `rvisor-worker`, shipped as the single static bundle: `join` in one round trip, spawn, cancel, terminate, tombstones, exit outbox, re-attach | step 0; B0 for the directory |
| N5 | null worker and load generator | step 0 |

Integration: I1, the end-to-end test. It fills the blob directory itself, then: create, SIGTERM, exit
status in the log exactly once, nothing left on the worker. It reports the join numbers of `spot.md`,
which are tracked and not a pass condition.

Two more, from the owner's note of 2026-11-28 (`contracts.md` section 13):

| id | package | needs |
|---|---|---|
| I2 | the local stack: one command brings up the API, the log, the scheduler host and a worker on one machine and keeps them running, natively on Linux and in the dev container on a Mac | N1 to N4; R8 for a real sandbox |
| I3 | Python SDK v0, in the style of Modal's: `from rvisor import rvisor`, `rvisor.App()`, the server from an environment variable, create and terminate a sandbox against the local stack. The surface is the package's to design. Exec arrives with M2, snapshots and clones with M3 | N2; I2 for its test |

### Shape

- The packages are cut and handed out by the swath leads (a ninth swath for the data primitives was
  added later; `primitives.md`), unthrottled (decision 4): the kernel lead has R1, R2 and R4 to R8, the two platform leads A1 and R3 (and their
  x86-64 counterparts), storage B0, control N1 to N5, I1 and I2, devex I3 and the suite. The ids are a
  starting cut a lead may redraw. Swaths are in `fanout.md`.
- Longest chain: step 0, R1, R2, R5, R6, R7c, R8, I1. Eight steps, and R1 is on it.
- Replication, plugins, the remote blob store, pager and restore are all out of G1. So are files: the
  gate needs no descriptor table and no filesystem.
- Spike 1 rides on R1. The arm64 dev machine (macOS + Linux container) is for iteration. The kill-criteria numbers and the dirty-page mechanism
  come from Linux with enough cores and the right kernel (`object-model.md`, `fanout.md`). Kernel
  floors: reading "written since restore" from the page map of a private file mapping needs no kernel
  feature; asynchronous write-protect needs Linux 6.7, and 6.10 on arm64; soft-dirty does not exist on
  arm64 as of 6.12.

### Decisions (owner, 2026-11-28)

1. Architecture: "arm64 first but it should be pretty trivial to shim it to be architecture-invariant i
   hope". So everything architecture-specific sits behind one `rvisor-kernel-arch` crate from day one (registers,
   signal frames, syscall numbers, thread pointer, FP state, ELF machine); A1 writes the arm64 side.
   x86-64 is a second implementation of that crate, mostly contained but not trivial: it has legacy
   syscalls arm64 lacks and a different FP save format.
2. Task model: "we should just benchmark and check scaling numbers / quiescence / wake times at scale".
   Not decided. Interim: G1 uses one host thread per guest thread behind a narrow wait interface (R4),
   with kernel code written in blocking style, so a green-thread implementation can replace it. New spike:
   wake latency, quiescence cost per syscall and memory per parked thread at 1, 64 and 10k guest threads.
3. Integration: GitHub pull requests with CI. The repo is public, so arm64 and x86-64 Linux runners are
   available and every work-in-progress branch is public. An agent opens a PR, an agent other than the
   author reviews it, and it merges when CI is green: by the swath's lead, or by the orchestrator when
   it touches the shared contracts (`fanout.md` rule 7).
4. Capacity: "just do all 8 at once and let the mac scheduler sort things out". Everything runs at once,
   unthrottled. Work was carried out by per-swath lead agents coordinated by an orchestrator. What
   bounds the arm64 dev machine (macOS + Linux container): its Docker VM has 7.7 GiB and 1 GiB of swap
   (tested), and several agents each running cargo at its default parallelism can exceed that
   (A:F20.1). Open for the owner only if work is killed for memory anyway.

Settled since, inside the owner's wording:

5. The gate is the spinloop alone. The owner's wording was "a busybox or spinloop". The busybox run
   needs a descriptor table, open files, pipes and a root filesystem, which F1 builds properly in M2;
   built for the gate they would be thrown away. It is M2's first acceptance (A:F21).
6. The gate binary is musl static. Which libc matters on arm64 (hazards below), so it is stated.

Still mine to settle: G1 builds on `rvisor-kernel-table` from day one, so R1 is on the critical path.

### Hazards

- A handler installed without `SA_RESTORER` returns to nothing if the trampoline page is missing, and
  the musl gate binary never takes that path (A:F1.2). R6's test installs a handler with a raw
  `rt_sigaction`.
- A syscall list written by hand names calls arm64 lacks (A:F1.1, B:F9.2). strace of the gate binary.
- ptrace does not say whether a fault was a read or a write (A:F1.3). R5's test writes a page it first
  only read.
- A stop that interrupts a wait after a side effect repeats the side effect. Every line of syscall code
  written from G1 on follows the two kinds of wait, or X3 becomes an audit of every file (A:F2).
- Every warden write to guest memory has to break sharing and mark the software dirty set; write
  protection and KVM's dirty log see only the guest's own writes (`contracts.md` section 2). R5's test.
- `Host` beside the backends, or `ExtentRun` as a table handle, makes a crate cycle (A:F3.1, O:D12.1).
  The workspace linking at step 0.
- A Rust file is compiled only if something declares it, so without the generator a dozen agents edit
  one module list (A:F19.2).
- Agents share a machine: one process table, one `/tmp`, one port space (A:F20.3; `fanout.md` rule 11).
- Docker's default profile blocks `userfaultfd`, `unshare` and `personality(ADDR_NO_RANDOMIZE)`, and the
  arm64 dev machine's Docker kernel (macOS + Linux container) has no userfaultfd and no KVM; ptrace
  works there (A:F20.2, tested).
- The arm64 dev machine's cache line is 128 bytes and most servers' is 64, so padding results from it
  do not transfer (A:F5.1). Spike 1 on a Linux host.

## M2: ubuntu-slim on the extent filesystem

First acceptance: static musl busybox runs `sh -c 'sleep 1; echo ok'` from an in-memory root
filesystem, end to end as in G1. It needs F1, W1, F10, F11, the copy at fork from F3 and a few of W3.

Demo: boot the ubuntu base image from an ingested copy, run `bash -lc 'ls /; cat /etc/os-release'`
interactively over a pty, then overwrite 4 KiB inside a 100 MiB file and show one extent copied up.
No network yet, so no `apt-get`.

### Packages

Step 0 for M2, written before F1 to F4 start:

- The contract between files and mappings. A file's content (extent map, size, the reverse map from
  its ranges to the address spaces that map them, their locks) is an object in `rvisor-kernel-mm` that
  an inode refers to. An invalidation finishes before the writer that caused it continues. The lock
  order between the reverse map and the address space is written down with the level order.
- The blob format of `contracts.md` section 3: the id over leaf digests, the leaf size, per-leaf
  compression frames. F4 writes the first stored blob.
- The image format (decision 1).

Narrow and design-critical (one agent each, close review):

| id | package | needs |
|---|---|---|
| P1a | `rvisor-blob` core, here and not in M4 because F4, S1 and S4 need it: the id over leaf digests, hashing through `rotary-sha256`, the two split rules, the index envelope, the local-directory backend | B0 |
| F1 | VFS core in `rvisor-kernel-fs`: one table set per filesystem (dentries, inodes, frozen names), the lock-free walk and its contract, the per-filesystem rename lock, the pin word, the evictor, mounts, open file descriptions, FD table, the attribute-file framework (show, store, notify) | G1, the contract |
| F2 | extent filesystem: a read-only base mounted from an ingested image, with extent-level copy-up and metadata-only copy-up above it | F1, F4, the contract |
| F3 | file content and mappings in `rvisor-kernel-mm`: the content object and its reverse map, private and shared file mmap, copy-on-write and extent counts including the copy at fork, the page cache as extents | G1, the contract; F1 for the test that maps by descriptor |
| F4 | `rvisor-image`: the image format and ingest, from a local `docker save` tarball to an image index plus data blobs | P1a. If decision 1 goes to table images instead: also F1's column layouts and the table-image format |
| F5 | dynamic ELF exec: interpreter, auxv, thread pointer | F1, F3, F10; F2 and F4, or W1, for the test |
| F6 | pty and line discipline | F1 |
| F7 | threads and futex: thread groups, a shared address space, futex, robust list, thread-directed signals, exit of a group | G1 |
| F8 | readiness: `poll`, `select`, epoll, eventfd | F1 |
| F9 | exec and PTY attach over the warden's control socket, reached through the worker until the edge exists | R8, F6 |
| F10 | process model: fork-style `clone`, static `execve`, `wait4`, exit status, reparenting | G1; F3 for the copy at fork |
| F11 | pipes | F1 |

Wide (one file per item, many agents):

| id | package | needs |
|---|---|---|
| W1 | tmpfs, devfs nodes (null, zero, urandom, tty, ptmx) | F1 |
| W2 | procfs and sysfs entries, one file each. Per-process entries read task and address-space rows directly, which the crate order allows | F1 |
| W3 | the remaining syscalls busybox, bash and coreutils use, taken from strace of the acceptance and the demo | F1, F3; F7 or F8 for some |
| W4 | `rvisor-conformance`: its own fully static build of gVisor's syscall tests, a runner, the published pass matrix | G1, W1; F7 for the 86 of 305 test sources that use threads |
| W5 | cgroup v2 root files reflecting the sandbox's limits, read-only at first | F1 |

W2, W5 and the guest interface in M3 are all built on F1's attribute-file framework.

W4 is the important one: once it exists, every failing test is a unit of work and fan-out stops needing
hand-written briefs.

### Shape

- F1 and F3 are the two packages where the object model meets real Linux semantics. They gate the rest,
  and they can run side by side only because the contract between them is written first.
- Each mounted filesystem has its own table set, so any number of images mount in one sandbox. What an
  image is on disk is decision 1. The working default is a format with image-local ids that the
  filesystem turns into rows of that set on lookup; it can be laid out like our tables, so reading it
  stays cheap, there is no foreign parser in the warden, and stored images do not depend on the table
  layout.
- Kernel table memory counts against the sandbox's memory limit.
- Widest point: W1 to W3 can absorb a dozen or more agents once F1 lands, one file each, with the lists
  generated.

### Decisions

1. Image format. Working default: our own format with image-local ids, materialised on lookup. Open
   for the owner, who has not been asked. Evidence (A:F7): storing the warden's own table images ties
   every image to the table layout, so a layout change means re-ingesting each image or converting it
   at every boot and losing sharing, and it makes ingest depend on F1's layouts and on the table-image
   format M3 defines. What the zero-parse mount buys is cold boot and template build, which are off the
   200 ms path: a create from a template maps the template's snapshot whatever the image format is.
   Other candidates: the image stored as a table set of its own (`object-model.md`), or a standard
   format such as EROFS, which puts a parser for a format we do not control inside the warden.
2. Conformance suite first: gVisor's syscall tests (recommended; they are written to run on a non-Linux
   kernel and say what to skip) or the Linux Test Project.
3. Blob hash, still open from before; it sits behind the algorithm tag, so this does not block M2.
   Whatever the hash, the id is over leaf digests. Open for the owner: the leaf size becomes part of the
   format with F4's first blob, so it is measured before then (`contracts.md` section 3).
4. vDSO: time calls trap as syscalls in M2, and the vDSO proper comes with the fast platforms (K5). The
   signal-return trampoline is not part of that deferral: it is mapped from G1, and ubuntu's glibc
   needs it.

Defaults I am proceeding on until the owner says otherwise: image-local ids, gVisor's tests first,
no vDSO time calls in M2, SHA-256 over leaves via `rotary-sha256`.

### Hazards

- Two cross-directory renames with disjoint parents each pass their own ancestor check and together
  build a loop (A:F4, O:D2.4). F1's test runs the race and walks `..` from both.
- A write that replaces the extent behind a page of a shared mapping, and a truncate, have to reach
  every address space that maps the object (A:F6). Two processes share a file mapping: write through
  one after a write-protect, then truncate and expect SIGBUS in the other.
- An image whose rows carry sandbox-wide table indices collides with the next image mounted (A:F7.1,
  O:D10.1). Mount two images.
- ubuntu's glibc installs handlers without `SA_RESTORER` (A:F1.2). The demo, with a `trap` in bash.
- Pins or locks stored beside cold fields make a clone dirty pages by reading (A:F5.2, O:D1.2). M3
  demo 4.
- Table memory that is not charged lets a guest grow dentries without limit (A:F5.3).
- The id definition cannot change once F4 has stored blobs (A:F11.1).
- gVisor's stock test build is not fully static, and threads, futex and epoll are needed long before
  the conformance matrix is useful (A:F21). W4's matrix.

## M3: snapshot, clone and restore on one host

Demo:

1. Cold-boot the ubuntu template, run a warm-up command, snapshot into the local blob directory.
2. Spawn N clones from that manifest; each reaches an interactive shell. Report create-to-first-exec time.
3. Fork a running process tree that is mutating a large heap; report the parent's pause.
4. Run many clones on one host; report unique memory per clone (dirty table pages plus dirty guest pages).
5. Stop a sandbox and resume it from its manifest with the same id; then run passes on a timer under a
   workload that dirties memory, and report the pause per pass, pages copied per pass and the worker's
   exposure against its bound (`spot.md`).

runsc checkpoint and restore is the comparator for 2 and 3. Demo 3 reports the pause as two terms,
dirty table pages and the write-protect walk over mapped memory, at 256 MiB, 4 GiB and 64 GiB with
4 KiB and 2 MiB mappings.

### Packages

Narrow and design-critical:

| id | package | needs |
|---|---|---|
| S1 | `rvisor-warden-snapshot`: manifest format, commit and load, schema registry with upgrade steps and the previous-build CI test. Durable manifests carry no TLS secrets; the manifest records the minimum build and, for a GPU sandbox, the GPU details | S2, P1a, M2 |
| S2 | table persistence in `rvisor-kernel-table`: tables backed through `Host`, by a private mapping of the image or by the table layer's own copy-on-write into a memfd, whichever spike 1 picks; the chunk directory, the dirty-page query, dump and restore, free state per chunk. Lock columns are not saved | G1 (R1) |
| S3 | stop-the-world: every registered thread reaches a safe point, vcpus are kicked, interruptible waits return, short waits are waited out under a timeout; resume | G1 (R4's wait interface, R6's restart machinery) |
| S4 | memory snapshot: write-protect address spaces, the snapshot's own hold on the frozen extents (kept outside the image it saves), background hashing into the local blob directory, lazy restore from blob files. Copy-on-write and extent counts are F3's | M2 (F3), S2, S3, P1a |
| S5a | restore, both modes: clock rebase, host-resource side table rebuilt | S1 |
| S5b | clone only: new job id, identity rewrite, RNG reseed, sandbox epoch bump, sockets reset eagerly with their waiters notified (candidate beside it: an epoll instance rescans on its first wait after the epoch moved) | S5a |
| S6 | spawn-from-manifest path in warden and worker, clone and resume, each with its own acceptance test | S1 to S5b |
| S7 | `rvisor-bench`: start time, fork pause and density, against runsc and native | S6, F9 |
| S8 | guest interface v0: the `events` counters `cloned` and `resumed`, and `meta`; the `snapshot` and `fork` knobs as per-open transaction files, so an unwound write does not trigger again after every restore | F1's framework, S5b; S6 for the knobs |
| S9 | passes: the snapshot run on a timer or a threshold, and exposure accounting in the worker (`spot.md`) | S6 |

Wide:

| id | package | needs |
|---|---|---|
| X1 | a schema descriptor and round-trip test per table type | S1, S2 |
| X2 | a rebuild hook per object that holds a host resource (files, timers, rings) | S5a |
| X3 | per blocking syscall: the audit that every interruptible wait sits before any side effect its restart record does not describe, and the record itself where one is needed, with a round-trip test and a place in the previous-build CI test | S3, R6 |

### A rule this milestone imposes on G1

Host thread stacks cannot be snapshotted, and green-thread stacks could not be either. So no kernel state
may live only on a stack across a blocking point, and a stop (snapshot, fork, move, upgrade) shows to a
blocked task as a pause and nothing else (owner: "Live migration is fully transparent to the container;
the only visible cost is a brief pause"). This holds whichever task model the benchmark picks.

The wait interface from G1 has two kinds of wait:

- Interruptible: readiness, a sleep, a lock, a lease. It may return "interrupted for a stop", and the
  syscall takes that as it takes a signal with no handler, with one difference: it does not return a
  short count. The task keeps a small fixed restart record in its row (pinned handles, bytes
  transferred, the absolute expiry in the clock it was armed on, a phase word). Its host stack is
  unwound, and afterwards it re-enters the syscall, continues a partly done transfer from the recorded
  count and never resolves its descriptors again.
- Short: a guest copy or a file read waiting on the pager. A stop does not interrupt it. The stop waits
  for it, up to a timeout after which the stop is abandoned and retried, never the syscall.

Every interruptible wait sits before any side effect the record does not describe: bytes are copied to
the guest before they are consumed from a queue. A long loop (a 1 GiB read into memory that is not yet
faulted in) checks for a pending stop between iterations and takes the same path. Signals need the same
restart machinery, so R6 builds it once.

Which syscalls keep a record. Because short waits are waited out, a stop only ever finds a task at an
interruptible wait, and most of those sit at entry: the call restarts from the top with the pins in its
row and needs no record of its own. A record is needed where a call can sleep after it has made
progress (a partly done pipe or socket transfer, a receive that waits for all of its bytes) or where
the wait is really a state (a `vfork` parent, a lingering `close`, a requeued futex waiter). X3 names
them, and the list is short.

The simpler alternative is gVisor's: unwind, return the short count, restart only what made no progress,
and keep a record only for sleeps and polls. A stop is then visible to the guest as short transfers.
Open for the owner, who would have to accept that visibility.

What it costs: a stop can stretch by one in-flight fetch, which belongs in demo 3's numbers and in the
lease margin (`contracts.md` section 5); and every record layout is snapshot schema that a later build
has to read.

### Decisions

1. Clone uniqueness (owner, 2026-11-28: "Yes, notify userspace"). The warden reseeds its own RNG on
   clone and guest userspace is told. A clone is any restore in clone mode: create from a template, fork
   of a running sandbox (the child only), and restoring a snapshot whose job id is already live.
   Resume, migration and warden upgrade are not clones and notify nothing. The primary mechanism is the
   guest interface (`contracts.md` section 11): the `cloned` counter in `events`, optionally raised as a
   signal, plus an optional hook command from the template spec. Owner, 2026-11-28: an in-container
   hook for guest processes is wanted, covering preemption and fork signals. Also proposed, not
   approved: bump the generation in the vDSO random data so libc generators reseed by themselves; change
   `boot_id`.
   Not done, owner's call: zeroing wipe-on-fork memory in a clone. TODO for the security review: without
   it, a library that uses a wipe-on-fork page as its only fork detector keeps its generator state across
   sibling clones unless the guest handles the `cloned` event. Note for that review: done lazily (supply
   zero pages on fault for such mappings when the sandbox epoch has advanced) the cost would be nil, so
   the argument against is departing from Linux behaviour, not performance.
2. Warden start for clones: a pool of pre-started warden processes waiting for a manifest, or a fresh
   process per create. To be benchmarked.
3. Blob cap and fetch unit for memory versus files (the sizes are defined in `contracts.md` section 3):
   to be benchmarked on dedupe ratio and fault latency. The hash does not constrain them; the
   verification leaf does, since the fetch unit is a multiple of it.
4. Clocks on restore: wall clock jumps to now; monotonic continues from its saved value. Default unless
   the owner objects. A sleeping task's record keeps the absolute expiry in the clock it was armed on,
   which gives both clocks the right answer with one rule.
5. Template definition: who specifies the warm-up command and when the snapshot is taken. Product
   question, can wait.
6. How fast a fork's child must start. Open for the owner; nothing promises it today, and the 200 ms
   target is create from a template. As designed the child waits for the parent's dirty memory to be
   hashed (about 2.4 GiB/s a thread), and uploaded if the commit rule says so: small after a clone that
   dirtied little, tens of seconds for 64 GiB dirty (A:F9.2). If the answer is "at once on the same
   host", the child's manifest names the parent's frozen extents as peer ranges.

### Hazards

- A stop that lands on a syscall which has acted and is now waiting for guest memory repeats or loses
  the action: bytes taken from a pipe, two descriptors from `pipe2`, a connection from `accept`, an
  `execve` whose old address space is gone (A:F2.1, O:D5). Snapshot in a loop under a pipe, socket and
  fork workload and compare byte counts and descriptor tables.
- A restarted syscall must not read its guest arguments again, must restore the signal mask it saved
  (`ppoll`, `epoll_pwait`, `rt_sigsuspend`), and must not appear to the guest's own seccomp filter as a
  new call (A:F2.6).
- The pause grows with mapped memory as well as with dirty table pages (A:F9.1). Demo 3 at 64 GiB.
- A written page of a privately mapped table is anonymous memory that no descriptor refers to, so a
  handover copies it (A:F8.1, O:D7.1). The upgrade pause in spike 1.
- `MADV_DONTNEED` on such a page brings the base bytes back, so a released chunk of a restored table
  shows old rows (A:F8.2, tested). S2's test reuses a released chunk.
- Reading "written since restore" from the host makes every pass copy again what the last one saved
  (A:F8.3). Demo 5 reports pages copied per pass.
- The table layer's own copy-on-write makes one host mapping per dirtied chunk and copies a whole chunk
  for a one-word write (A:F8). Spike 1, and demo 4.
- The dirty-page mechanism cannot be measured in the arm64 dev machine's Linux container: no userfaultfd in that
  kernel, and no soft-dirty on arm64 at all (A:F8.3, tested).
- While a snapshot is still uploading its parent may exit or be snapshotted again, so the frozen
  extents need a holder and someone to charge (A:F9.2). Fork, then kill the parent before the commit.
- A clone's resets have to produce a wake-up, or a task restarted into `epoll_wait` sleeps on a
  connection that now reads as reset (A:F9.3, O:D8.1). M6 demo 4.
- Passes put the snapshot on a timer, so each of the costs above is paid at the pass interval
  (`spot.md`). Demo 5.

## M4: pager and cross-host restore

Demo, with two workers and one object store (a local S3-compatible server with injected latency during
development; a real bucket for final numbers):

1. Build a template on worker A and upload it. Worker B, with a cold cache, spawns a clone that faults
   blobs in lazily. Report start time cold and warm, and bytes fetched against total.
2. A hundred clones on B share one host copy of the base image and template memory.
3. Record what a template touches in its first seconds, store that list with the template, prefetch it on
   spawn, and report the cold-start improvement.
4. Kill and restart the pager under running sandboxes, mid-fetch and with the cache at its size budget.
   Nothing breaks, the budget holds, and no blob is stored twice.

### Packages

Narrow:

| id | package | needs |
|---|---|---|
| P1b | the rest of `rvisor-blob` (its core is P1a in M2): the store trait, the S3-compatible backend, bring-your-own-bucket configuration | P1a |
| P2 | `rvisor-worker-pager` daemon: one file per blob, fetch and verify each leaf against the id, in-flight dedupe, the pin set per sandbox, eviction of unpinned blobs by unlink under a size budget, the presence record that survives a restart, descriptor passing, the external sources the worker registered for each sandbox | P1b, P3 |
| P3 | `rvisor-ring`: request ring plus the descriptor socket, client library for the warden | G1 |
| P4 | warden fault path: a fault or a `read` on an extent that is not local waits on the pager (a short wait), then maps the blob file from the one descriptor the warden keeps per blob. File-backed guest mappings map the cache pages directly. A mapping budget per sandbox | M3 (S4), P3; P2 for the test |
| P5 | upload path: dirty extents handed over as memfd ranges, hashed and uploaded by the pager from one private copy, the existence cache with the freshness rule of `contracts.md` section 3, upload; a manifest is committed only after every blob it names is durable | P1b, P2, S4 |
| P6 | working-set recorder and prefetch list stored with the template | P4 |

Wide: one store backend per provider; cache and fetch metrics.

Deferred out of M4: blob garbage collection (needs the control plane's registry of live manifests);
client-side encryption. The rule that makes collection safe is not deferred: P5 builds the existence
cache, so it builds the freshness rule.

### Shape

- Everything here can be built and tested on one machine: two cache directories, two daemons, one
  latency-injected store.
- P2 and P4 are the pair that decides cold-start time. The rest is plumbing.
- External object ranges for bucket-backed volumes use the same fetch path. The worker registers each
  sandbox's buckets with the pager from its spec, and the cache is keyed by tenant as well as by
  (bucket, key, version or ETag, offset). They are not content-verified: the content is pinned by
  version id where the bucket has versions, otherwise by ETag sent as `If-Match` on every ranged read,
  and a mismatch reaches the guest as an I/O error.
- Passes (M3, `spot.md`) create and drop manifests constantly. The store fills with short-lived blobs
  before the collector exists, and the dedupe race they set up is the one P5's rule closes.

### Decisions

Owner's answers, 2026-11-28:

1. Peer fetch: "a natural fast follow but doesn't affect the interface-level details (i.e. it'd just be
   another cache fallback tier). we can shelve it for later". Shelved.
2. Benchmarks: "yea have at it with the benchmarks. numbers are king". Compression, blob cap and fetch
   unit are settled by measurement.
3. Cache: "the full cache hierarchy will basically end up being ram -> local disk -> peer -> az bucket
   (maybe) -> region cdn -> global bucket". Tiers are an ordered list behind one trait.
4. Object-store client: "it's just blobs bro". One library.
5. Reference-holding blobs are demarcated on purpose (index blobs; `contracts.md` section 3).
6. A maximum blob size is to be decided, applied by every writer. Provisional cap 8 MiB pending benchmarks.

Benchmarks owed for this milestone: blob cap at 2, 4, 8 and 16 MiB (upload throughput, request count and
cost, dedupe); fetch unit at 64 KiB to 1 MiB (cold-fault latency, and host mapping count in the warden
and in a stub); compression none, lz4, zstd; all at 256 MiB, 4 GiB and 64 GiB sandboxes.

Open for the owner on the sizes: one of them cannot wait for this milestone. The verification leaf is
part of the blob format, so it is measured before M2's ingest stores the first blob; the fetch unit
stays a run-time multiple of it. And mapping count is reported, not used to fix a floor beforehand: the
limit is 65,530 mappings a process by default and a setting on hosts we own (A:F10.2, A:F11.1).

7. Range verification: "Yes, verify ranges", and "whatever is more performant. we should measure when it
   comes to it". A blob's id is over its leaf digests, so the pager can check any range it fetched; how
   eagerly it checks is one more benchmark (verify on fetch, verify lazily, or skip for trusted tiers).
   Open for the owner, with what the lazy arm means: on a late mismatch every sandbox that mapped the
   range has already run on bad bytes and is killed, and bytes from a tier we do not control would sit
   unverified in a cache all tenants share. For scale: hashing 64 KiB takes about 27 microseconds,
   against milliseconds for a remote fetch (A:F11.1).

Still open: which tier counts as durable for a manifest commit.

### Hazards

- Unlinking a mapped blob frees nothing until its last mapping goes, and the next resolve stores it a
  second time (A:F10.3, B:F8.3). Demo 4 against the size budget.
- A blob descriptor the warden closed cannot be mapped into a new stub (A:F10.1). Fork inside a restored
  sandbox on the ptrace platform.
- Each dirtied run inside a blob-backed range splits a host mapping, and a guest can do that on purpose
  (A:F10.2). The fetch-unit benchmark, plus a guest that writes every other page.
- A restarted pager cannot tell a finished fetch unit from a torn one by looking at the file (A:F10.4).
  Demo 4, killed mid-fetch.
- A dedupe hit on a blob the collector is about to delete commits a manifest that cannot be restored,
  and the existence cache makes the window as long as an entry lives (A:F12). P5's test runs a mock
  collector against repeating content.
- A warden can change bytes between the pager's hash and its upload, and sealing the memfd does not
  prevent it (A:F12.4, tested).
- A bucket and key can be guessed, and without versioning the bytes behind a key change under a reader
  (A:F13). Two tenants naming one bucket; an object overwritten during a read.
- A compressed blob cannot be read by range unless each leaf is its own frame (A:F11.2). The
  compression arm.
- A stop waits for fetches in flight (A:F2). Demo 1 with a snapshot taken during the cold start.

## M5: control plane at scale

Demo:

1. Null workers: 1M creates per second sustained across shards, with shard leaders killed and clients
   retrying during the run. Report duplicates (must be zero), losses (must be zero) and p99 time from
   accept to placed.
2. Real workers: end-to-end create latency with a per-stage breakdown (API, log commit, placement, push,
   clone, first exec) against the 200 ms target.
3. Swap a scheduler plugin live (pack to spread) with decision traces, and shadow-run a candidate plugin
   against recorded batches.
4. An autoscaler plugin grows and shrinks a fleet of asymmetric workers (arm64 and x86-64, with and
   without KVM, GPU classes) against a mocked cloud, and placements respect the classes.
5. A restore request lands on its remembered worker, then falls back to the same AZ, then the region.
6. Reclaim a worker, with a notice and without one, and lose nothing. With a notice no sandbox is
   rolled back or lost. Without one none is lost and no rollback is older than one pass interval. The
   drain scoreboard of `spot.md` starts here.

### Packages

Narrow:

| id | package | needs |
|---|---|---|
| C0 | `rvisor-infra-membership`: worker membership and leases on the replicated-log library; `join` in one round trip; a joined worker pushed to the scheduler shards at once; "draining until T" | C1's library |
| C1 | `rvisor-infra-log` replicated: one consensus group per shard, entries are batches of fixed-size records, group commit, leader terms for fencing. The shard numbers creates with its own counter. Compaction keeps a placement table and the map from request id to job id until each request's deadline. A move is an intent and then a placement or an abort, readable by its participants, and an exit is accepted only when it names the current placement. Membership change, so a group's replicas can be moved between regions (M11 L11) | N1 |
| C2 | `rvisor-infra-api` front: routes a create by a pure function of the request and a resume by its job id, batches to the shard's leader, returns the id the shard assigned, waits for ready, answers idempotent retries | C1, C0 |
| C3 | `rvisor-infra-scheduler` host: runs beside each shard leader, keeps the columnar worker table (reclaimability, notice, Machine Registry class, NUMA `sensitive` pool, two-ledger `guaranteed_free`/`effective_free`) fed by membership and telemetry, keeps the shard's own reservations until telemetry reflects them, runs built-in pre-filters and non-overridable post-guardrails, appends placements to the same log, exports twofold demand (passive + pending) to the autoscaler, and reconciles on startup | C1, C0 |
| C4 | Netfilter-style hotpluggable hook host & DES backtester: WebAssembly embedding (`ArcSwap<HookChain>` whole-chain CAS swaps, `match_predicate -> action | Continue`, non-deletable built-in fallbacks, chain-length/overhead scaling benchmark), batch interface over a copy of the worker table, CPU/memory limits, live swap, shadow mode, decision-trace schema, and deterministic DES backtester running unmodified sans-I/O cores (`Clock`, `Rng`, `CloudDriver`, `Transport`) at job + worker batched-heartbeat granularity | C3 |
| C5 | `rvisor-infra-autoscaler`: per-region singleton (active-passive lease), twofold scheduler demand feed, hotpluggable `scale` hooks, generic hyperscaler adapters (startup cloud reconciliation, spawnable catalogs/quotas, quotas-first EC2 `CreateFleet` instant mode with no ASGs, worker-pushed metadata spot notices) + 1:1 SSH bare-metal daemon adapter, ops `Cordoned` vs `Draining(reason, deadline)`, and drain by stop-and-resume. The guest reads the deadline on its `maintenance` line, which this package adds to S8's files | C3, C0, C9, C10; S6 for resume, S9 for passes, P5 for upload |
| C6 | `rvisor-worker` at scale: batched spawn with its two answers per item, cancel, `Cordoned`/`Draining`, admission, two-level nested per-job cgroups (`job-<id>/warden` vs `job-<id>/guest`), hardcoded per-job host directory, hotpluggable OOM eviction & EQ peak-hold `usage_estimator` hooks, batched telemetry (`interval_peak_rss`, PSI, reflected placements), worker-local spot-notice poller, lease term, journal, pre-started wardens. Each warden holds its own lease deadline and fences itself | N4, M3 (S6), C0, C9 |
| C7 | `rvisor-infra-registry`: manifest registry, blob replication groups (async replication within a group; eager-fetch-only outside), and blob garbage collection. Roots are templates, retained snapshots, live volumes, and live sandboxes read from the shards' placement tables. Mark over index blobs; sweep by the rule of `contracts.md` section 3 | M4 (P1b, P5), C1 |
| C8 | tenancy & direct attach: tenants, API keys and rate limits in `rvisor-infra-api`; quotas per tenant and tier (concurrent sandboxes, create rate, memory) counted in the shards, where exits are seen; short-lived signed direct-attach tickets for interactive sessions (`rvisor shell`) bypassing the control plane on the byte stream | C1, C2, C9 |
| C9 | `rvisor-infra-svid`: per-connection mTLS 1.3 X.509-SVID issuance/verification for all internal links and cross-region traffic, per-hyperscaler `NodeAttestor`, two-loop zero-downtime key rotation | G1 |
| C10 | `rvisor-infra-ami`: minimal worker AMI build/hillclimbing ops (fastest launch → spawn → join) and offline profiler populating the frozen Machine Registry (`cpu_perf`, caps, NUMA/GPU geometry per instance/machine type) | G1 |

Wide: one cloud driver per provider for the autoscaler (a static no-op driver and AWS first); telemetry
exporters; built-in scheduler stages, one file each; SDKs.

Demo 2's "first exec" goes through F9.

### Shape

- Strongly consistent, per shard: the create record, the placement, the exit. Strongly consistent,
  global but slow-moving: worker membership and liveness (C0). Everything else is batched and may be
  stale: capacity, cache contents, autoscaler signals, quotas.
- The scheduler runs in the same process as its shard's log leader, so a placement is one more record in
  a batch that is being committed anyway.
- The 1M per second run needs more hardware than a development machine; correctness under leader kills
  and the per-stage latency breakdown do not.
- Job tiers (`spot.md`). The tier and the preemption outcome ride in the request's flags. A built-in
  filter stage keeps on-demand-tier requests off reclaimable workers; preference among the rest is the
  plugin's business. Quotas and metering are per tenant and tier.
- Reclaim (`spot.md`). A notice cordons the worker; the scheduler places everything on it as one batch;
  each sandbox is stopped and resumed elsewhere, smallest residue first, and one with nowhere to land
  stays stopped with its snapshot. With no notice, or when the bytes cannot leave in time, a sandbox
  restarts from its last committed pass. Completeness arrives here; M11 replaces stop-and-resume with
  live moves and buys speed.

### Decisions

1. Who may place on a worker: decided by the owner, 2026-11-28, "Shared, optimistic" (I had recommended
   leasing). Every shard sees every worker through stale telemetry and the worker's admission check
   arbitrates. Consequences:
   - No global lease table. The only global consistent state left is worker membership and liveness,
     which is package C0.
   - Collisions are handled, not prevented: the plugin already receives a seed, the shard's own
     reservations and a refusal list (`contracts.md` section 7), and a refused request is re-placed with
     that worker excluded.
   - A restore can go straight to its remembered worker from any shard.
   - Telemetry freshness now bounds quality. The null-worker run reports refusal rate, retries per create
     and p99 accept-to-placed as functions of telemetry age and shard count; those numbers are what
     justify keeping this model.
   Owner's reason: "shared has higher max throughput".
2. Consensus (owner): "adopt and wrap is probably easier". An existing Raft crate behind our own log
   interface; candidates are benchmarked in the request-log spike.
3. Create call (owner): returns when the sandbox is interactive. Interactive means the warden's control
   endpoint accepts an exec, and `spawn` reports it per item without waiting for its batch
   (`contracts.md` section 5).
4. Tenancy (owner): "build in quotas and whatnot immediately (the surface isn't crazy i hope)". Tenants,
   API keys, quotas and rate limits are in the first version; package C8. Quotas are among the data
   that may be stale, so enforcement is approximate with a bounded overshoot. A strict cap would need a
   strongly consistent counter per tenant; not assumed. The bound depends on how a quota is divided: a
   limit enforced separately by each of N shards is N times the quota. Working default: a small tenant
   has one home shard, where its quota is exact at no cost, and a large tenant's quota is split into a
   share per shard. Routing is then a function of tenant and request id (A:F18.2).
5. Autoscaler drivers & bootstrap (owner, 2026-11-29): generic hyperscaler adapters (static + AWS first,
   EC2 `CreateFleet` instant mode, NO ASGs; startup cloud-side state reconciliation; worker-pushed local
   metadata spot-notice adapters; quotas-first then demand-type launch choice; live AWS tests on tiny
   instances like `t4g.nano`/`t3.nano`) plus a 1:1 SSH bare-metal daemon adapter. Offline Machine Registry
   and minimal worker AMI hillclimbing live in `rvisor-infra-ami`; per-connection mTLS 1.3 X.509-SVIDs
   live in `rvisor-infra-svid`.
6. Durable tier for a manifest commit, carried over from M4. Still open.
7. Spot capacity, bursting & hotplug hooks (owner, 2026-11-28/29/30): three tiers (`on-demand`, `spot`,
   `batch`); two-ledger bursting (`guaranteed_free` vs `effective_free`), nested `job-<id>/warden` and
   `job-<id>/guest` cgroups, dedicated NUMA `sensitive` pool, Netfilter-style hotplug hook chains across
   scheduler/OOM/estimator/autoscaler (benchmarked for hook-count scaling and per-check overhead), and
   deterministic DES backtester + shadow mode at job + batched-heartbeat granularity.

### Hazards

- "At most one instance" rests on membership and leases, which is why C0 comes ahead of C3 and C6
  (A:F16.1). Demo 1's leader kills, plus a worker partitioned from the control plane.
- A retry that reaches another shard, or arrives after compaction dropped its request id, creates a
  second sandbox (A:F15.2, S:D13.2). Demo 1 with retries.
- Two resumes of one sandbox both run unless the shard in its id decides (A:F14.2). Two resume requests
  sent at once.
- A push delayed past a cancel has to find a tombstone, a newer leader term or a newer lease term
  (A:F16.2).
- A fence takes time, so a warden's deadline needs a margin under the granter's (A:F16.4).
- A `spawn` answered once per batch holds every create in it behind the slowest restore (A:F15.3).
  Demo 2.
- Reservations dropped when telemetry arrives, not by what it reflects, undercount, and the refusal
  rate that justifies shared placement rises (A:F17.2). Demo 1 reports it against telemetry age.
- WebAssembly has no read-only memory, so the plugin's worker table is a copy per call (A:F17.3). C4
  reports the copy cost at 20,000 workers.
- The collector meets the dedupe race as soon as it runs against a store where passes commit
  constantly (A:F12). Run the sweep during demo 6.
- A drain by stop-and-resume needs upload capacity, not spare machines, and a worker can only ship what
  its exposure bound allowed it to hold (`spot.md`). Demo 6.
- Nothing on a reclaimed worker's disk survives, its exit outbox included (`spot.md`). Demo 6 without a
  notice.

## M6: network stack and dataplane

Owner: a netstack equivalent inside the warden, immediately, with no host-socket stage first. These
packages start right after G1 in parallel with M2; M6 is where they are demonstrated together.
Mechanisms are in `contracts.md` section 10.

Demo:

1. In ubuntu-slim, `apt-get update`, install a package and `curl` an HTTPS site, through the warden's own
   stack and the worker switch. IPv4 destinations are reached from the sandbox's fixed local IPv4 address.
2. TCP throughput between two sandboxes on one worker and across two workers, against native and runsc.
3. Snapshot a sandbox with an open outbound TCP connection and resume it on another worker; the
   connection continues. Then switch the first worker off: the connection still gets its replies.
4. Clone a sandbox with a listening socket, an established connection and a task parked in `epoll_wait`
   on that connection: the listener survives, the connection is reset, and the parked task wakes.
5. Create sandboxes at a high rate on one worker and show that no host network namespace or veth is
   created and that network setup adds nothing measurable to create time.
6. Egress policy. Under deny-all nothing leaves. Under a domain rule a TLS connection to the allowed name
   works and one to another name on the same address is refused, including when the hello is split
   across segments. A warden that claims a wider policy is ignored. Restart the switch: flows and learned
   allowances are unchanged.
7. Two tenants: a sandbox of one cannot reach a sandbox of the other, and cannot tell whether it exists.

### Packages

Narrow:

| id | package | needs |
|---|---|---|
| T1 | stack evaluation: adapt Fuchsia's Rust stack core, build on smoltcp, or write our own. Measure TCP feature coverage, throughput, multi-core scaling and the pause to snapshot 10,000 connections. Kill criteria, written down before measuring: connection state in tables or an export with a measured pause; a schema-upgrade path inside the M8 framework; buffers as extents; multi-core scaling. Prior: smoltcp's README lists selective acknowledgement, timestamps and path MTU probing as not implemented | G1 |
| T2 | `rvisor-kernel-net` socket layer: TCP, UDP and ICMP sockets over the chosen stack, IPv4 and IPv6; translation of the local address onto the sandbox's egress block | T1, M2 file descriptions |
| T3 | unix sockets: stream, datagram, seqpacket, descriptor passing, the cycle collector | M2 file descriptions |
| T4 | route netlink, enough for libc address and route queries and `ip addr` | M2 file descriptions, an interface table |
| T5 | virtual NIC over shared-memory rings, with segmentation and checksum offload so large frames cross the ring | `rvisor-ring` |
| T6 | `rvisor-worker-switch`: forwarding by sandbox identity with the tenant-network check; encapsulation to other workers and edge nodes; segmentation and checksums of the inner TCP on the way out and coalescing on the way in; egress policy; the DNS proxy and names; rate limits. Sandboxes are registered by `rvisor-worker`, at spawn and again after a switch restart | T5; built against mocks of the location lookup (C1), tenancy (C8) and the alias directory |
| T7 | `rvisor-infra-edge`: stateless routing, ingress by destination address and egress return by (address, port), both through the location lookup; ICMP errors routed by the header they quote; resumable exec and PTY streams to the warden's control endpoint; the TCP proxy tier for shared addresses, if decision 6 keeps it | T6 |
| T8 | network state in snapshots: TCP state save and restore, clone rules, the epoll rescan after a clone | T2, M3 |
| T9 | TLS on ingress as in section 10: the warden runs the handshake with `rvisor-worker` as a remote signer; a TLS 1.3 record layer whose state (traffic secrets, record numbers, key updates) the warden can serialise; the per-port TLS setting in the spec | T2, T8 |
| T10 | egress blocks as in section 10: assignment by the group that owns the address, quarantine and growth in that group, the switch's check of the public source | C1, T6, T7 |

Wide: socket options, one file each; interface ioctls; netlink message types; `/proc/net` and
`/proc/sys/net` entries. gVisor's packet-level TCP tests in the checkout serve as the conformance oracle
for the stack.

### Shape

- T3 and T4 do not depend on the stack choice and many programs need them before they need TCP, so they
  go first.
- T1 decides how much of M6 is adaptation and how much is new code. If an adopted stack keeps its state
  in its own heap structures, snapshots need a serialising pass for network state while everything else
  is mapped tables.
- Socket buffers can be megabytes each, so they must be extents, not copied bytes, for snapshots to stay cheap.
- The mechanisms are in `contracts.md` section 10: addresses and the fixed local IPv4 address, location
  as a read of the shard's placement table, egress blocks assigned by the group that owns the address,
  registration by the worker, ingress, TLS, and dropped return fragments. What that section leaves to
  these packages:
  - Aliases are set through the API after create and stored per tenant (C8). Tunnels between regions
    are authenticated and encrypted.
  - The edge holds packets briefly while a lookup is in flight, or the first reply of a new flow costs a
    retransmission timeout.
  - A block is held only while the sandbox is placed, so connections through translation do not survive
    a stop. Quarantine costs addresses under churn (neon's arithmetic: 10,000 egressing exits per
    second, 64 ports, 60 s is about 600 IPv4 addresses).
  - State the switch learns per sandbox must survive a move and a switch restart. Two ways are on the
    table: the worker carries it and attaches it to the manifest as its own section, or the warden
    holds it as opaque tokens authenticated with a key it lacks. The implementer picks.
  - Under domain-only rules the DNS proxy strips encrypted-hello configuration from answers, and a
    learned address admits TLS on TCP with a matching server name and, optionally, HTTP on port 80 with
    a matching Host. A second name check in the switch, with bounded reassembly and a remembered
    verdict per flow, defends against a compromised warden and comes later.

### Decisions

Owner's answers, 2026-11-28:

1. Sandbox-to-sandbox networking "should Just Work", "pretty easy to do with a virtual network device
   that can address by sandbox uuid or something customizable like this". So each sandbox has an
   address derived from its id, plus names and aliases; reachability is scoped to a tenant's network.
   Open for the owner: as sketched, traffic between sandboxes is IPv6 and names only, so a program that
   speaks only IPv4 to its peers does not work between sandboxes (B:F3.3). Fly's private network makes
   the same choice. The alternative is an IPv4 allocation per tenant network.
2. Stack source: settled by T1's measurements.
3. Egress identity: "what do current sandbox providers do? i need more priors". Survey done
   (`egress-survey.md`); owner then chose "Yes, port blocks": a port block per sandbox on a shared public
   address, translated beside the sandbox so the state migrates with it, edge stateless.
4. Ingress: "TLS should be brokered at the worker level, but the warden can be the one that actually
   consumes the connection". The worker holds certificate keys and signs for the handshake; the warden
   runs the handshake and holds the session, which migrates with it; the edge terminates no TLS.
5. Packet filtering: "seems like an incremental thing for `rvisor-net`" (now `rvisor-kernel-net`). Later, in the network crate.

6. Shared-address ingress on port 443, beside an address per sandbox: wanted (owner, 2026-11-29: "will
   definitely need a proxy as something that the networking folks build, but otherwise we should be
   able to configure to be public ipv6 or dedicated url as well"). The proxy tier is in `contracts.md`
   section 10 and asked of the network swath in issue 101. What it costs (B:F4, S:D10.1, S:D3.2):
   - a balancer in front that keeps flows sticky, because consistent hashing alone cannot drain a node;
   - on every edge upgrade, a bounded drain and then a reset of each client connection;
   - a preamble carrying the client's address, on legs that arrive at a warden-owned endpoint outside
     the guest's port space;
   - client connections that never survive the loss of their edge node, or a region evacuation.

Not decided:

7. When an egress block is assigned, at placement or on the first outbound flow: by measurement, on
   address consumption against first-flow latency (`contracts.md` section 10, which also names the
   alternative, S:D1).
8. Homes (`fanout.md`): the alias directory and the source of certificate keys are in
   `rvisor-infra-api`; the group that owns tenant-reserved addresses is in `rvisor-infra-membership`.
   The location lookup is a read interface of the request log (C1).

### Hazards

- A worker that leaves must not strand the egress of sandboxes that moved off it, and its ports must not
  be lent twice (B:F1.1, B:F1.2, S:D1). Demo 3.
- A tenant's one reserved address has to be usable from any worker (B:F1.3, S:D1.4).
- A compromised warden can put any public source on a packet (B:F1.5).
- Policy or identity supplied by the warden lets the confined party allow itself anything (B:F2.1,
  S:D10.2). Demo 6.
- Learned allowances are lost at a switch restart or a move, and a clone of a template that cached an
  address is blocked until it resolves again (B:F2.2). Demo 6.
- A TLS hello with a post-quantum key share spans segments and a guest can split it further, so a
  per-packet name check is bypassed (B:F2.3, S:D10.2). Demo 6.
- A proxy that terminates the guest's TCP on the worker would make name checks exact and break
  transparent migration (B:F2.3, S:D10).
- The location answer needs the network id, or the cross-tenant check has nothing to check; a refusal
  that differs from silence tells a tenant what exists (B:F3.1). Demo 7.
- Sequential job ids show any tenant the fleet's create rate per shard (B:F3.1).
- The location lookup and the alias directory are required by the dataplane and owned by no package
  (B:F3.2, B:F18.3).
- An IPv4 mapping private to each sandbox breaks when programs pass addresses to each other (B:F3.3).
- A ticket key kept in tables leaks into stored snapshots, and nothing says where the worker gets
  certificate keys (B:F4.3, S:D11.2).
- An outside client can make the worker spend signing CPU outside the sandbox's accounting (B:F4.3).
- Guest traffic or a guest packet filter can lock out exec and PTY if they share the guest's port space
  (B:F4.4).
- The host's UDP segmentation slices the outer payload and writes no inner headers, so it cannot carry a
  64 KiB inner TCP frame through a tunnel (B:F5.3). Demo 2 across two workers.
- A task parked in `epoll_wait` on a connection that a clone resets is never woken; a waiter on a
  byte-range lock raises the same question (B:F5.4). Demo 4.
- An adopted stack with private heap state breaks the pause invariant and adds a second schema
  mechanism (B:F5.1). T1's kill criteria.
- A stored snapshot resumed twice would reuse a TLS key and record number.

## M7: fast platforms

The ptrace backend from G1 is for bring-up only. This milestone is where "native-plus" is won or lost.

Demo: one benchmark suite run on native Linux, runsc and rvisor, on x86-64 and arm64, with and without
KVM. Microbenchmarks: a `getpid` loop, pipe read/write, futex ping-pong, mmap/munmap, fork+exec+wait, a
page-fault storm. Applications: Python and Node start-up, `git clone`, compiling a project, a Redis and
an nginx load test, SQLite.

### Packages

Narrow:

| id | package | needs |
|---|---|---|
| K1 | KVM backend with the warden on the host: every guest syscall is a VM exit. Simplest correct KVM backend, and the baseline. It needs guest page tables per address space and, on arm64, a few guest kernel-mode vectors that take the trap and leave by hypercall. Memory slots are few and large and never follow blobs or faults; the package states the guest-physical layout and how a dirty frame from `take_dirty` maps back to an extent | G1 |
| K2 | warden in guest ring 0, so a guest syscall is an ordinary ring 3 to ring 0 transition with no exit. Two arrangements, to be chosen by measurement: (a) the ordinary hosted warden binary enters guest mode and exits only when it needs the host itself, as gVisor's KVM platform does; (b) a freestanding warden with its own scheduler and interrupt handling, with I/O crossing to the host over shared-memory rings. Either needs a host half that is not designed yet, so this is a design to write before it is a package | K1 |
| K3 | seccomp-trap backend for hosts without KVM: guest threads in stub processes, messages over shared memory, no ptrace. Two techniques from gVisor's systrap belong in it: both sides spin on shared memory before they sleep, and frequent syscall sites are patched into a jump to the trampoline | G1 |
| K4 | experiment, x86-64: handle syscalls in the guest's own process by rewriting syscall sites, with the warden's memory behind hardware memory keys. Much faster than K3. Guest and warden are then one trust domain, bounded only by the warden's outer jail and the host daemons' checks | K3 |
| K5 | vDSO, grown from the signal-return trampoline page that exists from G1: time and random calls without a trap; a periodic update of its data page under a sequence count, clamped so monotonic time never steps back; the page also carries the clone generation | M2 |
| K6 | x86-64 port: syscall numbers and user-visible layouts, the architecture crate, the platform backends, and the handlers for the legacy syscalls arm64 lacks, which sit with the other syscalls | G1; M2 for the handlers |
| K7 | benchmark suite and performance tracking on a dedicated machine | M2 |

Wide: per-syscall fast paths; huge-page mappings; per-architecture pieces.

### Rule H1

Kernel crates reach the host only through one host trait in the platform crate. That keeps the kernel
testable without Linux and keeps arrangement (b) of K2 reachable.

The rule first also made the kernel crates `no_std`, on the claim that K2 was impossible otherwise. The
claim was wrong: gVisor's KVM platform runs its ordinary hosted binary in ring 0
(`pkg/sentry/platform/kvm/bluepill_amd64.go:113-132`). Asked whether to drop the `no_std` mandate for the
first wave, the owner answered "Drop it" (2026-11-28). If measurement picks arrangement (b), `no_std`
comes back then, for every crate linked into the ring-0 image, the warden-tier crates included.

The trait the kernel crates see lives in `rvisor-kernel-core`. `rvisor-kernel-platform` holds only the
host-side backends (KVM ioctls, stub processes), which can never run in ring 0.

### Shape

- With KVM, K2 makes a guest syscall cost about what it costs on Linux itself; K1 pays a VM exit per
  syscall. In arrangement (a) every host call the warden makes becomes a VM exit instead.
- Without KVM, K3 handles each syscall on another thread in another process. On the fast path both
  sides spin on shared memory and no kernel switch happens; when one side has gone to sleep, gVisor's
  own comment puts the round trip at about 40 microseconds. K4 is the only route to near-native syscall
  cost there, and it gives up the process boundary between guest and warden.
- In arrangement (b) of K2 the warden schedules guest threads onto vcpus itself, so the task model there
  is green threads by construction, which would settle the task-model benchmark of G1 decision 2 before
  it is run. Arrangement (a) keeps host threads. That is one more reason the G1 wait interface has to
  stay swappable.
- Blob mappings: one descriptor per blob, kept by the warden (`contracts.md` section 4), so a fork into
  a new stub or a warden upgrade passes descriptors instead of resolving again. The worker image sets
  `vm.max_map_count`. Mapping count is an output of the fetch-unit benchmark (M4), not a reason to fix
  the fetch unit beforehand.
- One crate owns syscall numbers and user-visible layouts, organised per architecture. Today
  `rvisor-kernel-abi` and `rvisor-kernel-arch` both claim the numbers; settled with the crate map.

### Decisions

1. Rule H1. Decided 2026-11-28: no `no_std` mandate for the first wave (owner: "Drop it"). The
   one-host-trait half stays as a default the owner has not been asked about separately.
2. Whether to pursue K4 beyond an experiment. Not yet put to the owner. To be judged on K3-versus-K4
   numbers and a security review that accepts guest and warden in one trust domain; until then K4 is not
   for sandboxes that share a machine with other tenants.
3. Benchmark hardware: a Linux machine with KVM for each architecture.
   - x86-64: the owner has provided the x86-64 dev host (WSL2, nested AMD-V /dev/kvm): Ryzen 9 9950X3D,
     16 cores and 32 threads, 96 GB, RTX 5090. It runs Linux under WSL2 for now, with 80 GB and nested
     virtualisation, so `/dev/kvm` is present. Under WSL2 the GPU is only `/dev/dxg`, so GPU proxy work (M10) needs native Linux.
   - arm64: still needed, a Linux machine with KVM and a kernel of at least 6.10, for the dirty-page
     measurements.
4. Which host types are the target on AWS (bare metal, or virtualised instances with or without nested
   virtualisation). This decides how much K1 and K2 matter in practice; I have not verified what AWS
   currently offers.
5. Which ring-0 arrangement. Settled by the trap-cost spike (`README.md`). Arrangement (a) needs no
   `no_std` and no guest scheduler, but it is one address space run in two modes, a delicate trick, and
   unified GPU memory is flaky on gVisor's version of it (M10).

### Hazards

- H1 has to bind every crate linked into a ring-0 image, and the platform crate mixes the trait with
  host-only code (B:F6.1).
- K2 needs a host half that runs the vcpus, owns memory slots, maps blob files, tracks dirty pages and
  takes part in handover; none of it is designed (B:F6.2).
- Arrangement (b) needs a stack per task, interrupt-safe locking and cross-vcpu shootdowns (B:F6.3).
- `WRPKRU` is an unprivileged instruction, so memory keys do not confine code the guest generates
  (B:F7.1).
- Patched text in a snapshot ties it to a platform that has the trampoline, against rule H2 and moves
  between platforms. Patch a template before its snapshot or not at all (B:F7.2).
- Under K4 one compromised guest process corrupts kernel state for the whole sandbox, and an upgrade
  has to replace warden code in every process (B:F7.3).
- One host mapping per fetch unit is up to half a million for a 64 GiB sandbox at 64 KiB, in the warden
  and in every stub, and ranges from different opens of one file never merge (B:F8.1).
- KVM allows about 32,000 memory slots and changing one stalls every vcpu (B:F8.2).
- The pager cannot see mappings: unlinking a mapped blob frees nothing and the next resolve makes a
  second copy, so eviction does not hold its budget. The pager needs a pin set per sandbox, which
  wardens re-declare after a pager restart (B:F8.3). M4 demo 4, run against a size budget.
- The ABI differs by architecture (`epoll_event` is packed only on x86-64; arm64 has its own `O_DIRECTORY`
  and related values), and arm64 lacks `arch_prctl`, `dup2` and the other legacy calls (B:F9.2).
- A vDSO clock without periodic calibration drifts (B:F9.3).
- vDSO `getrandom` needs Linux 6.11 or 6.12 and glibc 2.41. The demo images' libc never calls it, so the
  vDSO generation bump proposed in M3 decision 1 reaches only newer guests (B:F9.3).

## M8: upgrading everything under live sandboxes

Owner's requirement: every component is upgradable while sandboxes run, and no binary stays stale because
a sandbox has not exited. Mechanisms are in `contracts.md` section 9.

Demo:

1. A sandbox prints a counter, holds an open TCP connection and a shared-volume lease. Its warden is
   replaced by a newer build, blue-green on the same host. The counter continues, the connection stays
   up, the lease holds. Report the pause against dirty table pages.
2. The newer build adds one column and changes one table layout. Snapshots taken on every earlier schema
   version still load.
3. A layout change shipped as add-then-switch: the new build adds the new column and writes both, and a
   canary goes back to the previous build before activation.
4. `rvisor-worker`, the pager and the switch are each replaced under running sandboxes, with the
   warden's jail on.
5. A rollout controller upgrades the wardens on many workers with a rate limit and health gates, and
   halts itself when a gate fails. Workers reclaimed during the rollout do not trip a gate.
6. A warden exits while its worker is mid-handoff, and the exit is not lost. A worker restarted in the
   middle of a warden handover finds both wardens and decides.
7. The new warden is killed at each step of a handover. Before it is told to go, the old warden resumes
   over untouched state. After, it is an ordinary crash. At no step do both run, and nothing is sent
   twice.
8. A clone from a template taken several schema versions ago meets the create target and shares its
   table pages with its siblings.
9. A GPU sandbox using unified memory has its warden replaced with no GPU checkpoint (M10 decision 13).

### Packages

Narrow:

| id | package | needs |
|---|---|---|
| U1 | schema registry and upgrade-step framework in `rvisor-warden-snapshot`. This is S1's registry from M3 grown, not a second one: a snapshot carries one schema epoch, a step is a function over the table set, steps are chained, and an added column reads as zeros | M3 |
| U2 | compatibility CI, S1's previous-build test grown: snapshot a workload corpus on the previous release, restore on head, run conformance; keep a stored corpus covering every historical schema version | U1 |
| U3 | blue-green handover by the commit rule of `contracts.md` section 9. It hands over base table images and the snapshot's table delta in memfds, the extent memfd, rings and sockets | M3; U1 for any schema change |
| U4 | activation by add-then-switch (decision 5): the activation state is recorded per sandbox in its manifest and distributed by the control plane | U1, M5 |
| U5 | worker self-upgrade: **side-by-side spawn + `AF_UNIX` (`SCM_RIGHTS`)** listener/hot-state handover (`Active → Upgrading → Active` with atomic `ACK` rollback), re-attaching to running wardens via hardcoded per-job host directory paths (`contracts.md` sections 5 & 9); hermetic cutover benchmark comparing side-by-side `SCM_RIGHTS` vs `systemd FDSTORE` vs `execve` + `memfd`; one append-only journal for the exit outbox and tombstones; boot-time update, where a bundle older than N-1 replaces itself before joining (`spot.md`) | G1 |
| U6 | `vN`-versioned warden builds as signed blobs (exact monotonic integer `vN` on all binaries): an index blob over capped data blobs, assembled, verified and then executed; workers cache several builds and new jobs immediately pick up newly landed `rvisor-warden` `vN` via CD | M4 |
| U7 | rollout controller in `rvisor-infra-autoscaler`: which build a new sandbox gets, rate limit, health gates, halt, a limit on concurrent upgrades per machine, per-tenant `maintenance` events. It does not read reclaimed workers as failures of the build being rolled out (`spot.md`) | M5, U3, U6 |
| U8 | template upgrade: when a build becomes current each template is upgraded once and stored as new table images, and the registry maps the template to its current-schema manifest. One-off user snapshots upgrade at load | U1, C7 |

Wide: an upgrade step and round-trip test per schema change, for as long as the project lives; restart
and kill tests per daemon; a survives-handover test per subsystem.

### Shape

- U3 is the Resume restore path from M3 with descriptors passed instead of blobs fetched, so M8 is mostly
  discipline and test machinery rather than new mechanism.
- The commit rule, the copy of dirty table pages and when an upgrade may not start are in `contracts.md`
  section 9. Left to these packages: both wardens wait for the worker, and a restarted worker finds both
  and decides; the dirty pages are copied out and in, so the pause counts them twice; a new warden may
  not take a latched device event before commit; admission keeps headroom for the page tables and stubs
  that exist twice during a handover.
- What `rvisor-worker` rebuilds after a restart: certificate keys are a cache, and new handshakes stall
  while it is down; a GPU is treated as dirty and scrubbed before assignment unless a persisted mark
  says clean.
- Upgrade by turnover (`spot.md`): on reclaimable pools the cheapest worker upgrade is none. New
  machines start on the current bundle and old ones drain or are reclaimed; in-place replacement stays
  for long-lived workers and urgent fixes. No upgrade starts on a worker that has a reclaim notice.
- The real cost is permanent: every later change to a kernel table carries a migration and a test.

### Decisions

1. Compatibility promise: stored snapshots load on any later build forever, through the chain of steps
   (recommended), or only for a bounded number of releases with an offline converter beyond that.
2. Sign warden builds and verify on the worker (recommended; cheap now, awkward to add later).
3. Rollout policy built in first (recommended), or a third plugin type beside scheduler and autoscaler.
4. Upgrade pause: no target promised yet; measured at 256 MiB, 4 GiB and 64 GiB.
5. Activation rule: add-then-switch, or the simpler roll forward only (`contracts.md` section 9). Chosen
   when U1 is built. Under add-then-switch, a change that is not an added column ships an explicit
   downgrade step.

### Hazards

- If the new warden resumes before it is committed and then fails, the old one reuses TLS record numbers
  under the same key and processes ring contents twice (B:F10.1, S:D11.1). Demo 7.
- A privately mapped table cannot be handed over by descriptor; only its base passes (B:F10.2,
  S:D11.3). Demo 1's pause report.
- Background work at the freeze (an uploading snapshot, a peer pull, stack timers) has no owner during
  a handover (B:F10.3).
- A change that moves a field between two tables needs a step over the table set, not one per table
  (B:F10.4). Demo 2.
- A template on an old schema has its changed tables rewritten privately by every clone, on the create
  path (B:F10.4). Demo 8.
- "Reads new, writes old" is a wire-format rule. Live tables are the snapshot format, so a build cannot
  keep writing a layout it does not have (B:F11.1). Demo 3.
- Activation read from a live fleet-wide flag, instead of from the sandbox's manifest, can disagree
  with what the sandbox was written under (B:F11.2).
- The scheduler sees only the 192-byte request record and cannot filter on manifest fields (B:F11.3,
  S:D13.1).
- "Holds no sandbox-critical state" is too strong for tombstones, the exit outbox and the GPU scrub
  queue unless each has a stated way back (B:F12.1). Demo 4.
- A jailed warden cannot connect to a restarted daemon by path, and "rediscovery" names no mechanism
  (B:F12.2). Demo 4.
- A warden binary is larger than the blob cap (B:F12.3).
- A standby warden that issues a device ioctl or takes a latched event before commit leaves nothing to
  roll back to (S:D4.5). Demo 9.
- The handover is claimed by two crates, `rvisor-warden-snapshot` and `rvisor-warden-control` (B:F18.4).

## M9: shared volumes

Owner's decisions: concurrently running sandboxes can share a writable volume, with close-to-open
consistency. Protocol in `contracts.md` section 8.

Demo:

1. Two sandboxes on different workers mount one volume. A writes a file and closes it; B opens it and
   reads what A wrote, including when A created the file under a directory lease.
2. Uncontended writes under an exclusive lease run at local-filesystem speed, SQLite included. Report
   against the local extent filesystem and against a managed NFS service.
3. B opens for writing a file A holds exclusively: the lease is recalled, A publishes, B proceeds. With A
   partitioned away, A's late publish is rejected by its stale epoch.
4. Snapshot and fork a volume while writers are active. The snapshot is a fork of committed state at a
   log position and takes constant time. With the quiesce option it recalls leases first and takes time
   proportional to dirty data.
5. A sandbox holding leases and unpublished data is migrated; nothing is lost and nobody notices.
6. A volume whose base is a bucket prefix, imported lazily, with an explicit export back. An object
   overwritten under a lazy import gives an I/O error, never torn data.
7. SQLite in rollback-journal mode on one volume from two sandboxes stays consistent, with `synchronous`
   on and off. In write-ahead-log mode the second sandbox fails loudly.
8. Unpack a large package tree (tens of thousands of small files) in reasonable time.
9. Garbage collection runs, its grace period elapsed, over a volume whose published files no snapshot
   references. Nothing is lost.
10. A sandbox with deny-all egress mounts a volume.
11. A lease holder is killed: a contender proceeds within seconds. A holder publishing gigabytes on a
    recall keeps its lease while it reports progress.

### Packages

Narrow:

| id | package | needs |
|---|---|---|
| V1 | `rvisor-infra-volume`: the per-volume state machine of `contracts.md` section 8 on the replicated log: namespace, inodes, leases with epochs, locks, sessions, snapshots, and the tree stored as index blobs | M5 log |
| V2 | `rvisor-warden-volume`: the mount type, lease cache, local writes and local locks under a lease, the publish and revalidate rules, recall with progress reports, a new session whenever the old one is gone | M2, M4 |
| V3 | directory leases and batched namespace publish, for small-file workloads, by the rules of section 8 | V1, V2 |
| V4 | compaction: rewrite fragmented files into cap-sized blobs, as a conditional swap in the state machine on per-extent versions. Garbage-collection roots: at mark time the registry asks the volume service for current root ids and the blobs of the unflushed tail | V1, M4, C7 |
| V5 | bucket-backed base: import a prefix as external object ranges pinned by version id, or by ETag where the bucket has no versions; the pager checks every external resolve against the mounts the worker registered for that sandbox and keys cached external objects by tenant; export first copies in any external range another live root still reads | V1, M4 |
| V6 | quotas, ownership mapping across sandboxes, tenancy | V1 |
| V7 | benchmarks: sequential and random I/O, small-file and metadata-heavy workloads, against local and managed NFS | V2 |
| V8 | volume relay in `rvisor-worker-pager`: the warden's volume calls arrive on a ring; the relay holds the connection to `rvisor-infra-volume` with the worker's credentials, vouches for the job id and allows only the volumes named in the sandbox's spec | V1, `rvisor-ring` |

Wide: POSIX filesystem conformance cases; bucket adapters. Deferred: an NFS client in the warden.

### Shape

- V3 decides whether shared volumes are usable for real development workloads. Without directory leases
  every file create is a round trip to the metadata service.
- V1 reuses the replicated log from M5, so M9 cannot start before that library exists.
- Transport through the relay, sessions, recall timing, the tree as index blobs and the publish rules
  are in `contracts.md` section 8. Consequences for the packages: M9 does not depend on M6; nothing is
  published ahead of a pause; unlock publishes whatever `fsync` means on that volume; and a recall that
  arrives after a move is answered by the target, which pulls that file's unpublished extents first.

### Decisions

1. What `fsync` waits for. Remote durable storage: safe against losing the worker, costs an upload per
   fsync. Local disk with upload in the background: fast, but a worker lost between fsync and upload
   loses acknowledged data. Recommended: remote by default, local as a per-volume option. This is the same
   question as which tier makes a manifest commit durable.
2. Volumes are regional; no cross-region mounts at create time. A sandbox moved to another region keeps
   its mount through the relay on its new worker, over the wide-area link (M11 decision 1).
3. Scale targets (volume size, file count, concurrent mounts): measured, not promised yet.
4. Open for the owner: what close-to-open means in practice (B:F14, B:F15).
   - SQLite in write-ahead-log mode cannot be shared between sandboxes, as on NFS. Rollback-journal
     mode works.
   - A file created under a directory lease is visible to another sandbox at close because that
     sandbox's lookup recalls the lease.
   - Durability is at `fsync`, not at `close`. A revoked lease discards closed files that were never
     synced, like any write-behind cache.
   - Two sandboxes appending with `O_APPEND` can overwrite each other, as NFS warns.
5. Two writers inside one 4 KiB extent. Last publish wins per extent, which loses bytes only one of them
   wrote; NFS does not. Extents carry a version for compaction in any case (`contracts.md` section 8),
   so the choice is to document the loss or to have the client rebase a publish against a stale version.

### Hazards

- A live volume's blobs are referenced from a state machine and sit under no collection root, so a
  sweep deletes published data and an evacuation leaves it behind (B:F13). Demo 9.
- An upload that skips a blob because it already exists races the sweep, unless the existence hit
  refreshes the blob's age (B:F13; a rule for C7).
- A writer that unlocks without fsync leaves its pages local and the next lock holder reads stale data
  (B:F14.1). Demo 7 with `synchronous` off.
- POSIX byte-range locks belong to the process, not to the open file (B:F14.2).
- A shared write-ahead log corrupts silently unless the shared mapping is refused (B:F14.3). Demo 7.
- An absolute size in `publish` lets the later publisher cut off the other's data (B:F14.4).
- Lease and recall timers need a grace extension after a change of leader (B:F14.5).
- Without local locking under an exclusive lease, every SQLite lock is a commit (B:F14.5). Demo 2.
- A snapshot that does not recall leases misses unpublished data, and one that does is not constant
  time (B:F15.1). Demo 4.
- Directory leases need inode numbers for local creates, a rule for nested directories, and recall on
  lookups by others (B:F15.2). Demo 1.
- Opposed renames under two directory leases deadlock unless a service call counts as a blocking point:
  no local directory lock is held across one, and a rename across directories is one operation at the
  service (B:F15.2).
- Over the guest's own stack the volume stream is cut by deny-all egress and by a guest that takes its
  interface down, and the service is reachable from guest sockets (B:F16.1, S:D7.1, S:D7.2).
  Demo 10.
- One timeout doing two jobs: set long enough for a move's pause it stalls every contender behind a
  crashed holder, and fixed at seconds it revokes a live holder in the middle of a publish (B:F16.3,
  S:D7.4). Demo 11.
- A partitioned former instance and the moved one must never both hold a session; a new session that
  states its placement epoch fences exactly (S:D7.3). Demo 5.
- An external object range is a guessable name and the pager is shared by every tenant on the machine
  (B:F17.1).
- "The version pins the content" is true only on versioned buckets, and export onto the same prefix
  overwrites objects that snapshots still read (B:F17.2). Demo 6.
- Compaction that publishes with last-publish-wins overwrites a concurrent write (B:F17.3).

## M10: GPUs and passthrough devices

Owner's requirements: "gpus and other device i/o", "mig out of the box would be nice", memory snapshot
"with and without gpu", and the container is still running after a snapshot.

### Evidence, gathered 2026-11-28

gVisor at the pinned commit, read by me (`pkg/sentry/devices/nvproxy`, about 8,100 lines of Go):

- It proxies `ioctl` and `mmap` on `/dev/nvidiactl`, `/dev/nvidia#` and `/dev/nvidia-uvm` to the host
  driver. Nothing is emulated.
- The ioctl ABI changes between driver releases, so it carries a tree of driver versions (535 to 615)
  with struct tables per version, about 700 table entries, and a parity test against the driver source.
- Capabilities: compute, utility, graphics, video. The first two are on by default.
- Its source says "nvproxy currently does not support MIG" (`frontend.go:1665`); its guide lists
  `/dev/nvidia-caps/*` as unsupported and calls `cudaMallocManaged` flaky on its KVM platform.
- GPU checkpoint runs NVIDIA's `cuda-checkpoint` binary inside the container on every CUDA process
  before the pause and again after restore. Restore requires identical GPU hardware
  (`save_restore.go`, `CheckDevicesRemappable`). Its guide says this is unsupported on arm64.
- For memory the application asks the driver to pin, it pins the pages itself and hands the driver a
  mirror mapping (`pinOSDescriptor`, `frontend_unsafe.go`). `/dev/nvidia-uvm` mappings go through a
  precise-offset mmap path (`uvm_mmap.go`), and unified memory is initialised with the driver's
  multi-process sharing flag (`uvm.go`).
- Descriptors restored from a checkpoint have no mapping context, because the map ioctl is not run
  again (`frontend_mmap.go:67-69`). That is all the comment says. An earlier version of this file read
  it as "mapping contexts are one-shot", which was wrong.

gVisor, read during the triage of the reviews (`triage/new-sketches.md`), not by me:

- Device ioctls are issued in the sentry on private copies of their parameters, never inside a stub
  (`frontend_unsafe.go:40-41`, `uvm_unsafe.go:28-29`). Stubs only map.
- It maps one device descriptor twice, into the sentry and into the application
  (`frontend_mmap_unsafe.go:36-51`, `frontend_mmap.go:118-120`). What is once per descriptor is the map
  ioctl (`frontend.go:672-673`).
- It reads unified memory through the driver's own ioctls (`uvm_unsafe.go:42-89`).
- It takes its kernel out of pause to run the checkpoint (`control/state_cuda.go:57-66`) and parks
  threads that fault on mappings the checkpoint released (`kernel/task_run.go:339-347`).

Neon reviewed this milestone and M11 three times on 2026-11-28 (`milestones-review-neon-1.md`,
`milestones-review-neon-2.md`, `milestones-review-neon-5-new-sketches.md`). What stood up to the triage is
folded in below. Claims about driver internals that nobody checked are marked as such.

NVIDIA's cuda-checkpoint README and CUDA driver API reference, as reported by fetch subagents (I have
not re-read the pages):

- Needs driver 550 or later. 570 adds a driver API with the same functions as the tool
  (`cuCheckpointProcessLock`, `Checkpoint`, `Restore`, `Unlock`) and process trees through CRIU. 580 adds
  restore onto a different GPU. 595 adds ARM. 610 adds one kind of CUDA IPC memory.
- A checkpoint blocks the process's CUDA calls, lets submitted work finish, copies device memory into
  host memory and releases the GPU. Restore re-acquires GPUs and copies the memory back.
- The tool does not suspend CPU threads, and its CRIU example checkpoints first and dumps second. The
  lock call takes a timeout and leaves the process running if it expires. A process is not kept healthy
  after a failed checkpoint.
- Restore can remap GPUs by UUID. The target must be the same chip type and have enough memory.
- Unified (UVM) memory is not supported. MPS and multi-GPU processes are not mentioned.
- MIG is not supported. NVIDIA/cuda-checkpoint issue 42 (open since 2025-12-17): checkpoint fails on a
  MIG-enabled A100; a maintainer wrote on 2026-11-21 that users cannot enable it and that support is
  planned for a future release. So a sandbox on a MIG slice cannot be snapshotted with GPU state today.
- A custom-storage variant lets the caller copy the device memory out itself. The memory is mapped as
  device pointers into the calling process's own CUDA context, the caller copies it and then calls
  `cuCheckpointOperationComplete`. The caller must keep its primary context on every device the target
  uses. A process cannot do this for its own memory. The calls are in the CUDA 13.5 reference and
  absent from 13.3.1; the driver branch that carries them is not confirmed.

### Demo

1. `nvidia-smi` inside a sandbox shows only the GPU it was assigned.
2. A PyTorch inference loop and a training step on CUDA. Report throughput and latency against native
   and runsc.
3. Two tenants on two MIG slices of one card. Neither sees the other's slice.
4. Snapshot a sandbox with a model loaded on a whole card (a MIG slice cannot be checkpointed today). It
   keeps running. A clone starts on another GPU of the same model and serves. Report the pause and the
   clone's start time against GPU memory in use.
5. A snapshot of a sandbox holding state that cannot be checkpointed (unified memory, a graphics
   context, a MIG slice) is refused with a reason, before any checkpoint call, and the sandbox is
   unaffected.
6. Kill a sandbox mid-computation: the GPU is released, scrubbed and health-checked, and the next tenant
   can read nothing of it.
7. The scheduler places by GPU class across mixed workers and the autoscaler grows one GPU class.
8. Replace the warden of a GPU sandbox that uses unified memory. No GPU checkpoint, and the pause is
   that of any warden upgrade.
9. A guest thread rewrites an ioctl's parameters while the call is in flight. The driver sees only what
   the warden validated.

### Packages

Narrow, in build order:

| id | package | needs |
|---|---|---|
| D11 | GPU platform confirmation, standalone and first; it needs no rvisor code. Run a CUDA program that initialises unified memory and launches a kernel under runsc on systrap as the existence proof, then under a prototype in which a separate process issues the ioctls. Report the trap cost, the process hop per ioctl, whether a mapped device descriptor passed to another process can be mapped again, and the checkpoint questions of decisions 10 and 11 | GPU hardware on x86-64 Linux |
| D12a | device broker core in `rvisor-warden-gpuio` (decision 13): the per-sandbox process, its operations, the parameter arena at a fixed address, a small thread pool for ioctls that block | D11 |
| D1 | passthrough framework in `rvisor-warden-gpu`: proxied character devices; per ioctl, copy in to private memory, validate and translate, issue through the broker, copy out; broker descriptor numbers in the side table; an ioctl allowlist per capability | M2, D12a |
| D2 | device memory in the guest: the device source of `Platform::map` (`contracts.md` section 2), per platform; tracking of ranges the driver pins, by the pinned-extent rule of section 3 | D1 |
| D3 | NVIDIA ABI tables per driver version; tracking of the driver's object tree (clients, devices, handles) for clean-up and restore; guest-visible minors and device instances numbered from 0 and every enumeration call filtered to what the sandbox was assigned | D1 |
| D4 | `/dev/nvidia-uvm`: address-space registration and unified memory. The mapping address has to equal the offset in the process that calls `mmap`, so each guest address space needs its own host process. The broker opens the device with the driver's multi-process sharing flag, the stub's injection thread maps it, and guest buffers that live in device or unified memory are read through the driver's own ioctls or the broker's mapping | D2, D3 |
| D5 | driver userspace as a blob layer per driver version, mounted at spawn with the device nodes | M2, M4 |
| D6 | worker GPU inventory: enumerate cards, slices and driver version; assign, account, release on exit; scrub and health-check a card or slice before the next tenant gets it, treating it as dirty unless a persisted mark says clean; telemetry; a host device cgroup on each broker, so that a compromised warden or broker cannot open another tenant's card | M5 worker |
| D7 | MIG: instance ids, capability device minors, the `/proc/driver/nvidia/capabilities` tree, slice assignment, UUID pairs for restore onto another card, the proxy paths that differ under MIG | D3, D6 |
| D8 | GPU snapshot, in the order given under Shape; clone and resume restore with a GPU remap by UUID | M3, D2, D3 |
| D9 | GPU class in the shape class: the API front fills it from a registry cache keyed by manifest digest, and it interns the exact card model, configuration, slice profile and driver version; a built-in filter stage; sticky restore that honours them | M5 |
| D10 | benchmarks: proxy overhead including the broker hop, snapshot pause and clone start against GPU memory, against native and runsc | D3, D8 |
| D12b | broker re-attach: standby attach, commit and detach for warden upgrades; teardown when the last attached warden goes away | D12a, M8 (U3) |

Wide: one handler per ioctl that needs more than table-driven translation; one ABI delta per driver
release, for as long as the project lives; NVML and `nvidia-smi` behaviour; graphics and video
capabilities. Emulated devices (tun, fuse, loop) are kernel-crate long-tail work and not part of this.

### Shape

- The host driver does the work and the warden translates and filters. That makes a proprietary host
  kernel driver, reachable from the guest through a filter, the largest attack surface in the system.
  Mitigations: the allowlist, GPU hosts as their own worker class, no card shared between tenants except
  as MIG slices.
- Device memory and unified memory are tied to a host process's address space, so `Platform::map` has a
  second source for device ranges (`contracts.md` section 2).
- Platform. GPU sandboxes run on K3, called the stub-process platform below because each guest address
  space is its own host process, with the split gVisor uses and the broker in the sentry's place.
  Device ioctls are issued outside the stub from private memory: the warden copies in and validates,
  the broker issues, the warden copies out. No guest-writable byte is ever an ioctl argument. Device
  mappings are made inside the stub by its injection thread, which may only `mmap` and `munmap`.
- K1, host-mode KVM, is second. Ordinary CUDA opens `/dev/nvidia-uvm` but does not map it; only unified
  memory (`cudaMallocManaged`) does. So plain CUDA runs on K1, as it does on gVisor's KVM platform, whose
  guide says only `cudaMallocManaged` is flaky there. For the ring-0 platform (K2) I have no design.
- The driver's userspace libraries must match the kernel driver's version and are loaded in the
  snapshotted process. A GPU snapshot is therefore tied to the driver version it was taken on, which
  cuts across the M8 promise that a snapshot loads on any later build.
- GPU memory is neither copy-on-write nor lazily faulted. A snapshot pauses for a copy out and a copy
  back of the GPU memory in use, and every clone copies its GPU memory in before it runs. The 200 ms
  target does not apply to templates holding GPU state.
- Snapshot order (D8), with the default checkpoint:
  1. Container running. A helper the warden runs in the sandbox locks every CUDA process, with a
     timeout. When every lock has returned, the proxy turns on a gate that holds ioctls creating
     contexts, unified memory or graphics state, and checks the state it tracks. The helper's own
     checkpoint and restore work passes the gate. If anything cannot be checkpointed the helper
     unlocks, the gate opens and the snapshot is refused.
  2. Pause every process that is not a CUDA process. Checkpoint each CUDA process with its threads
     runnable. A thread that faults on a mapping the checkpoint released is parked, not signalled.
  3. Stop the world. Copy driver-pinned ranges. Take the ordinary snapshot.
  4. Restore and unlock each CUDA process, release parked threads, resume everything. A clone or a
     resume runs this step from the restored image, so the parked state and the headroom below live in
     tables.
- Checkpoint memory. With the default checkpoint the copy lands in guest memory. From lock to unlock the
  sandbox's memory limit is raised by the device memory the proxy's object tree shows in use, and by no
  more. The headroom is a table field, so clones inherit it and drop it at their own unlock, and no
  thread has to be identified.
- The driver writes to pinned guest pages behind the page tables. Without the pinned-range rule in
  `contracts.md` section 3, those writes land in a frozen snapshot extent or go missing from a move.
- A host device ioctl in flight is not restartable, so a freeze for a snapshot waits for it. A fence at
  a lease deadline waits for nothing (M11). Poll readiness from the driver is edge-triggered and is
  latched in the broker.
- MIG. Two MIG tenants share `/dev/nvidia0` and `/dev/nvidiactl`, so what holds them apart is the
  driver's capability check, the device cgroup on the capability device nodes, and the proxy's
  filtering.
- GPU fleets are mostly x86-64 (to my knowledge; not checked), so M10 needs K6.
- Needs GPU hardware, and a card that supports MIG for D7.

### Decisions

1. GPU snapshots across driver upgrades. Recommended: templates are rebuilt on the new driver, and a pool
   of workers stays on the old driver until stored user snapshots on it expire.
2. Sharing: whole cards and MIG slices only; no time-slicing or MPS between tenants. Recommended.
3. MIG geometry: fixed per worker class and chosen by the autoscaler (recommended), or repartitioned on
   demand.
4. Capabilities: compute and utility first. Graphics and video later; a sandbox using them cannot be
   snapshotted with GPU state.
5. Vendors: NVIDIA only for now.
6. ABI tables: generate struct layouts and parity tests from NVIDIA's open kernel-module headers per
   release. The handlers stay hand-written, as in gVisor: headers do not say which fields are user
   pointers, array lengths, file descriptors or object-tree edges (neon's second review, finding 20).
7. Crate names: the proxy stays `rvisor-warden-gpu`, and the device broker's crate is
   `rvisor-warden-gpuio` (owner, 2026-11-28, renaming it from `rvisor-warden-broker`: "too
   non-specific"). The broker is its own crate, not part of the proxy's, so that the one binary that
   cannot be replaced freely carries no driver ABI. My earlier suggestion of `rvisor-warden-device` for
   the proxy is dropped: the owner named both crates `gpu`.
8. Hardware for development and benchmarks.
9. Restore and move targets match the exact card model and configuration, not only the chip type, until
   restore across variants of one chip has been tested. Neon claims it breaks; unverified.
10. Pause during the GPU copy (owner, 2026-11-28: "standard procedure is to pause the container while
    copying over gpu stuff"). The whole container is paused for the copy, not only its CUDA processes.
    Open for the owner: the pause cannot be total for the CUDA processes themselves (S:D6.1). The
    driver's checkpoint runs on threads inside each CUDA process and lets submitted work finish,
    callbacks included. NVIDIA's documented order is to checkpoint with the process running and freeze
    afterwards, and gVisor takes its kernel out of pause to run the checkpoint. Freezing every thread of
    a process but one, and expecting that one to get through the process's own locks, is unsound. The
    nearest workable thing is the order under Shape: every process that is not a CUDA process is paused
    for the copy; the CUDA processes' threads stay runnable, with their CUDA calls blocked by the
    driver's lock; then a full stop for the ordinary snapshot. A literal pause may be reachable with the
    custom-storage calls, where our helper does the copy; D11 tests whether the target's threads have to
    run between the checkpoint call returning and `cuCheckpointOperationComplete`.
11. Where the checkpoint's copy goes (owner, 2026-11-28: "ram used by gpu checkpoint should be
    allowlisted or something; either that or we should retrofit `cuda-checkpoint` to write into our own
    channels directly instead of going through one layer of caching"). Both; my sketch:
    - Baseline: the headroom under Shape. Works on any driver with the checkpoint API.
    - Open for the owner: an allowance is not enough where a host has less RAM than GPU memory
      (S:D6.3). AWS g5.xlarge and g6.xlarge have 24 GiB of GPU memory on 16 GiB of RAM (from
      memory, not checked). The headroom pages are guest anonymous memory whose backing the warden
      owns, so they spill to local disk or straight to the upload path as they fill, with a bounded
      window resident. Admission then reserves a checkpoint budget per host and snapshots queue for
      it, instead of reserving RAM per sandbox.
    - Direct, later: our own helper on the custom-storage calls. The driver maps the target's GPU
      memory into the helper's own CUDA context and the helper copies it into a sink the warden serves,
      backed by extents outside the guest's memory accounting. Those extents are an ordinary extent
      tree in the manifest's reference list. The helper starts with the sandbox and keeps its context,
      so the GPU memory that context takes is taken up front and counted. The sink does not exist yet
      and is the real design work.
    - D11 also reports: whether custom storage works on a card that is 95 percent full, what the driver
      frees at unlock, and how much of the copy stays in the process's heap after restore.
12. GPU platform (owner, 2026-11-28, on CUDA possibly not running on host-mode KVM: a provider the owner
    knows first-hand switches GPU workloads "to a custom qemu-like thing to capture syscalls, we'll have
    to see what custom witchcraft we can cook to make this happen"). So GPU sandboxes may run on their
    own platform backend, chosen by shape class. Proposed answer: the stub-process platform with
    gVisor's split, as under Shape, which D11 confirms rather than searches for. Candidates dropped:
    - Device ioctls executed inside the guest's stub: their arguments are guest-writable
      (S:D5.1).
    - KVM with one monitor process per guest address space: it works, but it is one VM per guest
      process with a VM exit and a process hop per syscall, for no gain a GPU workload cares about
      (S:D5.2).
    - A monitor built on VFIO: that puts the device in a guest running NVIDIA's kernel driver, and our
      guest kernel is the warden, which cannot load it.
13. Warden upgrades under a GPU sandbox (owner, 2026-11-28: "Device broker process", over
    checkpoint-and-pause). A small per-sandbox process holds what cannot be handed from one warden to
    the next, and outlives wardens. My sketch, reviewed once (S:D4):
    - Why U3 alone is not enough: unified-memory mappings die with the address space that holds them,
      an ioctl in flight belongs to the process that issued it, and on the stub-process platform the
      stubs belong to the old warden. Falling back to a GPU checkpoint means a pause and is unavailable
      with unified memory or MIG.
    - It holds the host device descriptors; on the stub-process platform, the stubs and the descriptor
      table they share; latched poll readiness; the threads blocked in ioctls in flight; and which
      warden is active.
    - It does not hold the proxy. ABI tables, filtering and the object tree stay in the warden, in
      tables, so they snapshot, and driver ABI churn lands in a binary that upgrades freely. It keeps no
      mirror mapping beyond the ioctl that pins: what persists is the pin on pages of the extent memfd,
      which is handed to the next warden anyway.
    - Operations: open and close a device node; issue an ioctl (descriptor, request, offset in a shared
      arena); map and unmap in itself; receive a descriptor and return its number, and send one back;
      create and destroy a stub, handing back a pidfd and its channel; arm and take a poll latch;
      attach as standby, commit, detach.
    - It knows no driver ABI. The arena is mapped at an address the protocol fixes, so the warden
      writes parameter blocks with final pointer values. A descriptor embedded in parameters is a
      broker descriptor number; one returned by the driver lands in the broker's table and the warden
      reads its number out of the result.
    - Lifecycle. The broker tears down when the last attached warden goes away. In an upgrade the new
      warden attaches as standby before the old one detaches, and may not issue ioctls or take latched
      events until commit (M8's commit rule). A warden crash with no standby ends the sandbox. The
      worker scrubs the card before reuse; if the worker is down, the card stays marked dirty.
    - A warden upgrade is U3 plus that attach. No GPU checkpoint, so it works with unified memory and
      on MIG slices.
    - The broker is the one binary that can go stale. Replacing it needs a GPU checkpoint and pause, or
      a maintenance deadline where checkpointing is unsupported. It is kept to a few hundred lines and
      a versioned protocol, and is one more crate allowed `unsafe`.
    - Cost. On the stub-process platform it is not free: installing a descriptor into the shared table,
      creating a stub and learning that a stub died all cross to the broker, and each device ioctl gains
      a process hop. Nothing is added per syscall or per fault. Under host-mode KVM the broker need not
      own the VM if a new warden can map handed-over device descriptors again, which gVisor's code
      suggests and D11 tests.
    - Trust. The device cgroup is on the broker, and the warden opens no device. The warden is trusted
      to filter: against a compromised warden a MIG tenant has what a container on a bare host has, the
      driver's capability check. That was equally true when the warden held the descriptors.
14. Forced moves and evacuation of a sandbox whose GPU state cannot be checkpointed: M11 decision 9.

### Hazards

- An ioctl issued inside a stub has guest-writable arguments: another guest thread rewrites them
  between the warden's validation and the driver's read (S:D5.1). Demo 9.
- With the broker as the stubs' parent, the warden cannot read stub memory with `process_vm_readv` under
  the Yama restriction (S:D4.1).
- Stubs share the broker's descriptor table, so device descriptors are present in every stub. They must
  be unusable there: no guest thread's filter admits `ioctl`, and neither does the injection thread's
  (S:D4.2).
- Parameter blocks nest pointers and embed and return descriptors (S:D4.3). One debug control is
  bounded at 1 GiB instead of 1 MiB; refuse it at first.
- An allowlist or any other ABI knowledge in the broker goes stale with each driver release, in the one
  binary that cannot be replaced freely (S:D4).
- "Re-attach after a warden restart" and "clean up when either side dies" contradict each other unless
  teardown is at the last detach (S:D4.5). Demo 8.
- A gate that holds ioctls before the lock can hold one that a CUDA call in flight needs, and the lock
  then never returns (S:D6.2).
- A failed checkpoint leaves the process unhealthy, so a refusal has to come before the checkpoint call
  (S:D6.2). Demo 5.
- A clone restores with the copied GPU memory in its address space and is killed at its limit unless
  the headroom is in tables (S:D6.3). Demo 4.
- Exempting memory by thread identity is bypassable, since a hostile process controls its own library
  (S:D6.3).
- The helper's own CUDA context may need GPU memory and fail on a full card (S:D6.4; cannot tell).
- GPU checkpoint extents referenced from opaque device state would be invisible to garbage collection
  (S:D6.4).
- A guest fork after a pin shares the pinned extent, and the parent's next write copies the parent away
  from the pages the driver holds (S:D13.3).
- Freed GPU memory is not cleared on every card and mode, and a killed workload can leave a card
  faulted (neon's claim, not checked). Demo 6.
- Whether a mapped device descriptor can be mapped again from another process is likely, not proven
  (see Evidence). D11.

## M11: live migration

Owner's requirement: "completely transparent, the only cost passed onto the container should be maybe a
brief pause but otherwise everything should just work like a black boxed blue green internal rollover".
The owner also flagged that what stays behind needs clarifying; the table below is my proposal.

Mechanisms already sketched: Resume restore and peer ranges (`contracts.md` section 3), the pager's peer
calls (section 4), placement epochs (section 5), dataplane cutover (section 10), evacuation (section 12).

### What moves

| moves with the sandbox | rebuilt on the target | constrains the target |
|---|---|---|
| job id and address | platform state (vcpus, address spaces) | CPU architecture: never crosses |
| kernel tables and memory | pager descriptors, rings, device handles | CPU feature baseline of the shape class; between platforms, the feature fingerprint the guest can observe (decision 6) |
| local disk (dirty file extents) | blob cache, by prefetch | locality (VPC, AZ, region) is a preference, not a limit (decision 1) |
| TCP and TLS session state | the warden process, same build | GPU: exact card model, configuration and driver version (M10 decision 9) |
| egress port block (in the placement record) and translation state | the volume session, at the new placement epoch | |
| volume leases and unpublished data | | |
| clock bases, timers | | |
| exec and PTY streams, guest holds | | |

The host kernel version is invisible to the guest, whose kernel is the warden. It still decides what the
platform can do (dirty tracking, saving CPU state such as SVE or AMX), so it constrains targets through
the platform's capabilities.

### Demo

1. A sandbox serving a TCP stream under load, writing to disk and holding a volume lease is moved between
   workers in a loop for an hour. No connection resets, no lost data, no frame delivered twice. Report
   the pause distribution and the throughput dip.
2. The same with a write-heavy workload at 256 MiB, 4 GiB and 64 GiB. Report pause, time until the target
   no longer depends on the source, and bytes moved against unique memory.
3. Drain a worker hosting many sandboxes inside a two-minute interruption notice, including a sandbox
   that is still pulling memory from an earlier move. Scored on the drain scoreboard of `spot.md`, which
   takes over this demo: completeness first (continued without rollback, rolled back, stopped with a
   snapshot, lost), then speed.
4. Fault injection at every protocol step: target killed before commit (the source resumes), source
   killed after commit (outcome per decision 3), target killed mid-pull (the source frees its copy),
   source partitioned from the log (it never runs alongside the target and sends nothing after its
   deadline), the shard leader changed mid-move (the move is aborted), and the sandbox exiting between
   the intent and the freeze (the exit is accepted).
5. A move across availability zones with a TLS connection from an outside client held open.
6. A move from a KVM worker to a worker without KVM and back, between machines that show the guest the
   same feature fingerprint (decision 6).
7. A GPU sandbox is moved. Report the pause against GPU memory in use.
8. A move to another region, onto a worker with a cold cache, with one inbound and one outbound TCP
   connection held open. Both survive. Report the added latency on them and how long the sandbox stays
   tied to its origin region.
9. Evacuate a region holding running sandboxes, stored snapshots and shared volumes, with writes
   continuing during the copy, then switch off its workers, edge, log replicas and bucket. Every
   sandbox that can move still runs and every snapshot still restores. Report the duration, bytes
   moved, flows reset by kind of address, and sandboxes terminated because they could not move
   (decision 9).

### Packages

Narrow:

| id | package | needs |
|---|---|---|
| L1 | migration protocol in `rvisor-warden-snapshot` and `rvisor-warden-control`: prepare, freeze, hand over a transient manifest with peer ranges, commit, abort, by the intent, epoch and fencing rules of `contracts.md` section 5. Extends the upgrade handover (U3) | M3, M5 (C1, C6), M8 |
| L2 | peer tier in `rvisor-worker-pager`: the `serve`, `pull` and `release` calls of section 4, authenticated per move and rate limited; a background pass that pushes unique extents while the source still runs; and passes to a peer worker instead of the durable tier (`spot.md`) | M4, L1, L3 |
| L3 | dirty tracking for that pass: `take_dirty` where the platform has it, write-protect faults elsewhere; the residue set at freeze, which always includes driver-pinned ranges | M3, M7 |
| L4 | dataplane cutover as in section 10: location epoch, straggler forwarding with no fleet-wide acknowledgement, target buffering, eviction on the membership feed with the cache lifetime as a stated backstop, and the receive path parked with its consumer index published | M6 |
| L5 | leases and streams: a new volume session at the new epoch that re-presents leases, the announced pause, exec and PTY streams, and holds on the guest's `maintenance` lines, which exist since M5 (C5) | M6, M9 |
| L6 | CPU baseline: feature masking per platform, the fingerprint a guest can observe, clock parameters refreshed on resume, refusal when the target cannot honour the baseline | M7 |
| L7 | drain orchestration in infra: migration placements through the scheduler's `place`, the worker `drain` call, interruption notices with a deadline, limits on concurrency and bandwidth, retry. Live moves replace the stop-and-resume that the drain uses from M5 on (`spot.md`) | M5 |
| L8 | GPU sandboxes: checkpoint, move, restore with remap | M10, L1 to L4 |
| L9 | test rig and benchmarks: workloads under continuous load moved in a loop, with fault injection at every step | L1 to L4 |
| L10 | cross-region moves (section 10): authenticated tunnels between regions' switches and edges, the relay through the origin edge, an egress block in the new region and release of the old one, the pager's read of another region's durable tier, locality ranking of targets, control ops routed to the origin shard | L4, L7 |
| L11 | region evacuation, in the order of `contracts.md` section 12: the draining flag, the switch of durable writes, learners and then voters for every consensus group, the repeating replicator, deadlines for sandboxes that cannot move, address pools moved or retired with guest notice, the emptiness check | L5, L10, M5 (C1, C7), M9 (V1) |

Wide: a survives-migration test per subsystem (timers, futex waiters, epoll, inotify, ptys, unix socket
pairs, file locks), which exercises the M3 restart and rebuild hooks across hosts.

### Shape

- Almost everything is composition of earlier milestones: Resume restore, peer ranges, cutover, volume
  sessions, placement epochs. New mechanism: the commit protocol, the background pass, drain
  orchestration. The test rig is most of the work.
- The peer tier was shelved from M4 as a fast follow. M11 is where it becomes required.
- Only unique memory moves. Everything shared with the base manifest comes from the target's caches or,
  in another region, from the origin region's durable tier, and the target can prefetch it while the
  source still runs.
- Peer ranges are sent unhashed, so the wire is the limit: 64 GiB of unique memory is about 55 s at
  10 Gbit/s and about 22 s at 25 Gbit/s.
- After commit and until the residue is pulled, the sandbox depends on two hosts. The background pass
  exists to make that window short. A voluntary move, a durable snapshot and a warden upgrade wait for
  the pull to finish.
- Epochs, aborts, leader changes and fencing follow `contracts.md` section 5. A fence waits for nothing;
  only a freeze for a snapshot waits for device ioctls.
- Spot capacity (`spot.md`): completeness under a reclaim arrives with M5, through passes and a stop
  snapshot resumed elsewhere. M11 buys speed: live moves in the drain, and passes sent to a peer.
- Where a platform cannot mask CPU feature discovery, the target has to show the guest the same
  features. gVisor disregards a failure to enable CPUID faulting on x86-64
  (`systrap/subprocess_amd64.go:172-183`); what each platform can mask on which kernel is unverified.
- A GPU sandbox moves with a pause proportional to its GPU memory. It is migratable, not transparent.
  The owner accepts that pause (M10 decision 10). One whose GPU state cannot be checkpointed does not
  move at all.
- Invariants the owner named for a move (2026-11-28: "not split brain and not double process packets"):
  at most one instance of a sandbox runs at any time, and no packet is consumed by two instances. During
  a move both hold by protocol, not by timers: the source is frozen before commit and resumes only on an
  abort record, and the receive path is parked with its index published. The lease rules are for
  recovery after a worker is presumed dead.

### Decisions

1. Scope (owner, 2026-11-28; I had recommended region only): "cross-region too but this should rarely
   happen (because not being in same vpc / az / region (in that order) really kills what 'transparent'
   feels like)". Moves are transparent everywhere and the target is chosen by locality. Everything below
   is my sketch of what that takes:
   - Target ranking for a move: same VPC, then same AZ, then same region, then elsewhere. I read the
     owner's order as a lexicographic preference. Worker telemetry carries (region, AZ, VPC).
   - A target in another region is chosen only when nothing nearer can take the sandbox (a region being
     evacuated or out of capacity). Rebalancing never crosses a region.
   - Public addresses belong to a region, so flows on an old address are relayed through the origin
     region's edge and new outbound flows take a block in the new region (`contracts.md` section 10).
     New inbound flows reach the new region's edge once names are updated; a new client that still
     resolves the old address works, through the relay. The new block is assigned by the group that
     owns that address to a sandbox whose shard is elsewhere.
   - So a sandbox moved across regions depends on its origin region's edge until its old flows end.
     Addresses announced from every region would remove that dependency; not assumed.
   - Private addresses are derived from the job id under one deployment-wide prefix, so the location
     lookup and the tunnels between switches span regions.
   - Control stays with the origin log shard, which records a placement on a worker in another region.
     Handing a sandbox from one shard to another is deferred until this is shown to hurt.
   - A shared volume stays in its home region and a moved sandbox keeps its mount through the relay on
     its new worker, over the wide-area link. M9's "no cross-region mounts" means none at create time.
   - Base blobs: the new region's pager reads the origin region's durable tier as a fall-through
     (`contracts.md` section 3). The sandbox record names its origin tier, so the common miss costs one
     probe.
   - Unique memory crosses a wide-area link: 64 GiB at 1 Gbit/s is about nine minutes. Background passes
     matter most here, and the two-host window is longest here.
   - On its own this serves a region that is full, not one that is going away: the relayed flows, the
     origin shard and any mounted volume stay behind. Emptying a region is decision 9.
   - A tenant's reserved egress pool is regional too. After a cross-region move, new flows either keep
     leaving through the origin pool (more relay) or change address, which breaks allowlists held by
     the tenant's counterparties.
2. Mode: no background pass (the contract as written), one pass (recommended starting point), or passes
   until the dirty set stops shrinking. One code path with a round count, settled by benchmark.
3. A host lost with residue outstanding. Source lost after commit: accept the loss with the window
   measured and bounded (recommended for voluntary moves), or require the residue on the target before
   commit, which lengthens the pause in proportion to the residue. Target lost mid-pull: the sandbox is
   lost, the mirror case, and the source frees its copy by the release rules of `contracts.md`
   section 3. On reclaimable workers the exposure rule of `spot.md` bounds what either loss can cost.
4. Who may trigger a move: autoscaler drain, interruption notices and operators. Scheduler rebalancing
   off by default. A tenant-facing move call later. Recommended.
5. Guest holds: the longest a guest may delay a voluntary move. Forced evacuations ignore holds.
6. Moves between KVM and non-KVM workers: only between machines that show the guest an equal feature
   fingerprint (identification registers, extended-state mask, hardware capability words, vector
   lengths), with matching platform capabilities (a GPU sandbox never moves to a platform without GPU
   support) and the common address-space layout of rule H2. On the KVM side nothing is masked below
   that fingerprint. An equal CPU model is not enough: without KVM, arm64 cannot hide its
   identification registers and x86-64 cannot hide `XGETBV`, so a guest that ran there has seen the
   unmasked set. A difference in cache-line or zeroing block size silently corrupts programs that
   cached it, and raw cycle-counter reads stay monotonic only under KVM.
7. The CPU baseline per architecture for each shape class.
8. Region pinning: a tenant or a sandbox spec may forbid leaving a region (data residency). Recommended:
   supported, unpinned by default. A pinned sandbox in an evacuated region is stopped with a snapshot.
9. What cross-region moves are for (owner, 2026-11-28: "Evacuation too"; I had assumed overflow only).
   A region can be emptied and switched off under running sandboxes. My sketch, also in `contracts.md`
   section 12, reviewed once (S:D2, S:D3):
   - Evacuation is planned and takes hours, bounded by the wide-area link. 10,000 sandboxes with 2 GiB
     of unique memory each is about 20 TB, four to five hours at 10 Gbit/s. A region that fails without
     warning is not an evacuation: its sandboxes are lost and only what was durable elsewhere survives.
   - How groups move, the order of steps and the emptiness check are in `contracts.md` section 12.
     Not stated there: while durable writes go to the destination tier, existence checks consult the
     destination only; sandboxes that cannot move get a deadline before addresses are retired;
     tenant-owned buckets stay where the tenant put them.
   - Open for the owner: a sandbox whose GPU state cannot be checkpointed (a MIG slice, unified memory,
     a graphics context) cannot be moved or snapshotted, so evacuation can only terminate it at a
     deadline, with notice on the `maintenance` line (S:D2.5). A region-pinned sandbox is stopped
     with a snapshot instead.
   - Open for the owner: which flows survive (S:D3). Only those on dedicated per-sandbox addresses and
     on egress pools from a prefix the operator announces itself. On AWS no public-address flow does:
     a bring-your-own range is in one region at a time, with up to a day to deprovision and up to a
     week to provision (AWS EC2 user guide), so those flows are relayed until a deadline and then
     reset, with the guest told beforehand. Flows through shared-address ingress on port 443 never
     survive on any network.
10. Address pools. Recommended: cloud-owned addresses first (evacuation resets old flows at a deadline),
    with prefixes the operator announces itself as the transparent option behind the same pool
    interface. On AWS that option does not exist (decision 9).
11. A region lost without warning. Recommended: out of scope for migration; the durable tier stays in
    the sandbox's region, with asynchronous replication to a second region as a per-tenant option. This
    sits badly with the owner's tier list, which ends in a global bucket (M4 decision 3), and with
    cross-region reads (decision 1). It is the open durable-tier question in its sharpest form.
12. A forced move during a pull may chain, with ranges on two sources (`contracts.md` section 3). The
    intent record lists the outstanding source so that it can authorise the new target.

### Hazards

- An abort that advances the epoch makes the log reject a real exit queued at the old epoch, and leaves
  the resumed source dropped as stale (S:D8.1, S:D8.2). Demo 4.
- A new leader that finishes an open intent without knowing the target holds the manifest commits a
  placement to an empty target while the source runs (S:D8.3). Demo 4.
- A freeze that waits behind an uninterruptible driver ioctl misses the lease deadline; a fence must
  wait for nothing (S:D8.4).
- A partitioned worker's switch has not learned the new epoch and keeps forwarding (S:D8.4).
  Demo 4.
- A restarted worker that unfreezes fenced wardens without checking runs a sandbox that was placed
  elsewhere (S:D8.4).
- The pager has no call to serve, pull or release peer ranges, and nothing said which process on the
  source holds memory that is the only copy (S:D9.1). M4 demo 4 during a pull.
- A target that dies before it releases leaves the source holding the memory for ever (S:D9.2).
  Demo 4.
- "Finish pulling before moving again" loses a sandbox whose new host gets a two-minute notice partway
  through a long pull (S:D9.3). Demo 3.
- A guest that ran without KVM has seen unmasked CPU features and dies with an illegal instruction on a
  KVM worker that masks them (S:D14.1). Demo 6.
- A tunnel without connections never times out, so a peer keeps sending to a dead worker for the whole
  cache lifetime (S:D14.2).
- A frame the warden ingested before it published its consumer index is forwarded and delivered twice
  (S:D14.3). Demo 1.
- A sandbox moved to another region faults on base blobs its new pager cannot find (S:D2.2).
  Demo 8.
- Blobs committed in the old region after the replicator passed are missed, so one pass is never enough
  (S:D2.1). Demo 9.
- Nothing distributes which replicas form a group, so nobody can find a relocated one (S:D2.3).
- Moving sandboxes long before their volume's group puts wide-area round trips on every volume call
  (S:D2.4).
- One `maintenance` line cannot hold a pending `renumber` and a `migrate` at once; it is one line per
  active event, each with its id (S:D12.2).
- A resume after a stop and a move differ only in the manifest's kind, which the restore has to read:
  only a durable manifest bumps `resumed` (S:D12.3).
- A clone blocked in `read` on the `fork` file is never completed unless the open file's row records the
  snapshot generation it waits for (S:D12.1; S8).
- The shape class needs the CPU fingerprint for classes that allow non-KVM platforms, and a flag for a
  pinned region (S:D13.1).
- Routing from request to shard has to be a pure function of the request id, or a retry lands in
  another shard (S:D13.2; C2).

## All milestones are drilled down

G1 and M2 to M11. The build started on 2026-11-28 and G1 passed on arm64 on 2026-11-29; where each
swath stands is in `README.md`. Open owner decisions are collected in `README.md`.
