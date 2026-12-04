# `rvisor-infra-membership`

Replicated worker membership, monotonic leases, draining/cordon lifecycle, region health tracking, and consensus group-to-replica-set directory for the rvisor control plane.

## Architecture

- **`src/state_machine/`**: Deterministic Raft `StateMachine` (`MembershipStateMachine`) split into:
  - `mod.rs`: `MembershipCommand` binary codec, `StateMachine` impl, reply encode/decode helpers.
  - `workers.rs`: Worker join, monotonic `LeaseTerm` fencing, `RenewLease`, draining, ops cordon/uncordon, cloud-confirmed termination, and monotonic lease-expiry sweep.
  - `groups.rs`: Consensus group-to-replica-set directory (`GroupId -> Vec<ReplicaEndpoint>`).
  - `regions.rs`: Region health / blackout status (`Healthy`, `Degraded`, `Blackout`, `Recovering`) with epoch CAS and gated recovery transitions.
  - `snapshot.rs`: CRC-32-protected `"RVMS"` snapshot format (`SNAPSHOT_VERSION = 3`). Unconditionally writes inline `gpu_classes` counts inside every `WorkerRecord`'s `HostProbe` and an explicit `regions` count; older snapshot versions are refused.
  - `tests.rs`: Unit tests for state machine transitions, snapshot round-trips, and version refusal.
- **`src/wire/`**: Stream-safe `"RVMB"` TCP/mTLS RPC framing (`MEMBERSHIP_PROTOCOL_VERSION = 3`, `MIN_SUPPORTED_MEMBERSHIP_PROTOCOL_VERSION = 3`, 16 MiB cap, 64 KiB initial read cap):
  - `mod.rs`: Public wire exports.
  - `frame.rs`: Frame header, stream-safe readers/writers, and deadline-enforcing `MembershipIo` framing.
  - `codec.rs`: `MembershipMessage` encode/decode with single-version explicit counts and tags.
  - `tests.rs`: Wire round-trip, anti-OOM header, and unsupported-version refusal tests.
- **`src/codec.rs`**: Shared little-endian binary helpers (`Cursor`, `put_*`, `crc32`) used by commands, snapshots, and RPC frames. `HostProbe` unconditionally encodes its `gpu_classes` count inline.
- **`src/node.rs`**: `MembershipNode` wrapping `rvisor_infra_log::raft::RaftNode<MembershipStateMachine>` with 1-RTT `join`, immediate subscriber push, and background monotonic lease-expiry sweep.
- **`src/events.rs` & `src/events_test.rs`**: `EventHub` bounded fan-out to scheduler/autoscaler/edge subscribers and departure hooks.
- **`src/server.rs` & `src/client.rs`**: Blocking TCP/mTLS `"RVMB"` RPC server (`MembershipServer`) and client (`MembershipClient`, `RemoteEventStream`).
- **`src/mtls.rs`**: SPIFFE SVID mTLS 1.3 listener and connector with `SIGHUP` hot rotation.
- **`src/main.rs` & `src/main_test.rs`**: Standalone daemon binary supporting `-V`/`--version`, `-h`/`--help`, `--listen`, `--state-dir`, `--durability <memory|buffered|fdatasync>`, `--raft-node-id` (alias `--node-id`), `--raft-listen`, `--raft-peer` (alias `--peer`), `--raft-addr-file`, `--addr-file`, `--region` (alongside `--tls-region`), `--tls-*` mTLS flags, and `--flag=value` syntax.

## Invariants

- `#![forbid(unsafe_code)]` on both `src/lib.rs` and `src/main.rs`.
- Local lease expiration deadlines use monotonic `Instant`, never wall-clock `SystemTime`.
- Pre-1.0 single-version policy: `"RVMS"` snapshots and `"RVMB"` wire frames carry one current schema (`v3`) with explicit counts and reject unsupported versions.
- No secrets on CLI argv; TLS credentials are loaded from PEM file paths.

## Testing

```bash
cargo fmt --all -- --check
cargo clippy -p rvisor-infra-membership --all-targets -- -D warnings
cargo xtask test rvisor-infra-membership
```
