# `rvisor-kernel-task`

Columnar task, thread-group, signal, futex, wait-queue, clock, and stop-the-world state for the rvisor userspace kernel.

Keep the crate `#![forbid(unsafe_code)]`. All host clock reads go strictly through `rvisor_kernel_core::host()` (Rule H1), and references to higher kernel object kinds use `rvisor_kernel_core::kind::*` handle markers with zero upward crate dependencies.

## Module Layout

- `src/tables.rs` — Columnar `Table<Task>`, `Table<ThreadGroup>`, and `Table<SignalHandlers>` (`TaskTables`), `OwnershipColumn<Task>` (`Unbound`/`Running`/`Parked`/`Claimed`) protecting private task columns, handle sets, and signal delivery state.
- `src/process.rs` — Multi-thread groups and process tree: `clone_thread` / `clone_thread_with_options`, `fork_process`, zombie lifecycle, `wait4`/`waitpid` (`wait_for_child`), reparenting to init or subreaper (`PR_SET_CHILD_SUBREAPER`), group stop, ptrace state, `tkill`/`tgkill`, and `SIGCHLD`.
- `src/signal.rs` — Pending signal queues (standard signals `1..=31` coalesced as a bitset; real-time signals `32..=64` queued FIFO with `SigInfo`), per-task blocked masks (`SigSet`), and shareable `SignalHandlers` (`CLONE_SIGHAND`).
- `src/futex/` — Sharded cache-line-padded futex bucket table (`LockLevel::FutexBucket`):
  - `mod.rs` — `FutexTable` storage, bucket locking, and waiter unqueue/wake helpers.
  - `types.rs` — ABI constants, `FutexKey`, `GuestFutexMemory`, `FutexError`, `RobustListState`, and plain waiter row state.
  - `wait.rs` — `futex_wait`, `futex_wait_bitset`, `futex_wait_bitset_at`, `futex_wake`, `futex_wake_bitset`.
  - `requeue.rs` — `futex_requeue`, `futex_cmp_requeue*`, and `futex_wake_op*` (ascending bucket-index pair locking).
  - `pi.rs` — Priority-inheritance futex operations (`futex_lock_pi_begin`, `futex_lock_pi_wait`, `futex_trylock_pi_at`, `futex_unlock_pi_at`).
  - `robust.rs` — Robust futex death marking (`mark_robust_futex_died_locked`) and `exit_robust_list*`.
- `src/wait.rs` & `src/wait_queue.rs` — Narrow two-kind wait interface (`WaitKind::Interruptible` vs `WaitKind::Short`) and intrusive wait table (`LockLevel::WaitQueue`) supporting `Task` (inline under queue lock), `Epoll`, and `Async` (deferred onto `DeferredList`) wake kinds.
- `src/stw.rs` — Serialized `StopTheWorldCoordinator` with `WorldStoppedGuard`, vCPU kick hook, interruptible wait unwind, and short-wait timeout rollback.
- `src/clock.rs`, `src/cputime.rs`, `src/itimer.rs` — Monotonic/realtime/boottime clocks via `Host`, `ClockRebase`/`ClockOffsets`, CPU-time accounting, and interval timers.
- `src/regs.rs`, `src/restart.rs`, `src/resources.rs`, `src/creds.rs`, `src/caps.rs`, `src/snapshot.rs` — General and FP register columns, fixed-layout zero-padding `RestartRecord`, rlimits/identity, credentials, capabilities, and task-tree snapshots.

## Testing

```sh
cargo xtask test rvisor-kernel-task
```

## Live Invariants and Known Hazards

- **No kernel state may live only on a host stack across a blocking point:** Host stacks cannot be snapshotted. Store pins and partial-progress restart metadata in the task's `RestartRecord` row so a stop-the-world appears to the guest only as a pause.
- **Enforce the two wait kinds:**
  - `WaitKind::Interruptible` (readiness, sleep, lock, lease) returns early on a pending stop-the-world request or unblocked signal so the host stack unwinds cleanly and the syscall restarts via its `RestartRecord`. Place every interruptible wait *before* uncommitted side effects so restart never duplicates or loses data.
  - `WaitKind::Short` (paging in guest memory or reading a blob from the pager) is NOT interrupted by stop-the-world; the coordinator waits up to a timeout and rolls back rather than aborting a mid-commit operation.
- **Store deadlines as absolute expiry in the armed clock:** Wall-clock (`CLOCK_REALTIME`) jumps on restore while `CLOCK_MONOTONIC` continues from its saved value; storing an absolute expiry in the clock the timer was armed on handles both uniformly without drift.
- **Offline for quiescence != relinquishing private row:** A task thread marks itself offline for quiescence while executing guest code, but still holds `PrivateOwner<Task>`. Another thread (tracer, `/proc`, snapshot) may touch private columns only after claiming a `parked` task via the ownership word, and the owner must win the word back before resuming.
- **Never invoke epoll/async callbacks under a subsystem lock:** Notifiers are routinely called while holding a pipe, socket, or signal lock. Defer non-task wakes onto the caller's `DeferredList` and drain only when `held_lock_count() == 0` to prevent lock-order inversions.
- **Shared signal handler sets (`CLONE_SIGHAND`):** Thread-group signal state locks at `LockLevel::ThreadGroupSignal` with the shared `SignalHandlers` row locked nested inside at `LockLevel::SignalHandlers`. `execve` swaps a thread group onto a fresh handler set so concurrent `rt_sigaction` and delivery across sharing groups cannot race or deadlock.
- **Uncatchable signals:** `SIGKILL` (9) and `SIGSTOP` (19) must always be stripped from blocked masks and rejected by `rt_sigaction`.
- **Futex bucket locking and non-faulting memory:** Cross-bucket operations (`futex_requeue*`, `futex_wake_op*`, `mark_robust_futex_died_locked`) acquire distinct buckets strictly in ascending bucket-index order (`try_write_pair_checked`). Non-faulting guest loads/CAS drop `LockLevel::FutexBucket` before returning `FutexError::WouldFault` so callers fault pages in outside all kernel locks.
