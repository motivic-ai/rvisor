# Kernel swath handbook

For the other leads: how to run a guest under `rvisor-warden`, what the guest sees, the seams you build against, and what snapshots and live upgrades keep today. It describes `main` at `a5f2e658` (2026-11-30); plans, Phase 2 steps, decisions and the full list of traps are in `docs/roadmap/kernel.md`, kept current by the kernel lead. Talk to this swath in an issue titled `[to:kernel] ...`.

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
- **Boot executable:** static (`ET_EXEC` or static PIE) on `main`; dynamic init booting from the sandbox root is PR `#430` (in backlog drain). Dynamically linked programs already run when a static init `execve`s them (including `#!` scripts and `execveat`, `#404`).
- `--snapshot-roundtrip <blob-dir>` (not with `--rootfs`): boots, waits for a line starting `ready` on the guest's stdout, takes a live Full snapshot into `<blob-dir>`, kills the guest, restores it, kills it again and prints one `snapshot_ms=... stw_ms=... restore_ms=... data_bytes=... manifest=...` line.

### Control-socket mode, as `rvisor-worker` runs it

```sh
rvisor-warden [--platform <p>] --control-socket <socket> --blob-dir <dir> [--pager-socket <socket>] --exit-journal <file>
```

The warden binds `<socket>` before anything else and never connects out. It waits for `StartColdBoot` or `StartFromManifest`, answers `Ready`, then `Exited` with the `ExitRecord` it has already written atomically to `<file>`. A cold boot reads the `ColdBootSpec` blob from `<dir>` (or through `--pager-socket` with working-set prefetch, `#582`): its image is either a raw ELF data blob or an `RVIM` image mounted directly as `/` via `ExtentFs` (`#273`, with direct unmodified file reads `#551`). Guest fds 1 **and** 2 both go to the warden's stdout, so the warden's stderr carries only its own diagnostics. The process exits 0 whatever the guest did (the reason is in the record) and 1 on a warden failure. `Terminate { grace_ms }` sends `SIGTERM`, then `SIGKILL` after the grace period; a host `SIGTERM`/`SIGINT` to the warden does the same with 5 s.

Console attach/output through the API and worker landed in `#396`; PTY mode (`--tty`, PR `#422`) and control-socket `ColdBootSpec::tty` / `ConsoleResize` (`#694`) are next.

### Platform

| | x86-64 Linux | arm64 Linux |
|---|---|---|
| default (`auto`) | `SeccompTrapPlatform` (`systrap`) | `SeccompTrapPlatform` (`systrap`) |
| also | `ptrace`, `kvm` | `ptrace` |

`--platform <p>` wins; without it, `RVISOR_PLATFORM` is read; without that, the default. `--platform auto` means the default and ignores `RVISOR_PLATFORM`. `seccomp-trap` is accepted for `systrap`. Multi-vCPU execution within one address space works in parallel on `systrap` on both architectures (`#323`, `#322`, `#633`). `StartFromManifest` honors `--platform` since `#467`.

## What a guest sees

### Mounts (`crates/rvisor-warden/src/fs_mount.rs`)

| path | filesystem | notes |
|---|---|---|
| `/` | TmpFs, or `ExtentFs` over an `RVIM` image (`RootSource::Image`, `#273`, `#551`, `#582`) | direct unmodified reads on `ExtentFs`; copy-up on write |
| `/dev` | DevFs, mounted read-only | `null`, `zero`, `full`, `random`, `urandom`, `ptmx`, `tty`; `stdin`/`stdout`/`stderr` link to `/proc/self/fd/{0,1,2}`; custom char devices (`#279`, `#335`, `#375`, `#593`) |
| `/dev/pts`, `/dev/shm` | DevPtsFs, TmpFs | |
| `/proc` | ProcFs | `cpuinfo` (with arm64 `AT_HWCAP`/`AT_HWCAP2` from `guest_view()`, `#590`), `meminfo`, `uptime`, `version`, `stat`, `loadavg`, `mounts`, `filesystems`, `self`, `<pid>/{stat,status,comm,cmdline,exe,maps,fd,limits,mounts,cgroup,oom_score_adj}`, `<pid>/task/<tid>/comm` (`#643`); empty `/proc/net` and `/proc/sys/net` mountpoints |
| `/sys`, `/sys/fs/cgroup` | SysFs (read-only), CgroupFs (cgroup v2 files) | |
| `/tmp` | TmpFs | 64 MiB and 65,536 inodes, like `/dev/shm` |
| `/run/rvisor` | `rvisor-warden-guestfs`, `nosuid,nodev,noexec` | `events`, `maintenance`, `hold`, `signal`, `meta/{job_id,template,region,tier}`, `snapshot`, `fork`, `lifetime` (wiring into live snapshot/passes in PR `#652`) |

### Syscalls (`crates/rvisor-kernel-sys/src/sys/`, one file per syscall)

**163 syscalls on x86-64, 136 on arm64** (counted on `main` at `b6310933`). The 27 x86-64-only ones are legacy calls arm64 lacks (`open`, `stat`, `fork`, `pipe`, `poll`, `arch_prctl`, etc.). A syscall with no file returns `ENOSYS` to the guest. To list them:

```sh
grep -L 'SYSCALL_NR_ARM64: Option<usize> = None' crates/rvisor-kernel-sys/src/sys/[a-z]*.rs   # arm64
grep -l 'SYSCALL_NR_X86_64: Option<usize> = Some' crates/rvisor-kernel-sys/src/sys/[a-z]*.rs  # x86-64
```

Both lists include `placeholder.rs` (test entry). Covered groups: process model (`clone`, `clone3`, `fork`, `vfork`, `execve`, `execveat` + `#!` scripts `#404`, `wait4`/`waitid` flags `#573`, `exit_group`, sessions and process groups), signals (`rt_sig*`, `sigaltstack`, x86-64 full XSAVE across signal handlers `#466`, `SIGBUS` vs `SIGSEGV` `#579`, `kill`/`tkill`/`tgkill`), `futex` and robust lists, identity and limits (`RLIMIT_DATA` `#573`), time and sleep, memory (`mmap`/`munmap`/`mprotect`/`brk`/`madvise`, `noexec` `#573`, `copy_out` unshared WP exec pages `#498`), files and `*at` family, `statx`, `getdents64`, pipes, FIFOs (`mknodat`, `#376`), `poll`/`ppoll`/`epoll`/`eventfd`, `ioctl`, `fcntl` (including POSIX record locks, OFD locks, and `flock`, `#372`), sockets. `rseq` and `membarrier` are deliberately `ENOSYS`.

### Gaps currently draining in backlog / Phase 2

- **Networking in the warden:** `NetSubsystem` + optional `--nic-socket` switch NIC landed in `#265` (`a5f2e658`); M8 network handover + `/etc/resolv.conf` copy-up follow in `#800`.
- **In backlog PRs:** `--tty` console (`#422`), dynamic init + `pselect6`/`select` + arm64 `MAP_DENYWRITE` + `copy_file_range` + `/proc/self` (`#430`), `capget`/`capset` + CPU-time clocks + `setitimer` + `/proc/<pid>/fd` links & `fdinfo` (`#470`), `/run/rvisor` live transaction wiring (`#652`).
- **No vDSO on `main` yet:** platform PR `#297` is in progress; kernel follow-ups are tracked in `#440`, `#441`, `#446`, `#447`.
- **TmpFs `mmap`:** files in `/`, `/tmp`, `/dev/shm` promote to `FileContent` on first `mmap` (`#378`); VFS snapshot format `RVFS0001` (`#680`) supports them, and live warden integration is Phase 2 Step 4.

## Seams other swaths build against

| to add | build against | where | rules |
|---|---|---|---|
| a root filesystem | `RootSource::{Empty, HostDir, Image}`; for `Image`, an `ExtentImageSource` | `crates/rvisor-warden/src/fs_mount.rs`, `crates/rvisor-kernel-fs/src/extentfs.rs` | the source serves image-local inode ids and extents read-only; `ExtentFs` does direct unmodified reads (`#551`) and copies up on write. Optional fallible lock-free mutation hooks for RPC-backed `VolumeFs` are tracked in `#719`. |
| a file kind or device | `FileOps`, `FileKind(FileKind::CUSTOM_BASE + n)`, `Vfs::register_file_ops`, `CreateInodeSpec::char_dev` | `crates/rvisor-kernel-fs/src/{ops,vfs}.rs` | kinds `32..=63`; duplicate registration is refused (`#593`), unregistered kinds return `ENXIO` (except `O_PATH`), `O_PATH` skips `flush`/`release`, and blocking device ioctls use an offline quiescence bracket (`#593`/`#452`). |
| a file that blocks | `poll_readiness`, `wait_queues`, and `read`/`write` returning `EAGAIN` | the same | never block inside an op while holding kernel locks; `retry_fd_blocking` parks interruptibly and restarts cleanly across signals and STW. |
| networking | `NetSubsystem` | `crates/rvisor-kernel-net/src/vfs_seam.rs` | handed via `KernelConfig::net` (`crates/rvisor-kernel-sys/src/process.rs`) and `RunLoopServices::net`. |
| a platform backend | `&dyn Platform`; host services through `Host` | `crates/rvisor-kernel-core/src/{platform,host}.rs` | Rule H1 (`rvisor_kernel_core::host()`); Rule H2 (`ARM64_LAYOUT`, `X86_64_LAYOUT`). |
| pager & mapping budget | `PagerClientBlobStore`, `PagerPinTracker`, `MappingBudget` | `crates/rvisor-warden/src/{pager,snapshot}.rs` | pin-set re-declaration across pager restarts and per-sandbox host mapping budget (`#673`). |
| live warden handover (M8) | `HandoverCoordinator`, `HandoverTransport`, `ExternalFd`, `SchemaRegistry` (`RVHO`) | `crates/rvisor-warden-snapshot/src/handover.rs` | single-commit blue-green protocol over `SCM_RIGHTS` Unix sockets (`#671`, `#785`); network standby hooks tracked in `#800`. |
| a guest control file | `GuestFs`, `GuestTxBackend` | `crates/rvisor-warden-guestfs/src/` | `AttrOps` over `AttrFileStore`; `AttrNotifier::notify` asserts `held_lock_count() == 0`. Data seam tracked in `#300`. |
| worker to warden control | `WardenControlServer`, `ControlCommand`, `ExitJournal`, `LeaseFence` | `crates/rvisor-warden-control/src/` | `rvisor_protocol::WardenControlMessage`; exits are journaled atomically before reporting. |

## Snapshot, restore, and live upgrade today

- **Live warden snapshot (`crates/rvisor-warden/src/snapshot.rs`):** `snapshot_live` and `snapshot_and_end` (`#467`, `#612`, `#682`) stop the world, validate `guest_cpu` compatibility (and guard arm64 PAC), capture init registers, FP state, `RestartRecord`, signal state (`ProcessSnapshotState`, manifest v2), and freeze mapped memory/files. `Stop`/`Move` snapshots hold the guest stopped through commit.
- **Subsystem snapshot formats on `main` (ready for live warden wiring in Phase 2 Step 4):**
  - `RVTB0001` (`rvisor-kernel-table`, `#127`): columnar table dump/restore with `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN`.
  - `RVFS0001` (`rvisor-kernel-fs`, `#680`): multi-mount TmpFs/paged files, `FsContext`, shared `FdTable`s, pipes, FIFOs, `eventfd`, `epoll`.
  - `RVPT0001` (`rvisor-kernel-task`, `#697`): multi-process & multi-thread `TaskTables` capture/restore.
  - `RVHO` (`rvisor-warden-snapshot`, `#671`): M8 blue-green live warden handover over `SCM_RIGHTS` with schema-upgrade corpus.
- **Current live-warden refusals (fail-closed until Phase 2 Step 4 wires `RVFS0001` + `RVPT0001`):** `FS_ONLY` or `GPU` parts in control mode, >1 live task or changed pgrp/session/job-control stop, and modified root/TmpFs/FD state flagged by `FsSnapshotGuard`.
- **Known losses (tracked for closure in Phase 2 Step 4):**

| issue | what is lost or wrong |
|---|---|
| 449 | anonymous `MAP_SHARED` memory is not kept shared across address spaces |
| 417 | a `Platform::run` return does not prove the guest stopped |
| 659 | `/run/rvisor` open FDs, signal registrations, and holds are not yet carried across snapshot/restore |
| - | after restore `/proc/self/{comm,cmdline,exe,limits}` are empty/defaults (while `PR_GET_NAME` and `getrlimit` carry values); restored `job_id` in `/run/rvisor/meta/job_id` is fixed in PR `#623` |

## Rules that bite contributors to kernel crates

Condensed from "Traps" in `docs/roadmap/kernel.md`:

- **Lock order:** levels in `crates/rvisor-kernel-core/src/lock_level.rs`, checked at run time. Never hold a kernel lock across `Platform` calls, blocking host/blob/RPC I/O, `AttrNotifier::notify`, wait-queue wakes, or sleeps (`held_lock_count() == 0`).
- **Stop-the-world and restarts:** persist absolute deadlines and progress in `RestartRecord`; return `SyscallOutcome::Restart` rather than a short count.
- **One file per syscall** under `crates/rvisor-kernel-sys/src/sys/`: `build.rs` generates dual-arch dispatch tables and rejects duplicate numbers at compile time.
- **Two ABIs:** `struct stat` (128 B arm64 vs 144 B x86-64 with swapped `st_nlink`/`st_mode`), packed `epoll_event` on x86-64 only, differing `O_DIRECTORY`/`O_NOFOLLOW`, arm64 lacks legacy syscalls. Mutate `blocked_mask` only through `TaskTables::set_blocked_mask`.
- **Per-process `cargo nextest` isolation:** always initialize the test `Host` inside each integration test rather than assuming another test in the binary did.
- **Teardown is counted:** warden tests assert `live_frames_after_teardown == 0`.

## Measured numbers

Pointers to committed `BENCHMARKS.md` records (all measured on one shared x86-64 WSL2 host with nested KVM unless noted):

| file | headline | at |
|---|---|---|
| `crates/rvisor-kernel-mm/BENCHMARKS.md` | anonymous fault-around `16/512` + `CaptureOptions::discard_zero_pages` | `5f0dd13`, `95d7d43` |
| `crates/rvisor-kernel-table/BENCHMARKS.md` | lazy zero-filled table chunks (`364 -> 120 KiB`), columnar tables (`76.7×–181.9×` over `Arc<RwLock>`), `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (also verified on native arm64 Linux 7.0, `#252`) | `69d001c`, `e80c7cd`, `7e57eda` |
| `crates/rvisor-kernel-task/BENCHMARKS.md` | nested signal locks (`2.34×–3.37×` shared); G1 Decision 2 `task_model` (1:1 OS threads `<= ~64`, green pool `0.10–0.37 ms` STW & `2.05 KiB/task` up to `N = 10,000`) | `4cee072`, `6f035a6a` |
| `crates/rvisor-kernel-fs/BENCHMARKS.md` | `epoll_clone_reset` (lazy epoch rescan `20–80 ns` STW, `~300×–40,500×` faster than eager); file-lock set benchmark (`#372`) | `#639`, `#372` |
| `crates/rvisor-kernel-frames/BENCHMARKS.md` | `RangeMapVec` refcounts (`32 B`, `4.5 ns` fork) | Linux 6.6 run |
| `crates/rvisor-kernel-sys/BENCHMARKS.md` | vDSO `clock_gettime` `20.9–23.3 ns` vs `2.57–2.83 µs` trapped | `3c3da6e` |
| `crates/rvisor-warden-snapshot/BENCHMARKS.md` | delta write amp `1.000×–1.018×`; S3 + NVMe sweep harness (`LocalDirStore` + `MockS3`, AWS S3 column pending `#229`) | `b81f805`, `#660` |
| `crates/rvisor-warden/BENCHMARKS.md` | 16 MiB snapshot vs `runsc`; RVIM `ExtentFs` direct reads (`#551`); M3 Decision 2 idle warden pool (`-0.99 to -1.34 ms` p50 at `~512 KiB` PSS/idle warden, `#640`); x86-64 XSAVE signal cost (`#466`) | `12bd780`, `304b718`, `#551`, `a51b8051`, `#466` |

## Working with the kernel swath

- Requests and bugs: an issue titled `[to:kernel] ...`, with the command that shows it.
- A pull request from another swath that touches a kernel crate needs a review from the kernel lead or its reviewer. Before asking, merge `origin/main`, run `cargo xtask check`, and run the tests of the crates you touched.
- Plans, Phase 2 steps, decisions, and full traps: `docs/roadmap/kernel.md`. Per-crate briefs: `AGENTS.md` in each kernel crate.
