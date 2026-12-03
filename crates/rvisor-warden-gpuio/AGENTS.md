# `rvisor-warden-gpuio`

Per-sandbox GPU device broker binary and library holding host device descriptors, a fixed-address
shared parameter arena, latched edge-triggered readiness, and a bounded blocking-ioctl worker pool
across zero-downtime warden upgrades.

`unsafe` is permitted in this crate (repo rule 4) to isolate Linux syscalls, `mmap`, shared-memory
atomics, and `SCM_RIGHTS` control-message handling behind a safe Rust API.

## Platform Support (Linux vs. non-Linux hosts)

The device broker runtime is **Linux-only** because it depends on Linux kernel primitives that do
not exist on macOS (`memfd_create` with `MFD_ALLOW_SEALING` / `F_ADD_SEALS`, `MAP_FIXED_NOREPLACE`,
cross-process `SYS_futex`, `eventfd`, `epoll`, `MSG_CMSG_CLOEXEC`, `O_TMPFILE`, and Linux `ioctl`
request widths).

To keep `cargo xtask check` (`cargo check --workspace --all-targets` and `cargo clippy --workspace
--all-targets -- -D warnings`) green on macOS development hosts:

- **Portable across Unix hosts (including macOS arm64):**
  - `protocol` — single-version little-endian wire framing (`PROTOCOL_VERSION`), request/response
    codec, and protocol constants/types.
  - `error` — `BrokerError`, `BrokerErrorCode`, and `Result`.
  - `cli` — `BrokerConfig`, `CliOptions`, `USAGE`, `parse_cli_args`, `run_broker`, and
    `run_broker_cli` (used by both the standalone `rvisor-warden-gpuio` binary and
    `rvisor-worker --personality gpuio`). On non-Linux hosts, `parse_cli_args` and `--help` /
    usage validation run normally, while `run_broker` returns `BrokerError::Os` with `ENOSYS` and
    `run_broker_cli` exits with status `1` after printing an unsupported-OS diagnostic.
- **Linux-only (`#[cfg(target_os = "linux")]`):**
  - `arena` — size-sealed `memfd` fixed-address shared parameter arena (`SharedArena`, `ArenaLease`).
  - `ring` — per-epoch lock-free Vyukov submission ring + 64-bit completion bitmap + cross-process
    `SYS_futex` wakeup (`IoctlRing`, `IoctlJobRequest`).
  - `poll` — generation-tokened edge-triggered `epoll` poll monitor (`PollMonitor`); writes a
    byte to the `Active` warden's `PollNotifier` pipe per latch.
  - `server` — multi-threaded broker server, bounded ioctl worker pool, `IoctlExecutor`,
    `RealIoctlExecutor`, and two-phase `Standby`/`CommitActive` upgrade state (`BrokerServer`,
    `BrokerShutdownHandle`).
  - `client` — warden-side broker client (`BrokerClient`).
  - `devcgroup` — host device-cgroup confinement (`DeviceCgroup`, `DeviceRule`): see below.
  - `sys` and `uds` — internal Linux syscall and `SCM_RIGHTS` UDS helpers.
  - `tests/broker_acceptance.rs` — multi-process acceptance suite (`#![cfg(target_os = "linux")]`).
  - `tests/device_cgroup.rs` — confinement tests; they need root and print `skipping: ...` and
    pass without it (CI is not root).
  - `examples/ipc_bench` — cross-process IPC transport benchmark (`examples/ipc_bench/linux.rs`;
    non-Linux stub exits `1`).
  - `examples/dxg_bench` — live `/dev/dxg` direct vs. broker benchmark (`examples/dxg_bench/linux.rs`;
    non-Linux stub exits `1`).
  - `examples/wake_bench` — cross-process pipe vs. `eventfd` vs. futex wakeup latency
    (`examples/wake_bench/linux.rs`; non-Linux stub exits `1`).
  - `examples/patch_bench` — real `BrokerServer` child + `BrokerClient` ioctl latency with and without
    struct-embedded descriptor patches (`examples/patch_bench/linux.rs`; non-Linux stub exits `1`).
  - `examples/native_gpu_probe` — native NVIDIA confirmation probe (broker hop on a real RM control,
    cross-process device-fd `mmap`, UVM process binding; `--self-test` runs without a GPU). It
    reads NVIDIA struct layouts from `rvisor-warden-gpu::abi` through a Linux-only
    dev-dependency; that dev-dependency cycle (`rvisor-warden-gpu` depends on this crate) is
    intended and only affects examples and tests. Driven by
    `crates/rvisor-warden-gpu/tools/native_gpu_probe.sh`; see that crate's `BENCHMARKS.md`.

## Device cgroup confinement

`DeviceCgroup::create(parent, name, rules)` makes a fresh cgroup v2 directory and attaches a
hand-assembled `BPF_PROG_TYPE_CGROUP_DEVICE` allowlist with `BPF_F_ALLOW_MULTI`, so ancestor
programs attached with `ALLOW_MULTI` (systemd, runc, crun) still apply and every program must
allow. An ancestor attached with `BPF_F_ALLOW_OVERRIDE` would be replaced by ours rather than
combined, so `create` queries every ancestor and refuses in that case. Default deny; block devices
are always denied; a request passes a rule only if every access bit it asks for (`ACCESS_READ`,
`ACCESS_WRITE`, `ACCESS_MKNOD`) is granted. `confine(&mut Command)` joins the child to the cgroup
in a `pre_exec` hook (one `write(2)` of `0` to `cgroup.procs`), so nothing runs unconfined after
`fork`. Dropping the handle removes the directory; reap or `kill()` its processes first.

- cgroup v2 only. A v1 `devices` fallback is not implemented: current distributions, systemd and
  Kubernetes default to v2, and on v1 `create` returns `Unsupported` so the caller can refuse to
  hand out GPUs instead of running a broker unconfined.
- The kernel checks device access at `open(2)` and `mknod(2)` only; descriptors inherited across
  `exec` are not re-checked.
- Confinement holds only if the broker runs as a non-root uid without `CAP_SYS_ADMIN`, `CAP_BPF`
  or `CAP_NET_ADMIN` (set `Command::uid` / `gid`); a root broker can migrate out of the cgroup or
  detach the program. Callers must refuse GPU placement when they cannot spawn it that way.
- Rule lists that would exceed `BPF_MAXINSNS` (4096 instructions, about 800 rules) are rejected
  with `InvalidInput` before anything is created.
- Run the tests as root without building as root (x86-64 host shown); `RVISOR_DEVCG_REQUIRE=1`
  turns a privilege skip into a failure:
  `cargo test -p rvisor-warden-gpuio --lib --test device_cgroup --config 'target.x86_64-unknown-linux-gnu.runner="sudo -n env RVISOR_DEVCG_REQUIRE=1"'`.

## When a warden's connection ends

The broker's descriptor table, its transient mappings and the poll arms and latched readiness of
its descriptors belong to the broker, not to a connection. Callers (the warden's teardown, the
blue-green handover) rely on these rules; a change to one of them is a change to that contract.

- A warden must drain its socket replies. The broker writes a reply into the warden's socket
  without blocking. While the socket is full it retries, asking the kernel to wait at most 10 ms
  between attempts, for as long as a clock reading finds less than `reply_send_timeout` (2 s by
  default) gone since the start of that reply's write. A reply still incomplete when a reading
  finds the time gone ends that warden's connection. An attempt admitted in time can finish later,
  so the bound says when the broker stops retrying, not a latest time of arrival. The broker knows
  whether the socket took the bytes, not when the warden reads them. Replies to one warden are
  written one at a time, so a reply can wait for others before its own time starts. A missing or
  partial reply gives the warden no assurance that the request had no effect or is safe to retry.
- The end of a connection, however it ends (`Detach`, a closed or shut-down socket, a crash,
  `BrokerClient::abandon`), drops that connection's transport, clears its role and, when it is the
  registered one, its poll notifier. An active one also has its ring revoked, its unclaimed ring
  slots cancelled and its queued ioctls dropped. Their `NotActive` replies are written one after
  another from a thread of their own and may not arrive; when that thread cannot be started the
  connection is shut down instead. An ioctl a worker has already admitted runs to its end: it may still call
  the driver and write its result into the arena after the client has seen `Closed`. A ring slot
  claimed but not yet admitted completes with `NotActive`.
- While an active or a standby stays attached, the disconnect closes no descriptor in the table
  and removes no mapping, whichever connection created it. The active closes, unmaps and consumes
  them by id.
- When a connection ends and leaves neither an active nor a standby, and some connection has held
  a role before, the broker starts its shutdown: it joins its workers and handlers, then removes
  the mappings and poll entries, closes the table's descriptors and exits. A connection that never
  attached, or a demoted one, does not keep the broker alive. A driver call that does not return
  holds the shutdown; killing the broker is the worker's job.
- A demoted connection may send `Ping`, `GetState` and `Detach`. An open, close, import, export,
  ioctl, map, unmap, poll arm or latch read from it is refused with `NotActive`; a second
  `PollNotifier` is `InvalidArgument` and its `CommitActive` is `NotStandby`. `CommitActive` by a
  registered standby does not need the old active to be attached. It revokes the old ring,
  rejects queued ioctls with `NotActive` and waits for the running ioctls to finish before it
  advances the epoch and grants the new ring. The wait for running ioctls is bounded (2 s by
  default). On `CommitDrainTimeout` there is no active, the old epoch stays fenced and the
  standby may retry or detach.

`BrokerClient::abandon` itself is local to its process: it retires the client's arena allocator,
marks the client's side of its ring closed and shuts down its own socket. It sends no request and
writes nothing to the shared arena or to a ring another warden uses, so the retiring side of a
handover may abandon without touching what the other side holds. It does not show that an ioctl
already issued has finished. `tests/broker_acceptance.rs` holds these rules for an imported
descriptor across a `Detach`, a dropped socket, and an abandon by a demoted and by an active
warden, and shows that the waiters of ioctls in flight return `Closed` on an abandon. What the
broker does with such an ioctl afterwards, and an abandon with a transient mapping or an armed
poll entry, have no test.

## Commands

```sh
# Workspace lint, format, and rule check (must stay green on both Linux and macOS):
cargo xtask check

# Full unit + multi-process acceptance suite (Linux):
cargo xtask test rvisor-warden-gpuio

# Cross-process IPC transport benchmark (Linux, see BENCHMARKS.md):
cargo run --release -p rvisor-warden-gpuio --example ipc_bench

# Readiness-notification wakeup primitives (Linux, see BENCHMARKS.md):
cargo run --release -p rvisor-warden-gpuio --example wake_bench

# Real-broker ioctl latency with/without descriptor patches (Linux, see BENCHMARKS.md):
cargo run --release -p rvisor-warden-gpuio --example patch_bench -- --rounds 3

# Native NVIDIA probe self-test (no GPU needed) and the full probe report:
cargo run --release -p rvisor-warden-gpuio --example native_gpu_probe -- --self-test
crates/rvisor-warden-gpu/tools/native_gpu_probe.sh --self-test
```

## Struct-embedded descriptors (`IoctlPatch`)

The broker stays ABI-agnostic. A warden that needs a broker descriptor or a pointer to a nested
struct inside an ioctl block sends up to `MAX_IOCTL_PATCHES` (2) `IoctlPatch`es with the ioctl
(`IOCTL_FLAG_PATCHED`, carried in the ring slot's former padding and in the UDS `Ioctl` frame). The broker validates them (descriptor in its table, aligned in-block offsets, no
overlap, relocated pointer inside the block), copies the block into a per-worker scratch buffer
that ends at a `PROT_NONE` guard page, applies the patches there, runs the ioctl on the copy,
restores the patched bytes and copies the block back. Patched fields are input-only. Every pointer
into a patched block must itself be patched; nested buffers that are not must live in another
lease.

## `nv_interpose` and the experiment knobs

`examples/nv_interpose/` is an `LD_PRELOAD` bring-up and measuring tool: a native process's
`/dev/nvidia*` calls go through `NvidiaProxy` and a broker child (see its module doc and
`crates/rvisor-warden-gpu/tools/native_gpu_scoreboard.sh`). It is not an isolation boundary.
Its OS-descriptor region backing (`standin.rs`) exists only because a native process's memory
is not region-backed; rvisor's guest memory is. `tests/nv_interpose.rs` keeps it alive in CI.

Experiment-only knobs, not tuning interfaces and not defaults: `RVISOR_GPUIO_SPIN_NS` (how long
both sides of the ring spin before the futex, in nanoseconds, read once per process; the default is
`ring::DEFAULT_SPIN_BUDGET_NS`, 20 us), `RVISOR_GPUIO_SPIN` (spin a count of iterations instead,
which is what the ring did before; `u32::MAX` makes waiting threads busy-spin;
`RVISOR_GPUIO_SPIN_NS` wins when both are set),
`ring::set_thread_ring_timing` /
`ring::take_thread_ring_ns` (per-thread time from ring submission to completion; off by default so
the normal hot path pays one TLS load and zero clock reads), and the interposer's
`RVISOR_NV_PASSTHROUGH` and `RVISOR_NV_BROKER_CPU`. What they measured is in
`crates/rvisor-warden-gpu/BENCHMARKS.md`, "Where the interposed overhead goes".
