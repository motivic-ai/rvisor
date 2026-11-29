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
- Files without F3 `FileContent` (TmpFs/MemFs): `MAP_SHARED` is `ENODEV`; `MAP_PRIVATE` is a `MappingKind::FileSnapshot` copy that `madvise` never discards. Shared maps of a read-only fd carry `MappingFlags::NO_MAYWRITE`, so `mprotect(PROT_WRITE)` is `EACCES`.
- Known gaps: `RENAME_EXCHANGE` is `EINVAL` (the VFS has no exchange); `MADV_DONTFORK`/`MADV_DONTDUMP` only validate the range.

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
