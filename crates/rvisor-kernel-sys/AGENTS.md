# `rvisor-kernel-sys` — Packages R6 (Delivery), R7a, R7b, R7c, and R7d

Every syscall lives in its own file under `src/sys/<name>.rs`. `build.rs` scans `src/sys/` at compile time to emit the module declarations and `sys::SYSCALL_TABLE`; duplicate syscall numbers fail to compile. Never maintain a shared registration list by hand.

Empirically observed Linux arm64 `strace` of the G1 fixtures (`cargo xtask fixtures`):
- `spinloop` (musl `sigaction` with `SA_RESTORER`): `set_tid_address` (96), `rt_sigprocmask` (135), `rt_sigaction` (134), `rt_sigreturn` (139), `exit_group` (94).
- `spinloop-raw-sigaction` (raw `rt_sigaction` with `sa_flags = 0`, no `SA_RESTORER`): `set_tid_address` (96), `rt_sigaction` (134), `rt_sigreturn` (139), `exit_group` (94).

Keep the crate `#![forbid(unsafe_code)]`.

File and VFS syscalls (M2):
- Shared helpers live in `src/sys/_fs.rs`: guest paths, `*at` resolution (`with_at` runs a `Vfs` call under a temporary `FsContext` whose `cwd` is `dirfd`; two-path calls use `Vfs::rename_at` / `Vfs::link_at`), byte-exact `struct stat` / `statx` / `statfs` encoders, iovecs, and arm64 syscall numbers missing from `rvisor-kernel-arch`.
- Legacy x86-64 wrappers (`stat`, `mkdir`, `rename`, ...) call the `pub(crate) fn *_impl` in their `*at` sibling file.
- `getdents64` `d_off` is `rvisor_kernel_fs::dir_cookie(name)`, a stable name hash; entries come back in cookie order so unlink-during-iteration (busybox `rm -r`) sees every survivor once.
- `mmap` of a regular file maps its F3 `FileContent` (`Vfs::file_content_for_fd`). TmpFs/MemFs files keep bytes inline until their first `mmap` moves them into the VFS's content host, which must be the sandbox `MmManager` (`Vfs::with_content_host`); under plain `Vfs::with_tasks` they have none and `mmap` is `ENODEV`. Teardown calls `Vfs::release_file_contents` after the address spaces are gone and before the `MmManager` drops. Shared maps of a read-only fd carry `MappingFlags::NO_MAYWRITE`, so `mprotect(PROT_WRITE)` is `EACCES`.
- FIFOs (`mknodat` `S_IFIFO`) open as `FileKind::PIPE` descriptions on a per-inode pipe (`PipeStore::fifo_open`); `openat` goes through `Vfs::open_waiting`, which blocks a partnerless open *before* allocating the description and, when interrupted, undoes its reader/writer count under the pipe lock, so a stop-the-world restart re-runs the open with no side effect left behind. `Vfs::open` / `open_file_description` never wait.
- `Pipe::write_blocking` queues `SIGPIPE` itself when readers vanish after a partial write (the full-`EPIPE` case is queued by the syscall layer).
- Known gaps:
  - `RENAME_EXCHANGE` is `EINVAL` on read-through filesystems (`ExtentFs`), whose backing keeps the old names; tmpfs/memfs swap the two dentries in place.
  - `MADV_DONTNEED` leaves ELF-load and private-extent pages alone (Linux re-reads the file).
  - Directories list in hash-cookie order, not creation order; each `getdents64` call rebuilds and hashes the whole listing (O(n^2) over a large directory), and two names with the same 62-bit cookie could skip one across a buffer boundary.
  - `MADV_DONTFORK`/`MADV_DONTDUMP` only validate the range.

---

## Package R6 (Sys Half): Signal Delivery, `rt_sigreturn`, and Syscall Restart

### Goal

Implement guest signal delivery and restart machinery in `rvisor-kernel-sys` (paired with queues, masks, and handler sets in `rvisor-kernel-task`):

- Dequeue deliverable signals before returning to guest mode, handle default actions (`SIG_DFL` terminate/ignore/stop) and caught handlers.
- Build arm64 signal frames on the guest stack (via `A1` and `R5`'s guest-copy path), set `x0..x2`, `sp`, `pc`, and `x30`:
  - When `SA_RESTORER` is set, load `sa_restorer` into `x30`.
  - When `SA_RESTORER` is NOT set, load `ARM64_LAYOUT.sigreturn_trampoline_addr` into `x30` (Rule H2).
- Implement `rt_sigreturn` context restoration (general registers, `pstate` validation, `FpState`, signal mask).
- Implement syscall restart machinery (`ERESTARTSYS`, `ERESTARTNOINTR`, `ERESTARTNOHAND`, `ERESTART_RESTARTBLOCK`) shared by signals AND stop-the-world interruptions.

### Needs Merged First

- `R4`, `R5`, `A1` (and `R3` for the Linux test).

### Acceptance Command

```sh
cargo xtask linux-test rvisor-kernel-sys acceptance_r6_delivery
```

### Known Hazards (R6)

- **musl hides a missing trampoline page:** musl's `sigaction` on arm64 sets `SA_RESTORER` and its own restorer, so the plain `spinloop` fixture passes even if the trampoline page is broken. `acceptance_r6_delivery` explicitly tests the `spinloop-raw-sigaction` path (no `SA_RESTORER`) where returning from the handler jumps to `ARM64_LAYOUT.sigreturn_trampoline_addr`.
- **Restart correctness:** A restarted syscall MUST NOT re-read guest memory arguments, MUST restore any temporarily swapped signal mask (`rt_sigsuspend`, `ppoll`), MUST preserve absolute deadlines in the armed clock, and MUST NOT appear to a guest seccomp filter as a brand-new syscall.
- **`rt_sigreturn` return register:** Do not overwrite restored `x0` with a syscall return value of `0`.

---

## Package R7a: Run Loop, Static ELF Loader, and Process Core Syscalls

### Goal

Implement the task execution loop, static arm64 ELF64 loader, and the first batch of one-file-per-item syscalls in `src/sys/`:

- **Run loop:** Drive `Platform::run` (marking the thread offline for quiescence while executing guest code, without giving up task private-row ownership), handle `Exit::Syscall` through the build-time generated `SYSCALL_TABLE`, route `Exit::Fault` to `rvisor-kernel-mm`, route `Exit::Signal` and `Exit::Kicked` to signal/stop handling, and drain the per-thread deferred list on syscall exit when no guard is held.
- **Static arm64 ELF64 loader:** Parse ELF64 headers, map `PT_LOAD` segments via `rvisor-kernel-mm` (honoring `PF_R`/`PF_W`/`PF_X` and zero-filling BSS), build the 16-byte-aligned initial guest stack (`argc`, `argv`, `envp`, `auxv` via `A1`), ensure the fixed Rule H2 trampoline page is mapped, and initialize `pc`/`sp`.
- **Syscalls (one file each in `src/sys/`):** `getpid` (172), `set_tid_address` (96), `exit` (93), `exit_group` (94).

### Needs Merged First

- `R4`, `R5`, `A1`; `R3` for the Linux test.

### Acceptance Command

```sh
cargo xtask linux-test rvisor-kernel-sys acceptance_r7a
```

### Known Hazards (R7a)

- **arm64 syscall numbers only:** Always import numbers from `rvisor_kernel_arch::arm64::syscall`; never hand-write x86-64 numbers.
- **Deferred work drain:** Always drain the thread's deferred list at syscall exit with zero guards held so deferred wakes and refcount drops never starve or invert locks.
- **Interruptible waits before side effects:** Every syscall written here and in R7b–R7d must follow the two-wait-kinds rule so stop-the-world never repeats an already-committed side effect.

---

## Package R7b: Memory Syscalls (`brk`, `mmap`, `munmap`, `mprotect`)

### Goal

Add one file per syscall in `src/sys/`: `brk` (214), `mmap` (222), `munmap` (215), `mprotect` (226), delegating to `rvisor-kernel-mm` (`R5`).

### Needs Merged First

- `R4`, `R5` (and `R7a`'s syscall handler context signature once merged).

### Acceptance Command

```sh
cargo xtask test rvisor-kernel-sys acceptance_r7b
```

### Known Hazards (R7b)

- **Linux `brk` failure semantics:** On invalid or OOM requests, Linux `brk` returns the unchanged current program break rather than a negative errno.
- **Rule H2 enforcement:** Reject guest `mmap`, `munmap`, or `mprotect` calls that touch `low_reserved`, `vdso_reserved` (including the trampoline page), or `stub_reserved`, and reject unaligned/zero/overflowing ranges with `-EINVAL`/`-ENOMEM`.

---

## Package R7c: Signal Syscalls (`rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn`)

### Goal

Add one file per syscall in `src/sys/`: `rt_sigaction` (134), `rt_sigprocmask` (135), `rt_sigreturn` (139), delegating to `R6`.

### Needs Merged First

- `R4`, `R6`.

### Acceptance Command

```sh
cargo xtask test rvisor-kernel-sys acceptance_r7c
```

### Known Hazards (R7c)

- **`sigsetsize` validation:** Return `-EINVAL` unless `sigsetsize == 8`.
- **Guest copy path:** Read/write `KernelSigAction` and `SigSet` strictly through `rvisor-kernel-mm`'s guest-copy path so sharing is broken and software dirty bits are set.
- **Uncatchable signals:** `rt_sigaction` must reject `SIGKILL` and `SIGSTOP` with `-EINVAL`; `rt_sigprocmask` must silently strip them.

---

## Package R7d: Console and Time Syscalls (`write`, `clock_gettime`, `nanosleep`)

### Goal

Add one file per syscall in `src/sys/`: `write` (64, routing fd 1 and fd 2 to `Host::write_console` and returning `-EBADF` for other fds in G1), `clock_gettime` (113, `CLOCK_REALTIME` and `CLOCK_MONOTONIC` via `Host`), and `nanosleep` (101, using `R4`'s interruptible wait interface).

### Needs Merged First

- `R4`, `R5`.

### Acceptance Command

```sh
cargo xtask test rvisor-kernel-sys acceptance_r7d
```

### Known Hazards (R7d)

- **`nanosleep` must use `R4`'s interruptible wait:** Never call `std::thread::sleep` directly; `nanosleep` must wake on pending signals (writing remaining time to `rem` if non-null) and unwind cleanly on stop-the-world requests with its absolute deadline saved in the armed clock.
- **Timespec validation:** Reject negative `tv_sec` or `tv_nsec` outside `0..1_000_000_000` with `-EINVAL`, and copy out through `rvisor-kernel-mm` so dirty pages are tracked.

---

## M2 process model (`src/process.rs`)

- `Kernel` is the sandbox-wide state: a `TaskSpawner` (the warden or a test starts host threads; this crate never does), the `VcpuRegistry` used for kicks, vfork waits, and threads zapped by `execve`. Every task runs `run_guest_task` on its own host thread and vCPU. The task's exit path, not `exit.rs`, handles `CLONE_CHILD_CLEARTID` (write 0 + futex wake), the robust list, and the release of the address space, files, and fs context, before `exit_task_with_status` notifies the parent.
- Kick a task through `ctx.kernel.vcpus()` whenever you queue a signal it must see while running guest code. `exit_group` and init's death already do this.
- `execve` swaps the address space through `ctx.address_space`. The run loop picks the new space up after the syscall. It loads through F5's `load_elf64`, mapping the file's `FileContent` when there is one, and resolves `PT_INTERP` through the same VFS view.
- Traps:
  - A vfork parent waits at the run-loop top, not inside the syscall, so stop-the-world can park it.
  - `execve` marks its thread group exec-in-progress (`Kernel::begin_exec`). Every other thread of the group exits at its next safe point. That includes a second exec-er and a thread cloned during the exec. Each one is woken by a task-directed `SIGKILL` that must never be delivered, so the run loop checks `is_zapped` right before each `deliver_pending_signals`.
  - `SIGCHLD` with `SIG_DFL` is discarded, not queued.
  - A thread exiting after `exit_group` reports the group's status, not its own.
- A task that starts after init's death exits as `SIGKILL` at once; `kill_all` may have missed it.
- Descriptor tables: `Kernel` records which table each task uses and how many tasks use each (`adopt_task_files`, `release_task_files`). A table's descriptors are closed when its last task releases it, never by dropping an `Arc`, so a reader (`task_fd_table`, `/proc/<pid>/fd`) may hold a table that is being drained and cannot keep it open. `execve` copies a table another task still uses, after the de-thread, and releases the displaced one at the exec. A task is counted from `Kernel::spawn`, before it runs; every path that gives up a task before it runs goes through `finish_task` or `release_task_files`.
- Live snapshot refuses a sandbox with more than one task, and restore refuses a manifest with more than one task. Multi-process snapshot is M3 work.
- Not done:
  - `__WCLONE` returns `EINVAL`.
  - `waitid` requires `WEXITED`.
- arm64 `SeccompTrapPlatform` runs one vCPU per address space at a time with no preemption (#298), so a spinning thread starves its siblings there. x86-64 got one stub thread per vCPU in #323.

---

## M2 Task, Signal, Identity and System-Query Syscalls (`tests/m2_task_syscalls.rs`)

- **Futex value checks never walk the active map under `FutexBucket`:** `futex.rs` resolves the word to its backing extent outside all locks (`GuestMm::resolve_guest_word`), loads it through the extent under the bucket lock, and `GuestFutexMemory::still_current` re-resolves it after queueing so a CoW break or remap in between retries instead of losing a wake-up.
- **Restart records belong to a call site:** blocking calls (`futex`, `clock_nanosleep`, `rt_sigsuspend`, `rt_sigtimedwait`) reuse a saved deadline or decoded argument only when `restart_record_matches(rec, nr, post_syscall_pc)`. A call made from a signal handler puts the interrupted outer syscall's record back when it completes; if the nested call is itself interrupted it takes over the task's single record (Linux has one `restart_block`, and never carries it across a handler at all: a handler turns `ERESTART_RESTARTBLOCK` into `-EINTR` and `rt_sigreturn` resets it; rvisor's put-back only matters for its own stop-the-world restarts), and the outer syscall later restarts from its guest arguments.
- **`rt_sigtimedwait` must keep its waited set visible to senders** (`TaskTables::set_sigwait_set`, Linux `real_blocked`): it unblocks that set while sleeping, and a default-ignored signal (`SIGCHLD`) that is not blocked is otherwise discarded at send time.
- **`FUTEX_CMP_REQUEUE` never blocks, so it compares under `GuestMm::with_resident_u32_reader`** (active map held shared, then the bucket locks), which rules out a stale copy after a CoW break.
- **`rt_sigsuspend`/`pause` return `ERESTARTNOHAND` with the old mask parked in `saved_sigmask`;** delivery writes it into the frame, so it comes back only through `rt_sigreturn`. `rt_sigtimedwait` instead swaps the mask itself and restores it before returning (Linux `real_blocked`).
- **Fixed root identity:** `set*id` accept only `0` or `-1`; anything else is `EPERM` so privilege-dropping code fails loudly.
- **Callers outside this file:** `clone`/`fork` copy `comm` inside `rvisor-kernel-task`; `execve` and the warden's first exec must call `TaskTables::set_comm_from_exec_path`.
- **File locks (`fcntl` record/OFD locks, `flock`; state in `rvisor_kernel_fs::lock`):** POSIX locks belong to the `FdTable` (`FdTable::id`, Linux `files_struct`), so every path that takes an fd out of a table must go through `Vfs::close`/`dup2`/`dup3`/`close_on_exec`/`close_all_fds`, which drop them; process exit must call `close_all_fds`. OFD and `flock` locks go with the last reference to the open file description. A sandbox holds at most `MAX_LOCK_RECORDS` range and `flock` records; past it a lock, a splitting unlock or a new `flock` fails with `ENOLCK`. Lock state is not in snapshots yet; blocked waiters unwind on stop-the-world and restart from their guest arguments.
- **Not done yet:** `prlimit64(RLIMIT_NOFILE)` on another process is recorded but not pushed into that process's `FdTable`; `alarm`/`setitimer`/`getitimer` (need an asynchronous timer that can kick a running vCPU), parent-death signal delivery (stored only), CPU-time accounting (`getrusage`/`times` report zero), futexes shared between address spaces, `FUTEX_WAKE_OP` and PI futexes.
