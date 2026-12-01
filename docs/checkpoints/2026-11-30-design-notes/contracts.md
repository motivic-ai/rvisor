> Sanitized copy of the owner's design note as of 2026-11-30 (host, account, and fleet-operation details removed).

# rvisor contracts (draft 4)

Sketches, 2026-11-28. Purpose: fix enough interface that runtime, storage and control work can proceed
against mocks. Nothing here is owner-approved except where the owner is quoted. Names are placeholders.

These are starting points, not specifications. Owner, 2026-11-28: "we shouldn't be overly rigid with
protocols, specs, and whatnot - impl should ultimately be determined by benchmark performance and
simplicity of implementation (i.e. simpler / fewer clock cycles almost always better unless there are
glaring cases that a more complex impl cover better)". Where an implementation finds something simpler
or faster than what is written here, the implementation wins and this file is updated to match.

How to read it. Each section states what parallel packages have to agree on, then a short list of
hazards. A hazard is something a review showed will go wrong if ignored; it names the finding that
carries the argument and does not prescribe the fix. Tags: `B:` is `triage/m6-m9.md`, `S:` is
`triage/new-sketches.md`, `A:` is `triage/g1-m5.md`, `O:` is `triage/object-model.md`.

Review status: six adversarial reviews by gemini-4-neon so far. The four of 2026-11-28 were triaged
against sources and all four triage reports are folded in here. This draft has not been reviewed
again; the shared interfaces get their next review as code, in the step 0 pull request.

## Gate G1: spinloop end to end

The only serial gate: a static musl binary for arm64 that installs a SIGTERM handler, writes `ready`
and a newline to its console, spins, and on SIGTERM exits 0. The ready line is there so a harness never
sends the signal before the handler exists (found by the skeleton's critic; pull request 34). No
filesystem. The owner's wording for the gate was "a busybox or spinloop"; this is the spinloop. The
busybox run (`sh -c 'sleep 1; echo ok'`) is M2's first acceptance, on the real file tables, so nothing
is built for the gate and then thrown away (A:F21).

Done means: a create request enters the API, is logged, placed, pushed to a worker, the warden
cold-boots the binary, a terminate call is routed to the right worker and delivers SIGTERM, the process
exits, the exit status reaches the request log exactly once, and the worker holds no leftover extents,
table slots or host resources.

G1 uses the cold-boot source of `spawn` (section 5). The request record carries only digests, so G1
includes `rvisor-blob` v0: a blob directory on the worker (files named by digest) and the index
envelope. The spec blob names the cold-boot image, argv and env, so it is an index blob (section 3).
The end-to-end test fills the directory itself. No remote blob store, pager or restore is needed.

Syscall surface: derive it by running the chosen binary under strace on Linux for the target
architecture, not from a hand list. arm64 is first, and it has no `arch_prctl`, `dup2`, `open`, `pipe`
or `fork`; binaries use `dup3`, `openat`, `pipe2` and `clone` there. The thread pointer on arm64 is a
register the program sets itself, so it is task state the platform carries (section 2).

Signal return: on arm64 a handler installed without `SA_RESTORER` returns through a trampoline the
kernel maps with the vDSO. musl installs its own restorer and glibc on arm64 does not, so the gate
binary passes without the trampoline and the ubuntu image of M2 cannot (A:F1.2). One read-and-execute
trampoline page is part of the guest address-space layout from G1 regardless (rule H2, section 2).

The worker in G1 is already the single static bundle, and its `join` (section 5) runs against the
single-node control plane in one round trip (`spot.md`). The gate run reports the join numbers. They
are tracked, not a pass condition.

## 1. Object model (warden-internal, provisional until spike 1)

`object-model.md` (draft 3) is the authority; where a bullet here differs, that file wins. It also
carries the hazards for this section, as a list of tests. What other packages rely on:

- Every object kind has a header table holding only a generation (odd while live, never repeating) and
  column tables on the same index. A column is atomic, guarded, private or frozen, and that fixes how it
  may be accessed. Sequence counters, locks and counts are columns; lock columns are never saved.
- `Handle<T> { index: u32, generation: u32 }`, local to its table set. The kernel has one set and each
  filesystem instance has its own. A stale handle resolves to nothing. There is no `Arc` between kernel
  objects, and counted sharing is a closed list of kinds.
- Tables hold plain data and handles only, with no padding bytes: no host pointers, no host file
  descriptors. Host resources live in a side table that is rebuilt on restore. Saved register state lives
  in the task table.
- One lock-level order, defined in `rvisor-kernel-core`. Lock-free readers touch only atomic and frozen
  columns.
- Blocking points: faulting guest memory access and a call to the volume service. Nothing borrowed from
  a table and no guard survives one. Work that needs a lock out of order (wakes, releases at zero) goes
  on a per-thread deferred list that runs with no guard held.
- No kernel state lives only on a stack across a blocking point. A blocked syscall's pins and a small
  fixed restart record live in the task's row; re-entry uses them and does not resolve descriptors
  again, so a snapshot, move or upgrade shows the guest only a pause. Each record layout is snapshot
  schema.
- A stop covers every registered thread, not only guest tasks.
- Memory is accounted in extents (runs of frames), counted by range, never one slot per 4 KiB frame.
- How table memory is backed and how dirty table pages are found are host-trait operations. Starting
  point: private mappings, with dirty meaning present and not file-backed. Candidate: copy-on-write in
  the table layer into a memfd. Spike 1 measures both, on Linux, not on macOS.
- Must scale from 1 to 64 threads.

## 2. Platform

```rust
trait Platform {
    type AddressSpace;
    type Vcpu;
    fn caps(&self) -> PlatformCaps;                 // arch, cpu feature masking, native dirty tracking
    fn new_address_space(&self) -> Self::AddressSpace;
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Self::Vcpu;   // cfg carries the cpu feature baseline
    fn map(&self, s: &Self::AddressSpace, at: GuestRange, src: MapSource, prot: Prot);
    fn protect(&self, s: &Self::AddressSpace, at: GuestRange, prot: Prot);
    fn unmap(&self, s: &Self::AddressSpace, at: GuestRange);
    fn run(&self, v: &mut Self::Vcpu, s: &Self::AddressSpace, regs: &mut Regs) -> Exit;
    fn kick(&self, v: VcpuId);                      // force `run` to return from another thread; a kick latches
    fn take_dirty(&self) -> Option<DirtyFrames>;    // per VM, as (region, page range); None: by write faults
}
enum MapSource { Extents(ExtentRun), Device(DeviceRange) }   // Device arrives with M10
enum Exit { Syscall, Fault { addr: u64, access: Access }, Signal(SignalInfo), Kicked }
```

- `Regs` carries the general registers and the thread pointer, in the layouts `rvisor-kernel-arch`
  defines. FP state is not in it: its size is fixed on arm64 and depends on the host CPU on x86-64
  (kilobytes with AVX-512), so it is a separately stored buffer whose size and feature mask the platform
  reports at start, kept in its own task-table column, and a snapshot records the mask it was saved
  with. (Step 0 embedded it in `Regs`; the change is a `[contract]` pull request led by platform-x86.)
- The guest architecture is the host architecture, chosen by `target_arch`. There is no architecture
  type parameter on `Platform` or through the kernel crates. Everything that is pure data (register
  layouts, signal frames, the layout, ELF and auxv, syscall numbers) is written per architecture module
  and tested on every host; only code that runs a guest is native-only. The syscall dispatch table is
  generated for both architectures on every host from one handler file per syscall, and the active one
  is dispatched.
- A vcpu need not be `Send`: under ptrace only the tracer thread can drive its tracee. A platform whose
  vcpus can move between threads says so in its capabilities. CPU features are an architecture-defined
  descriptor (also what a shape class and a snapshot record), not a fixed bit array.
- How kernel crates hold the platform is open (kernel lead with both platform leads): one warden binary
  picks ptrace, seccomp-trap or KVM at start, and a trait with associated types cannot be one
  process-wide object the way `Host` is. Candidates: an enum over backends, opaque handles, or a kernel
  generic over the platform. Settled by measuring the `run` path.
- `Signal` carries number, code and address, which `SA_SIGINFO` handlers read. `Fault.access` may be
  imprecise: the ptrace backend cannot see whether a fault was a read or a write. The address space
  knows what it installed, so a fault on a page it already mapped readable is a write.
- `protect` and `unmap` return only once no vcpu can still use the old mapping.
- Guest memory is backed by extents the warden can map itself, so reading and writing it is not a
  platform operation. The warden's own writes never pass the guest's page tables, so neither `protect`
  nor `take_dirty` sees them. Every warden write to guest memory goes through one copy path:
  `rvisor-kernel-mm` translates the address and breaks sharing when the extent is shared, then
  `rvisor-kernel-frames` copies and records the write in a software dirty set. The dirty set of a pass
  is the platform's plus that one.
- Device ranges (M10) are not extents: they carry a caching attribute, are mapped whole and eagerly, and
  are read through the driver's own calls or the broker's mapping, not through the trait.
- Rule H2: the guest's address-space layout (size, reserved holes, the signal-return trampoline page)
  is the same on every platform and fixed from G1, or a sandbox cannot move between platforms. The
  trampoline's address is saved in signal frames, so it also has to be the same after restore, clone,
  move and upgrade.
- Rule H1: kernel crates reach the host only through one `Host` trait. There is no `no_std` mandate for
  the first wave (owner, 2026-11-28: "Drop it"). The trait's first version covers memory regions
  (allocate, map a read-only source privately, release) and the dirty-page query; further methods
  (random bytes, discarding pages, boot-time clock, dirty reset, source registration) are added as
  first needed. A kernel crate reaches the implementation through one process-wide instance set at
  start (chosen at step 0), with a scoped override for tests so two tests in one binary can run
  different hosts.
- Host memory has one id type and two kinds of region. A private region (tables, kernel-internal
  memory) is anonymous and costs no descriptor. A backing region is shareable and is the only kind
  `map` accepts.
- Where it lives. `Host`, `Platform` and the plain types they mention (`ExtentRun`, `GuestRange`,
  `Prot`, `Exit`) are in `rvisor-kernel-core`, below the table and frames crates (`fanout.md` has the
  order). `ExtentRun` there is plain data (backing id, offset, length), not a table handle.
  `rvisor-kernel-platform` holds the backends and the Linux implementation of `Host` and is linked by
  the warden; no kernel crate depends on it, except as a dev-dependency for integration tests against
  a real backend.
- The bullets above that differ from step 0's code are the orchestrator's decisions on the skeleton
  critic's review (issue 20 in the repo, 2026-11-28), not the owner's.

Backends: ptrace (bring-up, runs anywhere), KVM with the warden on the host, seccomp-trap (no KVM
needed), and later the warden in ring 0 in one of two arrangements (`milestones.md` M7).

Hazards:

- `Host` kept beside the backends, or `ExtentRun` made a table handle, puts frames and platform (or
  core and table) in a dependency cycle, which cargo refuses (A:F3.1). The workspace building at step 0
  is the check.
- The stub-process backends map into the guest by descriptor from inside the stub, so whatever a
  mapping came from has to stay open while any address space maps it (A:F10.1).
- KVM memory slots are few and large and never follow blobs or faults; a dirty frame from `take_dirty`
  has to map back to an extent (B:F8.2).
- The KVM backend needs guest page tables per address space, and on arm64 guest kernel-mode vectors (B:F6.4).
- A move between platforms needs the guest-observable CPU feature set to be equal on both sides, not the
  CPU model (S:D14.1).

## 3. Blobs and snapshot manifest

Vocabulary: a blob is an immutable object in the store. "Chunk" in these documents means only a slab
chunk of a table.

- `BlobId { tag: u8, digest: [u8; 32] }`. The tag carries the hash algorithm and the blob class. Object
  key is the class prefix plus the hex digest. Dedupe is global, at blob granularity. A content hash is
  valid from any copy, so any pager may read any region's durable tier as a fall-through after its own.
- Cross-region blob replication groups (owner, 2026-11-29): regions belong to optional replication groups
  (for example, `us-west` and `us-east` in one group; `eu-west` ungrouped). Blobs committed inside a
  replication group replicate asynchronously in the background to peer regions in the same group (also
  enabling blackout recovery for eligible `spot`/`batch` jobs); cross-region placements outside the
  origin's replication group fetch blobs eagerly on demand without background replication.
- The digest is taken over the blob's list of leaf digests together with its length and leaf size, not
  over its bytes. Whoever holds the list can check it against the id, and any leaf against the list,
  so a ranged read is verifiable by a party that trusts nobody (owner, 2026-11-28: "Yes, verify
  ranges"). Where the list travels (in the referencing index blob, beside the blob, or both) is the
  implementer's choice. This is fixed before the first stored blob is written, which is M2's ingest.
- Two classes (owner, 2026-11-28: blobs that hold references are demarcated on purpose):
  - Data blob: opaque bytes. References nothing.
  - Index blob: holds references. Fixed envelope: header (format version, kind, reference count), then the
    referenced `BlobId`s, then a payload that names them by position. Kinds so far: manifest, spec,
    image index, table-image index, extent-tree node, volume tree node, working-set list, build index.
  - Rule: a reference to another blob may appear only in an index blob's reference list. What belongs to
    a disk or a snapshot, what garbage collection may delete and what to replicate are all computable
    from envelopes alone, without understanding any payload. Prefetch is not: an envelope names whole
    blobs, and the working-set list names ranges in its payload.
- Garbage-collection roots: templates, live sandboxes, retained snapshots, and the current tree roots of
  live volumes, which the volume service reports at mark time together with its unflushed tail. Live
  sandboxes are read from the shards' placement tables at mark time; nothing is written to the registry
  per sandbox.
- Dedupe against collection. An uploader may skip a blob that already exists only if the blob is known
  to have been written within a period F; otherwise it writes it again, which is idempotent and
  refreshes it. The collector deletes only what was unreferenced at a mark and is older than the mark by
  more than G, where G exceeds F plus the longest commit plus clock slack. A delete and a rewrite of one
  blob meet at a single serialisation point. The mechanism is free; the rule exists from the first
  existence cache (M4), before the collector does (M5).
- A staging tier for the sweep (owner's suggestion, 2026-11-28, from a blob store they know; put to the
  storage lead on issue 62, built beside the merged rule and measured against it in pull request 125;
  the result is at the end of this bullet): "gc first sweeps to a 'staging' tier and there's some
  behavioral differences fetching from staging vs fetching from main tier to differentiate whether
  something should die or not but that basically avoids your 'marked for death but still accessed' race
  condition methinks". Read as: the sweep moves an unreferenced blob out of the main tier instead of
  deleting it; a fetch or an existence check that finds a blob only in staging counts as proof it is
  still wanted and brings it back; only what sat in staging untouched for the grace period is deleted.
  Being condemned becomes a state that can be seen and undone, so a late reference costs a slower read
  instead of a lost blob, and correctness stops resting on clock and stall bounds. What the registry
  merged first (reservations with expiry for unversioned stores, the F and G rule for versioned ones)
  rests on exactly those bounds. Its concurrent stress test failed three times on arm64 CI; the storage
  lead's finding (pull request 74) is that no blob was lost: the mark treated a reservation taken before
  the upload as a committed root and reported the not-yet-written blob as dangling. So the failures
  are not evidence against the bounds, and the staging tier stands as a candidate on its own merits.
  Measured (storage lead, 2026-11-29; the repo's `crates/rvisor-infra-registry/BENCHMARKS.md`; one
  x86-64 host under WSL2, a mock S3 server on loopback with 2 ms added per request, copies done by
  the client): on a versioned store the merged rule stays, since its sweep was 5.0 to 5.7 times
  faster than moving to staging and deleting later (1.2 s against 6.0 s for 500 blobs of 64 KiB),
  with a fifth of the requests and a pager that never needs write permission; on an unversioned
  store or a local directory the staging collector is the one to use (no reservation fsyncs, a
  rename locally). The staging tier still needs a stall bound one tier down, so it does not remove
  the dependence on bounds; it moves it. Measured again against a real S3 implementation with
  server-side copy (RustFS 1.0.7 in Docker on the same host, same run as the mock; pull request
  189): the verdict stands. Server-side `CopyObject` cuts the bytes on the wire about a thousandfold
  (0.19 MiB against 200 MiB for the sweep of 1 MiB blobs), and the staging sweep is still 3.36 times
  slower (5,532 ms against 1,645 ms at 2 ms per request) with four times the requests, and a miss
  costs twice as much. Listing versions costs the same as listing objects at 100,000 objects. Not
  measured: a provider's WAN tails and price per request, lifecycle expiry over a real day, 10^6 to
  10^7 objects (issue 139).
- Four sizes that are easy to conflate:
  - Blob cap: the largest any blob may be; the unit of upload and dedupe. Provisional 8 MiB, to be
    benchmarked at 2, 4, 8 and 16.
  - Verification leaf: the run of bytes one digest covers. Part of the blob format and fixed per blob.
    Open for the owner: sizes are settled by measurement ("numbers are king"), and this one cannot
    change after blobs are stored, so it is measured before the format is frozen.
  - Fetch unit: the range read from inside a blob on a fault, with readahead; a run-time multiple of
    the leaf. Provisional 64 KiB to 1 MiB, to be benchmarked. The benchmark also reports host mapping
    count.
  - Extent granularity: the unit of copy-on-write, 4 KiB.
- Two split rules, for two things. A whole immutable object (an image file, a warden build) is cut at
  multiples of the cap in its own offset space by every writer, so identical content at identical
  offsets gives identical blobs whoever wrote it. Dirty data from one snapshot is packed into data blobs
  up to the cap, and extents point at (blob, offset, length); sharing with the base is structural,
  because unchanged extents keep pointing at the base's blobs. Either way no blob exceeds the cap, and
  anything larger is an index blob over data blobs. A packed blob dedupes only as a whole and stays
  alive while one extent in it is live; repacking is later work for the registry.
- If blobs are compressed (a benchmark arm), each leaf is its own frame with an offset table beside the
  digests, and ids stay over the raw bytes, so dedupe does not depend on the codec.
- When the pager checks a leaf (on every remote fetch, lazily, or only for some tiers) is set by
  measurement (owner: "whatever is more performant. we should measure when it comes to it"). Open for
  the owner, with what the lazy arm means: on a late mismatch every sandbox that mapped the range has
  already run on bad bytes and is killed. For scale, hashing 64 KiB takes about 27 microseconds against
  milliseconds for a remote fetch (A:F11.1).
- `Manifest` is an index blob:
  - kind: durable (stop, fork, template, pass) or transient (move, upgrade; used once, bound to one
    sandbox and placement epoch, never a garbage-collection root)
  - minimum warden build, one schema epoch for the whole table set, platform class (arch, guest-visible
    cpu feature set)
  - identity: job id, network identity, clock bases (monotonic, boottime)
  - table images; unchanged ones are shared with the base manifest
  - memory map: extent tree from guest ranges to one of: blob range, zero, or a peer range
    (worker, sandbox, placement epoch, extent) that is still unhashed on a live source
  - filesystem roots per mount; for shared volumes, the reference, held lease epochs and unpublished deltas
  - network: the receive ring's consumer index; egress policy state the switch learned (section 10)
  - device state (GPU): the driver's bytes are opaque; GPU memory is an ordinary extent tree in the
    reference list; for a GPU sandbox also card model, configuration, slice profile and driver version
- A durable manifest never contains TLS session secrets: resuming one stored snapshot twice would
  encrypt different data under the same key and record number. TLS connections are reset in durable
  snapshots. Only a transient manifest carries them.
- Snapshot: pause vcpus at safe points, copy dirty table pages, write-protect memory, resume, hash and
  upload in the background, commit. The pause has two terms: dirty table pages, and the write-protect
  walk over mapped guest memory, which is per page-table entry (measured in the dev VM at 6 to 16 ns a
  4 KiB page: 0.1 to 0.3 s per 64 GiB, one address space, one thread).
  - Between resume and commit the snapshot itself holds counts on the frozen extents. They outlive the
    guest processes that owned them and a second snapshot, and are charged to the sandbox that was
    snapshotted until the commit or an abandon. A warden that dies first loses the snapshot; no
    manifest was committed.
  - A manifest names blobs by hash, so nothing can restore from a snapshot until its dirty memory is
    hashed, and uploaded if the commit rule says so. Open for the owner: how fast a fork's child must
    start. Nothing promises it today (the 200 ms target is create from a template). If the answer is
    "at once on the same host", the child's manifest names the parent's frozen extents as peer ranges.
- Restore has two modes:
  - Resume (restore after stop, move, in-place upgrade, restart from a pass): identity and leases are
    kept; connections are kept when the manifest is transient.
  - Clone (create from template, fork): new job id and network identity; inherited TCP connections
    are reset in the clone; leases are not inherited, and unpublished deltas become ordinary local dirty
    data that needs a fresh lease to publish.
- Extents pinned by a passthrough driver (M10) are written by the device behind the page tables.
  A pinned extent is never shared: sharing is broken before a pin is forwarded to the driver, and a
  guest fork copies pinned extents for the child. They are copied during the pause while the device is
  quiesced, and they are always part of a move's residue.
- Move: hand the target a transient manifest whose dirty memory is peer ranges, resume on the target at
  once, pull peer ranges in the background straight into the target warden's own extents. They are
  hashed at the target's next snapshot; the source uploads nothing.
  - The commit point is the new placement record in the log, preceded by an intent record (section 5).
    A frozen source resumes only if the log says the move was aborted, so source and target never run
    together.
  - The frozen source warden stays alive holding the memory until it is released: by the target's
    explicit release, or when the log shows the sandbox ended, or when membership declares the target's
    worker dead. A source lost before release is a lost sandbox, which is why reclaimable workers bound
    what they hold (`spot.md`).
  - A voluntary move waits for the pull to finish. A forced move may chain: the manifest then names
    ranges on two sources. A durable snapshot waits.
  - Background passes may push unique extents to the target before the freeze. How many is a benchmark
    parameter (M11).

Parts of a snapshot, and delta against full (owner, 2026-11-29; under discussion, nothing here is
built):

- Owner: "each image build step should clarify if you want to snapshot (default) or memory snapshot
  (memory_snapshot=True); functions / sandboxes / steps (implicitly) can take either a normal
  image/snapshot or a memory snapshot (there's no difference, it's all blobs, let's be honest here)".
  And: "gpu snapshots also should exist; the sdk would probably look like `.snapshot(memory=True,
  gpu=True)` or something like that. you can snapshot gpu without snapshotting kernel state, so
  `.snapshot(gpu=True)` is also valid".
- Owner, on cost: "snapshotting every step would be super expensive so delta snapshots kind of have to
  exist", and before that: "we'll want to distinguish clearly between incremental snapshotting and full
  re-snapshotting", "blob storage obviates some things (how to keep track of dirty) and makes others
  kind of hard (how to restore from an incremental? does every incremental need to track parent image
  index? what about the ones before, or are incremental indices purely off of the first snapshot?
  surely not because after a point there will be a lot of divergence etc)".
- Reading (Claude's): the manifest above already has the parts as separate entries: the filesystem
  (table images and filesystem roots), memory (the memory map), devices (GPU state and GPU memory). A
  snapshot's flags choose which are captured and the manifest says which it holds. With only the
  filesystem part it is an image, and starting from it is a cold boot on that filesystem; with memory
  it is resumed or cloned. So an image and a snapshot are one kind of object with different parts, and
  OCI ingest is how foreign bytes get in.
- Reading: every snapshot is written as a delta and read as a whole. Written as a delta: only extents
  dirtied since the state it started from are packed into new data blobs, and only the tree nodes on
  the way to them are rewritten; everything else keeps pointing at the blobs it came from (the second
  split rule above). Read as a whole: its extent tree names every range, so restoring never walks a
  chain of earlier snapshots, needs no parent, and costs the same at step 30 as at step 1 apart from
  scatter. A parent is worth recording as provenance (lineage, an image build's cache keys, what a
  snapshot added) and is never read on the way to a restore. What has to be tracked is in the warden:
  which blob range backs each clean extent. "Dirty" is then simply an extent with no blob behind it.
- Reading: what a full snapshot is for. Deltas pack data by generation, so after many of them a restore
  reads small ranges from many blobs, old packed blobs stay alive for a few live extents (the last
  sentence of the split-rule bullet above), and the tree fills with small extents. A full snapshot
  rewrites everything live into fresh blobs laid out for restore and depends on nothing older. It
  costs in proportion to size, not to change. It is also the check on dirty tracking: a full snapshot
  and a delta of the same state must describe the same bytes.
- Settled in the same discussion (owner, 2026-11-29, about 00:45): a GPU part needs the memory part
  ("oops, yea, i guess `.snapshot(gpu=True)` can't exist"); "repacking: warden doing it async makes
  sense"; "steps delta and final image full by default is correct; scatter we can shelve for the time
  being".
- Owner's idea, with their own doubts: "one way to potentially resolve the delta vs full thing is to
  just 'rehydrate' a delta snapshot into a full snapshot when it's first used, with the expectation
  that delta snapshots aren't usually used every time maybe...?"; "image intermediate layer caching
  kinda has a poorer story though, and this may incur extra writes to an image manifest db / make it
  harder to GC at petabyte scale. this warrants more discussion". And the two things to resolve: "how
  to resolve delta snapshots properly without making write amp go to the moon and how to GC all these
  roots when everything's said and done".
- Reading (Claude's), where write amplification can come from in a delta, and what keeps each small:
  - Data. Dirty extents are packed, so a delta writes about what changed. Cutting a delta at fixed
    offsets would instead rewrite a whole blob for one page (8 MiB for 4 KiB). Packing is for deltas;
    cutting by offset is for full snapshots.
  - The index. Rewriting the path from each changed leaf of the extent tree to its root costs about
    one node per isolated dirty run. With extents kept as runs the whole tree is only about 24 bytes
    a run, and with nodes no larger than a page the index a delta writes is at worst about the size
    of its data (many isolated single pages) and usually far less (a build step writes files, which
    are contiguous). If measurement shows scattered memory deltas hurting, the next candidate keeps
    overrides in buffers high in the tree and pushes them down in batches; a list of overrides on top
    of the parent's tree is cheaper still to write but brings back parents and chains.
  - The base. A delta is taken against the state just before it, never against the first snapshot;
    against the first, every step rewrites everything since, which is quadratic over a build.
  - False dirt. A page written with the bytes it already had is dirty to the tracker and unchanged in
    content, and a packed blob never dedupes against the base. Comparing before packing, when the base
    page is at hand, removes it; how common it is has to be measured.
  - Rehydrating. Turning a delta into a full snapshot rewrites everything live. Done on first use, a
    cache hit on one layer of a 5 GB image writes 5 GB to run one step. A delta whose index names
    every range can be restored as it is, so nothing has to be rehydrated to be used; a full snapshot
    is for what is kept or restored often (final images, templates), not for what is used once.
- Reading (Claude's), collecting the roots without a global trace:
  - Two populations. Full snapshots (final images, templates) are cut by offset, dedupe globally and
    depend on nothing older; there are few of them, and they can be accounted for an image at a time.
    Deltas hold packed blobs.
  - A packed blob is referenced only by the snapshot that wrote it and by snapshots derived from that
    one, and down any line of descent references only disappear. So whether a packed blob is live is
    decided inside its family (a snapshot and what was derived from it without a full snapshot in
    between): mark from the family's retained snapshots over the family's manifests. Nothing global is
    traced and no count is kept per blob.
  - That makes the parent worth recording after all: not to restore, but to say which family a
    snapshot's blobs belong to. And it gives a full snapshot a second job: it is where a family's hold
    on everything before it ends.
  - Snapshots nobody asked to keep (a build's cached layers, a spot pass) are roots under a lease in
    the registry, one record a snapshot, renewed when a cache hit uses it. When the lease runs out the
    root is dead and the family's sweep frees what only it held. One write to the registry per
    snapshot and none per blob, which is the answer to the worry about writes to a manifest database.
  - A family pins its base image with one reference, not one per blob.
  - Given up: packed blobs deduping across families. It was rare (a packed blob dedupes only as a
    whole, so two snapshots would have to pack identical bytes) but not impossible, which is why the
    family goes into the key (below). Measured since (see the end of this block): copying a family's
    survivor out as full, and the family sweep with and without the owner's staging tier.
- Owner's answers to that reading (2026-11-29, about 00:50). On families grown wide by forks: "yea,
  imagine an agent that forks every time it makes a game decision in an environment or something". On
  whether a kept delta should be made full: "if you can make deltas restore exactly as fast as fulls
  and maybe keep GCing costs about the same that'd be great". On measuring the staging tier at the
  family sweep: "most definitely, this is another benchmark-wins moment". So the targets are: a delta
  restores as fast as a full snapshot, collection costs about the same for both, and a tree of very
  many forks is an ordinary workload.
- Reading (Claude's), a delta that restores as fast as a full one. What makes a delta slower is only
  where its bytes sit, since its index already names every range:
  - A fork on the same host restores from the parent's frozen extents in memory and reads no blob.
    That settles the question left open above ("how fast a fork's child must start"): at once, by
    naming the parent's extents as peer ranges. It also means a fork is not hashed or uploaded until
    it is kept or has to leave the host; most nodes of a search tree are dropped before either, and
    leave nothing in the store to collect.
  - Restoring from blobs is lazy and its speed is the time to fetch the working set. The pager fetches
    a working-set list in parallel wherever the ranges sit, so scatter costs more requests, not more
    waiting, up to the parallelism available.
  - The first restore of a snapshot records its working set. After it, the warden may write that set
    (tens of megabytes, not the image) as one contiguous blob beside the snapshot, as a hint the next
    restore reads first. This is the owner's "rehydrate on first use" cut down to the part that pays:
    the working set, not everything. The hint is not part of the manifest and nothing depends on it.
- Reading (Claude's), collection that costs about the same. A family is an arena:
  - Packed blobs get a key that includes their family, so nothing outside the family can come to
    reference one, not even by packing identical bytes. (Without that, two unrelated snapshots that
    pack the same bytes share a blob and a family's sweep could delete another family's data.)
  - A family whose every member is gone is deleted by its prefix. No mark, no list of roots. A finished
    agent run with a million forks is one such delete.
  - Whatever is to outlive its family is copied out as a full snapshot into the shared pool (which
    "final image full by default" already does), and then the arena can go.
  - Only a family that lives long with some members kept needs a sweep inside it, and its cost is in
    proportion to the index the family's live snapshots wrote, triggered when dead snapshots' bytes
    pass a share of the family's size.
  - What was never uploaded costs nothing to collect, which with forks is most of it.
- `BlobProfile` (owner, 2026-11-29, about 00:58): "we should have an idea of a `BlobProfile` that we can
  staple to images. for certain job types it's written at certain times - for example you could imagine
  that functions should get a `BlobProfile` written from first boot to exit or something like that so
  function scaleup instances preload warm; sandbox snapshot restores might want a BlobProfile as well,
  and so forth". This is the working-set list of M4 (package P6, built: recorder, list, prefetch pool),
  given a name and a wider job, and it is what the "working-set hint" above should be called. Reading
  (Claude's):
  - It is derived and it improves, while an image is immutable, so it sits beside the image: a blob
    holding the list, and a record in the registry from (image or snapshot, what ran, whose) to the
    current list. A hint under a lease; nothing depends on it.
  - More than one per image. Two functions on one base image touch different things, so the key
    includes what ran; and what a tenant's code touched is that tenant's, so a profile is not shared
    across tenants even when the image is.
  - When it is written depends on the job: a function from boot until it has served, refined over its
    first invocations; a restored sandbox from the restore until it goes quiet; a workflow step like a
    function. Recording to exit can list a whole dataset, so entries keep the order of first touch and
    a loader takes as much of the front as its budget allows.
  - It names ranges of the image (guest pages, file ranges), not ranges of blobs, and is resolved
    through the manifest when loaded. Then it survives a repack and a child snapshot can start from
    its parent's profile.
  - It serves twice: as what to prefetch, and as the layout for a full snapshot (hot ranges first and
    together).
  - It gives the scheduler a cheap kind of warm: the profile's blobs already in a worker's cache
    before any instance exists there. The other kinds are a restored, paused instance and an idle
    running one; which a function's pool keeps is a benchmark.
- Still open in this block: copying a large memory snapshot out of a family that should otherwise die
  costs its size; what counts as one family when a cached build layer is shared by many builds; who
  decides a snapshot is worth a full one besides "final image"; whether a full snapshot cuts by offset
  or packs; the scatter policy (shelved by the owner).
- Measured (issue 100, closed; storage lead, pull request 157, 2026-11-29; the repo's
  `crates/rvisor-worker-pager/BENCHMARKS.md` and `crates/rvisor-infra-registry/BENCHMARKS.md`; one
  x86-64 host under WSL2, three runs, the object store a mock on loopback with 2 ms added per
  request). The owner's three targets, as far as this host can say:
  - A delta restores like a full snapshot. Warm, 0.17 to 0.26 ms whether the snapshot is full or 1,
    10 or 100 deltas deep, since the extent tree names every range. Cold at depth 100: 616 ms with
    no hint, 80 ms with the `BlobProfile` as an eight-way prefetch, 10.2 ms in three reads with the
    hot-set index, against 10.1 ms for a full snapshot laid out by the profile.
  - Writing deltas costs what changed: total bytes written were 1.005 to 1.007 times the dirty bytes
    when writes cluster and 1.02 to 1.03 when they scatter, with pages rewritten to the same bytes
    dropped by comparing them.
  - A fork tree collects cheaply. On 400 forks in ten families of which two survive, the family
    collector wrote the registry 1.02 times per snapshot against 1.98, ran 1.56 times faster than
    the global rule (30.6 ms against 47.9 ms) and 3.85 times faster than a global staging sweep.
    Copying a 64 MiB survivor out as full ran at 892 MiB/s.
  - A function's cold start on a second worker, with the profile fetched there: 341 ms to 35 ms.
  - In the code: `SnapshotParts` (filesystem always, GPU only with memory), the copy-on-write extent
    tree, a manifest whose parent is provenance only, family arenas deleted by prefix, the
    `BlobProfile` and its hot-set index. The same parts byte is on the wire in version 2:
    `SnapshotRequest.parts` and `SnapshotResponse.captured_parts` (pull request 176, merged
    2026-11-29). Not measured: a real disk's fsync, more than one machine (issue 139).
  - Through the warden (storage lead, pull request 187, reviewed and merged by the kernel lead on
    2026-11-29 with four restore fixes of its own; the lead's report and `crates/rvisor-warden/BENCHMARKS.md`;
    the same host, `runsc` release-20261123.2): a live 16 MiB x86-64 guest on the KVM platform is
    snapshotted in 11.02 ms with the guest stopped for 0.97 ms (full), or 2.27 ms with 0.84 ms
    stopped (a delta of 16 dirty pages), and a lazy restore through the pager is running again after
    3.02 ms. Cold start with a 4 MiB init, three columns: native 1.59 ms, `runsc` systrap 35.38 ms,
    rvisor 24.73 ms on KVM and 179.49 ms on ptrace. The `runsc` checkpoint and restore cells are
    empty: `runsc create` refuses to run rootless on that host. Getting there turned up five bugs
    on the live path, one of them silent loss of delta data on the ptrace platform (a page upgraded
    in place from write-protected was not marked dirty).

Hazards:

- A dedupe hit on a blob the collector has already condemned commits a manifest that can never be
  restored, and an existence cache widens the window to the life of an entry (A:F12, B:F13). A test
  that sweeps while snapshots of repeating content commit.
- On S3 a delete conditional on the ETag does not serialise against a rewrite of the same bytes, which
  has the same ETag; a versioned bucket with delete by version, or reservations through the registry,
  does (A:F12).
- Pass manifests are short-lived and leave garbage at a high rate, which is the condition for the race
  above (`spot.md`).
- The pager cannot check a 64 KiB read against a hash of 8 MiB, and digests supplied by a warden would
  let one tenant poison a cache every tenant shares (A:F11.1).
- Clone resets are lazy and produce no readiness edge, so a task restarted into `epoll_wait` sleeps on a
  connection that now reads as reset (A:F9.3, B:F5.4). M6 demo 4.
- A clone, or a resume from an old stop snapshot, publishes deltas it inherited over what has been
  written since, unless a publish is conditional on the version it was based on (A:F9.4, B:F14.4).
- A sandbox moved to another region faults on base blobs its new pager cannot find unless the
  cross-region read path exists (S:D2.2).

## 4. Pager (warden to `rvisor-worker-pager`)

Requests travel on a shared-memory ring; file descriptors come back on a unix socket. The pager, like
the worker and the switch, treats every warden as possibly compromised: the cache is shared by all
tenants on the machine.

- `resolve(source, range) -> read-only fd, present range` where source is a `BlobId` or an external
  object range (bucket, key, version or ETag, offset). The daemon keeps one sparse file per blob and
  fills it a fetch unit at a time. The warden keeps one descriptor per blob for as long as any address
  space maps it, and maps from it; the host page cache holds one copy for all sandboxes.
- Verification: the pager checks a blob's leaf-digest list against the id and each leaf it fetched
  against the list (section 3). It takes no digest from a warden.
- A warden can only ever map what it was handed. For blobs that follows from ids being unguessable.
  External sources have names, so the worker registers each sandbox's bucket mounts with the pager from
  the spec, the pager checks every external resolve against them, and cached external objects are keyed
  by tenant. External content is pinned by version id where the bucket has versions, otherwise by ETag
  sent as `If-Match` on every ranged read. A changed external object is an I/O error, never torn data.
- Pins: a resolve pins the blob for that sandbox; unmap or exit unpins, and a closed connection
  releases everything that warden held. The pager evicts only unpinned blobs, by unlinking the whole
  file. Holes are never punched in a file that may be mapped.
- Waiting on `resolve` is a short wait: a stop does not interrupt it but waits for it, up to a timeout
  after which the stop is abandoned and retried, never the syscall. So one in-flight fetch can stretch
  a snapshot pause or a drain.
- `prefetch(sources)`.
- `put(memfd_range) -> BlobId`: the daemon hashes and uploads dirty data, both from one private copy it
  takes first, because the warden still has the memory mapped writable.
- Peer ranges for moves: `serve(memfd ranges, key)` on the source, `pull(key, into memfd range)` on the
  target, `release(key)`. Peer ranges are never cached.

Sources are an ordered list of tiers behind one trait; a miss falls through to the next. The owner's full
hierarchy: memory, local disk, peer workers, an AZ bucket (maybe), a regional CDN, the global bucket.
Adding or removing a tier does not change this interface. The peer tier is shelved as a fast follow.
Open: which tier a blob must reach before a manifest naming it may be committed.

A daemon restart invalidates nothing already mapped. The warden's descriptors stay valid, and it
re-declares its pins and re-sends the requests that were in flight when the daemon comes back. Which
fetch units of a file are complete and verified is recorded once a unit is complete, and the record
survives a restart of the daemon. The cache is discarded after a host reboot.

Hazards:

- Unlinking a mapped file frees nothing until the last mapping goes, and the next resolve makes a
  second copy, so eviction has to know the pins (A:F10.3, B:F8.3). M4 demo 4, run against a size budget.
- Adjacent ranges merge into one host mapping only when mapped from the same open file (B:F8.1).
- Each dirtied run inside a blob-backed range splits a host mapping, in the warden and in every stub. A
  guest that writes every other page can push the count past `vm.max_map_count` (65,530 by default) on
  purpose (A:F10.2). The fetch-unit benchmark reports mapping count.
- A restarted daemon cannot tell a finished fetch unit from a torn write by looking at the file
  (A:F10.4). M4 demo 4.
- `F_SEAL_WRITE` fails while a writable shared mapping exists and `F_SEAL_FUTURE_WRITE` leaves that
  mapping writable, so sealing cannot stop a warden changing bytes between the hash and the upload
  (A:F12.4, tested).
- A bucket and key can be guessed where a blob id cannot, and without versioning the content behind a
  key changes under a reader (A:F13).

## 5. Worker API (control plane to `rvisor-worker`)

- The unit is a job. Owner, 2026-11-28, on the step 0 structs: "backend structs are too obviated with
  assuming that the only entity is a Sandbox. for example, TerminateRequest struct internally refers to
  a sandbox_id which... doesn't quite feel right", offering either explicit names
  (`SandboxTerminateRequest`) or "a plain `job_id` with the underlying assumption that Sandbox is one
  type of job and that terminations and snapshotting and resumption so forth might work similarly (this
  is compared to, say, a serverless Function job)". Taken: the second, proposed by Claude and
  confirmed by the owner ("Keep job_id"). The API creates a job, the log assigns its id, the scheduler places it, a worker
  spawns it and reports its exit, and it has a tier; records and worker calls are keyed by job id and
  are the same for every kind. A sandbox is the isolation boundary one warden provides and the first
  kind of job (`JobKind` in the create record). What isolates a job is its runtime, a byte of the
  create record: today only `rvisor`, one sandbox under one warden, so "sandbox" stays the word for
  that runtime and for what an SDK user holds. A type that only makes sense for one kind carries the
  kind in its name. Reserved and not designed: a kind for image builds (discriminant 1) and the
  runtimes `vm` and `bare` (owner, 2026-11-29; `primitives.md`). Not designed: other kinds, and how a
  kind with many replicas maps to jobs (functions and services are both that; `primitives.md`,
  "Reading: a service").
- Three counters, kept apart by name: the leader term of a log shard, the lease term of a worker, and
  the placement epoch of a job.
- `join(identity, host probe) -> worker id, lease, tunnel keys, fleet configuration`: one round trip.
  Membership (`rvisor-infra-membership`) commits the worker and pushes it to the scheduler shards
  (`spot.md`). Leases are durations on a monotonic clock, and each grant starts a new lease term. In G1
  the single-node control plane answers `join` itself.
- `spawn(batch of { request_id, attempt, source, mode, spec, limits })`. Each push carries the leader
  term and the lease term it was issued under, and a worker rejects one that is stale in either.
  - source: manifest, or cold boot. Cold boot names only the spec index blob; the image, argv and env
    are named inside it, and the scheduler never reads a blob. Cold boot is how templates get built.
  - mode: resume or clone (section 3).
  - Two answers per item, neither waiting for the rest of the batch: admitted or refused, at once, and
    later ready or failed. Ready means the warden's control endpoint accepts an exec; that is what
    "returns when the sandbox is interactive" (owner) waits for. Ready is not a log record: if it is
    lost the API front asks.
  - Idempotent on `(request_id, attempt)`. The worker keeps tombstones until the request's deadline.
  - May refuse with a reason code; the worker is the authority on admission. The worker picks the warden
    build and enforces the manifest's minimum build.
- `cancel(request_id, attempt) -> cancelled, running or exited`. It leaves a tombstone, so a spawn that
  arrives after it is refused.
- A job id is (region, shard, sequence), 80 bits (embedding `region_id` bits for direct regional routing
  under autonomous per-region cells), assigned when the create is logged and returned with the commit,
  and kept across resume, move and upgrade. The sequence is the shard state machine's own counter, not
  the consensus index, which numbers batches. It fits in the host bits of an IPv6 address under the
  private prefix.
- The 16-byte request id stays the idempotency key. The shard a create goes to is a pure function of
  the request (its request id, and its tenant if quotas are counted on a home shard; `milestones.md`
  M5), so a retry reaches the same shard. The map from request id to job id is part of the shard's
  compacted state until the request's deadline, and a retry after the deadline is refused. A resume
  goes to the shard in its job id (section 6).
- The placement record is (job id -> worker, attempt, epoch, network id, egress blocks). It is
  committed to the log shard before the push. A request is re-placed on another worker only after the
  first worker answers a cancel with "cancelled", its lease has expired, or the cloud confirms the
  machine is gone. The record routes `terminate` and `snapshot`, and it is what the location lookup
  reads (section 10).
- A move is logged twice: an intent record (source, target), which takes the next epoch for the target,
  then either the new placement or an abort. An abort changes nothing about the source and the taken
  number is never reused. A leader that takes over mid-move aborts every open intent. A prepared target
  and a frozen source ask the shard for the outcome instead of waiting to be told.
- Fencing. To fence is to stop vcpus and every output at once, waiting for nothing; it is not the
  quiesced freeze a snapshot takes. Each warden holds its own lease deadline and checks it inline on
  every output path (ring transmit, volume call, control message), and the worker switch checks it per
  batch, because the worker process may be down or stuck. The warden's deadline is earlier than the
  granter's by the time a fence takes plus clock slack, and a warden that has not fenced by its deadline
  kills itself. After a lapse a worker resumes a fenced warden only once it holds a new lease and the
  shard confirms the placement is still current; otherwise it kills it.
- `snapshot(job_id, mode) -> manifest` with mode fork, stop, pass or move.
- `terminate(job_id, grace)`.
- The log is the interface between the API and the scheduler; there is no call between them. The API
  appends creates and reads placements; the scheduler follows the log, appends placements and pushes
  `spawn`; `terminate` goes from the API to the worker the placement names. The contract to write down
  is the log's client protocol.
- Versions. Record versions and wire versions are separate: records are persisted, so every record
  version ever written stays readable until a migration says otherwise. Frames carry their version,
  both ends agree on N or N-1 at `join` and at the warden control handshake, and a frame has a maximum
  length. (Step 0 checked records against the wire version; the control lead owns the fix. Both this
  and the two bullets above are the orchestrator's decisions on issue 20, not the owner's.)
- `drain(deadline)`: refuse new spawns, flush the exit outbox, report draining to membership. Used by
  autoscaler shrink, host maintenance and spot reclaim alike.
- Exit events sit in an outbox on the worker that survives a process restart, and are deduplicated in
  the log by job id; an exit is accepted when it names the current placement. A warden that ends
  because its sandbox moved away reports "moved", not "exited". The warden journals its exit so one
  that happens while the worker process is down is kept.
- The worker registers each sandbox with the switch and the pager. The warden supplies nothing either
  of them trusts. A warden never connects out: it binds one listening socket before its jail is
  applied, and the worker, pager and switch connect to it and are identified by peer credentials.
- The worker keeps a small journal: tombstones, the exit outbox, the highest leader terms it has seen,
  quarantine timers. It has to survive a restart of the worker process, not a reboot, since a reboot
  kills every warden and starts a new lease term that invalidates every older push. Memory-backed
  storage is enough.
- Explicit state machines (owner, 2026-11-29/30): every lifecycle in the control plane and worker is an
  explicit enum with validated transitions — Worker, Job, Attach, and Region. The worker state machine is:
  `Provisioning → Attesting → Joining → Active ↔ Upgrading → {Cordoned, Draining(reason, deadline)} →
  Drained → Terminating → Terminated | Lost`. `Cordoned` means unavailable for new placements while
  existing jobs keep running undisturbed and the autoscaler does not terminate the host (ops/debugging);
  `Draining` means unavailable for new placements and actively evacuating/waiting out existing jobs.
- Binary versioning & internal security (owner, 2026-11-29):
  - Every rvisor binary uses exact monotonic integer versioning **`vN`** (e.g., `v1`, `v42`, Cloud
    Hypervisor style) for feature flags, compatibility checks, and CD rollouts.
  - All internal TCP links (`RVSC`, `RVSP`, `RVMB`, `RVDT`, Raft, worker↔control, cross-region) use
    per-connection **mTLS 1.3 X.509-SVIDs** issued by `rvisor-infra-svid` (per-hyperscaler `NodeAttestor`
    for worker bootstrap, two-loop zero-downtime key rotation).
- Hardcoded per-job machine directory & nested cgroups (owner, 2026-11-29/30):
  - Every job gets a hardcoded deterministic host directory layout (e.g., `/run/rvisor/jobs/<job_id>/`
    and staging/mount dir) holding the warden's listening Unix socket, per-job staged files, and optional
    host-to-guest bind/mount staging. Deterministic socket paths let both live `rvisor-worker` upgrades
    and crash recovery reattach to running wardens through one code path.
  - Each job runs in a **two-level nested cgroup v2 hierarchy** (`job-<id>/warden` and `job-<id>/guest`)
    so warden and guest memory are accounted separately and warden memory reservation is tuned
    independently of guest memory.
- Direct interactive attach (owner, 2026-11-29): for interactive sessions (`rvisor shell`, PTY/exec
  streams), the API issues a short-lived signed attach ticket so the user's client connects directly to
  the target worker/warden (or edge), bypassing the control plane on the byte stream.
- Capacity and telemetry are sent in batches and may be stale. Each telemetry batch says, per shard,
  the last placement it reflects (section 7), and reports per-job/host memory readouts including cgroup
  v2 **`interval_peak_rss`** and **PSI stall counters** (`memory.pressure`, `cpu.pressure`) so sub-heartbeat
  spikes are visible to estimators and the backtester at heartbeat granularity.
- Port traffic does not use this API; it goes through the edge and the worker switch (section 10), and
  so do exec and PTY streams once M6 exists. Until then exec and PTY attach reach the warden's control
  endpoint through the worker, which M2's demo and the "first exec" measurements of M3 and M5 need.

Hazards:

- An exit queued by a source between a move's intent and its freeze must stay valid if the move aborts
  (S:D8.1).
- A partitioned worker's switch does not know a newer epoch exists, so stale-epoch drops cannot be the
  only fence (S:D8.4).
- Nothing on a reclaimable worker's disk survives the machine, so the outbox is only as durable as the
  host (`spot.md`).
- A `spawn` answered once per batch holds every create in it behind the slowest restore (A:F15.3).
  M5 demo 2.
- A retry that reaches another shard, or arrives after compaction dropped its request id, creates a
  second sandbox (A:F15.2). M5 demo 1, with client retries during the leader kills.
- A worker holds no placement epoch for a sandbox it never hosted, so a delayed push is stopped only by
  the leader term, the lease term or a tombstone (A:F16.2).

## 6. JobCreateRequest

Fixed 192 bytes, three cache lines. Per job the log also takes a placement and an exit record, so
budget about 256 bytes per job: 256 MB/s at 1M/s, spread over shards.

| field | bytes |
|---|---|
| request id (idempotency key) | 16 |
| tenant id | 8 |
| blob tag (algorithm and class; both digests name index blobs) | 1 |
| job kind (sandbox is 0) | 1 |
| manifest digest | 32 |
| spec digest (zero if none) | 32 |
| shape class | 4 |
| cpu millis, memory MiB | 8 |
| affinity hint (worker, AZ, region, volume) for sticky restore | 16 |
| deadline, flags, policy id, record version | 18 |
| job id, for a resume (zero for a create) | 10 |
| runtime (`rvisor` is 0) | 1 |
| reserved | 45 |

- A record is a create or a resume, said in the flags. A create gets a new job id. A resume names
  an existing one and is routed to the shard in that id, which is the only place that can decide
  whether the job is already live; otherwise two resumes of one job can both run. A second
  record kind would do as well as the field.
- The kind byte is all the fixed records know about what a job is. Anything specific to a kind goes in
  the spec blob. Kind 1 is reserved for image builds and refused until something implements it.
- The runtime byte says what isolates the job on its worker (owner, 2026-11-29: "we should reserve a
  runtime byte now yea"). Only `rvisor` exists, so the struct has no field for it: encoding writes 0
  and decoding refuses anything else. `vm` and `bare` are the owner's roadmap: "`vm` gpu sandboxes
  would be cool yea; `bare` for our own services is good dogfooding. runtime can also be reused for
  functions/steps as well". Kind and runtime are independent: kind is what the control plane does
  with a job, runtime is what isolates it.
- The shape class is an interned id filled in by the API front from metadata cached per manifest
  digest. It covers architecture, platform class, exact GPU model, configuration, slice profile and
  driver, and for classes that allow non-KVM platforms the guest-visible CPU feature set. The scheduler
  never reads a manifest. The minimum warden build is not a placement constraint; the worker checks it
  where it picks the build (section 5).
- Flags carry the job tier (settled 2026-11-29: `on-demand`, `spot`, `batch`), the preemption outcome a
  spot-tier job chose, a `sensitive` flag, and a region pin (`spot.md`).
- Job scheduling constraints (owner, 2026-11-29):
  - `tier`: `on-demand` | `spot` | `batch`
  - `runtime`: `rvisor` | `rustvm` (`vm`) | `bare`
  - `cpu_caps`, `arch`, `os`
  - `cpu_perf`: baseline score from the offline frozen Machine Registry populated by `rvisor-infra-ami`
    (e.g., `--cpu-score=1.5` or `--cpu=zen5`; no boot-time benchmarking on workers — worker `Hello` only
    verifies fast sysfs/CPUID/PCI facts against the registry)
  - `gpu`: kind + quantity
  - `region`: cloud-agnostic logical region (`us-west`, `latam`, `eu-west`, `jp-east`)
  - Resources: `vcpus` requested/limit (min & default `0.125`), `ram` requested/limit (min & default
    `256 MiB`), `disk` (min & default `10 GiB`)
  - `sensitive`: non-bursting job placed onto a dedicated, isolated NUMA/chiplet-sliced worker pool with
    predefined `cpu:ram` ratios.
- The spec blob holds what is shared by many creates (mounts, network policy, default env). Anything
  unique to one create (commands, secrets) is sent by the client over the data path after start, not
  through the log.

## 7. Scheduler, autoscaler, OOM hooks & backtester

Owner decisions (2026-11-29/30): every hotpluggable policy surface uses **Netfilter-style hook chains**
(narrowing `match_predicate -> action | Continue`) running Wasmtime modules, backed by immutable
`ArcSwap<HookChain>` snapshots and a deterministic discrete-event backtester sharing the exact same
code paths.

### Hotpluggable hook chains
- **Hook surfaces:**
  - **Scheduler (`place`):** e.g., non-bursting jobs routed to a moving-trunk packing hook, bursting jobs
    routed to a Po$k$C spread hook (with `k` tuned via the backtester).
  - **Worker OOM eviction (`evict`):** takes job tier and usage excess as inputs (e.g., tier-weighted
    `excess_over_requested` rather than a hardcoded "spot first" order).
  - **Memory usage estimator (`usage_estimator`):** default hook candidate is an EQ peak-hold decaying
    memory estimator over per-job heartbeat samples.
  - **Autoscaler (`scale`):** consumes twofold scheduler demand (passive demand + pending unplaceable
    demand) and emits launch/drain actions.
- **Chain updates, deletions & safety:**
  - Each hook point holds an immutable versioned snapshot (`chain_epoch`, `chain_hash`) behind `ArcSwap`.
    In-flight passes hold one `Arc` to completion — zero mid-pass tearing.
  - Updates use **declarative whole-chain CAS swaps** (`expected_epoch`), with optional `requires` /
    `conflicts_with` validation. Deleting a hook causes previously matched traffic to fall through cleanly
    to the next matching hook and finally to a **non-deletable built-in terminal fallback**.
  - **Non-overridable guardrails:** built-in pre-filters (shape class, tier eligibility, draining/cordoned
    workers, NUMA `sensitive` pool isolation) and post-guardrails (hard feasibility, non-bursting
    `on-demand` OOM protection) cannot be bypassed or deleted by any hotplug hook.
  - **Stateful hooks on deletion/swap:** raw heartbeat observations live in a core-owned ring buffer so
    falling through or swapping to a new estimator warm-starts cleanly without a cold-start blind spot;
    hook-private derived state is keyed by `(hook_id, state_version)` and swept once old `Arc`s drop.
  - **Benchmarking requirement:** benchmark runtime scaling with hook count in a chain and the marginal
    overhead of each check/guardrail so hot-path budgets stay verified.

### Two-ledger capacity, bursting & scheduler inputs
- `place(requests, workers, reserved, excluded, seed, out, trace)`: one call per batch.
  - `workers` is a columnar table, possibly stale, copied into the plugin's memory for each call; the
    host's copy is authoritative. It carries each worker's locality (region, AZ, VPC), reclaimability &
    notice, Machine Registry class/NUMA pool, and **two capacity ledgers**:
    - `guaranteed_free = allocatable - sum(on_demand.requested)` (`spot`/`batch` consume 0
      `guaranteed_free`), protecting committed `on-demand` reservations.
    - `effective_free`: live memory/CPU readouts (via `usage_estimator`, e.g., EQ peak-hold) plus an
      initial startup reservation weight for newly placed `spot`/`batch` jobs.
  - `reserved` is this shard's own placements that the worker's telemetry does not yet reflect. The
    shard drops a reservation when a telemetry batch says it reflects that placement (section 5).
  - `excluded` lists workers that already refused a request in the batch.
  - `seed` lets shards randomise ties so they do not stampede the same workers.
  - Still a pure function of its inputs, so a recorded batch can be replayed against another hook chain.
- The host buckets requests by shape class before calling. Within a batch the hook chain spends capacity
  from its own copy; the host checks the result against its own numbers and re-places what does not
  fit. The worker's admission check is still the arbiter.

### Autoscaler & hyperscaler adapters
- **Singleton per region:** one active `rvisor-infra-autoscaler` per region using an active-passive lease
  to prevent overlapping rolling deploys/restarts.
- **Twofold demand feed from scheduler:** (a) passive demand (live job count + requested CPU/RAM/disk/
  GPU/tier/capabilities) and (b) pending unplaceable waiting demand.
- **Generic per-hyperscaler adapters (AWS first):** startup cloud-side state reconciliation against
  serialized state; spawnable instance catalog & quotas; **EC2 `CreateFleet` in instant mode (no ASGs)**;
  worker-pushed metadata spot preemption notices; plus a dedicated **1:1 SSH bare-metal daemon adapter**
  for bare-metal/fixed reservations. Launch choice (spot vs on-demand) is determined by **quotas first,
  then type of demand**.
- **Offline Machine Registry (`rvisor-infra-ami`):** hyperscaler instance types and bare-metal classes
  are configured/profiled offline so the autoscaler knows exact CPU/RAM/disk/GPU/caps/`cpu_perf` up
  front without boot-time benchmarking.

### Deterministic DES backtester & shadow mode
- Scheduler, autoscaler, OOM policy, and `usage_estimator` share **sans-I/O cores** behind thin traits
  (`Clock`, `Rng`, `CloudDriver`, `Transport`), so the backtester executes the **exact same compiled code
  paths and Wasmtime hook chains** as production.
- **Discrete-Event Simulation (DES):** priority queue ordered by `(timestamp_us, seq)` acting at the
  granularity of **every job event + every worker's batched heartbeat** (carrying `interval_peak_rss` and
  PSI counters), using change-point compressed trace logs. Includes explicit closed-loop models for
  eviction retries and CPU contention stretch, calibrated by baseline prod replay and validated in live
  **shadow/counterfactual mode** before flipping candidate hooks live.

Hazards:

- WebAssembly has no read-only linear memory, so a "read-only view" can only be a copy the host
  refreshes: about 1.3 MiB a call for 20,000 workers at 64 bytes each (A:F17.3).
- Telemetry sampled before a placement can arrive after it. Reservations dropped on arrival, not on
  what the batch reflects, undercount, and the refusal rate that justifies shared placement rises
  (A:F17.2). M5 demo 1 reports it.
- Requests of one shape class differ in size, so a host that decrements capacity per placement and a
  plugin called once per batch cannot both be the one doing the arithmetic (A:F17.1).
- Deleting a hook in a packet-filter chain can expose downstream hooks to traffic an earlier hook used
  to shadow unless hooks carry explicit narrowing predicates and swaps validate the full chain.

## 8. Shared volume metadata

Per-volume replicated state machine, close-to-open consistency. Shares one replicated-log library with
the request log.

- Transport: the warden's volume client talks over a ring to a relay in the worker tier, as it talks to
  the pager; the relay holds the connections to the volume service and allows only the volumes named in
  the sandbox's spec. The service is never reachable from a sandbox's network, so a sandbox with egress
  denied can still mount a volume.
- A session is (volume, job id, placement epoch). Every call carries a sequence number and is
  idempotent. After a move, a resume, a relay restart or a change of leader the client opens a new
  session and re-presents its leases; a higher epoch supersedes the old session.
- Namespace: `lookup`, `readdir`, `getattr`, `setattr`, `create`, `mkdir`, `unlink`, `rename`,
  `truncate`. Readers revalidate on open. A rename across directories is one operation at the service.
- The tree is stored as index blobs, copy-on-write, and the state machine holds root ids plus a bounded
  unflushed tail. That keeps the rule that only index blobs hold references, makes live volumes
  garbage-collection roots, and makes `snapshot(volume) -> root` a fork of committed state at a log
  position. A snapshot that must include unpublished data recalls leases first and takes time
  proportional to that data.
- `acquire_lease(target, mode, job_id) -> epoch`, with a `recall` message. Modes: exclusive (writes
  stay local until close) and shared-write (several writers; each publishes on close).
- `publish(inode, extent_delta, times, epoch)` on close, on fsync, on unlock, on `msync`, and when a
  shared mapping is unmapped. A stale epoch is rejected. A publish raises the file size to cover its
  extents and never lowers it. Each extent has a version; concurrent publishes resolve per extent, last
  publish wins, and compaction swaps only against the version it read.
- `lock` / `unlock`: advisory byte-range locks keyed by (job id, opaque owner); the warden supplies
  the owner and implements Linux's rules for each lock kind. Acquiring a lock revalidates the file. A
  holder of an exclusive lease locks locally and hands its locks over on recall.
- A writable shared mapping of a volume file is allowed under an exclusive lease and refused otherwise.
- Directory leases let a sandbox create and unlink under a directory locally and publish in batches.
  A lease comes with a reserved range of inode ids. A directory created under a lease is leased to its
  creator until published. Another sandbox's lookup, readdir or getattr under a leased directory recalls
  the lease. Batches are capped in size and age. `fsync` on a file publishes its creation; `fsync` on a
  directory flushes the batch.
- Recall timing: a holder that neither acknowledges nor reports progress within a few seconds is
  revoked. A holder that is publishing keeps its lease while it reports bytes remaining. A planned pause
  is announced with a bound and silence is excused until then. A holder that overruns loses the lease
  and its unpublished data becomes ordinary local dirty data. Timers get a grace extension after a
  change of leader.

What close-to-open means in practice (for the owner): SQLite in write-ahead-log mode cannot be shared
between sandboxes, as on NFS, and fails loudly here rather than corrupting. A file created under a
directory lease becomes visible to others at close, by recall. Durability is at `fsync`, not at `close`.
Appends from two sandboxes can interleave as on NFS.

Hazards:

- A local directory lock held across a call to the service deadlocks opposed renames (B:F15.2).
- Two writers inside one 4 KiB extent lose the bytes only one of them wrote unless the publish is
  conditional on the extent version (B:F14.4).
- A fixed short recall timeout revokes a live holder in the middle of a large publish (B:F16.3).

## 9. Upgrade and version skew

Requirement (owner): every component is upgradable while sandboxes run, and no binary may stay stale
because a sandbox on the machine has not exited.

| Component | How it upgrades under live sandboxes | What that needs |
|---|---|---|
| Scheduler and autoscaler plugins | Load the new module, switch atomically | Plugin interface version |
| Control services | Rolling restart; state lives in the replicated log | Protocols accept N and N-1 |
| Worker (`rvisor-worker`) | **Side-by-side spawn + `AF_UNIX` (`SCM_RIGHTS`)** (owner, 2026-11-30): `vN` enters `Upgrading`, spawns `v(N+1)` which completes all cold init before taking over, hands over listener FDs + hot state over Unix socket with atomic `ACK` rollback, and `v(N+1)` reattaches to running wardens at their hardcoded per-job host directory paths (sharing the crash-recovery path). Benchmark hermetic cutover pause against `systemd FDSTORE` and `execve` + `memfd`. | Hardcoded per-job host dir, versioned `HandoverSnapshot`, journal for exit outbox & tombstones |
| Pager (`rvisor-worker-pager`) | Restart. Blob mappings and descriptors outlive the process; wardens re-declare pins | Pin re-declaration |
| Worker switch | Restart; the worker re-registers every sandbox. State the switch learned per sandbox survives outside the switch process | Re-registration by the worker |
| Edge (`rvisor-infra-edge`) | Rolling. Packet routing keeps no state. The TCP proxy tier for shared IPv4 addresses gives its connections a bounded drain and then resets them (section 10) | Stateless routing; resumable streams |
| Warden | Blue-green on the same host, by the commit rule below | Versioned table schemas with upgrade steps |
| Device broker (GPU sandboxes only; owner, 2026-11-28: "Device broker process") | Outlives wardens by design. A new warden attaches as standby and may issue nothing until commit; the broker tears down when its last warden detaches. The broker itself is replaced only by a GPU checkpoint and pause, or at a maintenance deadline where checkpointing is unsupported | Kept small: issues ioctls and mappings from a shared arena, knows no driver ABI; versioned protocol to the warden |
| Worker bundle | New machines start on the current bundle; one older than N-1 replaces itself before joining (`spot.md`) | Content-addressed, signed bundle |
| Host kernel, hardware | Drain by live migration | Already required |

In-place exec was rejected: it invalidates KVM descriptors, kills the guest-side threads, and leaves
nothing to roll back to if the new binary dies while loading.

Rules:

- Warden commit rule. The new warden loads, runs upgrade steps into fresh memory, rebuilds platform
  state and attaches to rings, sockets and the broker as standby. It reports ready without having run a
  guest instruction, sent a frame, or written to anything the old warden shares. The worker then retires
  the old warden, and only then does the new one resume. Before that a failure unfreezes the old one
  over untouched state; after it a failure is an ordinary crash.
- Warden upgrade is the Resume restore path with descriptors passed instead of blobs fetched. Guest
  memory passes by descriptor. Under the starting-point table backing (private mappings) dirty table pages are copied; the pause
  is proportional to dirty table pages.
- No upgrade starts while a snapshot commit or a peer pull is in flight, or on a worker that is draining.
- A snapshot carries one schema epoch for its whole table set, and an upgrade step is a function over
  the table set. Steps are kept indefinitely and chained, so any stored snapshot loads on any later build.
- When a build becomes current, templates are upgraded once and stored as new table images; other
  stored snapshots upgrade at load.
- Schema changes are add-then-switch: a build may add columns, which the previous build ignores; a
  layout change adds the new column and writes both, switches reads at activation, and removes the old
  column in a later build. The simpler alternative, to choose when the framework is built: roll forward
  only, with rollback limited to sandboxes not yet upgraded.
- CI snapshots on the previous build, restores on the new one, then runs conformance.
- Binary versioning (owner, 2026-11-29): all rvisor binaries (`rvisor-worker`, `rvisor-warden`, control
  services) carry exact monotonic integer versions **`vN`** (e.g., `v1`, `v42`). When CD lands a new
  `rvisor-warden` `vN` on a machine, newly spawned jobs pick it up immediately while existing sandboxes
  keep running or upgrade via the blue-green handover below.
- Every wire protocol (worker API, pager, dataplane rings, volume metadata, request record) negotiates a
  version and supports N and N-1.
- Warden builds are content-addressed and fetched as blobs, so any worker can run any build. The warden
  version is per sandbox and independent of the worker's version.

Hazards:

- A template many schema versions old is rewritten by every clone, privately, on the create path, unless
  templates are upgraded once (B:F10.4).
- A new warden that sends before commit and then fails makes the old one reuse TLS record numbers
  (S:D11.1).
- Page tables and stubs exist twice during a handover; admission needs the headroom (B:F10.3).

## 10. Dataplane (warden, worker switch, edge)

Owner, 2026-11-28: sandbox-to-sandbox networking "should Just Work", through "a virtual network device
that can address by sandbox uuid or something customizable"; ingress "TLS should be brokered at the
worker level, but the warden can be the one that actually consumes the connection"; packet filtering is
"an incremental thing" for the network crate. Everything below those quotes is my sketch.

Addressing and reachability:

- Each sandbox has one virtual NIC: a pair of shared-memory packet rings to the worker switch. No host
  network namespace or veth is created per sandbox.
- A sandbox's IPv6 address is derived from its job id under the deployment's private prefix, so
  nothing is allocated and nothing changes on a move. The job id and tenant-chosen aliases resolve
  as names through the switch's DNS. A clone has a new id and therefore a new address.
- Every sandbox also has the same fixed local IPv4 address, which the warden's stack translates onto
  its egress block. Sandbox-to-sandbox traffic is IPv6 and names only. Open for the owner: programs that
  speak only IPv4 to their peers then do not work between sandboxes; per-network IPv4 allocation is the
  alternative.
- Reachability is scoped to a tenant's network. The placement record carries the network id; the source
  switch drops silently when networks differ and no rule allows it, and the destination switch checks
  again against the network id stamped in the tunnel header.
- Location is a read of the owning shard's placement table, which the job id names. Any replica may
  answer; a stale answer is corrected by "moved" with the newer epoch. Anything older than the known
  epoch is dropped, which prevents loops. Switches also evict a departed worker's entries when
  membership says it left.

Ingress:

- The edge terminates no TLS. Where a sandbox has its own public address the edge forwards by
  destination address and keeps no state, and the warden's stack owns the client's TCP connection.
- Where an address is shared (IPv4, port 443) something has to terminate TCP to read the server name. A
  proxy tier at the edge does, behind a balancer that keeps flows on one node, and carries the
  still-encrypted bytes to the sandbox over an internal connection that moves with the sandbox. The
  internal leg starts with a preamble carrying the client's address; the warden consumes it and presents
  the client as the socket's peer. The client-facing leg dies with its edge node. Owner, 2026-11-29:
  wanted ("will definitely need a proxy as something that the networking folks build"), with a public
  IPv6 address or a dedicated URL as the other ways to expose a job. As sketched the proxy never sees
  a request, so it balances per connection; what a pool of replicas needs beyond that is in
  `primitives.md` ("Reading: a service"). Measured in issue 101 (pull request 131): the shared edge
  stays pass-through, and a pool that needs per-request balancing gets a router of its own inside the
  tenant's boundary.
- TLS. The warden runs the handshake and asks the worker only to sign; the worker holds certificate
  keys as a cache, signs on its own queue, and rate-limits per sandbox. Session keys and record state
  live in the warden, in a record layer whose state it can serialise, so a TLS connection moves like any
  other. First version: TLS 1.3 only on warden-terminated ports, no session tickets. The spec says, per
  exposed port, whether the warden terminates TLS and to which guest port the plaintext goes, or passes
  it through.
- Replies on a connection accepted on a public address leave with that address through the edge that
  owns it, never through the egress block.
- Exec and PTY streams arrive at a control endpoint in the warden with its own address under a separate
  prefix, routed only from edges, authenticated, and demultiplexed before any in-sandbox packet filter.
  They stay resumable by (session id, offset).

Egress (owner, 2026-11-28: "Yes, port blocks", after the survey in `egress-survey.md`):

- Each sandbox that may send to the internet owns a block of ports on a shared public address. The
  warden's stack translates; the switch drops any packet whose public source is outside the sandbox's
  blocks. Translation state lives with the sandbox and moves with it.
- A public address is owned by one replicated group: a request-log shard for the shared pool. The shard
  assigns the block when it places the sandbox and writes it in the placement record, so there is no
  extra write and no worker that must stay alive. Blocks are held while the sandbox is placed; released
  blocks are quarantined in the group for the peers' TIME_WAIT if they were ever used. More blocks are
  one log record each.
- The edge resolves (address, port) to block, to job id, to (worker, epoch) with the lookup it uses
  for ingress, caches the answer, and keeps no per-flow state.
- A tenant's reserved egress address is the same mechanism with its own owning group.
- To measure: assign at placement (one block per placed sandbox that may egress) or on the first
  outbound flow (one log record, the first packet waits a commit). If both disappoint, the alternative
  is chunks of blocks leased to workers with a block detached to the sandbox when it moves (S:D1).
- ICMP errors are routed by the header they quote; echo is translated by identifier within the block.
  Later fragments of a reply carry no ports, so on a shared egress address they are dropped; what is
  lost is fragmented UDP replies. The switch's DNS proxy advertises a small UDP payload size.
- Egress policy (CIDR and domain allow and deny lists) is enforced at the switch and its DNS proxy.
  State the switch learns from DNS answers belongs to the sandbox and survives a move and a switch
  restart; the warden must not be able to widen it. Domain rules are a guardrail, checked against the
  TLS server name in the warden's stack; CIDR rules are the hard boundary. Under domain-only rules UDP
  is denied unless a CIDR rule allows it.

Moves:

- Cutover: the warden's receive path parks at a batch boundary with its consumer index published; the
  index travels in the manifest and the switch forwards from it. The source switch drains; the target
  switch buffers; the location epoch advances; the source forwards stragglers for a bounded grace period
  and answers "moved". Edges are told when the move commits, without waiting for them. There is no
  fleet-wide acknowledgement, which one dead switch could stall. TCP and TLS state travel in the
  transient manifest. Handshakes in progress at the freeze get a short bound and are then reset.
- Invariants (owner, 2026-11-28: "not split brain and not double process packets"). At most one
  instance of a sandbox runs at any time (section 5). No packet is consumed by two instances. Packets
  may be lost at cutover; they may not be delivered twice by us.
- Cross-region moves (owner, 2026-11-28: "cross-region too but this should rarely happen"). The private
  prefix is deployment-wide. A public address belongs to one region, so the return path of a flow is
  chosen by which region owns its local address: flows on an old address are relayed through the origin
  region's edge in both directions, and new outbound flows take a block in the new region. A sandbox may
  hold several (region, address, block) entries after chained moves. Target choice prefers the same VPC,
  then AZ, then region.

Packet filtering inside the sandbox comes later, as incremental work in the network crate.

Hazards:

- A TLS ClientHello with a post-quantum key share spans segments, so a per-packet server-name check at
  the switch is bypassable and breaks honest clients (B:F2.3).
- Consistent hashing alone cannot drain a proxy node (B:F4.1).
- A 64 KiB frame from the ring cannot be cut up by the host's UDP segmentation; the switch segments the
  inner TCP itself (B:F5.3).
- A task parked in `epoll_wait` is never woken in a clone unless the epoll instance notices the sandbox
  epoch changed (B:F5.4).
- A tunnel with no connections never times out; without eviction on the membership feed a peer keeps
  sending to a dead worker (S:D14.2).

## 11. Guest interface (warden to processes inside the sandbox)

Requirement (owner, 2026-11-28): guest processes get an in-container hook to interact with and receive
signals from, including a preemption signal and a "you just got forked" signal.

Decided (owner, 2026-11-28: "Warden-served files"): the warden serves it directly as a small
pseudo-filesystem (for example at `/run/rvisor`), so no daemon has to run inside the container and any
language can use it by reading files. The record kinds and file names below are still my sketch.

Mechanism (owner's suggestion, 2026-11-28: an equivalent of what the kernel uses for special files such
as cgroup's). Linux backs those with attribute files: a read runs a show handler, a write runs a store
handler, and the kernel can wake pollers when the value changes. The warden needs exactly that for
`/proc`, `/sys` and cgroup files anyway, so `rvisor-kernel-fs` gets one attribute-file framework (show, store,
notify; one file per attribute, registered) and the guest interface is built on it.

Conventions borrowed from cgroup v2:

- `events`: flat `key value` lines of counters, as in `memory.events`. Each open file remembers the
  change count it last saw, set on open and whenever the content is generated (a read from offset 0, not
  the end-of-file read that follows it), and `poll` reports `POLLPRI|POLLERR` whenever the current count
  differs, as kernfs does. A change that lands while nobody is waiting is therefore still delivered,
  including `cloned` being bumped at restore before tasks re-enter `poll`.
  Keys: `cloned` (counts clones in this sandbox's ancestry), `resumed` (counts restores of a durable
  manifest; a move or an upgrade bumps nothing), `maintenance`.
- `maintenance`: one line per active event, `<id> <migrate|pause|terminate|renumber> <remaining_ms>`,
  empty when there is none. This is the preemption signal. `renumber` warns that flows on a public
  address that cannot leave its region will be reset at the deadline (section 12).
- Holds are scoped to an open file descriptor, as pressure triggers are: a process opens `hold`, writes
  what it wants to be waited for and for how long at most, and is given until it acknowledges with the
  event's id or the deadline passes. If the process dies the descriptor closes and the hold is released.
- A process can ask for a signal of its choice to be raised when a key changes. The request is scoped
  to its thread group, cleared on exec, and limited to catchable signals.
- `meta/*`: read-only single-value files (job id, template, region, job tier). No network metadata
  endpoint.
- `snapshot` and `fork` are transaction files, not plain attributes. The write returns before the world
  stops; a read on the same open file blocks for the result and says whether the reader is the parent or
  the clone. The open file's row records the snapshot generation it waits for and the sandbox epoch, and
  a restore resolves a waiting row from those. `lifetime` is a plain attribute.
- Files that change the sandbox (`hold`, `snapshot`, `fork`, `lifetime`) default to root-only.
- Resource limits are not reported here. The standard cgroup v2 files under `/sys/fs/cgroup`
  (`memory.max`, `memory.current`, `memory.events`, `memory.pressure`, `cpu.max`, `pids.max`) reflect the
  sandbox's limits, so container-aware runtimes size themselves without knowing about rvisor.
- An optional `rvisor-guest` library and CLI wraps these files; nothing depends on it.

Exec, PTY and file access for SDK clients do not need an in-container daemon either: the warden starts
processes and reads files itself, on behalf of the edge, or of the worker until the dataplane exists (M6).

Events are the primary way userspace learns it was cloned. The warden does not zero wipe-on-fork memory
in a clone (owner's call; revisit at security review, see `milestones.md` M3).

## 12. Multi-region cells, region evacuation & region blackout

Owner, 2026-11-28/29: autonomous **per-region cells** (each region runs its own control plane, request
log shards, scheduler, singleton autoscaler, and durable blob tier; `JobId` embeds `region_id` bits for
direct SDK/ALB routing) paired with a **thin global store/outbox** for per-tenant metrics, logs, billing,
and region/job blackout status. Cross-region moves cover emptying a region ("Evacuation too"), and
confirmed entire-region blackouts are explicitly handled for eligible workloads.

### Planned region evacuation
- Every replicated group (request-log shards, volume state machines, worker membership, the manifest
  registry) supports membership change, so its replicas can be moved to another region without changing
  which group owns what. A sandbox never changes shard. The membership group carries a directory from
  group to replica set and is itself found from a seed list. The location lookup is a derived view with
  instances in every region.
- Order: mark the region draining; switch durable writes of everything still in it to the destination
  tier; add learners for every group in the destination; replicate reachable blobs, repeating until a
  pass copies nothing, with no sweep in either tier meanwhile; move sandboxes, grouped by shared volume,
  flipping a group's voters when most of its users have moved; retire or move addresses; check; switch
  off.
- A region is empty when no worker in it is a member, no group has a replica in it, no live blob exists
  only in it, and its edge relays nothing.

### Unplanned region blackout (owner, 2026-11-29)
- Each region has an explicit Region state machine (`Healthy → Degraded → Blackout → Recovering`).
- On a confirmed entire-region blackout, the thin global store marks affected jobs as
  `region_blackout` / `missing` (feeding `/v1/frontend/*` and CLI queries cleanly) and reschedules
  eligible `spot` and `batch` jobs into healthy peer regions in the same blob **replication group**
  (section 3), using epoch fencing so a recovered origin region cannot split-brain resurrected jobs.
  `on-demand` jobs that were not replicated or are region-pinned remain marked `region_blackout` rather
  than silently rolling back.

What survives, open for the owner:

- Flows survive only on dedicated per-sandbox addresses and on egress pools from a prefix the operator
  announces itself. On AWS no public-address flow survives: a bring-your-own range lives in one region
  at a time and takes hours to days to move (S:D3). Those flows are relayed through the origin edge
  until a deadline and then reset; the guest sees the deadline on the `maintenance` line.
- Flows through shared-address ingress never survive, on any network.
- A sandbox whose GPU state cannot be checkpointed (a MIG slice, unified memory, a graphics context)
  cannot be moved or snapshotted, so evacuation can only end it at a deadline with notice (S:D2.5).
  A region-pinned sandbox is stopped with a snapshot.

## 13. Client SDK and the local stack

Owner, 2026-11-28: "as a prompt for how you might structure a user-facing python SDK, you could probably
take some design inspirations from modal's SDK", with this sketch:

```
import platform from rvisor
import Sandbox from rvisor

# which server this talks to is via env var
# eg. RVISOR_PLATFORM_GATEWAY_URL or something yk
# could be localhost, could be the prod guy, etc...

@platform.App()
def main():
  sb = Sandbox() # burstable cpu, burstable ram, default ubuntu slim
  snapshot = sb.exec("sleep 1", snapshot=True) # snapshots if exec success - good qol!
  sb2 = Sandbox(image=snapshot) # use like this too
  # etc...
  pass
```

And: "as part of an intermediate goal, you'll want to be able to stand up the entire e2e stack locally
(either on [the arm64 dev machine (macOS + Linux container)] or on [the x86-64 dev host (WSL2, nested AMD-V /dev/kvm)])".

The sketch shows the flavour and nothing more. Owner, same day: "my example was just to show that
it's kind of modal-y and nothing more lol, you shouldn't use my limited example as exact compass". And
on naming: "`platform` being shadowed is kind of lame, how about just `from rvisor import rvisor` and
`rvisor.App()` etc? it's kind of boring but boring is good".

So what is fixed is small:

- A Python SDK in the style of Modal's, entered through `from rvisor import rvisor`, with `rvisor.App()`
  and the rest hanging off that name.
- Which server it talks to comes from an environment variable, so the same script runs against a local
  stack or production.
- The rest of the surface is the SDK package's to design, with Modal's SDK as the reference for what
  feels right. Ideas in the sketch (a sandbox that works with no arguments, a snapshot returned by a
  successful `exec`, a snapshot usable as an image) are welcome, not required.
- It grows with the milestones: create and terminate at G1, exec at M2, snapshot and clone at M3.
- The local stack is one command that brings up the API, the log, the scheduler host and a worker on
  one machine, natively on Linux and inside the Linux dev container on a Mac. It is the G1 end-to-end
  test kept running, and the SDK points at it through the environment variable.
- One end-to-end suite runs against that stack through the SDK and grows with every milestone (owner:
  "the eventual e2e should test *everything*", incrementally: first that things work end to end, then
  "snapshots, gpus, forking, execs, perf hill climbing, whatever else").
- gVisor is the suite's yardstick (owner: "continuing to use gvisor as a standard candle (at least when
  the swarm gets to the point of e2e tests)"). Each scoreboard reports native Linux, `runsc` and rvisor
  from the same machine and run, with the `runsc` version and platform recorded. `runsc` is a
  comparator only; nothing runs on it.
