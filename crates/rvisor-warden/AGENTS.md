# `rvisor-warden`

Per-sandbox userspace Linux kernel binary and runtime library. Keep the crate `#![forbid(unsafe_code)]`.

## Overview

- **Control-socket mode (`--control-socket <path>`):** binds one listening Unix domain socket before booting the guest (the warden **never** connects out; the worker connects to it) and speaks framed `rvisor_protocol::WardenControlMessage` messages (`StartColdBoot`, `StartFromManifest`, `Ready`, `GuestReady`, `Exec`, `Snapshot`, `Terminate`, `QueryStatus`, `Status`, `RenewLease`, `ConsoleResize`, `Exited`, `Error`).
- **Direct modes (`--run`, `--rootfs`, `--image`):** launches a static ELF, rootfs directory, or `RVIM` image directly for local runs and black-box testing.
- **Persistence & lifecycle:** loads images/manifests from `--blob-dir <dir>` or `--pager-socket <path>`, atomically persists the terminal `ExitRecord` to `--exit-journal <path>`, supports live snapshots, manifest restore/clone, blue-green handover, GPU passthrough/snapshot, shared volumes, and clean teardown of all stub processes and memory regions.

## Module Layout (`src/`)

- `lib.rs`, `main.rs`, `error.rs` — crate entry point, `RLIMIT_NOFILE` setup, and `WardenError`.
- `cli.rs` — CLI argument parsing (`--control-socket`, `--run`, `--rootfs`, `--image`, `--job-dir`, `--volume`, `--export-root`, GPU/network flags).
- `control.rs`, `direct.rs` — control-socket lifecycle loop and direct-mode launchers.
- `runtime.rs`, `tasks.rs`, `exec.rs`, `tty.rs`, `vdso.rs`, `cgroup.rs`, `services.rs` — sandbox runtime, task loop, guest exec, console/PTY, vDSO, cgroup bridge, and NIC/service wiring.
- `fs_mount.rs`, `image.rs`, `rootfs.rs`, `guestfs_bridge.rs`, `volume.rs`, `pager_session.rs` — rootfs/image mounting, GuestFS bridge, shared volumes, and pager blob store sessions.
- `snapshot.rs`, `cpu_snapshot.rs`, `pass_driver.rs` — live snapshot capture, manifest restore/clone, CPU state capture, and periodic pass scheduling.
- `gpu_snapshot/` — GPU snapshot/restore bridge (`mod.rs`, `codec.rs`, `sink.rs`, `bridge.rs`, `helper.rs`, `tests.rs`), `gpu_handover.rs`, `gpu_migration.rs`.
- `handover_transport.rs`, `live_stub_handover.rs`, `net_handover.rs` — blue-green handover transport, stub handover, and network handover.

## CLI Contract

```sh
rvisor-warden --control-socket <unix-socket-path> --blob-dir <dir> --exit-journal <file-path> [--export-root <file> [--export-blob-dir <dir>]]
```

### Root Export at Exit (`--export-root <file>`)

Rejected with `--run` / `--rootfs`. Who asks for the export differs by mode:

- **Direct `--image` mode:** the flag asks. `--export-root <file>` exports on exit status `0`.
- **Control-socket mode:** the cold-boot spec asks (`ColdBootOptions::export_root`); the flag only names the file. With `--job-dir` the file defaults to `<job-dir>/root-export.id`. A spec that asks for an export on a warden with neither is refused at start, and a spec that does not ask leaves no file. A spec that asks for an export on a warden started with `--volume` is refused at start as well, like `--export-root` with `--volume` in direct mode. A warden from the pre-started pool therefore needs no per-job flag. A restore from a manifest never exports.

In both:

- Any stale `<file>` is removed at warden startup before the guest runs.
- When exporting, the warden mounts nothing at `/tmp` and does not create it: what the guest writes there lands in the root and is exported, and the image's own `/tmp` content is visible, as in a Docker build. When not exporting (without `--export-root` in direct `--image` mode, or when `ColdBootOptions::export_root` is `false` in control-socket mode), `/tmp` is a fresh `tmpfs`.
- On a normal guest exit with status `0` from an `RVIM` image root, the warden exports the root overlay (data blobs written before the index blob; an untouched root exports the base image id) and atomically writes `<66-hex-BlobId>\n` to `<file>` (usable directly as `--image $(cat <file>)`). For an explicit `--export-root <file>` (in either direct or control-socket mode), the parent directory of `<file>` must already exist; for the `--job-dir` default (`<job-dir>/root-export.id`), the warden may create `<job-dir>`.
- `--export-blob-dir <dir>` (valid only with `--export-root` or `--job-dir`): reads try `<dir>` before the base store (`--blob-dir` or `--pager-socket`) with no read-through promotion, and the export writes only to `<dir>` (the exported index may reference base data blobs stored only in the base store). When absent, export writes to the store the image was loaded from.
- **Cold-boot spec options (`ColdBootOptions`):** the warden applies `cwd` (as `--cwd`, including relative `argv[0]` resolution), `user` (Dockerfile `USER` syntax `<uid|user>[:<gid|group>]`, falling back to `ImageConfig::user` when unset), `export_root`, and `volume_mounts` (requiring `--pager-socket`, mutually exclusive with `--volume`, `export_root`, and explicit `--export-root`), accepts `net_policy` only when started with `--net-policy-enforced` (control-socket mode, requiring `--nic-socket`), and refuses unenforced `net_policy`, naming it.
- Direct `--image` mode also accepts repeatable `--env KEY=VALUE` (merged over the image `env`, flag value wins on duplicate keys) and `--cwd <path>` (absolute path replacing the image's `working_dir` for both `chdir` and relative `argv[0]` resolution; launch fails before the guest runs if missing).
- In control-socket mode, `<file>` is written before `--exit-journal` is atomically renamed into place and before `WardenControlMessage::Exited` is emitted, so any reader observing either sees the file already present.
- An absent `<file>` means no image was produced (non-zero exit, signal, kill, or export failure). In direct `--image` mode, an export failure after exit `0` logs to stderr and exits `125`.

### Direct-Mode Exit Status (`--run`, `--rootfs`, `--image`)

| Condition | Exit status |
|---|---|
| Guest normal exit (`n`) | `n & 0xFF` |
| Guest killed by signal (`signo`) | `128 + signo` |
| CLI usage error | `2` |
| Warden failure (launch, I/O, or export error after exit `0`) | `125` |

## Shared Volumes (`--volume`)

- Direct `--image` mode and control-socket mode accept repeatable `--volume <volume-id>,<guest-path>[,ro]` when `--pager-socket <path>` is configured (plus `--job-id` and optional `--volume-epoch <n>`, default `1`, in direct `--image` mode; control mode uses the start message's job id and placement epoch).
- Guest mount paths must be absolute, normalized, not `/`, and not under `/proc`, `/sys`, `/dev`, or `/run/rvisor`; duplicate or overlapping guest paths and mountpoints traversing image symlinks are rejected before the guest runs.
- Volume RPCs and extent blobs share the sandbox's `WardenPagerBlobStore` session through a per-sandbox `VolumeFsRegistry`. A per-sandbox recall thread polls `poll_and_handle_recalls(true)` and joins before teardown runs `sync_mount` and unmounts every volume; a failed final publish is reported on stderr and makes direct-mode exit non-zero.
- Live snapshots fail closed in `FsSnapshotGuard` (across all `SnapshotParts` combinations) while any shared volume is mounted.
- `--export-root` and `--volume` cannot be combined: an exported root is not tested with a volume mounted over it.

## Guest Readiness (`WardenControlMessage::GuestReady`)

- `Ready` remains the launch acknowledgement sent as soon as the guest is launched (cold boot or manifest).
- In control-socket mode, the warden unconditionally installs a `GuestReadySink` on `/run/rvisor/ready` after `Ready` has been sent. When the guest first writes `1` (or immediately after `Ready` if the node was already written before sink installation or restored as ready from a snapshot manifest, for both resume and clone), the warden broadcasts `WardenControlMessage::GuestReady` (no payload, `correlation_id = 0`) once to every connected client that has sent a frame.
- A client whose first frame comes later while the sandbox is `Running` receives `GuestReady` once, after the answer the server writes to that frame (`HelloAck`, `Status`, `RenewLeaseAck`, an error). A result delivered later (`ExecResult`, `SnapshotCommitted`, `Exited`) may follow `GuestReady` on any connection; a client tells them apart by correlation id.
- Ordering: `GuestReady` never precedes `Ready`, is suppressed once termination/ending is requested, and is never sent after `Exited` (a client connecting after exit gets `Exited` only).

## Test Commands

```sh
cargo xtask check
cargo xtask linux-test rvisor-warden
cargo xtask linux-test rvisor-warden <filter>
```

Examples of targeted suites:

```sh
cargo xtask linux-test rvisor-warden acceptance_r8
cargo xtask linux-test rvisor-warden warden_cli_and_control
cargo xtask linux-test rvisor-warden live_snapshot_restore
cargo xtask linux-test rvisor-warden gpu_snapshot
```

## Known Hazards

- **Warden never connects out:** Binding the listening Unix socket before jailing/running lets the worker restart and re-attach cleanly.
- **Test BOTH signal fixtures:** The standard musl `spinloop` sets `SA_RESTORER` and masks a broken trampoline page; `spinloop-raw-sigaction` verifies the Rule H2 trampoline page end to end.
- **Atomic exit journal:** Write the `ExitRecord` via temp-file + rename so a restarting worker never reads a truncated journal file or loses an exit that happened while the worker was down.
- **No leaked stub processes or resources:** Ensure every exit path (normal exit, signal exit, control error, or `Terminate`) reaps stub processes and releases host memory regions cleanly.
- **One `Host` per test binary:** The first `init_host` wins for the whole process, so every unit test installs the host with `runtime::ensure_host_initialized()`. A fixture that installs another `Host` makes a native sandbox launch in the same binary fail with `Mm(Platform(InvalidArgument))`, depending on which test ran first.
