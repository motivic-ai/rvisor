# `rvisor-worker`

Per-machine worker bundle supervisor.

The worker advertises GPUs when configured with a broker and a scrub command. Each warden job gets its spawn item’s count of clean slots matching its GPU kind. This replaces `--gpu-every-job`.

## Module Layout

- `src/worker/`: core state machine split into `mod.rs`, `state.rs`, `console_cache.rs`, `shared.rs`, `gpu_reconcile.rs`, `session.rs`, `inbound.rs`, `spawn.rs`, `lifecycle.rs`, `snapshot.rs`, `loops.rs`, `exit_outbox.rs`, `exec.rs`, `runtime_io.rs`, and `tests/`.
- `src/supervisor/`: per-sandbox warden/bare/vivid supervision (`mod.rs`, `control.rs`, `recovery.rs`, `launch.rs`, `spec_io.rs`, `tests.rs`).
- `src/hooks/`: cross-swath hooks (`mod.rs`, `spec_validator.rs`, `tls_signer.rs`, `gpu_cleanup.rs`, `gpu_scrub_cmd.rs`, `lifecycle.rs`, `tests.rs`, `gpu_scrub_tests.rs`).
- `src/cli/`: single-bundle personality dispatch and daemon CLI (`mod.rs`, `config.rs`, `parse.rs`, `tests.rs`).
- `src/imds/`: multi-cloud spot reclaim/rebalance pollers using `rvisor_common::json` (`mod.rs`, `http.rs`, `aws.rs`, `gcp.rs`, `azure.rs`, `poller.rs`, `tests.rs`).
- `src/mtls.rs`: worker-scoped mTLS 1.3 listener/connector delegating to `rvisor_infra_svid::service`.
- Remaining single-file modules (`bare.rs`, `cgroup.rs`, `console.rs`, `exposure.rs`, `gpu_broker.rs`, `image_build.rs`, `job_series.rs`, `journal.rs`, `live_upgrade.rs`, `net.rs`, `pager_hook.rs`, `peer_auth.rs`, `pool.rs`, `probe.rs`, `telemetry.rs`, `vivid.rs`, `wire.rs`) keep their unit tests in sibling `*_test.rs` files.


## Goal

Implement `rvisor-worker` v0, shipped as the single static bundle executable (exposing `worker`, `pager`, `switch`, and `gpuio` personalities) for Gate G1:

- **One-round-trip `join`:** Probe the host (architecture, CPU/memory, kernel version, KVM availability, reclaimability) and send `rvisor_protocol::JoinRequest`, completing join in one round trip on `JoinResponse`. Keep cache warm-up and background tasks strictly off the join critical path.
- **Batched `spawn` with two per-item answers:** Enforce fencing against both `LeaderTerm` and `LeaseTerm`, check tombstones and draining state, check capacity, reply `SpawnAdmitReply` immediately per item (never waiting for other items in the batch), launch `rvisor-warden` (connecting to the warden's control socket), and emit `SpawnReadyEvent` per item once the warden reports `Ready` (or `Failed`).
- **Idempotency and `cancel`:** Keep `(request_id, attempt)` idempotent until the request deadline. Answer `CancelRequest` with `Cancelled`, `Running`, or `Exited`, recording a tombstone on cancellation so delayed `SpawnBatch` pushes for the same `(request_id, attempt)` are refused with `RefusalReason::Tombstoned`.
- **`terminate` and `drain`:** Route `TerminateRequest` to the hosting warden (respecting `LeaderTerm`/`LeaseTerm`/`PlacementEpoch`), and on `DrainRequest` cordon immediately (refusing new spawns with `RefusalReason::Draining`) and flush the exit outbox.
- **Restart-surviving journal and re-attach:** Persist tombstones, highest seen `LeaderTerm`, active job metadata, and the undelivered exit outbox in `--journal-dir` (memory-backed/tmpfs-safe atomic files are enough — survives worker process restart, not host reboot). On restart, reload the journal, re-attach to live warden control sockets, read any warden exit journals written while the worker was down, and keep delivering exit outbox entries until `ExitAck`.
- **One worker per journal directory:** Before setting up a cgroup, pager or listener, `run` makes one nonblocking attempt to lock `<journal-dir>/worker.lock`. A busy result stops startup. On orderly drop the store calls `unlock`. If it succeeds, an inherited descriptor cannot keep that lock held (#2496). SIGKILL before drop skips that call. A surviving child can retain the lock through a duplicate until close, successful exec or exit. A supervisor should retry a start that finds the lock busy.
- **Single-bundle personality dispatch:** Support running as `--personality worker|pager|switch|gpuio` (or via `argv[0]` basename) so one static executable carries all host daemons.

Keep the crate `#![forbid(unsafe_code)]`.

## CLI Contract (Used by Black-Box Tests)

```sh
rvisor-worker \
  [--personality <worker|pager|switch|gpuio|data|bare|image-build>] \
  --control-plane <host:port> \
  --listen <host:port> \
  --blob-dir <dir> \
  --journal-dir <dir> \
  [--warden-bin <path>] \
  [--region <name>] \
  [--pager-admin-socket <path>] \
  [--upgrade-handover-socket <path>] \
  [--api-addr <ip:port> [--api-key-file <path>]] \
  [-V | --version]
```

Legacy aliases (`--pager-admin-sock`, `--upgrade-handover-sock`, `--net-api`, `--net-api-key-file`, `--tls-region`) remain accepted for backwards compatibility. `-V` / `--version` prints `rvisor-worker {BINARY_VERSION_TAG}` and exits 0.

## Needs Merged First

- Step 0 (`B0` for reading/validating the local blob directory; can start in Wave 1).

## Acceptance Command

```sh
cargo xtask test rvisor-worker acceptance_n4
```

(Also verify building a static arm64 Linux binary via `cargo xtask linux-test rvisor-worker acceptance_n4`.) `tests/acceptance_n4.rs` is a black-box test driving `rvisor-worker` against a mock `rvisor-protocol` control plane. Do not weaken it; remove `#[ignore]` once passing and run `cargo xtask check`.

## Known Hazards

- **Stale pushes on jobs the worker never hosted:** A worker holds no `PlacementEpoch` for a job it has never seen, so delayed pushes can only be stopped by checking `LeaderTerm`, `LeaseTerm`, and `(request_id, attempt)` tombstones.
- **Two independent answers per batch item:** Never wait for all items in a `SpawnBatch` to admit or become ready before replying; answer each item immediately as its admission and readiness complete.
- **Worker process restarts:** Tombstones, highest leader terms, and undelivered exits must survive a worker process restart without losing exits or admitting a previously cancelled `(request_id, attempt)`.
- **Lease deadline and fence margin:** Track the lease on a monotonic clock (never wall clock) and pass each warden its fenced deadline (`lease_duration_ms - fence_margin_ms`).
- **Fast join path:** Do not block `join` on DNS lookups, clock synchronization, huge-page setup, or cache pre-warming.

## Bare runtime (`JobRuntime::Bare`, `SpawnSource::Bare`)

- A bare job runs under `rvisor-worker --personality bare` (`src/bare.rs`) in place of a warden. It speaks the warden control protocol, so spawn, `RenewLease`, terminate, re-attach after a worker restart and the exit journal are the warden paths unchanged. Do not add a second supervision path in `supervisor.rs`.
- The job's executable is the data-class image of its cold-boot spec, copied into the job directory `<journal-dir>/s-<tag>.d/` (also its cwd, environment cleared to the spec's), which is removed once the exit is journalled.
- The job is started through `--personality bare --exec`, which sets `PR_SET_PDEATHSIG(SIGKILL)` before `exec`, so the job's leader dies with its supervisor however the supervisor dies. If the worker itself dies, the supervisor's own lease fence kills the job.
- The job leads its own process group. TERM and KILL go to the group, and the group is killed when the leader exits (before it is reaped). Before the worker SIGKILLs a bare supervisor (self-fence, hard-kill deadline) it sends `Terminate(0)` and waits up to 100 ms, so the supervisor kills the group first. PDEATHSIG reaches only the leader, so if the supervisor dies any other way (killed from outside, or not answering within the 100 ms), descendants of the job survive: a bare service must not leave long-lived helpers behind.
- `cpu_millis` and `memory_mib` are counted against worker capacity but not enforced on a bare job (no rlimit or cgroup).
- The worker journal is written at v3, with a runtime byte per active job, only while a bare job is active; otherwise it stays v2, which the previous build reads. v2 journals load as all `rvisor`.
- Linux only (`src/bare/linux.rs`). Elsewhere a bare item is refused at admission with `UnsupportedBuild` and `--personality bare` exits with an error.
- The worker speaks single-version `rvisor_protocol::PROTOCOL_VERSION` (v7) on both outbound control-plane sessions and inbound `--listen` peers; unsupported protocol versions are rejected at join.
- Inbound `--listen` peers are unauthenticated (when mTLS is not configured) and may only send `TerminateRequest` and `SnapshotRequest`; every other control message is accepted only on the outbound control-plane session. A `SnapshotRequest` is served only from a loopback peer (IPv4-mapped included); any other peer gets exactly the answer an unknown job gets, and the request never reaches worker state. Neither message from an inbound peer raises the leader term, and a wrong lease term reads as an unknown job.

## Vivid image jobs (`JobRuntime::Vivid`, a cold boot with a non-zero spec)

- The monitor gets `--initrd <--vivid-initrd>`, `--lower-disk <job dir>/lower.erofs`, `--upper-disk <job dir>/upper.ext4` and `--agent` after the three per-job arguments and before the operator's `--vivid-monitor-arg` words. The image's init is the guest agent, so an image job needs a monitor whose probe says `agent=1` (as it needs `overlay=1`, the cache directory and the initrd), and its Ready is the agent's. An operator does not forward `--agent` for image jobs: the monitor refuses the second one. Of the `--vivid-monitor-arg` values that reach the worker's flag parser (the personality selection and the scan for a separate `--help` word run before it, as for every flag), the worker refuses one whose text before the first `=` is `--root-disk`, `--job-dir`, `--control-socket` or `--exit-journal`, and passes the others on in order. It reads them no further: a word the monitor takes as a second `--initrd` or disk option is the monitor's to refuse.
- `--vivid-cache-dir` is a directory for this cache alone, and its entries are `rvisor_image::ensure_root_lower`'s to create, replace and remove, which that function does in the worker's process. The worker's own code changes nothing there but a mode: it sets 0444 through the descriptor the function returns, reads the file's identity from that descriptor, and hard-links the returned path into the job directory. The start fails unless the link is a regular file with that device and inode. A change of mode that fails leaves the cache's entry. The worker takes the returned lower whoever owns the file.
- A Vivid job's directory is made by its supervisor with a plain `mkdir`, and is that launch's to remove from then on. A name that is taken fails the start with the path and the error, and the launch leaves what holds the name.
- A job directory holds disks, so one that outlives its job is removed at a later start. After the join the worker lists `--journal-dir`; a listing that cannot be opened or read to its end is logged once and nothing is removed at that start. For each entry named `s-<shard>-<sequence>-<attempt>-<epoch>.d` (lower-case hexadecimal as `sandbox_paths` prints it) that is a directory and not an active placement's, it tries to remove the directory with what it holds. An entry whose metadata cannot be read is skipped. A removal can stop part-way; it is logged unless the directory was already gone, and the next start tries again. A placement that recovery could not reach and recorded as exited is not active.
- An exec for a Vivid job goes to its monitor on a control connection of its own, as one for a warden does. The worker does not ask whether the job has an agent: a monitor started without one answers the exec with a failure.
- `--journal-dir` is the worker's alone. Do not create, link or mount anything in it, and do not add another directory of a job directory's form.
