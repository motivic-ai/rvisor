# `rvisor-kernel-task` — Packages R4 and R6 (Queues, Masks, Handler Sets)

## Package R4: Task Tables, Clocks, Wait Table, and Wait Interface

### Goal

Implement `rvisor-kernel-task` v0:

- **Task and thread-group tables:** Columnar tables (via `rvisor-kernel-table`) storing task metadata, handles to higher kinds via `rvisor_kernel_core::kind::*` markers, an atomic **ownership word** (`running` / `parked` / `claimed`) protecting private task columns, and a fixed-layout, zero-padding **restart-record column** (pinned handles, bytes transferred, absolute deadline in the armed clock, phase word).
- **Clocks and sleep:** Monotonic and realtime clocks read strictly through `rvisor_kernel_core::host()` (Rule H1), plus interruptible sleep armed on an absolute deadline.
- **Wait table:** Intrusive wait entries linked into wait queues (container-guarded by `LockLevel::WaitQueue`), supporting a closed set of wake kinds: `Task` (woken directly under the queue lock), `Epoll`, and `Async` (chained onto the caller's per-thread deferred list and executed once no guard is held).
- **Narrow wait interface with two kinds of wait:**
  - **Interruptible wait** (readiness, sleep, lock, lease): returns early on a pending stop-the-world request or pending signal so the host stack can unwind cleanly and the syscall can restart using its restart record.
  - **Short wait** (paging in guest memory or reading a blob from the pager): NOT interrupted by a stop-the-world request; the stop waits for it up to a timeout and retries the stop rather than aborting the syscall.
  Use one host thread per guest thread behind this narrow wait interface for G1, keeping kernel code in blocking style so a green-thread implementation can be benchmarked against it later.

### Needs Merged First

- `R1` (`rvisor-kernel-table`).

### Acceptance Command

```sh
cargo xtask test rvisor-kernel-task acceptance_r4
```

### Known Hazards (R4)

- **No kernel state may live only on a host stack across a blocking point:** Host stacks cannot be snapshotted. Store pins and partial-progress restart metadata in the task's row so a stop-the-world appears to the guest only as a pause.
- **Enforce the two wait kinds from day one:** Interrupting a syscall after it has committed a side effect (e.g. popping pipe bytes) duplicates or loses data on restart. Keeping short waits non-interruptible by stops and placing every interruptible wait before uncommitted side effects avoids auditing every syscall later.
- **Store deadlines as absolute expiry in the armed clock:** Wall-clock (`CLOCK_REALTIME`) jumps on restore while `CLOCK_MONOTONIC` continues from its saved value; storing an absolute expiry in the clock the timer was armed on handles both uniformly without drift.
- **Offline for quiescence != relinquishing private row:** A task thread marks itself offline for quiescence while executing guest code, but still owns its private task row. Another thread (tracer, `/proc`, snapshot) may touch private columns only after claiming a `parked` task via the ownership word, and the owner must win the word back before resuming.
- **Never invoke epoll/async callbacks under a subsystem lock:** Notifiers are routinely called while holding a pipe, socket, or signal lock. Defer non-task wakes onto the caller's deferred list to prevent lock-order inversions.

---

## Package R6 (Task Half): Signal Queues, Masks, and Handler Sets

### Goal

Add per-thread-group and per-task signal state to `rvisor-kernel-task` (paired with guest delivery, `rt_sigreturn`, and syscall restart in `rvisor-kernel-sys`):

- Pending signal queues (standard signals coalesced as a bitset; real-time signals queued with `SigInfo`).
- Per-task blocked signal mask (`SigSet`), ensuring `SIGKILL` and `SIGSTOP` can never be blocked or ignored.
- Shareable signal handler sets (`SignalHandlers`, `CLONE_SIGHAND`) with thread-group signal state locked at `LockLevel::ThreadGroupSignal` and the shared handler set locked nested inside at `LockLevel::SignalHandlers` (or measure against a single handler-set container lock and pick the simpler/faster sound design).

### Needs Merged First

- `R4` (and `R5`, `A1`, `R3` for the combined Linux delivery tests in `rvisor-kernel-sys`).

### Acceptance Command

```sh
cargo xtask test rvisor-kernel-task acceptance_r6_queues
```

### Known Hazards (R6 — Task Half)

- **Shared handler sets across thread groups:** Two thread groups created with `CLONE_SIGHAND` share one `SignalHandlers` row, and `execve` swaps a thread group onto a fresh handler set. Concurrent `rt_sigaction` in one group racing signal delivery in the other must not race or deadlock.
- **Uncatchable signals:** `SIGKILL` (9) and `SIGSTOP` (19) must always be stripped from blocked masks and rejected by `rt_sigaction`.
