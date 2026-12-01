# Kernel swath handbook

For the other leads: how to run a guest under `rvisor-warden`, what the guest sees, the seams you build against, and what snapshots and live upgrades keep today. It describes `main` at `397293e2` (2026-12-01); plans, Phase 2 completion ledger, Phase 3 candidates, decisions, and the full list of traps are in `docs/roadmap/kernel.md`, kept current by the kernel lead. Talk to this swath in an issue titled `[to:kernel] ...`.

The swath owns `rvisor-kernel-table`, `-frames`, `-task`, `-mm`, `-fs`, `-sys`, `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs` and `rvisor-warden-snapshot`. It does not own `rvisor-kernel-arch`, `-platform` (platform swath) or `rvisor-kernel-net` (network swath).

## Running a guest

Build once: `cargo build --release --bin rvisor-warden`. Test guests: `cargo xtask fixtures` builds the musl-static fixtures and a pinned static busybox into `target/fixtures/<arch>-linux-musl/` (`x86_64` or `aarch64`); `cargo xtask fixtures --ubuntu` also unpacks Ubuntu 24.04 base into `target/fixtures/<arch>-linux-gnu/ubuntu-rootfs/`.

### Direct modes (`--run` and `--image`), for people, conformance and benchmarks

```sh
rvisor-warden [--platform <p>] [--rootfs <dir>] [--tty [--tty-size RxC]] [--nic-socket <sock> --job-id <shard>:<seq>] [--guest-cgroup <dir>] --run <elf> [-- <guest-args...>]
rvisor-warden [--platform <p>] --image <id> (--blob-dir <dir> | --pager-socket <path> --job-id <shard>:<seq>) [--guest-cgroup <dir>] [-- <guest-args...>]
target/release/rvisor-warden --run target/fixtures/x86_64-linux-musl/busybox -- sh -c 'echo hi'
```

| | `--run <elf>` without `--rootfs` | `--run <elf>` with `--rootfs <dir>` | `--image <id>` (standalone mode; rejects `--run`/`--rootfs`/`--tty`/`--nic-socket`) |
|---|---|---|---|
| boot binary | a host path; the file is read and copied into an empty in-memory root at that same path | a path inside the root | `entrypoint` + `cmd` from the `RVIM` image (overridable via `-- <guest-args...>`) |
| root | empty TmpFs (`RootSource::Empty`) | TmpFs filled from `<dir>` at boot (`RootSource::HostDir`) | `ExtentFs` over the `RVIM` image (`RootSource::Image`, direct unmodified reads, copy-up on write) |
| guest `argv` | `<elf>`, then the guest args | the same | image `entrypoint` + `cmd`, or the trailing `-- <guest-args...>` |
| guest `envp` | the warden's whole environment | the same | image `env` |

- **Exit status:** the guest's exit code (`& 0xff`), or `128 + signo` when a signal killed it; `2` for a command-line error; `125` when the warden itself failed (the reason on stderr; a guest may also exit 125). Code: `crates/rvisor-warden/src/{lib,cli,direct}.rs`.
- **Signals:** the first `SIGTERM` or `SIGINT` to the warden is forwarded to the guest; a second one of the same kind sends `SIGKILL`.
- **Guest fds 0/1/2:** fd 0 reads the warden's stdin, fd 1 writes the warden's stdout (flushed per write), fd 2 writes the warden's **stderr**. With `--tty` (`#422`), fds 0/1/2 attach to `/dev/pts/0` with controlling terminal, job control, and optional `--tty-size <rows>x<cols>`.
- **Boot executable:** static (`ET_EXEC` or static PIE) **and** dynamically linked ELF64 binaries (`PT_INTERP`, `#430`, e.g. stock Ubuntu 24.04 `/bin/bash`, `dpkg`, `apt-get`, `perl`), plus `#!` scripts and `execveat` (`#404`).
- `--snapshot-roundtrip <blob-dir>` (not with `--rootfs`): boots, waits for a line starting `ready` on the guest's stdout, takes a live Full snapshot into `<blob-dir>`, kills the guest, restores it, kills it again and prints one `snapshot_ms=... stw_ms=... restore_ms=... data_bytes=... manifest=...` line.

### Control-socket mode, as `rvisor-worker` runs it

```sh
rvisor-warden [--platform <p>] [--job-dir <dir> | --control-socket <socket> --exit-journal <file>] --blob-dir <dir> [--pager-socket <socket>] [--nic-socket <socket>] [--guest-cgroup <dir>] [--data-socket <sock> | --data-worker-socket <sock>] [--data-namespace <ns>]
```

The warden binds its control socket before anything else (either `--control-socket <socket>` or inside the deterministic per-job host run directory `--job-dir <dir>`, `#1120`) and never connects out. It reports its monotonic `vN` binary version (`--wire-version` and control handshake, `#1120`), cleanly accepts control-socket reconnects across `rvisor-worker` live upgrades (`Active -> Upgrading -> Active`) without disturbing running guest tasks (`#1120`), and enforces `minimum_warden_build` on restore.

It waits for `StartColdBoot` (including `ColdBootSpec::tty`, `#1104`) or `StartFromManifest`, answers `Ready`, forwards `ConsoleResize { rows, cols }` (`#1104`), and sends `Exited` with the `ExitRecord` already written atomically to the exit journal. A cold boot reads the `ColdBootSpec` blob from `--blob-dir` (or through `--pager-socket` with working-set prefetch, `#582`, `#902`): its image is either a raw ELF data blob or an `RVIM` image mounted directly as `/` via `ExtentFs` (`#273`, `#551`). Guest fds 1 **and** 2 both go to the warden's stdout, so the warden's stderr carries only its own diagnostics. The process exits 0 whatever the guest did (the reason is in the record) and 1 on a warden failure. `Terminate { grace_ms }` sends `SIGTERM`, then `SIGKILL` after the grace period; a host `SIGTERM`/`SIGINT` to the warden does the same with 5 s.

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
| `/` | TmpFs, or `ExtentFs` over an `RVIM` image (`RootSource::Image`, `#273`, `#551`, `#582`) | direct unmodified reads on `ExtentFs`; copy-up on write (including `/etc/resolv.conf` on `--nic-socket`, `#986`); overlay export to RVIM (`#583`) |
| `/dev` | DevFs, mounted read-only | `null`, `zero`, `full`, `random`, `urandom`, `ptmx`, `tty`; `stdin`/`stdout`/`stderr` link to `/proc/self/fd/{0,1,2}`; custom char devices + GPU device nodes (`#279`, `#335`, `#375`, `#489`, `#593`, `#1154`) |
| `/dev/pts`, `/dev/shm` | DevPtsFs, TmpFs | `/dev/pts` supports PTY job control (`#422`, `#1104`, `#1255`) |
| `/proc` | ProcFs | `cpuinfo` (with arm64 `AT_HWCAP`/`AT_HWCAP2`, `#590`), `meminfo`, `uptime` & `stat` (rebased clock, `#1107`), `version`, `loadavg`, `mounts`, `filesystems`, `sys/fs/nr_open` (`#1240`), `self`, `<pid>/{stat,status,comm,cmdline,exe,maps,fd/*,fdinfo/*,limits,mounts,cgroup,oom_score_adj}` (`#470`, `#1250`, `#1255`), `<pid>/task/<tid>/comm` (`#643`); `/proc/net` and `/proc/sys/net` mountpoints |
| `/sys`, `/sys/fs/cgroup` | SysFs (read-only), CgroupFs (cgroup v2) | `/sys/fs/cgroup` bridges host nested per-job cgroup v2 limits/usage when `--guest-cgroup <dir>` is passed (`#1167`, `#1214`) |
| `/tmp` | TmpFs | 64 MiB and 65,536 inodes, like `/dev/shm` |
| `/run/rvisor` | `rvisor-warden-guestfs`, `nosuid,nodev,noexec` | `events`, `maintenance`, `hold`, `signal`, `meta/{job_id,template,region,tier}`, `snapshot`, `fork`, `lifetime` (wired to live snapshot/passes in `#652`, carried across snapshot/restore in `#1144`), plus `/run/rvisor/data` when data socket is configured (`#596`, `#988`) |

### Syscalls (`crates/rvisor-kernel-sys/src/sys/`, one file per syscall)

**201 syscalls on x86-64, 170 on arm64** (counted on `main` at `397293e2`). The 31 x86-64-only ones are legacy calls arm64 lacks (`open`, `stat`, `fork`, `pipe`, `poll`, `select`, `epoll_create`, `signalfd`, `arch_prctl`, etc.). A syscall with no file returns `ENOSYS` to the guest. To list them:

```sh
grep -L 'SYSCALL_NR_ARM64: Option<usize> = None' crates/rvisor-kernel-sys/src/sys/[a-z]*.rs   # arm64
grep -l 'SYSCALL_NR_X86_64: Option<usize> = Some' crates/rvisor-kernel-sys/src/sys/[a-z]*.rs  # x86-64
```

Both lists include `placeholder.rs` (test entry). Covered groups:
- **Process model & scheduling:** `clone`, `clone3`, `fork`, `vfork`, `execve`, `execveat` + `#!` scripts (`#404`) + dynamic ELF (`#430`), `wait4`/`waitid` + `SIG_IGN`/`SA_NOCLDWAIT` (`#573`, `#1246`), `exit_group`, `ptrace` (`#1246`), `getpriority`/`setpriority` (`#1246`), `sched_getparam`/`sched_getscheduler` (`#1197`), `unshare` (`#1090`), sessions/pgrps/controlling-TTY (`#422`, `#1104`, `#1255`), `prctl` (`PR_SET/GET_NO_NEW_PRIVS`, `#1246`).
- **Signals & futexes:** `rt_sig*`, `sigaltstack`, x86-64 full XSAVE across signal handlers (`#466`), `SIGBUS` vs `SIGSEGV` (`#579`), `kill`/`tkill`/`tgkill`, `signalfd4`/`signalfd` (`#1228`), `futex` (private, inter-process shared, `FUTEX_WAKE_OP`, `FUTEX_LOCK_PI`/`UNLOCK_PI`/`TRYLOCK_PI`, lock-order-safe robust lists & cross-TID `get_robust_list`, `#1197`, `#1271`).
- **Credentials, time & limits:** `capget`/`capset` (`#470`), DAC permission checks & suid/sgid clearing (`#1240`), `RLIMIT_DATA`/`RLIMIT_FSIZE`/`RLIMIT_NOFILE` + `/proc/sys/fs/nr_open` (`#573`, `#1200`, `#1240`), guest vDSO + vvar `clock_gettime` + rebased `sysinfo`/`times`/`/proc/uptime`/`/proc/stat` (`#297`, `#1107`, `#1151`), CPU-time clocks, `rusage`, `setitimer` (`#470`).
- **Memory:** `mmap`/`munmap`/`mprotect`/`brk`/`madvise`/`msync` (`#1090`), `noexec` (`#573`), `PROT_WRITE` readability (`#1200`), `copy_out` unshared WP exec pages (`#498`), anonymous `MAP_SHARED` snapshot preservation (`#1122`), GPU `MapSource::Device` (`#477`) & `pin_backing` (`#627`).
- **VFS, pipes, readiness & sockets:** `*at` family, `statx`, `getdents64`, `rename` semantics & deleted-parent `..` (`#1240`), pipes (`O_DIRECT` packet mode, `POLLERR|POLLOUT|POLLWRNORM`, `#1255`, `#1262`), FIFOs (`mknodat`, `#376`), `splice`/`tee`/`vmsplice` (`#1090`, `#1262`), `poll`/`ppoll`/`select`/`pselect6`/`epoll*` (`epoll_create`, `epoll_pwait2`, `EPOLLEXCLUSIVE`)/`eventfd` (`#1197`, `#1228`, `#1255`), `ioctl`, `fcntl` (POSIX record locks, OFD locks, `flock`, `#372`), sockets (`sendmmsg`/`recvmmsg`, `SO_RCVTIMEO`/`SO_SNDTIMEO`, `MSG_ERRQUEUE`, `TIOCOUTQ`, `#1090`, `#1103`). `rseq` and `membarrier` are deliberately `ENOSYS`.

## Seams other swaths build against

| to add | build against | where | rules |
|---|---|---|---|
| a root filesystem | `RootSource::{Empty, HostDir, Image}`; for `Image`, an `ExtentImageSource`; optional `FsBacking` mutation hooks & `FileOps::fsync` | `crates/rvisor-warden/src/fs_mount.rs`, `crates/rvisor-kernel-fs/src/{extentfs,ops,vfs}.rs` | `ExtentFs` serves direct unmodified reads (`#551`), copies up on write, and exports overlays (`#583`). Optional fallible lock-free `FsBacking` mutation hooks + `FileOps::fsync` (`#1089`) support RPC-backed `VolumeFs` outside dentry locks. |
| a file kind or device | `FileOps`, `FileKind(FileKind::CUSTOM_BASE + n)`, `Vfs::register_file_ops`, `CreateInodeSpec::char_dev`, `MapSource::Device`, `DeviceIo`, `pin_backing` | `crates/rvisor-kernel-fs/src/{ops,vfs}.rs`, `crates/rvisor-kernel-mm/src/` | kinds `32..=63`; duplicate registration refused (`#593`), unregistered kinds return `ENXIO` (except `O_PATH`), `O_PATH` skips `flush`/`release`, blocking device ioctls use offline quiescence (`#593`/`#452`); GPU device mmap/IO/pinning (`#477`, `#489`, `#594`, `#627`, `#1154`). |
| a file that blocks | `poll_readiness`, `wait_queues`, and `read`/`write` returning `EAGAIN` | `crates/rvisor-kernel-fs/src/ops.rs` | never block inside an op while holding kernel locks; `retry_fd_blocking` parks interruptibly and restarts cleanly across signals and STW. |
| networking | `NetSubsystem`, `StandbyWardenShmNic`, `Tls13RecordLayer` handover | `crates/rvisor-kernel-net/src/vfs_seam.rs`, `crates/rvisor-warden/src/net_handover.rs` | handed via `KernelConfig::net` and `RunLoopServices::net`; `--nic-socket` attaches switch NIC and copies up `/etc/resolv.conf` (`#265`, `#486`, `#986`); M8 `RVHO` network handover (`#922`). |
| a platform backend | `&dyn Platform`; host services through `Host`; `host_cpu_features()` | `crates/rvisor-kernel-core/src/{platform,host}.rs`, `crates/rvisor-warden/src/cpu_snapshot.rs` | Rule H1 (`rvisor_kernel_core::host()`); Rule H2 (`ARM64_LAYOUT`, `X86_64_LAYOUT` + vDSO window `#1151`); `guest_view()` + `is_superset_of` checked on snapshot/restore (`#682`, `#1083`). |
| pager & mapping budget | `PagerClientBlobStore`, `PagerPinTracker`, `MappingBudget` | `crates/rvisor-warden/src/{pager_session,snapshot}.rs` | pin-set re-declaration across pager restarts and per-sandbox host mapping budget (`#673`). |
| live warden handover & migration (M8/M11) | `HandoverCoordinator`, `HandoverTransport`, `ExternalFd`, `SchemaRegistry`, `live_stub_handover`, `gpu_handover`, M8 U4/U8 & M11 L1/L3 | `crates/rvisor-warden-snapshot/src/`, `crates/rvisor-warden/src/{handover_transport,live_stub_handover,net_handover,gpu_handover}.rs` | single-commit blue-green `RVHO` over `SCM_RIGHTS` (`#671`, `#785`) carrying network (`#922`), GPU (`#1163`, `#1190`), and live `SeccompTrapPlatform` stub FDs (`#1232`); U4 add-then-switch & U8 offline upgrade (`#1142`); M11 transient peer-range & pre-copy (`#1162`). |
| a guest control file | `GuestFs`, `GuestFs::add_custom_node`, `GuestTxBackend` | `crates/rvisor-warden-guestfs/src/` | `AttrOps` over `AttrFileStore`; `AttrNotifier::notify` asserts `held_lock_count() == 0`; `/run/rvisor/data` uses `add_custom_node` (`#596`, `#988`). |
| worker to warden control | `WardenControlServer`, `ControlCommand`, `ExitJournal`, `LeaseFence`, nested cgroup v2 module | `crates/rvisor-warden-control/src/`, `crates/rvisor-warden/src/{control,cgroup}.rs` | `rvisor_protocol::WardenControlMessage`; exits journaled atomically; reconnect survival & `vN` version gating (`#1120`); nested per-job cgroup bridge (`#1167`, `#1214`). |

## Snapshot, restore, and live upgrade today

- **Live warden snapshot (`crates/rvisor-warden/src/{snapshot,runtime,fs_mount,gpu_snapshot}.rs`):** `snapshot_live` and `snapshot_and_end` (`#467`, `#612`, `#682`, `#1083`, `#1122`, `#1144`, `#1169`, `#1222`, `#1250`) stop the world, validate `guest_cpu` compatibility (x86-64 `host_cpu_features()` + arm64 PAC guard), and capture:
  - **Multi-process & multi-thread task state (`RVPT0001`, `#697`, `#1250`):** all live processes/threads, registers, FP/XSAVE state, `RestartRecord`, signal queues/masks/handlers, process groups, sessions, and job-control state.
  - **Memory (`#467`, `#1122`):** frozen mapped memory and private file pages point-in-time, plus anonymous `MAP_SHARED` sharing across address spaces (`#1122`).
  - **VFS & `/proc` metadata (`RVFS0001` + `console_fds_v1` + `proc_meta_v1`, `#680`, `#1250`):** multi-mount unpromoted TmpFs trees, `FsContext`, shared `FdTable`s, console FDs, pipes, FIFOs, `eventfd`, `epoll`, and `/proc/self/{comm,cmdline,exe,limits}` restored truthfully.
  - **`/run/rvisor` guestfs state (`#1144`):** open `/run/rvisor/*` FDs, signal registrations, holds, and pending `snapshot`/`fork` transactions.
  - **GPU snapshot state (`#1169`, `#1222`):** manifest bridge and `FsSnapshotGuard::check_for_parts(SnapshotParts::GPU)` rules for registered GPU `/dev` FDs.
- **Fail-closed refusals still enforced by `FsSnapshotGuard::check_for_parts`:** `--tty` PTY sessions, non-TmpFs root (`ExtentFs` copy-up capture not yet wired into live `RVFS0001`), `TmpFs` files `mmap`-promoted to `FileContent` (`vfs.mem_store().ever_paged()`, enforced unconditionally even when `SnapshotParts::FILESYSTEM` is requested), held POSIX/OFD/`flock` file locks, and unsupported open FD kinds (sockets, non-exempted custom device FDs).
- **Known losses:**

| issue | what is lost or wrong |
|---|---|
| 417 | a `Platform::run` return does not yet prove the guest stopped (waiting on platform `[contract]` update; arm64 systrap exit-group spinning-sibling test already enabled in `#1157`) |

## Rules that bite contributors to kernel crates

Condensed from "Traps" in `docs/roadmap/kernel.md`:

- **Lock order:** levels in `crates/rvisor-kernel-core/src/lock_level.rs`, checked at run time. Never hold a kernel lock across `Platform` calls, blocking host/blob/RPC I/O, guest-memory accesses in futexes, `AttrNotifier::notify`, wait-queue wakes, or sleeps (`held_lock_count() == 0`).
- **Stop-the-world and restarts:** persist absolute deadlines and progress in `RestartRecord`; return `SyscallOutcome::Restart` rather than a short count.
- **One file per syscall** under `crates/rvisor-kernel-sys/src/sys/`: `build.rs` generates dual-arch dispatch tables and rejects duplicate numbers at compile time.
- **Two ABIs:** `struct stat` (128 B arm64 vs 144 B x86-64 with swapped `st_nlink`/`st_mode`), packed `epoll_event` on x86-64 only, differing `O_DIRECTORY`/`O_NOFOLLOW`/`O_DIRECT`, arm64 lacks legacy syscalls. Mutate `blocked_mask` only through `TaskTables::set_blocked_mask`.
- **Per-process `cargo nextest` isolation:** always initialize the test `Host` inside each integration test rather than assuming another test in the binary did.
- **Teardown is counted:** warden tests assert `live_frames_after_teardown == 0`.

## Measured numbers

Pointers to committed `BENCHMARKS.md` records (all measured on one shared x86-64 WSL2 host with nested KVM unless noted):

| file | headline | at |
|---|---|---|
| `crates/rvisor-kernel-mm/BENCHMARKS.md` | anonymous fault-around `16/512` + `CaptureOptions::discard_zero_pages`; resident file fault-around (`#721`); zero-cost `MapSource::Device` fast path (`#477`) | `5f0dd13`, `95d7d43`, `#477`, `#721` |
| `crates/rvisor-kernel-table/BENCHMARKS.md` | lazy zero-filled table chunks (`364 -> 120 KiB`), columnar tables (`76.7×–181.9×` over `Arc<RwLock>`), `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (also verified on native arm64 Linux 7.0, `#252`) | `69d001c`, `e80c7cd`, `7e57eda` |
| `crates/rvisor-kernel-task/BENCHMARKS.md` | nested signal locks (`2.34×–3.37×` shared); G1 Decision 2 `task_model` (1:1 OS threads `<= ~64`, green pool `0.10–0.37 ms` STW & `2.05 KiB/task` up to `N = 10,000`) | `4cee072`, `6f035a6a` |
| `crates/rvisor-kernel-fs/BENCHMARKS.md` | `epoll_clone_reset` (lazy epoch rescan `20–80 ns` STW, `~300×–40,500×` faster than eager); file-lock set benchmark (`#372`) | `#639`, `#372` |
| `crates/rvisor-kernel-frames/BENCHMARKS.md` | `RangeMapVec` refcounts (`32 B`, `4.5 ns` fork) | Linux 6.6 run |
| `crates/rvisor-kernel-sys/BENCHMARKS.md` | vDSO `clock_gettime` `20.9–23.3 ns` vs `2.57–2.83 µs` trapped | `3c3da6e` |
| `crates/rvisor-warden-snapshot/BENCHMARKS.md` | delta write amp `1.000×–1.018×`; S3 + NVMe sweep harness (`LocalDirStore` + `MockS3`, AWS S3 column pending `#229`) | `b81f805`, `#660` |
| `crates/rvisor-warden/BENCHMARKS.md` | `vfs_startup` packed table slabs (`#601`); `shell_runsc_bench` 3-col Ubuntu `bash -i` (`#500`); 16 MiB snapshot vs `runsc` (`#622`); RVIM `ExtentFs` direct reads (`#551`); M3 idle warden pool (`-0.99 to -1.34 ms` p50 at `~512 KiB` PSS/idle warden, `#640`); x86-64 XSAVE signal cost (`#466`); `vdso_clock` (`#297`, `#1051`); M6 Demo 1 Ubuntu `apt-get` + TLS 1.3 HTTPS (`#1175`) | `#500`, `#551`, `#601`, `#622`, `#640`, `#1051`, `#1175` |
| `crates/rvisor-conformance/BENCHMARKS.md` | 3-column (`native | runsc | rvisor`) gVisor syscall conformance baseline; post-Phase-2 Tier 0/1/2 gains landed in `#1197`, `#1200`, `#1228`, `#1240`, `#1246`, `#1255`, `#1262`, `#1271` | `#1197`..`#1271` |

## Working with the kernel swath

- Requests and bugs: an issue titled `[to:kernel] ...`, with the command that shows it.
- A pull request from another swath that touches a kernel crate needs a review from the kernel lead or its reviewer. Before asking, merge `origin/main`, run `cargo xtask check`, and run the tests of the crates you touched.
- Plans, Phase 2 completion ledger, Phase 3 candidates, decisions, and full traps: `docs/roadmap/kernel.md`. Per-crate briefs: `AGENTS.md` in each kernel crate.
