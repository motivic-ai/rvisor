# Kernel swath handbook

For the other leads: how to run a guest under `rvisor-warden`, what the guest sees, the seams you build against, and what snapshots and live upgrades keep today. It describes `main` at `6676166a` (2026-12-03); plans, Phase 2 completion ledger, remaining backlog, decisions, and the full list of traps are in `docs/roadmap/kernel.md`, kept current by the kernel lead. Talk to this swath in an issue titled `[to:kernel] ...`.

The swath owns `rvisor-kernel-table`, `-frames`, `-task`, `-mm`, `-fs`, `-sys`, `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs` and `rvisor-warden-snapshot`. It does not own `rvisor-kernel-arch`, `-platform` (platform swath) or `rvisor-kernel-net` (network swath).

## Running a guest

Build once: `cargo build --release --bin rvisor-warden`. Test guests: `cargo xtask fixtures` builds the musl-static fixtures and a pinned static busybox into `target/fixtures/<arch>-linux-musl/` (`x86_64` or `aarch64`); `cargo xtask fixtures --ubuntu` also unpacks Ubuntu 24.04 base into `target/fixtures/<arch>-linux-gnu/ubuntu-rootfs/`.

### Direct modes (`--run` and `--image`), for people, conformance and benchmarks

```sh
rvisor-warden [--platform <p>] [--guest-cgroup <path>] [(--data-socket <path> | --data-worker-socket <path>) [--data-namespace <ns>]] [--tty [--tty-size <rows>x<cols>]] [--rootfs <dir>] --run <elf-path> [--snapshot-roundtrip <blob-dir>] [--job-id <job_id> [--nic-socket <unix-socket-path>]] [-- <guest-args...>]
rvisor-warden [--platform <p>] [--guest-cgroup <path>] [(--data-socket <path> | --data-worker-socket <path>) [--data-namespace <ns>]] --image <blob-id-hex> (--blob-dir <dir> | --pager-socket <path> --job-id <job_id> [--volume <volume-id>,<guest-path>[,ro]]... [--volume-epoch <n>]) [--env <KEY=VALUE>]... [--cwd <path>] [--export-root <file> [--export-blob-dir <dir>]] [-- <argv...>]
target/release/rvisor-warden --run target/fixtures/x86_64-linux-musl/busybox -- sh -c 'echo hi'
```

| | `--run <elf>` without `--rootfs` | `--run <elf>` with `--rootfs <dir>` | `--image <id>` (standalone mode; rejects `--run`/`--rootfs`/`--tty`/`--nic-socket`) |
|---|---|---|---|
| boot binary | a host path; the file is read and copied into an empty in-memory root at that same path | a path inside the root | `entrypoint` + `cmd` from the `RVIM` image (overridable via `-- <argv...>`) |
| root | empty TmpFs (`RootSource::Empty`) | TmpFs filled from `<dir>` at boot (`RootSource::HostDir`) | `ExtentFs` over the `RVIM` image (`RootSource::Image`, direct unmodified reads, copy-up on write) |
| guest `argv` | `<elf>`, then the guest args | the same | image `entrypoint` + `cmd`, or the trailing `-- <argv...>` |
| guest `envp` | the warden's whole environment | the same | image `env`, overridden by repeatable `--env <KEY=VALUE>` (`#1433`) |

- **Exit status:** the guest's exit code (`& 0xff`), or `128 + signo` when a signal killed it; `2` for a command-line error; `125` when the warden itself failed (the reason on stderr; a guest may also exit 125). Code: `crates/rvisor-warden/src/{lib,cli,direct}.rs`.
- **Signals:** the first `SIGTERM` or `SIGINT` to the warden is forwarded to the guest; a second one of the same kind sends `SIGKILL`.
- **Guest fds 0/1/2:** fd 0 reads the warden's stdin, fd 1 writes the warden's stdout (flushed per write), fd 2 writes the warden's **stderr**. With `--tty` (`#422`), fds 0/1/2 attach to `/dev/pts/0` with controlling terminal, job control, and optional `--tty-size <rows>x<cols>` (default `24x80`, or the host terminal's size when stdin is a terminal).
- **Boot executable:** static (`ET_EXEC` or static PIE) **and** dynamically linked ELF64 binaries (`PT_INTERP`, `#430`, e.g. stock Ubuntu 24.04 `/bin/bash`, `dpkg`, `apt-get`, `perl`), plus `#!` scripts and `execveat` (`#404`).
- **Image options (`--image`):** `--cwd <path>` overrides the image working directory (`#1433`); `--export-root <file>` commits the root overlay as a new `RVIM` image when guest exit status is 0 and writes its 66-hex `BlobId` atomically to `<file>`, with optional `--export-blob-dir <dir>` layered over the base store without promotion (`#1433`); repeatable `--volume <volume-id>,<guest-path>[,ro]` (with `--pager-socket`, `--job-id`, and optional `--volume-epoch <n>`, default `1`) mounts shared volumes (`#1484`).
- **Data relay (`--data-worker-socket`):** in direct modes (`--run`, `--image`), `--data-worker-socket` requires `--job-id` (`#1963`; the relay refuses job zero, and `--image` passes `--job-id` even without a volume).
- **GPUs (any mode):** `--gpu-broker <socket>` with `--nvidia-driver <version>` and repeatable `--nvidia-gpu minor=<n>,id=<gpu id>,uuid=GPU-<uuid>,pci=<addr>[,pci-id=..][,vram=..][,model=..]` (`[--nvidia-dev-dir <dir>] [--nvidia-driver-layer <dir>]`), or repeatable `--dxg-adapter <high:low>`.
- `--snapshot-roundtrip <blob-dir>` (not with `--rootfs`): boots, waits for a line starting `ready` on the guest's stdout, takes a live Full snapshot into `<blob-dir>`, kills the guest, restores it, kills it again and prints one `snapshot_ms=... stw_ms=... restore_ms=... data_bytes=... manifest=...` line.

### Control-socket mode, as `rvisor-worker` runs it

```sh
rvisor-warden [--platform <p>] [--guest-cgroup <path>] [(--data-socket <path> | --data-worker-socket <path>) [--data-namespace <ns>]] (--job-dir <dir> | --control-socket <unix-socket-path> --exit-journal <file-path>) --blob-dir <dir> [--pager-socket <path> [--volume <volume-id>,<guest-path>[,ro]]...] [--nic-socket <unix-socket-path>] [--export-root <file>] [--export-blob-dir <dir>] [--gpu-resume-stall-ms <n>]
```

The warden binds its control socket before anything else (either `--control-socket <unix-socket-path>` or inside the deterministic per-job host run directory `--job-dir <dir>`, which defaults `--control-socket` to `<dir>/warden.sock`, `--exit-journal` to `<dir>/exit.journal`, and `--export-root` to `<dir>/root-export.id`, `#1120`, `#1721`) and never connects out. It reports its monotonic `vN` binary version (`--wire-version` and control handshake, `#1120`), cleanly accepts control-socket reconnects across `rvisor-worker` live upgrades (`Active -> Upgrading -> Active`) without disturbing running guest tasks (`#1120`), and enforces `minimum_warden_build` on restore.

It waits for `StartColdBoot` (carrying `ColdBootSpec::tty` and `ColdBootSpec::options` including `cwd` and `export_root`, `#1104`, `#1721`) or `StartFromManifest`, answers `Ready`, sends `GuestReady` (control message `117`, `#1815`, `#1956`, `#1996`) once the guest writes `1` to `/run/rvisor/ready` (replayed to later control clients after their first frame, never after `Exited`), handles live `Exec` (`#1350`, carrying `admitted_at` for timeout accounting, `#2604`) and `ConsoleResize { rows, cols }` (`#1104`), and sends `Exited` with the `ExitRecord` already written atomically to the exit journal. `ControlHandle::close_admission` refuses new `Exec` and `Snapshot` commands with `INVALID_STATE` while the sandbox drains, and `WardenControlConfig::max_pending_commands` bounds queued `Exec` and `Snapshot` commands (overflow returns `COMMAND_QUEUE_FULL`, `#2604`).

A cold boot reads the `ColdBootSpec` blob from `--blob-dir` (or through `--pager-socket` with working-set prefetch, `#582`, `#902`): its image is either a raw ELF data blob or an `RVIM` image mounted directly as `/` via `ExtentFs` (`#273`, `#551`). Guest fds 1 **and** 2 both go through a bounded console output buffer drained by its own thread (`#1825`) to the warden's stdout, so the warden's stderr carries only its own diagnostics. `--gpu-resume-stall-ms <n>` (default `180000`) bounds GPU resume after `StartFromManifest` without snapshot backing progress and supports cancellation (`#2174`, `#2291`). A failed final Volume publish (`#1684`) or a guest task dying on a warden error (`#1973`) ends the job as `Failed`. The process exits 0 whatever the guest did (the reason is in the record) and 1 on a warden failure. `Terminate { grace_ms }` sends `SIGTERM`, then `SIGKILL` after the grace period; a host `SIGTERM`/`SIGINT` to the warden does the same with 5 s.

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
| `/` | TmpFs, or `ExtentFs` over an `RVIM` image (`RootSource::Image`, `#273`, `#551`, `#582`) | direct unmodified reads on `ExtentFs`; copy-up on write (including `/etc/resolv.conf` on `--nic-socket`, `#986`); overlay export to RVIM at exit (`#583`, `#1433`); `mkdir`/`mknod`/`symlink`/`link` on `/` return `EEXIST` (`#1469`) |
| `/dev` | DevFs, mounted read-only | `null`, `zero`, `full`, `random`, `urandom`, `ptmx`, `tty`; `stdin`/`stdout`/`stderr` link to `/proc/self/fd/{0,1,2}`; custom char devices + GPU device nodes (`#279`, `#335`, `#375`, `#489`, `#593`, `#1154`) |
| `/dev/pts`, `/dev/shm` | DevPtsFs, TmpFs | `/dev/pts` supports PTY job control (`#422`, `#1104`, `#1255`) |
| `/proc` | ProcFs | `cpuinfo` (with arm64 `AT_HWCAP`/`AT_HWCAP2`, `#590`), `meminfo`, `uptime` & `stat` (rebased clock, `#1107`), `version`, `loadavg`, `mounts`, `filesystems`, `sys/fs/nr_open` (`#1240`), `self`, `<pid>/{stat,status,comm,cmdline,exe,maps,fd/*,fdinfo/*,limits,mounts,cgroup,oom_score_adj}` (`#470`, `#1250`, `#1255`, `#1320` per-task `S`/`T` states, `#1793` `maps` paths/dev/ino/offset), `<pid>/task/<tid>/{comm,stat,status}` (`#643`, `#1320`); `/proc/net` and `/proc/sys/net` mountpoints |
| `/sys`, `/sys/fs/cgroup` | SysFs (read-only), CgroupFs (cgroup v2) | `/sys/fs/cgroup` bridges host nested per-job cgroup v2 limits/usage when `--guest-cgroup <dir>` is passed (`#1167`, `#1214`) |
| `/tmp` | TmpFs (or on `/` when exporting) | 64 MiB and 65,536 inodes, like `/dev/shm`; kept on the root filesystem when the root is exported at exit (`#1514`) |
| `/run/rvisor` | `rvisor-warden-guestfs`, `nosuid,nodev,noexec` | `events`, `maintenance`, `hold`, `signal`, `ready` (sticky `0` -> `1`, `#1418`), `meta/{job_id,template,region,tier}`, `snapshot`, `fork`, `lifetime` (wired to live snapshot/passes in `#652`, carried across snapshot/restore in `#1144`, `#1418`), plus `/run/rvisor/data` when data socket is configured (`#596`, `#988`) |
| `<guest-path>` | `VolumeFs` (`--volume` over `--pager-socket`) | shared Volumes mounted over the sandbox's pager session (`#1484`, `#1743`, `#1784`, `#1845`, `#1984`, `#2245`); `<guest-path>` must be absolute, normalized, not `/`, and not under `/proc`, `/sys`, `/dev`, `/run/rvisor` |

### Syscalls (`crates/rvisor-kernel-sys/src/sys/`, one file per syscall)

**201 syscalls on x86-64, 170 on arm64** (counted on `main` at `6676166a`). The 31 x86-64-only ones are legacy calls arm64 lacks (`open`, `stat`, `fork`, `pipe`, `poll`, `select`, `epoll_create`, `signalfd`, `arch_prctl`, etc.). A syscall with no file returns `ENOSYS` to the guest. To list them:

```sh
grep -L 'SYSCALL_NR_ARM64: Option<usize> = None' crates/rvisor-kernel-sys/src/sys/[a-z]*.rs   # arm64
grep -l 'SYSCALL_NR_X86_64: Option<usize> = Some' crates/rvisor-kernel-sys/src/sys/[a-z]*.rs  # x86-64
```

Both lists include `placeholder.rs` (test entry). Covered groups:
- **Process model & scheduling:** `clone`, `clone3`, `fork`, `vfork`, `execve`, `execveat` + `#!` scripts (`#404`) + dynamic ELF (`#430`), `wait4`/`waitid` + `SIG_IGN`/`SA_NOCLDWAIT` (`#573`, `#1246`, `#2436`), `exit_group`, `ptrace` (`#1246`), `getpriority`/`setpriority` (`#1246`), `sched_getparam`/`sched_getscheduler` (`#1197`), `unshare` (`#1090`), sessions/pgrps/controlling-TTY (`#422`, `#1104`, `#1255`, `#2471`, `#2612`), `prctl` (`PR_SET/GET_NO_NEW_PRIVS`, `#1246`).
- **Signals & futexes:** `rt_sig*`, `sigaltstack`, x86-64 full XSAVE across signal handlers (`#466`), `SIGBUS` vs `SIGSEGV` (`#579`), `SIGXFSZ` siginfo (`#1334`), `kill`/`tkill`/`tgkill`, `signalfd4`/`signalfd` (`#1228`, `#2364`), group-signal retargeting & wake-up hardening (`#2210`, `#2244`, `#2314`, `#2442`, `#2471`), `futex` (private, inter-process shared, `FUTEX_WAKE_OP`, `FUTEX_LOCK_PI`/`UNLOCK_PI`/`TRYLOCK_PI`, lock-order-safe robust lists & cross-TID `get_robust_list`, `#1197`, `#1271`).
- **Credentials, time & limits:** `capget`/`capset` (`#470`), DAC permission checks & suid/sgid clearing (`#1240`), `RLIMIT_AS`/`RLIMIT_DATA`/`RLIMIT_FSIZE`/`RLIMIT_NOFILE` + `/proc/sys/fs/nr_open` (`#573`, `#1200`, `#1240`, `#1334`, Tier 0 9/9), guest vDSO + vvar `clock_gettime` + rebased `sysinfo`/`times`/`/proc/uptime`/`/proc/stat` (`#297`, `#1107`, `#1151`), CPU-time clocks, `rusage`, `setitimer` (`#470`).
- **Memory:** `mmap`/`munmap`/`mprotect`/`brk`/`madvise`/`msync` (`#1090`, `#1334`, `#2002`), `noexec` (`#573`), `PROT_WRITE` readability (`#1200`), `copy_out` unshared WP exec pages (`#498`), anonymous `MAP_SHARED` snapshot preservation (`#1122`, `#1726`, `#1960`), GPU `MapSource::Device` (`#477`) & `pin_backing` (`#627`).
- **VFS, pipes, readiness & sockets:** `*at` family, `statx`, `getdents64`, `rename` semantics & deleted-parent `..` (`#1240`), `link(2)` refused on filesystems without hard links (`#1568`), pipes (`O_DIRECT` packet mode, `POLLERR|POLLOUT|POLLWRNORM`, `#1255`, `#1262`), FIFOs (`mknodat`, `#376`), `splice`/`tee`/`vmsplice` (`#1090`, `#1262`), `poll`/`ppoll`/`select`/`pselect6`/`epoll*` (`epoll_create`, `epoll_pwait2`, `EPOLLEXCLUSIVE`)/`eventfd` (`#1197`, `#1228`, `#1255`, `#2364`), `ioctl`, `fcntl` (POSIX record locks, OFD locks, `flock`, `#372`), sockets (`sendmmsg`/`recvmmsg`, `SO_RCVTIMEO`/`SO_SNDTIMEO`, `MSG_ERRQUEUE`, `TIOCOUTQ`, `#1090`, `#1103`). `rseq` and `membarrier` are deliberately `ENOSYS`.

## Seams other swaths build against

| to add | build against | where | rules |
|---|---|---|---|
| a root filesystem | `RootSource::{Empty, HostDir, Image}`; for `Image`, an `ExtentImageSource`; optional `FsBacking` mutation hooks & `FileOps::fsync` | `crates/rvisor-warden/src/fs_mount.rs`, `crates/rvisor-kernel-fs/src/{extentfs,ops,vfs}.rs` | `ExtentFs` serves direct unmodified reads (`#551`), copies up on write, exports overlays (`#583`, `#1433`), and checkpoints into live snapshots (`#1351`). Optional fallible lock-free `FsBacking` mutation hooks + `FileOps::fsync` (`#1089`) support RPC-backed `VolumeFs` outside dentry locks (`#1484`, `#1743`). |
| a file kind or device | `FileOps`, `FileKind(FileKind::CUSTOM_BASE + n)`, `Vfs::register_file_ops`, `CreateInodeSpec::char_dev`, `MapSource::Device`, `DeviceIo`, `pin_backing` | `crates/rvisor-kernel-fs/src/{ops,vfs}.rs`, `crates/rvisor-kernel-mm/src/` | kinds `32..=63`; duplicate registration refused (`#593`), unregistered kinds return `ENXIO` (except `O_PATH`), `O_PATH` skips `flush`/`release`, blocking device ioctls use offline quiescence (`#593`/`#452`); GPU device mmap/IO/pinning (`#477`, `#489`, `#594`, `#627`, `#1154`). |
| a file that blocks | `poll_readiness`, `wait_queues`, and `read`/`write` returning `EAGAIN` | `crates/rvisor-kernel-fs/src/ops.rs` | never block inside an op while holding kernel locks; `retry_fd_blocking` parks interruptibly and restarts cleanly across signals and STW. |
| networking | `NetSubsystem`, `StandbyWardenShmNic`, `Tls13RecordLayer` handover | `crates/rvisor-kernel-net/src/vfs_seam.rs`, `crates/rvisor-warden/src/net_handover.rs` | handed via `KernelConfig::net` and `RunLoopServices::net`; `--nic-socket` attaches switch NIC and copies up `/etc/resolv.conf` (`#265`, `#486`, `#986`); M8 `RVHO` network handover (`#922`). |
| a platform backend | `&dyn Platform`; host services through `Host`; `host_cpu_features()`; `Platform::reset_vcpu` | `crates/rvisor-kernel-core/src/{platform,host}.rs`, `crates/rvisor-warden/src/cpu_snapshot.rs` | Rule H1 (`rvisor_kernel_core::host()`); Rule H2 (`ARM64_LAYOUT`, `X86_64_LAYOUT` + vDSO window `#1151`); `guest_view()` + `is_superset_of` checked on snapshot/restore (`#682`, `#1083`); pooled task threads reuse vCPUs only via `Platform::reset_vcpu` (`#1738`, `#1886`). |
| pager & mapping budget | `PagerClientBlobStore`, `PagerPinTracker`, `MappingBudget` | `crates/rvisor-warden/src/{pager_session,snapshot}.rs` | pin-set re-declaration across pager restarts and per-sandbox host mapping budget (`#673`). |
| live warden handover & migration (M8/M11) | `HandoverCoordinator`, `HandoverTransport`, `ExternalFd`, `SchemaRegistry`, `live_stub_handover`, `gpu_handover`, `gpu_migration`, M8 U4/U8 & M11 L1/L3 | `crates/rvisor-warden-snapshot/src/`, `crates/rvisor-warden/src/{handover_transport,live_stub_handover,net_handover,gpu_handover,gpu_migration}.rs` | single-commit blue-green `RVHO` over `SCM_RIGHTS` (`#671`, `#785`) carrying network (`#922`), GPU (`#1163`, `#1190`), and live `SeccompTrapPlatform` stub FDs (`#1232`); U4 add-then-switch & U8 offline upgrade (`#1142`); M11 transient peer-range & pre-copy (`#1162`) and GPU migration bridge (`#1337`). |
| a guest control file | `GuestFs`, `GuestFs::add_custom_node`, `GuestTxBackend`, `GuestFs::is_ready`/`set_ready_sink` | `crates/rvisor-warden-guestfs/src/` | `AttrOps` over `AttrFileStore`; `AttrNotifier::notify` asserts `held_lock_count() == 0`; `/run/rvisor/data` uses `add_custom_node` (`#596`, `#988`); `/run/rvisor/ready` drives `GuestReady` (`#1418`, `#1815`). |
| worker to warden control | `WardenControlServer`, `ControlCommand`, `ControlHandle::close_admission`, `WardenControlConfig::max_pending_commands`, `ExitJournal`, `LeaseFence`, nested cgroup v2 module | `crates/rvisor-warden-control/src/`, `crates/rvisor-warden/src/{control,cgroup}.rs` | `rvisor_protocol::WardenControlMessage` (including `Exec` `#1350`, `GuestReady` `117` `#1815`, bounded `Exec`/`Snapshot` queue `#2604`); exits journaled atomically; reconnect survival & `vN` version gating (`#1120`); nested per-job cgroup bridge (`#1167`, `#1214`). |

## Snapshot, restore, and live upgrade today

- **Live warden snapshot (`crates/rvisor-warden/src/{snapshot,runtime,fs_mount,gpu_snapshot}.rs`):** `snapshot_live` and `snapshot_and_end` (`#467`, `#612`, `#682`, `#1083`, `#1122`, `#1144`, `#1169`, `#1222`, `#1250`, `#1351`, `#1352`, `#1510`, `#1515`, `#1743`, `#1960`, `#2042`, `#2613`, `#2665`) stop the world, validate `guest_cpu` compatibility (x86-64 `host_cpu_features()` + arm64 PAC guard), serialize host signal delivery (`delivery_lock`, shared with `RunningSandbox::send_signal`, `#2613`) and the `--tty` console pump (`io_lock`, `#1510`) across task and VFS capture, and capture:
  - **Multi-process & multi-thread task state (`RVPT0002`, `#697`, `#1250`, `#2613`):** all live processes/threads, registers, FP/XSAVE state, `RestartRecord`, signal queues/masks/handlers, process groups, sessions, job-control state, and uncollected `WAIT_EVENT_CONTINUED` wait events (`RVPT0001` is refused).
  - **Memory (`#467`, `#1122`, `#1352`, `#1726`, `#1876`, `#1960`, `#2042`, `#2060`, `#2064`):** frozen mapped memory and private file pages streamed into bounded packs (`#1352`, 8 MiB default cap); anonymous `MAP_SHARED` sharing preserved across address spaces without copying unchanged pages inside STW (`#1960`, `#2060`: `Stop`/`Move` pins extents, live delta copies only unproven pages, restore records extents clean); lazy restore reads the blob fetch unit a fault falls in (`RestoreOptions::blob_aligned_fetch`, default on, `#2042`, `#2064`).
  - **VFS, PTY, image overlays, Volumes & `/proc` metadata (`RVFS0001` v2 + `console_fds_v2` + `proc_meta_v2`, `#680`, `#1250`, `#1351`, `#1510`, `#1515`, `#1743`, `#1793`, `#1828`, `#2045`):** multi-mount unpromoted TmpFs trees, `ExtentFs` `image_rvim` copy-up overlays with mapped files and linked descriptors (`#1351`, manifest v3 `#1515`), `--tty` PTY state (`#1510`), `FsContext`, shared `FdTable`s (restore closes unreferenced tables `#2557`, capture reads post-`execve` copied tables `#2263`), console FDs, pipes, FIFOs, `eventfd`, `epoll`, listening abstract Unix sockets (`#1828`, `#2045`), `/proc/<pid>/{comm,cmdline,exe,limits,maps}` names/offsets (`#1250`, `#1793`), and `Stop`/`Move` snapshots with mounted Volumes when the guest holds nothing on them (manifest v4 `#1743`).
  - **`/run/rvisor` guestfs state (`#1144`, `#1418`):** open `/run/rvisor/*` FDs, `/run/rvisor/ready`, signal registrations, holds, and pending `snapshot`/`fork` transactions (layout v2; v1 refused).
  - **GPU snapshot & restore (`#1169`, `#1222`, `#1955`, `#2174`, `#2291`):** guest checkpoint helper bridge (`#1955`), manifest bridge, `FsSnapshotGuard` rules, stall-bounded cancellable resume (`--gpu-resume-stall-ms`, `#2174`), and non-blocking failure/kill if the GPU broker stops answering (`#2291`).
- **Fail-closed refusals enforced at capture (`FsSnapshotGuard` & `VfsSnapshot::capture`):**
  - Live (non-`Stop`/`Move`) snapshots while a shared Volume is mounted (`#1484`), or `Stop`/`Move` snapshots where any live task holds an advisory lock, memory mapping, open FD, `cwd`, `root`, or local symlink on a Volume mount (`#1743`).
  - Memory-only snapshots (without `SnapshotParts::FILESYSTEM`) unless every live `FdTable` equals init's and `FsContext`/`TmpFs`/`--tty` match the boot baseline (`#2358`).
  - `TmpFs` files `mmap`-promoted to `FileContent` (`vfs.mem_store().ever_paged()`, enforced unconditionally).
  - Held POSIX/OFD/`flock` advisory file locks.
  - In-flight `SCM_RIGHTS` open file descriptions of every kind queued on a Unix socket (`#2665`).
  - Unsupported open FD kinds (non-listening sockets, non-exempted custom device FDs, open GPU `/dev` FDs).
- **Known losses:**

| issue | what is lost or wrong |
|---|---|
| 417 | a `Platform::run` return does not yet prove the guest stopped (waiting on platform `[contract]` update; arm64 systrap exit-group spinning-sibling test already enabled in `#1157`) |

## Rules that bite contributors to kernel crates

Condensed from "Traps" in `docs/roadmap/kernel.md`:

- **Lock order:** levels in `crates/rvisor-kernel-core/src/lock_level.rs`, checked at run time. Never hold a kernel lock across `Platform` calls, blocking host/blob/RPC I/O, guest-memory accesses in futexes, `AttrNotifier::notify`, wait-queue wakes, or sleeps (`held_lock_count() == 0`).
- **Stop-the-world and restarts:** persist absolute deadlines and progress in `RestartRecord`; return `SyscallOutcome::Restart` rather than a short count. Do not call the Unix socket cycle collector under STW (`#2537`).
- **One file per syscall** under `crates/rvisor-kernel-sys/src/sys/`: `build.rs` generates dual-arch dispatch tables and rejects duplicate numbers at compile time.
- **Two ABIs:** `struct stat` (128 B arm64 vs 144 B x86-64 with swapped `st_nlink`/`st_mode`), packed `epoll_event` on x86-64 only, differing `O_DIRECTORY`/`O_NOFOLLOW`/`O_DIRECT`, arm64 lacks legacy syscalls. Mutate `blocked_mask` only through `TaskTables::set_blocked_mask`.
- **Per-process `cargo nextest` isolation:** always initialize the test `Host` inside each integration test rather than assuming another test in the binary did.
- **Teardown is counted:** warden tests assert `live_frames_after_teardown == 0`.

## Measured numbers

Pointers to committed `BENCHMARKS.md` records (all measured on shared x86-64 Linux hosts with nested KVM unless noted):

| file | headline | at |
|---|---|---|
| `crates/rvisor-kernel-mm/BENCHMARKS.md` | anonymous fault-around `16/512` + `CaptureOptions::discard_zero_pages`; resident file fault-around (`#721`); zero-cost `MapSource::Device` fast path (`#477`) | `5f0dd13`, `95d7d43`, `#477`, `#721` |
| `crates/rvisor-kernel-table/BENCHMARKS.md` | lazy zero-filled table chunks (`364 -> 120 KiB`), columnar tables (`76.7×–181.9×` over `Arc<RwLock>`), `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (also verified on native arm64 Linux 7.0, `#252`) | `69d001c`, `e80c7cd`, `7e57eda` |
| `crates/rvisor-kernel-task/BENCHMARKS.md` | nested signal locks (`2.34×–3.37×` shared); G1 Decision 2 `task_model` (1:1 OS threads `<= ~64`, green pool `0.10–0.37 ms` STW & `2.05 KiB/task` up to `N = 10,000`); `set_blocked_mask` retarget check (`+3.06–3.09 ns` alternating, `#2244`) | `4cee072`, `6f035a6a`, `6d91ef16` |
| `crates/rvisor-kernel-fs/BENCHMARKS.md` | `epoll_clone_reset` (lazy epoch rescan `20–80 ns` STW, `~300×–40,500×` faster than eager); file-lock set benchmark (`#372`) | `#639`, `#372` |
| `crates/rvisor-kernel-frames/BENCHMARKS.md` | `RangeMapVec` refcounts (`32 B`, `4.5 ns` fork) | Linux 6.6 run |
| `crates/rvisor-kernel-sys/BENCHMARKS.md` | vDSO `clock_gettime` `20.9–23.3 ns` vs `2.57–2.83 µs` trapped | `3c3da6e` |
| `crates/rvisor-warden-snapshot/BENCHMARKS.md` | delta write amp `1.000×–1.018×`; S3 + NVMe sweep harness (`LocalDirStore` + `MockS3`, AWS S3 column pending `#229`); bounded checkpoint packing (`-44%` cgroup peak / `-58%` warden HWM at 96 MiB, interim `#1352`); shared-anon STW (`0` bytes read on unchanged delta, 256 MiB stop `113.8 -> 3.6 ms`, `#1960`); blob-unit lazy fetch (`1.00×` descending `ReadAmp` vs `15.94×–1024.50×`, `#2042`) | `b81f805`, `#660`, `#1352`, `652dfb82`, `acd504b6` |
| `crates/rvisor-warden/BENCHMARKS.md` | `vfs_startup` packed table slabs (`#601`); `shell_runsc_bench` 3-col Ubuntu `bash -i` (`#500`); 16 MiB snapshot vs `runsc` (`#622`); RVIM `ExtentFs` direct reads (`#551`); M3 idle warden pool (`-0.99 to -1.34 ms` p50 at `~512 KiB` PSS/idle warden, `#640`); x86-64 XSAVE signal cost (`#466`); `vdso_clock` (`#297`, `#1051`); M6 Demo 1 Ubuntu `apt-get` + TLS 1.3 HTTPS (`#1175`); `process_churn` baseline (`#1496`), task thread pool (`#1692`), and vCPU reuse (`-775.8 µs/iter` on KVM, `#1886`) | `#500`, `#551`, `#601`, `#622`, `#640`, `#1051`, `#1175`, `#1496`, `#1692`, `82bfef7b` |
| `crates/rvisor-conformance/BENCHMARKS.md` | 3-column (`native \| runsc \| rvisor`) gVisor syscall conformance baseline across Tier 0–3 (`#1338` at `3e67bf19`; post-`#1334` Tier 0 at 9/9) | `3e67bf19` |

## Working with the kernel swath

- Requests and bugs: an issue titled `[to:kernel] ...`, with the command that shows it.
- A pull request from another swath that touches a kernel crate needs a review from the kernel lead or its reviewer. Before asking, merge `origin/main`, run `cargo xtask check`, and run the tests of the crates you touched.
- Plans, Phase 2 completion ledger, remaining backlog, decisions, and full traps: `docs/roadmap/kernel.md`. Per-crate briefs: `AGENTS.md` in each kernel crate.
