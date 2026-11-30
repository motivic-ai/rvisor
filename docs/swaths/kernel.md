# Kernel swath handbook

For the other leads: how to run a guest under `rvisor-warden`, what the guest sees, the seams you build against, and what snapshots keep today. It describes `main`; plans, decisions and the full list of traps are in `docs/roadmap/kernel.md`, kept current by the kernel lead. Talk to this swath in an issue titled `[to:kernel] ...`.

The swath owns `rvisor-kernel-table`, `-frames`, `-task`, `-mm`, `-fs`, `-sys`, `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs` and `rvisor-warden-snapshot`. It does not own `rvisor-kernel-arch`, `-platform` (platform swath) or `rvisor-kernel-net` (network swath).

## Running a guest

Build once: `cargo build --release --bin rvisor-warden`. Test guests: `cargo xtask fixtures` builds the musl-static fixtures and a pinned static busybox into `target/fixtures/<arch>-linux-musl/` (`x86_64` or `aarch64`); `cargo xtask fixtures --ubuntu` also unpacks Ubuntu 24.04 base into `target/fixtures/<arch>-linux-gnu/ubuntu-rootfs/`.

### Direct mode (`--run`), for people, conformance and benchmarks

```sh
rvisor-warden [--platform <p>] [--rootfs <dir>] --run <elf> [-- <guest-args...>]
target/release/rvisor-warden --run target/fixtures/x86_64-linux-musl/busybox -- sh -c 'echo hi'
```

| | without `--rootfs` | with `--rootfs <dir>` |
|---|---|---|
| `<elf>` is | a host path; the file is read and copied into an empty in-memory root at that same path | a path inside the root |
| root | empty TmpFs (`RootSource::Empty`) | TmpFs filled from `<dir>` at boot (`RootSource::HostDir`) |
| guest `argv` | `<elf>`, then the guest args | the same |
| guest `envp` | the warden's whole environment | the same |

- **Exit status:** the guest's exit code (`& 0xff`), or `128 + signo` when a signal killed it; `2` for a command-line error; `1` when the warden itself failed (the reason on stderr). Code: `crates/rvisor-warden/src/{lib,direct}.rs`.
- **Signals:** the first `SIGTERM` or `SIGINT` to the warden is forwarded to the guest; a second one of the same kind sends `SIGKILL`.
- **Guest fds 0/1/2:** fd 0 reads the warden's stdin, fd 1 writes the warden's stdout (flushed per write), fd 2 writes the warden's **stderr**.
- **The boot executable must be static** (`ET_EXEC` or static PIE). The boot path calls `load_static_elf64`, which refuses `PT_INTERP` (`dynamically linked ELF (PT_INTERP) passed to the static loader`). A dynamically linked program runs when a static init `execve`s it; `execve` resolves the interpreter through the guest's VFS. Booting a dynamic init is draft PR #430.
- `--snapshot-roundtrip <blob-dir>` (not with `--rootfs`): boots, waits for a line starting `ready` on the guest's stdout, takes a live Full snapshot into `<blob-dir>`, kills the guest, restores it, kills it again and prints one `snapshot_ms=... stw_ms=... restore_ms=... data_bytes=... manifest=...` line.

### Control-socket mode, as `rvisor-worker` runs it

```sh
rvisor-warden [--platform <p>] --control-socket <socket> --blob-dir <dir> --exit-journal <file>
```

The warden binds `<socket>` before anything else and never connects out. It waits for `StartColdBoot` or `StartFromManifest`, answers `Ready`, then `Exited` with the `ExitRecord` it has already written atomically to `<file>`. A cold boot reads the `ColdBootSpec` blob from `<dir>`: its image is either a raw ELF data blob or an `RVIM` image, from which only the executable is extracted (`crates/rvisor-warden/src/image.rs`). The root is always empty (`SandboxFsConfig::for_job`); an image is not mounted as `/` yet (PR #273). Guest fds 1 **and** 2 both go to the warden's stdout, so the warden's stderr carries only its own diagnostics. The process exits 0 whatever the guest did (the reason is in the record) and 1 on a warden failure. `Terminate { grace_ms }` sends `SIGTERM`, then `SIGKILL` after the grace period; a host `SIGTERM`/`SIGINT` to the warden does the same with 5 s.

Under `rvisor-worker` on `main` the warden's stdin is `/dev/null` and its stdout is discarded unless the worker runs with `--inherit-warden-stdout` (`crates/rvisor-worker/src/supervisor.rs`).

### Platform

| | x86-64 Linux | arm64 Linux |
|---|---|---|
| default (`auto`) | `SeccompTrapPlatform` (`systrap`) | `SeccompTrapPlatform` (`systrap`) |
| also | `ptrace`, `kvm` | `ptrace` |

`--platform <p>` wins; without it, `RVISOR_PLATFORM` is read; without that, the default. `--platform auto` means the default and ignores `RVISOR_PLATFORM`. `seccomp-trap` is accepted for `systrap`. Several vCPUs of one address space run in parallel on `systrap` on both architectures since #323 (x86-64) and #322 (arm64), so issue 298 is closed. One exception: `StartFromManifest` restores through `RunningSandbox::restore_native`, which reads `RVISOR_PLATFORM` but not `--platform`.

## What a guest sees

### Mounts (`crates/rvisor-warden/src/fs_mount.rs`)

| path | filesystem | notes |
|---|---|---|
| `/` | TmpFs, or ExtentFs over an image (`RootSource::Image`, Rust API only today) | no size cap on the TmpFs root |
| `/dev` | DevFs, mounted read-only | `null`, `zero`, `full`, `random`, `urandom`, `ptmx`, `tty`; `stdin`/`stdout`/`stderr` link to `/proc/self/fd/{0,1,2}`; no `/dev/fd` |
| `/dev/pts`, `/dev/shm` | DevPtsFs, TmpFs | |
| `/proc` | ProcFs | `cpuinfo`, `meminfo`, `uptime`, `version`, `stat`, `loadavg`, `mounts`, `filesystems`, `self`, `<pid>/{stat,status,comm,cmdline,exe,maps,fd,limits,mounts,cgroup,oom_score_adj}`; empty `/proc/net` and `/proc/sys/net` are mountpoints for the network swath |
| `/sys`, `/sys/fs/cgroup` | SysFs (read-only, one CPU), CgroupFs (cgroup v2 files, defaults: no limits) | |
| `/tmp` | TmpFs | 64 MiB and 65,536 inodes, like `/dev/shm` |
| `/run/rvisor` | `rvisor-warden-guestfs`, `nosuid,nodev,noexec` | see below |

`/proc` is thin outside init: `/proc/self` resolves to init's pid in every process (nothing sets the caller's tgid for ProcFs), only init is registered with the process provider, so another process's `/proc/<pid>/fd` is empty and its `comm` reads `rvisor`, and `/proc/<pid>/maps` is empty for every process because the warden never fills it. Opening `/dev/stdout` for writing fails with `EACCES`, even in init. `/run/rvisor` serves `events`, `maintenance`, `hold`, `signal`, `meta/{job_id,template,region,tier}`, `snapshot`, `fork` and `lifetime` (formats in `crates/rvisor-warden-guestfs/src/lib.rs`), but nothing in the warden drives them yet: events never fire, `snapshot`/`fork` transactions stay pending, `meta/job_id` is the job id in control mode and `0:0` in direct mode and after any restore.

### Syscalls (`crates/rvisor-kernel-sys/src/sys/`, one file per syscall)

160 syscalls on x86-64, 133 on arm64 (counted on `main` at `c763a34`). The 27 x86-64-only ones are calls arm64 does not have: legacy forms such as `open`, `stat`, `fork`, `pipe`, `poll`, plus `arch_prctl`. A syscall with no file returns `ENOSYS` to the guest; nothing is logged. To list them:

```sh
grep -L 'SYSCALL_NR_ARM64: Option<usize> = None' crates/rvisor-kernel-sys/src/sys/[a-z]*.rs   # arm64
grep -l 'SYSCALL_NR_X86_64: Option<usize> = Some' crates/rvisor-kernel-sys/src/sys/[a-z]*.rs  # x86-64
```

Both lists include `placeholder.rs`, a test entry on a number no Linux syscall uses. In groups: process model (`clone`, `clone3`, `fork`, `vfork`, `execve`, `wait4`, `waitid`, `exit_group`, sessions and process groups), signals (`rt_sig*`, `sigaltstack`, `kill`, `tkill`, `tgkill`), `futex` and robust lists, identity and limits, time and sleep, memory (`mmap`, `munmap`, `mprotect`, `brk`, `madvise`), files and the `*at` family, `statx`, `getdents64`, pipes, FIFOs, `poll`, `ppoll`, `epoll`, `eventfd`, `ioctl`, `fcntl`, sockets. `rseq` and `membarrier` are deliberately `ENOSYS`.

### Gaps that matter to integrators

- **No networking in the warden:** it passes `net: None`, so every socket syscall is `ENOSYS`, `AF_UNIX` included. Network's PR #265 attaches `NetSubsystem`.
- **Missing:** `select`, `pselect6` (readline's wait on arm64), `setitimer`/`alarm`, `timerfd`, `signalfd`, `inotify`, `memfd_create`, `mremap`, `capget`, `execveat`, `flock` (storage's PR #372), `copy_file_range`, `/proc/self/auxv`.
- **arm64 glibc:** anonymous `mmap` with `MAP_DENYWRITE` returns `EINVAL`, which stops every dynamically linked Ubuntu arm64 binary (issue 423).
- **TmpFs files and `mmap`:** a file in `/`, `/tmp` or `/dev/shm` moves into a `FileContent` on its first `mmap` (#378), so `MAP_SHARED` works and truncation invalidates mappings. Once a sandbox has mapped any TmpFs file, live snapshot is refused for the rest of its life.
- **`--rootfs` copies the whole tree into memory at boot,** file by file: regular files, directories, symlinks and permission bits; owners and special files are not kept. Boot time and memory grow with the tree.
- **No vDSO** on `main` (draft PR #297), so every `clock_gettime` traps; `AT_HWCAP` is 0 on arm64. x86-64 AVX state is lost across signal handlers (issue 384).

## Seams other swaths build against

| to add | build against | where | rules |
|---|---|---|---|
| a root filesystem | `RootSource::{Empty, HostDir, Image}`; for `Image`, an `ExtentImageSource` | `crates/rvisor-warden/src/fs_mount.rs`, `crates/rvisor-kernel-fs/src/extentfs.rs` | the source serves image-local inode ids and extents read-only; ExtentFs copies up on write. Launch with `RunningSandbox::launch_with_fs(backend, boot, SandboxFsConfig::with_root(..))`. |
| a file kind or device | `FileOps`, `FileKind(FileKind::CUSTOM_BASE + n)`, `Vfs::register_file_ops`, `CreateInodeSpec::char_dev` | `crates/rvisor-kernel-fs/src/{ops,vfs}.rs` | kinds `32..=63`; the console uses 32 and gpu 48 and 49, and a duplicate silently replaces the slot (issue 452). `on_open`/`abort_open` map an inode to a description; `ioctl_with_memory` gets a `GuestMemoryIo` to copy parameter blocks. |
| a file that blocks | `poll_readiness`, `wait_queues`, and `read`/`write` returning `EAGAIN` when not ready | the same | never block inside an op: `read`/`write` reach your op through `Vfs::read_blocking`/`write_blocking`, and on `EAGAIN` the syscall layer (`retry_fd_blocking` in `crates/rvisor-kernel-sys/src/sys/_sock.rs`) parks the task on your wait queues, interruptibly, and restarts the call after a signal or a stop-the-world. A file with no wait queues returns `EAGAIN` to the guest. Device ops run inside an epoch pin, so a long one stalls stop-the-world (issue 452). The console's `ConsoleOps` in `fs_mount.rs` is the worked example. |
| networking | `NetSubsystem` | `crates/rvisor-kernel-net/src/vfs_seam.rs` | handed to the kernel through `KernelConfig::net` (`crates/rvisor-kernel-sys/src/process.rs`); syscalls see it through `RunLoopServices::net`. |
| a platform backend | `&dyn Platform`; host services through `Host` | `crates/rvisor-kernel-core/src/{platform,host}.rs` | Rule H1: kernel crates reach the host only through `rvisor_kernel_core::host()`. Rule H2: every backend enforces the `AddressSpaceLayout` of `rvisor-kernel-arch` (`ARM64_LAYOUT`, `X86_64_LAYOUT`). `rvisor-kernel-core` and `-arch` are contract crates (`[contract]` PRs). |
| a guest control file | `GuestFs`, `GuestTxBackend` | `crates/rvisor-warden-guestfs/src/` | files are `AttrOps` over `AttrFileStore`; `AttrNotifier::notify` asserts no kernel lock is held. |
| worker to warden control | `WardenControlServer`, `ControlCommand`, `ExitJournal`, `LeaseFence` | `crates/rvisor-warden-control/src/` | messages are `rvisor_protocol::WardenControlMessage` (`crates/rvisor-protocol/src/warden.rs`): `StartColdBoot`, `StartFromManifest`, `Snapshot`/`SnapshotCommitted`, `Terminate`, `RenewLease`, `QueryStatus`/`Status`, `Ready`, `Exited`, `Error`. A failed start is `Error` and the warden stays idle for another start. |

## Snapshot and restore today

`RunningSandbox::snapshot_live` (`crates/rvisor-warden/src/snapshot.rs`) stops the world, captures the init task's registers, FP state, restart record, signal mask, alternate signal stack and robust-list and tid pointers, its process's dispositions, pending signals (with siginfo), rlimits, comm, dumpable, pdeathsig and subreaper flag (`ProcessSnapshotState`, manifest version 2), and freezes its address space and every file it maps; the guest resumes before hashing and upload. `RunningSandbox::snapshot_and_end` keeps the guest stopped through the commit and kills it before it can resume. In control mode, `Snapshot` always takes a durable Full snapshot into `--blob-dir`; `Stop` and `Move` use `snapshot_and_end`, reply with the guest stopped, hold it until the worker's `Terminate` (or 5 s) and record the exit as `Moved`. The manifest's parts say `MEMORY` (no filesystem state is carried); the wire's `captured_parts` adds `FILESYSTEM`, which protocol v2 requires.

It refuses, rather than lose state:

- parts without `MEMORY` (`FS_ONLY`), and `GPU` in control mode;
- more than one live task: capture freezes one address space and restore resumes one task;
- task state the record cannot describe: child processes, a changed process group or session, a job-control stop, an exiting or killed process;
- anything `FsSnapshotGuard` sees has changed since boot: a root other than `Empty`, the init task's fd table or fd flags, its cwd, root, umask or controlling tty, the used bytes or inodes of any TmpFs (`/`, `/tmp`, `/dev/shm`), or any TmpFs file having been mapped. It does not see a same-size overwrite in a TmpFs, status flags set on the console fds, or writes under `/run/rvisor`.

Restore (`RestoreOptions::resume` / `clone_sandbox`, modes `RestoreMode::{Resume, Clone}`; in control mode on the `--platform` backend) brings back that one task, with its signal state, onto a fresh empty root with the console on fds 0/1/2, lazily paging memory from the store. A clone gets a new job id, a reseeded RNG and a new sandbox epoch; over the control socket, `SpawnMode::Resume` must keep the manifest's job id and `Clone` must name a new one. Known losses, so nobody builds on them:

| issue | what is lost or wrong |
|---|---|
| 449 | anonymous `MAP_SHARED` memory is not kept shared across address spaces |
| 417 | a `Platform::run` return does not prove the guest stopped |
| - | after any restore `/proc/self/{comm,cmdline,exe,limits}` are empty or defaults (procfs is registered with no boot record), while `PR_GET_NAME` and `getrlimit` return the carried values |

Also: a restored sandbox's `/run/rvisor/meta/job_id` reads `0:0`.

## The console and `rvisor shell` (issues 356, 391)

Without a terminal: guest fd 0 is the warden's stdin, read by one pump thread that starts the first time the guest reads or waits on fd 0, buffers 64 KiB and turns end of file into a guest `read` of 0. Fd 1 is the warden's stdout. Fd 2 is the warden's stderr in direct mode and its stdout in control mode. A write error on stdout is dropped; a stdout pipe nobody drains blocks the guest thread that writes. A control-socket warden touches neither stdin nor stdout before `StartColdBoot`/`StartFromManifest`.

With a terminal (`rvisor-warden --tty [--tty-size <rows>x<cols>] --run ...`, `crates/rvisor-warden/src/tty.rs`):

- The warden opens a guest pty, keeps the master in a private fd table, puts the slave on guest fds 0/1/2 and makes init a session leader with it as controlling terminal and foreground group. A pump thread moves warden stdin to the master and master output to warden stdout (both streams arrive on stdout). Echo, line editing, `^C`/`^Z`/`^\`, job control, `SIGTTIN`/`SIGTTOU` and `SIGWINCH` are the guest kernel's (`rvisor-kernel-fs/src/pty.rs`, `rvisor-kernel-sys/src/sys/_tty.rs`).
- Stdin and stdout may be pipes (the worker: 24x80 or `--tty-size`) or a terminal (a person: raw mode for the life of the sandbox, restored on every exit but `SIGKILL`; size copied at start and on host `SIGWINCH`).
- End of file on the warden's stdin hangs the terminal up (`SIGHUP` then `SIGCONT` to the session leader). The hang-up waits until init owns the terminal and the guest has read what was sent and its output has been quiet for 200 ms, or 10 s after the end of stdin at most, so `printf 'echo hello\n' | rvisor-warden --tty ...` prints `hello`.
- An inherited `O_NONBLOCK` stdin or stdout is waited on with `poll`; the flag is left as it was.
- What the worker should expect from stdout: the guest blocks while stdout does not drain, as on a real terminal. Once the guest has ended, teardown waits at most 2 s for the last terminal output, then drops it (`stdout is not draining` on stderr) and the warden exits and writes its exit record. Without `--tty` the guest writes to stdout from its own thread, and this bound does not apply.
- `RunningSandbox::resize_tty(TtySize)` sets the window size and raises `SIGWINCH` to the foreground group; `WardenControlMessage::ConsoleResize { rows, cols }` (control's `[contract]` PR, after #396) is to call it.
- Control-socket mode has no `--tty`; it is to take the terminal bit from `ColdBootSpec::tty` (PR #409) at the one marked seam in `control.rs` `start_sandbox_from_blob_dir` (`SandboxFsConfig::with_tty`). No host pty in the worker.
- A live snapshot of a sandbox with a terminal is refused.
- Tests: `crates/rvisor-warden/tests/console_tty.rs` (busybox `sh` through a host pty and through pipes, and the stdio behaviours above). Interactive Ubuntu `bash -i` needs `pselect6` (issue 423).
- The attach path is control's draft #396; the CLI side is devex's draft #424.

## Rules that bite contributors to kernel crates

Condensed from "Traps" in `docs/roadmap/kernel.md`; read it before a kernel change.

- **Lock order:** levels in `crates/rvisor-kernel-core/src/lock_level.rs`, checked at run time. Never hold a kernel lock across a `Platform` call, blocking host or blob I/O, `AttrNotifier::notify`, a wait-queue wake or a sleep; those paths assert `held_lock_count() == 0` (`rvisor-kernel-table`).
- **Stop-the-world and restarts:** a blocking syscall must survive being stopped and restarted. Keep absolute deadlines and progress in the task's `RestartRecord` so a restart neither resets a timeout nor repeats a side effect; return `SyscallOutcome::Restart` rather than a short count.
- **One file per syscall** under `crates/rvisor-kernel-sys/src/sys/`: export `SYSCALL_NAME`, `SYSCALL_NR_ARM64`, `SYSCALL_NR_X86_64` and `handle`; `build.rs` generates the tables and a duplicate number fails to compile. Underscore-prefixed files are shared helpers.
- **Two ABIs:** `struct stat` is 128 bytes on arm64 and 144 on x86-64 with `st_nlink`/`st_mode` swapped; `epoll_event` is packed only on x86-64; open-flag constants differ; arm64 lacks the legacy calls. Change `blocked_mask` only through `TaskTables::set_blocked_mask`.
- **Teardown is counted:** the warden tests assert `live_frames_after_teardown == 0` (`SandboxCompletion`) after the guest exits, so a leaked extent, `FileContent` or task fails CI.

## Measured numbers

Only pointers; each file has the command, commit, machine and raw output. All were measured on one shared x86-64 WSL2 host with nested KVM unless the file says otherwise.

| file | headline | at |
|---|---|---|
| `crates/rvisor-kernel-mm/BENCHMARKS.md` | anonymous fault-around `16/512` settled against one page per fault and against eager install; `CaptureOptions::discard_zero_pages` on by default | `5f0dd13`, `95d7d43` |
| `crates/rvisor-kernel-table/BENCHMARKS.md` | lazy zero-filled table chunks: 364 to 120 KiB per default table set, time not decided; columnar tables over `Arc<RwLock>` | `69d001c`, `e80c7cd` |
| `crates/rvisor-kernel-sys/BENCHMARKS.md` | with a vDSO, `clock_gettime` 20.9-23.3 ns against 2.57-2.83 us trapped; copy vs map of ELF segments not decided | `3c3da6e` |
| `crates/rvisor-kernel-task/BENCHMARKS.md`, `crates/rvisor-kernel-frames/BENCHMARKS.md` | nested signal locks; `RangeMapVec` refcounts | `4cee072`; Linux 6.6 run |
| `crates/rvisor-warden-snapshot/BENCHMARKS.md` | delta write amplification 1.000x-1.018x | `b81f805` |
| `crates/rvisor-warden/BENCHMARKS.md` | 16 MiB guest on KVM against `runsc` systrap: Full STW pause 1.18-1.87 ms against a 23.18-53.06 ms checkpoint, time to resumed 5.36-10.14 against 51.48-118.06 ms, but touching all 16 MiB after a lazy restore slower than `runsc` in every run; spawn-to-Ready cold vs clone not decided | `12bd780`, `304b718` |

The end-to-end three-column scoreboard is devex's: `cargo xtask bench runtime --warden-bin target/release/rvisor-warden`, recorded in `crates/rvisor-bench/BENCHMARKS.md`. Conformance against gVisor's tests: `cargo xtask conform run --preset g1-adjacent --compare-runners native,runsc,rvisor --warden-bin target/release/rvisor-warden`.

## Working with the kernel swath

- Requests and bugs: an issue titled `[to:kernel] ...`, with the command that shows it.
- A pull request from another swath that touches a kernel crate needs a review from the kernel lead or its reviewer. Before asking, merge `origin/main`, build, and run the tests of the crates you touched: CI that went green before `main` moved has broken `main` three times on 2026-11-29 (fixed by #389, #413, #436).
- Plans, decisions, the work in flight and the full traps: `docs/roadmap/kernel.md`. Per-crate briefs: the `AGENTS.md` in most kernel crates.
