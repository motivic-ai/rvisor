> Sanitized copy of the owner's design note as of 2026-11-30 (host, account, and fleet-operation details removed).

# rvisor object model (draft 3)

2026-11-28. Answers the original question: how to hold Linux-shaped object graphs (dentries, tasks,
mounts, waiters) in Rust without `Arc<Mutex<..>>` everywhere. Code is illustrative.

Spike 1 has run (2026-11-28, the kernel lead's committed benchmark in the repo at
`crates/rvisor-kernel-table/BENCHMARKS.md`; x86-64, 32 threads, Linux 6.18 under WSL2; not re-run by
the orchestrator). Its verdict is to proceed with columnar tables: against the `Arc<RwLock>` graph at 32
threads the path walk on a shared directory is 77 to 98 times faster, a hot leaf about 16 times, disjoint
directories about 4 times. Two limits on that. The kill criteria below name 64 threads and the machine
has 32, so the top point is unmeasured. And the comparator is the one this file chose, a locked Rust
graph, which is the weakest alternative; how it compares with gVisor's own VFS shows only when both run
the same workload, at M2. The spike also settled the candidates this file left open: a chained hash
table per filesystem for child lookup, padding chosen per table, private file mappings with the
page-map scan for dirty table pages. The implementation is the authority on those; this file's
"candidate" passages are history where they differ.

These are starting points, not specifications. Owner, 2026-11-28: "we shouldn't be overly rigid with
protocols, specs, and whatnot - impl should ultimately be determined by benchmark performance and
simplicity of implementation (i.e. simpler / fewer clock cycles almost always better unless there are
glaring cases that a more complex impl cover better)". Where an implementation finds something simpler
or faster than what is written here, the implementation wins and this file is updated to match.

How to read it. Each section gives the current starting point. "Candidate" marks a mechanism that is one
of several; spike 1 or the package that builds it picks. The hazards near the end are the part that
does not bend: each is a test an implementation has to pass whatever mechanism it picks. Tags name the
finding that carries the argument: `O:` is `triage/object-model.md`, `A:` is `triage/g1-m5.md`.

Review status: two adversarial reviews by gemini-4-neon (`object-model-review-neon-1.md`, `-2.md`). The
second was triaged against the gVisor and Linux sources, and this draft reflects that triage
(`triage/object-model.md`) and the measurements in `triage/g1-m5.md` that bear on the same points.

## The idea in three sentences

An object is an index, not a pointer. Its fields live in plain-data column tables addressed by that
index, split by who may touch them and how often they change. Because the tables are
position-independent plain data, they are also the snapshot format, the fork mechanism and the unit of
warden upgrade.

## Header and columns

```rust
#[repr(C)]
struct Header { generation: AtomicU32 }   // odd while live, even while free; nothing else lives here

#[derive(Copy, Clone, Eq)]
#[repr(C)]
struct Handle<T> { index: u32, generation: u32 }   // 8 bytes, same as a pointer; local to its table set

struct Column<C: Plain> { /* chunked array indexed by the same index; no per-slot header */ }
```

- `Plain` means `repr(C)`, no pointers, no padding bytes, no `Vec`/`String`/`Box`/`HashMap`. A derive
  rules padding out, so the same rows give the same bytes and the same digest wherever they were built.
  Variable-size data goes in table-backed containers.
- The header holds the generation and nothing else. It is read on every dereference and written only on
  allocate and free. Each of those bumps it, so parity says whether a slot is live and a scan can list
  live rows from the header alone. Sequence counters, locks and counts are ordinary columns, declared
  per table.
- A stale handle resolves to `None`: a use-after-free is a logic error, never memory corruption. That
  rests on a generation never repeating, so a slot whose generation reaches the maximum is retired.
- Allocation is a pop from a per-thread magazine. Nothing is heap-allocated per object.
- A chunk whose rows are all free is released after quiescence and marked absent in the chunk
  directory, which is saved with every snapshot. Liveness is read from the directory and the header,
  never from a chunk's content, and reuse initialises every column: a released chunk of a privately
  mapped table shows its base bytes again (A:F8.2). Header chunks are released the same way, the
  directory entry keeping a floor above every generation the chunk issued (candidate; spike 1 measures
  what a burst leaves behind).
- Sparse index spaces (file descriptors) use a radix of chunks, so one huge index does not allocate the range.
- Tables come in sets. The kernel proper has one. Each filesystem instance has its own for dentries,
  inodes, names and file content, so two independently built images mount side by side without
  renumbering. A handle is local to its set and a reference that crosses filesystems is a (mount,
  handle) pair, which path resolution carries anyway. What an image is on disk is a separate choice
  (`milestones.md` M2 decision 1): the working default is image-local ids that the filesystem turns into
  rows on lookup, so a stored image does not depend on table layout (A:F7).

## Four kinds of column

Every data column is exactly one of these. The kind decides the only way it may be accessed.

| kind | contents | readers | writers |
|---|---|---|---|
| atomic | atomics only | anyone, lock-free, through `&` | atomic operations; a multi-word update holds the object's lock and brackets itself with seq |
| guarded | plain data | only under the lock | `&mut` handed out by the lock's guard |
| private | plain data | the owning task thread | the owning task thread |
| frozen | plain data | anyone, lock-free, once published | only before the row is published |

Rules that make this sound under Rust's aliasing and data-race rules:

- A writer never forms `&mut` over an atomic column. A guarded column is never read without its lock.
  There is no "read plain data, then check seq": a racing non-atomic read is undefined behaviour even if
  the result is discarded.
- A frozen row is written through exclusive access, published by an atomic store of its handle, and
  never written again while reachable. Readers are safe because reuse waits for quiescence. Names are
  the first user.
- Structures that are read lock-free (a directory index, the FD table) are built from atomic cells:
  buckets are `AtomicU64` handles, resize swaps an atomic array handle.
- The seqlock helpers live in the table crate and nowhere else. An acquire load at the end of a read
  does not order the data loads before it; the reader needs an acquire fence and the writer a release
  fence after it stores the odd value. x86-64 hides the mistake and arm64 does not (O:D1.5).
- A private row belongs to its task thread. Each task has an atomic ownership word: running, parked or
  claimed. Another thread (a tracer, a `/proc` read, the snapshot) touches the row only after claiming a
  parked task, and the owner wins the word back before it touches the row again. The owner keeps its
  row while its vcpu runs guest code; being offline for quiescence is not giving the row up (O:D5.4).

Columns are also split by how often they change. Fields touched on read-only paths (pin counts, LRU
flags, access bits) sit in their own small columns, apart from cold fields (name, parent, inode).
Whether a hot column is padded to a cache line per row is chosen per table (candidate, by spike 1).
Padding helps small tables written by many threads. It hurts tables whose rows mostly come from a base
image, where every padded row a clone touches costs it more private pages (O:D1.2).

## Locks

A lock is a column too, and an object kind may have several, each at its own level: an address space
has a mapping lock and an active lock, and an inode has more than one. Lock columns are never saved; a
restored image gets zeroed ones.

Granularity is chosen per lock:

- global: one lock for the whole table (process tree)
- sharded: a lock picked by hashing the index
- per row (a directory, a thread group's signal state, a wait queue)

Hot tree-shaped objects get per-row locks: under one tree lock, 64 threads creating files in different
directories would queue.

Access always goes through a guard. Guards come in three forms and can downgrade from exclusive to
shared:

- own row: the lock and the fields it guards belong to the same row.
- container: list links are guarded by the lock of whichever container the row is linked into at the
  moment (a wait entry by its queue, a futex waiter by its bucket). The guard checks at run time that the
  row's recorded owner is the locked row.
- either-or-both: readable under either of two locks, writable only under both (a thread group's task
  list). Where the reads can be lock-free, an atomic column is simpler.

Order. All kernel locks sit in one level order, defined in one place, and are taken in that order.
Among rows of one tree-shaped table the order is parent before child. Two unrelated rows of one table
are taken in index order, and only under that table's serialising lock. How the order is enforced is a
candidate: by types, with the token that carries the level kept separate from the guard so that an
outer guard can be dropped before an inner one, as the page-fault path does; by a run-time checker in
debug builds; or both. The container form is checked at run time either way.

Three places where the order has to say something specific:

- Rename. Cross-directory renames on one filesystem are serialised by a per-filesystem rename lock, and
  the ancestor check runs under it. Without it two renames with disjoint parents build a loop (O:D2.4).
- Signals. Pending, blocked and stop state sit under a per-thread-group lock, which never changes for a
  task. A handler set can be shared by several thread groups and is swapped at `execve`, so it has its
  own row lock nested inside. Candidate; the alternative is Linux's and gVisor's single lock in the
  handler set, reached through a container guard (O:D3.1).
- Guest memory, in the next section.

## Quiescence

Slot reuse waits until every registered thread has passed a quiescent state.

- A thread is online only while it runs warden code and is not blocked. It is offline while running guest
  code, while blocked, and while parked.
- Nothing borrowed from a table survives a blocking point. After blocking, code re-resolves its handles
  or holds a counted pin taken before blocking.
- Guest memory access that can fault may wait on the pager, so it is a blocking point: no guard held,
  no table borrow live.
- Guest memory access that cannot fault is a separate primitive: a load, a compare-and-swap or a copy
  over resident memory that returns "would fault" where it would have had to wait. It is allowed under
  the leaf locks the level order names for it: a futex bucket, and the address space's active lock held
  shared. A caller that gets "would fault" drops its locks, resolves the fault and retries. Futex
  compares use it, and so does every copy of a resident range, holding the active lock shared so that
  `fork` cannot share an extent in the middle of a copy (O:D4.1, O:D4.2).
- A value read from guest memory is fetched once, through a volatile or atomic access, into warden
  memory. Bulk copies go through one out-of-line routine. No reference is ever formed over guest memory.
- Every thread that touches tables registers, including pager, dataplane and hashing helpers, and
  deregisters through a drop guard. A panic in a task thread ends the sandbox.

Deferred work. Whatever needs a lock the current thread cannot take in order goes on a per-thread
deferred list: wakes of epoll and async waiters, and the release of a count that reached zero. The list
runs when the thread holds no guard, which is syscall exit for a task thread and each loop turn for a
service thread. It is table-backed, so a snapshot carries what has not run yet.

Counts exist only for a closed list of shared-ownership kinds: open file descriptions, inodes, address
spaces, FD tables, filesystem contexts, signal-handler sets, mounts, filesystems, namespaces,
credentials, shared-memory segments and unix socket endpoints. A kind joins the list by review.

- An inode's count is its pins. Its link count is metadata. It is freed when both are zero.
- Dentries are owned by their tree, not counted. Sessions and process groups are owned by membership
  (candidate).
- Memory extents are counted by range, not by handle: holders keep ranges, so part of a shared run can
  be released. A range map or sparse per-frame counts is a candidate for benchmark (O:D9.1).
- A handle kept as an identity for an unbounded time is either counted or leans on generations never
  repeating.
- A count that reaches zero queues its release on the deferred list; nothing is released under a lock.
  A flush whose error the caller must see (publish on close) is not a release: the syscall does it
  itself, holding no lock.

## Blocking and stacks

No kernel state lives only on a stack across a blocking point, and a stop (snapshot, move, upgrade) is
invisible to a blocked task. Owner: "Live migration is fully transparent to the container; the only
visible cost is a brief pause".

- Pins held by a blocked syscall live in the task's row. A stop unwinds the host stack and removes the
  task's wait entries; the pins stay.
- Restart from entry is the default. After restore the task re-enters the syscall, which uses the
  handles pinned in its row and does not resolve descriptors again.
- A fixed-layout restart record in the task's row carries what a re-entry cannot rediscover from its
  arguments: pinned handles, bytes transferred, a deadline, and a phase word that the syscall's own
  file interprets. A partly done transfer continues from the recorded count; it does not return short.
  A wait that is really a state (a `vfork` parent, a lingering `close`) is a phase.
- A syscall does not block after a side effect its record does not describe. Bytes are copied to the
  guest before they are consumed from a queue, with the non-faulting copy and its retry (A:F2.1).

The cost, which is a hazard of its own: every record layout is snapshot schema, and a new build has to
read each one for the tasks that were blocked at the handover. The simpler alternative is gVisor's
plain unwind and restart, which keeps a record only for sleeps and polls. A stop then shows to the
guest as short transfers and descriptors resolved again. That trade is the owner's to make (O:D5.2).

The stop covers every registered thread, not only tasks. A safe point is "no guard held, and the
deferred list drained or saved". Per-thread magazines and limbo lists are flushed into per-chunk free
state before the dump (O:D5.3).

## Dentries, the original worry

```rust
struct DentryCold { parent: AtomicHandle<Dentry>, name: AtomicHandle<Str>, inode: AtomicHandle<Inode> }  // atomic
struct DentryPin  { word: AtomicU32 }     // pin count and flag bits in one word
```

- Parent and child are plain handles. There is no ownership cycle because the tables own every dentry.
- A dentry cannot be freed while it has children; that is an invariant kept under the directory's row
  lock, not a refcount. The only count is external pins (open files, working directories, mount points).
- The pin count shares one atomic word with the flags (cached, dead, unlinked-but-open, on the LRU), so
  "pin unless dead" and "kill unless pinned" are each one compare-and-swap (O:D2.5).
- LRU membership is a flag bit. Only the evictor edits the list, per shard or as a clock sweep
  (candidate), so create, unlink and stat take no cache-wide lock. The evictor picks candidates, drops
  its own lock, then takes row locks and checks again.
- Names are frozen rows; rename installs a new name handle. Short names can sit inline in the dentry row
  (candidate).
- Child lookup is a candidate between two shapes, and spike 1 times both. A map per directory built
  from atomic cells, which needs bucket arrays of varying size. Or one hash table per filesystem keyed
  by parent and name, with chain links in the dentry rows and a sibling list for `readdir`, which fits
  fixed rows.
- Lock-free walk. Its contract: it returns only what a walk that pins every component could have
  returned. The rename counter and the mount counter are sampled once, at walk start. At each step the
  child's seq is sampled before the parent's is validated. The rename counter is validated at every
  `..`, the mount counter at every crossing and again when the final pin is taken. That keeps `..`
  inside a root across a concurrent rename and keeps the final pin off a mount detached mid-walk
  (O:D2.2, O:D2.3). Scoped lookups (`RESOLVE_BENEATH`, `RESOLVE_IN_ROOT`) fail with EAGAIN on a race, as
  on Linux.
- If validation fails the walk falls back to taking a pin on each component in turn. It never holds a
  tree lock across a filesystem boundary.
- A walk that finds every component in cache touches no shared counter until the final pin.

## Waiting and waking

Wait entries are rows in a wait table, linked from the waited object's queue; the links are
container-guarded by the queue's lock. An entry has a kind from a closed set: task (set a wake bit, wake
the thread), epoll (append to that instance's ready set and continue to whoever waits on the instance),
async (queue a signal).

The notifier wakes task entries under the queue's lock. Epoll and async entries need other locks, and
the notifier's caller is usually inside a lock of its own (a pipe, a socket, the signal lock). So they
are chained through a link in the entry onto the caller's deferred list and run once it holds no guard
(O:D6.2). Nothing is collected into a buffer. Nested epoll is followed to a bounded depth.

An epoll interest is one row, but it is linked into four containers: the instance's interest set and
ready set, the file's queue and the file's list of watchers. Its lock order and teardown belong to the
package that owns epoll (O:D6.3).

## Sharing between clones

Restore maps the table images privately, so a clone starts with nothing copied and the host copies a
page when the clone first writes it. That is the starting point. The candidate beside it is the table
layer doing its own copy-on-write, a chunk at a time, into a memfd. Spike 1 measures both on first-write
cost, private bytes per clone and upgrade pause (O:D7.1).

- With private mappings a warden upgrade copies the dirty table pages, as a snapshot does, because the
  host's private copies cannot be passed as a descriptor. With its own copy-on-write the memfd is
  passed; the price is a check on every write, the lock-free ones included, a whole chunk copied on
  first touch, and readers that must look the chunk up again when they validate.
- Either way, backing table memory and asking which pages are dirty are operations of the host trait,
  not calls the table crate makes itself.
- Cold columns (names, parents, extent maps of the base image) are almost never written, so clones of a
  template keep sharing them through the host page cache. Hot columns are small and go private quickly.
- Dirty pages under private mappings: a page differs from its base exactly when the host reports it
  present and not file-backed, or swapped. That needs no kernel feature and gives "written since
  restore" (tested, A:F8.3). A later snapshot copies again what an earlier one saved. Tracking since the
  last snapshot is an optimisation: asynchronous write-protect where the kernel has it (on arm64, Linux
  6.10 or later), otherwise a software dirty bit per chunk. A cold-booted sandbox has no base, so its
  first snapshot copies every table page.
- A clone must not act on inherited TCP connections, shared-volume leases and locks, or RNG state.
  Sockets are reset at clone, eagerly, and their waiters are notified; the socket table is small and
  the live bit makes it scannable. Candidate alternative: an epoll instance rescans its interest list
  on the first wait after the sandbox epoch moved (A:F9.3). Lease and lock state on shared-volume
  inodes is large and is checked again on every use, so it is tagged with the sandbox epoch it was valid
  in, and clone bumps the epoch. Locks on local files are cloned together with their holders and stay
  valid (O:D8.1, O:D8.2).
- New objects are allocated in chunks the clone has already written, so base chunks stay shared. Free
  state is kept per chunk (live count, free head) to make that a cheap choice.
- A snapshot's own hold on the extents it is still uploading lives outside the image it saves.
  Candidate: an extent born before the last snapshot is shared by definition, which takes per-extent
  work out of the pause (O:D9.2).

## Upgrades

- Adding a field means adding a column. It reuses the existing header, so handles keep working. A new
  column must read correctly as zeros; a field that needs a non-zero default is a layout change.
- A layout change is add-then-switch: the new build adds the new column and writes both, reads switch
  at activation, and a later build removes the old column. The previous build ignores columns it does
  not know, which is what lets a canary go back before activation (O:D11.7).
- Never saved, so never schema: lock columns and host stacks. Saved, so schema: restart records and the
  deferred list.

## Where the pieces live

Kernel crates reach the host only through one host trait (rule H1). There is no `no_std` mandate for
the first wave (owner, 2026-11-28: "Drop it"). `fanout.md` carries the crate map; what the object model
needs from it is an order with no cycle:

```
rvisor-kernel-abi, rvisor-kernel-arch
rvisor-kernel-core      Host and Platform traits and their plain types; a marker type per object kind;
                        the lock-level order
rvisor-kernel-table     tables, handles, guards, containers, quiescence
rvisor-kernel-frames    extents and their counts
rvisor-kernel-task      tasks, signals, time, credentials, the wait table (needs table, not frames)
rvisor-kernel-mm        address spaces, file content, futex
rvisor-kernel-fs        the filesystems, proc and pty included
rvisor-kernel-net       sockets
rvisor-kernel-sys       the syscall tree, the run loop, clone, exec, exit; drains the deferred lists
```

Each crate depends only on crates above it. `rvisor-kernel-platform` holds the backends and the Linux
side of the host trait and is linked by the warden, not by the crates above. Tasks can sit this low
because a task is a row that holds handles, not a struct that embeds its address space and descriptor
table. Three seams carry the calls that would otherwise point upward (O:D12.1):

- Operations per file kind are a table indexed by kind tag, which the crate that owns the kind fills in.
- A lower crate may hold a handle to a higher kind (a task's address space, a mapping's file). The
  marker types make the handle typed, and its count is dropped through the deferred list.
- A file's content (extent map, size, reverse map, their locks) is an object in `-mm` that an inode
  refers to, so truncate calls down. Filling it from a backing store is one more operation the
  filesystem fills in.

## How the audit's hardest findings land

| Finding | Here |
|---|---|
| `Task` split across nine locking regimes | One column per regime, same index, a lock column for each |
| Speculative `TryIncRef` on freed memory | A generation that never repeats; reuse waits for quiescence |
| Mount table and FD table lock-free readers leaning on the GC | Atomic cells plus quiescence |
| Cached-at-zero, revivable dentries | Flag bits in the pin word |
| Epoll interest with four owners in a cycle | One wait-table row; its four links are container-guarded |
| Callbacks under the subject's lock | Closed set of wake kinds; those that need other locks are deferred until no guard is held |
| A signal lock shared across thread groups and swapped at exec | A lock per thread group, the handler set's lock nested inside |
| Address-space and file locks interleaved | Several lock columns per object, one level order |
| Whole-graph checkpoint walker | Tables are mapped as they are |
| File descriptors in flight forming cycles | Still needs a collector. Its candidates are sockets whose count equals their in-flight count; anything pinned otherwise is live (O:D11.4) |

## Costs, stated plainly

- No standard collections inside kernel objects. We write and maintain table-backed lists, maps, range
  trees and strings, and atomic-cell variants of the ones read lock-free.
- The four-kinds rule and the no-borrow-across-blocking rule constrain every line of kernel code. They
  need to be enforced by types and lints, not by review.
- Per-row locks bring back lock ordering as a concern, bounded by one level order and a checker.
- A handle dereference is a chunk lookup plus a generation compare, where a pointer is one load.
- Transparency across a stop costs a restart record for each kind of blocked syscall that needs one,
  kept readable by every later build.
- The table, quiescence and container code is `unsafe` inside. It has to be small, fuzzed and model-checked.

## Hazards: tests an implementation has to pass

1. A slot recycled 2^32 times never lets a stale handle resolve (O:D1.4).
2. Sixty-four threads working on unrelated neighbouring rows scale (O:D1.1); a seqlock reader on arm64
   never accepts a torn read under a model checker (O:D1.5).
3. Two concurrent cross-directory renames never leave a loop; `rmdir` against a create in the same
   directory never leaves a child in a dead directory (O:D2.4).
4. A final pin never lands on a dentry or mount that eviction or unmount has already killed (O:D2.2,
   O:D2.5).
5. Two thread groups share signal handlers: `sigaction` in one against delivery in the other (O:D3.1).
6. Futex wait against wake loses no wakeup; compare-requeue and wake-op are atomic against the guest
   word (O:D4.1).
7. A `read` into guest memory racing a sibling's `fork` never changes the child's memory after `fork`
   returns (O:D4.2).
8. Snapshot and restore with one thread blocked in `read` on a descriptor a sibling has closed, one in
   `vfork`, one half-way through a large pipe write and one in a lingering `close`: nothing is
   destroyed, duplicated or returned short (O:D5.1, O:D5.2).
9. A snapshot taken while a dataplane thread is busy restores with no lock held and no slot lost
   (O:D5.3).
10. A notifier called from inside a subsystem lock, with epoll and async waiters attached, does not
    deadlock (O:D6.2).
11. A warden upgrade of a restored sandbox keeps every table write made since restore (O:D7.1).
12. A clone whose template had a task in `epoll_wait` on an established TCP connection sees the
    connection fail, not silence (O:D8.1).
13. Unmapping all but one page of a shared run frees the rest (O:D9.1).
14. Two independently built images mount in one sandbox (O:D10.1).
15. A unix socket pinned only by a thread blocked in `recvmsg` survives the collector (O:D11.4).
16. Two identical ingests produce identical table-image digests (O:D11.5).
17. A canary is rolled back before activation (O:D11.7).
18. The workspace builds with every kernel crate's stubs in place (O:D12.1).
19. A new build resumes a task blocked in each syscall that keeps a restart record, reading the record
    the old build wrote (O:D5.2).
20. A stop that arrives while a syscall waits for guest memory to be paged in loses and repeats
    nothing; `pipe2`, `accept`, `recv` and `execve` are the cases (A:F2.1).
21. A restarted syscall does not read its guest arguments a second time, restores the signal mask it
    saved, and is not shown to the guest's own seccomp filter as a new call. A deadline is kept as an
    absolute time in the clock it was armed on (A:F2.6).
22. A chunk released from a restored table and later reused never shows a row of the base image
    (A:F8.2).

## What spike 1 must measure

Against an `Arc<RwLock<..>>` graph doing the same work, at 1, 8 and 64 threads:

- path walk per component: same directory, and disjoint directories; with each child-lookup candidate
- create and unlink in disjoint directories, and on neighbouring rows
- FD lookup plus pin
- fork of a process tree (N tasks, M mappings)
- snapshot pause and pages copied after a clone runs a read-mostly workload, with hot columns dense
  and padded, and with each table backing
- first-write cost and upgrade pause with each table backing
- bytes per dentry and per task, and header bytes left after a create-and-delete burst
- the dirty-page query on the target kernel

Where it runs. The arm64 dev machine (macOS + Linux container) is for iteration only: it has 11 cores of two kinds, 128-byte cache lines and
16 KiB pages, and its Docker kernel has no userfaultfd. Kill-criteria numbers come from an otherwise
idle Linux machine with at least as many cores as the largest thread count measured. The dirty-page
mechanism is measured on the arm64 kernel the fleet will run, 6.10 or later if asynchronous
write-protect is to be a candidate (O:D12.4).

Kill criteria: if the walk or FD lookup is not clearly ahead at 64 threads, or the rules above make the
filesystem code unreasonable to write, fall back to ordinary Rust structs with a serialising snapshot.
