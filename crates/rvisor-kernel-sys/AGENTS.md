# `rvisor-kernel-sys`

Syscall tree, task run loop, ELF64 loader, process lifecycle, and guest signal delivery for both `arm64` and `x86_64`.

Keep the crate `#![forbid(unsafe_code)]`.

## Module Layout

- `src/sys/<name>.rs` — One-file-per-item syscall handlers. `build.rs` scans `src/sys/` at compile time to emit module declarations and `sys::SYSCALL_TABLE_ARM64`, `sys::SYSCALL_TABLE_X86_64`, `sys::SYSCALL_TABLE`, and `sys::REGISTERED_SYSCALLS`; duplicate syscall numbers fail to compile. Never maintain a shared registration list by hand. Shared helpers live in `src/sys/_*.rs` (`_fs.rs`, `_task.rs`, `_sock.rs`, `_tty.rs`, `_caps.rs`, `_cputime.rs`, `_itimer.rs`).
- `src/runloop/` — Task execution loop and sandbox control handle:
  - `mod.rs` — `run_task_loop`, `run_task_loop_with_hooks`, `run_task_loop_with_services`, and deferred-list draining.
  - `control.rs` — `TaskExit`, `RunLoopStats`, `RunLoopOutcome`, `RunLoopError`, `RunLoopHooks`, `NoopHooks`, `RunLoopServices`, and `TaskControl`.
  - `fp_regs.rs` — Lazy FP/SIMD/XSAVE sync (`sync_fp_from_platform`, `fetch_fp_from_platform`, `sync_fp_to_platform`), platform register projection, and syscall return/spawn helpers.
  - `stop.rs` — Job-control and ptrace stopped wait loop (`wait_while_stopped`).
  - `tests.rs` — Unit tests for `wait_while_stopped`.
- `src/process.rs` — Sandbox-wide `Kernel`, `TaskSpawner`, `VcpuRegistry`, `do_clone`, `do_execve`, and `run_guest_task`.
- `src/signal.rs` — Guest signal delivery, signal frame construction, `rt_sigreturn`, and syscall restart machinery (`ERESTARTSYS`, `ERESTARTNOINTR`, `ERESTARTNOHAND`, `ERESTART_RESTARTBLOCK`, and `StopTheWorld`).
- `src/elf.rs` & `src/script.rs` — Static/dynamic ELF64 loader (`PT_LOAD`, `PT_INTERP`, Rule H2 trampoline mapping, 16-byte-aligned initial stack) and `#!` shebang loader.
- `src/ctx.rs`, `src/arch_regs.rs`, `src/itimer.rs` — `SyscallCtx` / `GuestMm`, architecture register conversions, and interval timer wiring.

## Testing

```sh
cargo xtask test rvisor-kernel-sys
cargo xtask linux-test rvisor-kernel-sys
```

## Run Loop, Signal Delivery, and Syscall Invariants

- **Quiescence and FP laziness:** `run_task_loop*` marks the host thread offline (`RegisteredThread::while_offline`) around `Platform::run` while retaining `PrivateOwner<Task>`. Only general registers cross `Platform::run`; FP/SIMD/XSAVE state syncs lazily at startup, spawn (`clone`/`fork`), signal delivery, `rt_sigreturn`, and stop-the-world park/unpark boundaries.
- **Deferred work drain:** Always drain the task's `DeferredList` at syscall/fault/trap exit with `held_lock_count() == 0` so deferred wakes and refcount drops never starve or invert locks.
- **Interruptible waits before side effects:** Every blocking syscall must follow the two-wait-kinds rule so stop-the-world never repeats an already-committed side effect. Never call `std::thread::sleep` directly; `nanosleep`/`clock_nanosleep` must use `rvisor-kernel-task`'s interruptible wait with absolute deadlines saved in the armed clock.
- **Architecture syscall numbers:** Always import syscall numbers from `rvisor_kernel_arch::{arm64,x86_64}::syscall`; never hand-write raw numbers.
- **Signal trampoline page (Rule H2):** When `SA_RESTORER` is not set, arm64 signal delivery loads `ARM64_LAYOUT.sigreturn_trampoline_addr` into `x30`. Note that musl's `sigaction` sets `SA_RESTORER` and hides a broken trampoline page, so raw `rt_sigaction` without `SA_RESTORER` must remain covered.
- **Syscall restart correctness:** A restarted syscall must not re-read guest memory arguments, must restore any temporarily swapped signal mask (`rt_sigsuspend`, `ppoll`), must preserve absolute deadlines in the armed clock, and must not appear to a guest seccomp filter as a brand-new syscall.
- **`rt_sigreturn` return register:** Returns `SyscallOutcome::NoWriteReturn` so restored `x0`/`rax` is never overwritten with `0`.
- **Signal and memory validation:**
  - `rt_sigaction`/`rt_sigprocmask` require `sigsetsize == 8`, reject `SIGKILL`/`SIGSTOP` in `rt_sigaction` (`-EINVAL`), strip them in `rt_sigprocmask`, and read/write guest structs strictly through `rvisor-kernel-mm`'s guest-copy path so sharing is broken and software dirty bits are set.
  - Linux `brk` returns the unchanged current program break on invalid or OOM requests rather than a negative errno.
  - `mmap`, `munmap`, and `mprotect` must enforce Rule H2 (rejecting overlaps with `low_reserved`, `vdso_reserved`, and `stub_reserved`) and reject unaligned/zero/overflowing ranges with `-EINVAL`/`-ENOMEM`.
  - Timespec validation rejects negative `tv_sec` or `tv_nsec` outside `0..1_000_000_000` with `-EINVAL`.

## File and VFS Syscalls

- Shared helpers live in `src/sys/_fs.rs`: guest paths, `*at` resolution (`with_at` runs a `Vfs` call under a temporary `FsContext` whose `cwd` is `dirfd`; two-path calls use `Vfs::rename_at` / `Vfs::link_at`), byte-exact `struct stat` / `statx` / `statfs` encoders, iovecs, and syscall constants.
- Legacy x86-64 wrappers (`stat`, `mkdir`, `rename`, ...) call the `pub(crate) fn *_impl` in their `*at` sibling file.
- `getdents64` `d_off` is `rvisor_kernel_fs::dir_cookie(name)`, a stable name hash; entries come back in cookie order so unlink-during-iteration (`rm -r`) sees every survivor once.
- `mmap` of a regular file maps its `FileContent` (`Vfs::file_content_for_fd`). TmpFs/MemFs files keep bytes inline until their first `mmap` moves them into the VFS's content host (`Vfs::with_content_host`, which must be the sandbox `MmManager`); under plain `Vfs::with_tasks` they have none and `mmap` returns `ENODEV`. Teardown calls `Vfs::release_file_contents` after address spaces are gone and before `MmManager` drops. Shared maps of a read-only fd carry `MappingFlags::NO_MAYWRITE`, so `mprotect(PROT_WRITE)` returns `EACCES`.
- FIFOs (`mknodat` `S_IFIFO`) open as `FileKind::PIPE` descriptions on a per-inode pipe (`PipeStore::fifo_open`); `openat` goes through `Vfs::open_waiting`, which blocks a partnerless open *before* allocating the description and, when interrupted, undoes its reader/writer count under the pipe lock so a stop-the-world restart leaves no side effect behind. `Vfs::open` / `open_file_description` never wait.
- `Pipe::write_blocking` queues `SIGPIPE` itself when readers vanish after a partial write (the full-`EPIPE` case is queued by the syscall layer).
- Known gaps:
  - `RENAME_EXCHANGE` returns `EINVAL` on read-through filesystems (`ExtentFs`), whose backing keeps the old names; tmpfs/memfs swap the two dentries in place.
  - `MADV_DONTNEED` leaves ELF-load and private-extent pages alone (Linux re-reads the file).
  - Directories list in hash-cookie order, not creation order; each `getdents64` call rebuilds and hashes the whole listing (O(n^2) over a large directory), and two names with the same 62-bit cookie could skip one across a buffer boundary.
  - `MADV_DONTFORK`/`MADV_DONTDUMP` only validate the range.

## Process Model (`src/process.rs`)

- `Kernel` holds sandbox-wide state: a `TaskSpawner` (the warden or a test starts host threads; this crate never does), and the `VcpuRegistry` used for kicks, vfork waits, and threads zapped by `execve`. Every task runs `run_guest_task` on its own host thread and vCPU. The task's exit path, not `exit.rs`, handles `CLONE_CHILD_CLEARTID` (write 0 + futex wake), the robust list, and release of the address space, files, and fs context before `exit_task_with_status` notifies the parent.
- Kick a task through `ctx.kernel.vcpus()` whenever you queue a signal it must see while running guest code. `exit_group` and init's death already do this.
- `execve` swaps the address space through `ctx.address_space`. The run loop picks the new space up after the syscall. It loads through `load_elf64`, mapping the file's `FileContent` when present, and resolves `PT_INTERP` through the same VFS view.
- Known traps:
  - A vfork parent waits at the run-loop top, not inside the syscall, so stop-the-world can park it.
  - `execve` marks its thread group exec-in-progress (`Kernel::begin_exec`). Every other thread of the group exits at its next safe point, including a second exec-er or a thread cloned during the exec. Each one is woken by a task-directed `SIGKILL` that must never be delivered, so the run loop checks `is_zapped` right before each `deliver_pending_signals`.
  - `SIGCHLD` with `SIG_DFL` is discarded, not queued.
  - A thread exiting after `exit_group` reports the group's status, not its own.
  - A task that starts after init's death exits as `SIGKILL` at once (`kill_all` may have missed it).
- Descriptor tables: `Kernel` records which table each task uses and how many tasks use each (`adopt_task_files`, `release_task_files`). A table's descriptors are closed when its last task releases it, never by dropping an `Arc`, so a reader (`task_fd_table`, `/proc/<pid>/fd`) cannot keep it open. `execve` copies a table another task still uses after de-threading and releases the displaced one at the exec. A task is counted from `Kernel::spawn` before it runs; every path that gives up a task before it runs goes through `finish_task` or `release_task_files`.
- arm64 `SeccompTrapPlatform` runs one vCPU per address space at a time with no preemption (#298), so a spinning thread starves its siblings there. x86-64 uses one stub thread per vCPU.

## Task, Signal, Identity, and System-Query Syscalls

- **Futex value checks never walk the active map under `FutexBucket`:** `sys/futex.rs` resolves the word to its backing extent outside all locks (`GuestMm::resolve_guest_word`), loads it through the extent under the bucket lock, and `GuestFutexMemory::still_current` re-resolves it after queueing so a CoW break or remap in between retries instead of losing a wake-up.
- **Restart records belong to a call site:** blocking calls (`futex`, `clock_nanosleep`, `rt_sigsuspend`, `rt_sigtimedwait`) reuse a saved deadline or decoded argument only when `restart_record_matches(rec, nr, post_syscall_pc)`. A call made from a signal handler puts the interrupted outer syscall's record back when it completes; if the nested call is itself interrupted it takes over the task's single record, and the outer syscall later restarts from its guest arguments.
- **`rt_sigtimedwait` must keep its waited set visible to senders** (`TaskTables::set_sigwait_set`, Linux `real_blocked`): it unblocks that set while sleeping, and a default-ignored signal (`SIGCHLD`) that is not blocked is otherwise discarded at send time.
- **`FUTEX_CMP_REQUEUE` never blocks**, so it compares under `GuestMm::with_resident_u32_reader` (active map held shared, then the bucket locks), which rules out a stale copy after a CoW break.
- **`rt_sigsuspend`/`pause` return `ERESTARTNOHAND` with the old mask parked in `saved_sigmask`;** delivery writes it into the frame, so it comes back only through `rt_sigreturn`. `rt_sigtimedwait` instead swaps the mask itself and restores it before returning (Linux `real_blocked`).
- **Fixed root identity:** `set*id` accept only `0` or `-1`; anything else returns `EPERM` so privilege-dropping code fails loudly.
- **Task `comm`:** `clone`/`fork` copy `comm` inside `rvisor-kernel-task`; `execve` and the warden's first exec must call `TaskTables::set_comm_from_exec_path`.
- **File locks (`fcntl` record/OFD locks, `flock`; state in `rvisor_kernel_fs::lock`):** POSIX locks belong to the `FdTable` (`FdTable::id`, Linux `files_struct`), so every path that takes an fd out of a table must go through `Vfs::close`/`dup2`/`dup3`/`close_on_exec`/`close_all_fds`, which drop them; process exit must call `close_all_fds`. OFD and `flock` locks go with the last reference to the open file description. A sandbox holds at most `MAX_LOCK_RECORDS` range and `flock` records; past it a lock, a splitting unlock, or a new `flock` fails with `ENOLCK`. Blocked waiters unwind on stop-the-world and restart from their guest arguments.
- **Known gaps:** `prlimit64(RLIMIT_NOFILE)` on another process is recorded but not pushed into that process's `FdTable`; parent-death signal delivery is stored only; `__WCLONE` returns `EINVAL`; `waitid` requires `WEXITED`.
