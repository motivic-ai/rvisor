# `RVDT` v2 Binary Wire Protocol Specification

Shared contract between `rvisor-infra-data` (Rust server/client), `rvisor-worker-data` / `rvisor-warden-data`, and `python/src/rvisor/` (pure-Python stdlib binary client). Zero JSON.

## 1. Frame Header (24 bytes, little-endian)

| Offset | Size | Type | Field | Description |
|---:|---:|---|---|---|
| 0 | 4 | `[u8; 4]` | `magic` | `*b"RVDT"` |
| 4 | 2 | `u16` | `version` | `2` (`MIN_DATA_PROTO_VERSION = 2`, `DATA_PROTO_VERSION = 2`) |
| 6 | 2 | `u16` | `flags` | Bitflags (unknown bits rejected with `InvalidFrame`) |
| 8 | 2 | `u16` | `opcode` | Operation code |
| 10 | 2 | `u16` | `status` | `0` on requests; `StatusCode` on responses (`0 = Ok`) |
| 12 | 8 | `u64` | `stream_id` | Client-assigned correlation / multiplexed stream ID (`0` for connection-level) |
| 20 | 4 | `u32` | `payload_len` | Payload length in bytes (`<= 16_777_216`, i.e., 16 MiB) |

### Flags (`u16`)
- `0x0001` `FLAG_RESPONSE`: `0` = request, `1` = response
- `0x0002` `FLAG_DURABLE`: `1` = wait for WAL before ack (in Raft mode every mutation is quorum-committed before ack regardless)
- `0x0004` `FLAG_STALE_OK`: `1` = allow local possibly-stale read on `global` object, or without a `ReadIndex` round in Raft mode (section 6)
- `0x0008` `FLAG_STREAM_END`: `1` = final frame for this `stream_id` (always set on unary responses)
- `0x0010` `FLAG_CANCEL`: `1` = cancel in-flight `stream_id`
- `0x0020` `FLAG_GRANT`: `1` = the request runs under a job's grant; the payload ends with `grant_handle: u32`, after everything the opcode's request lists (section 11)

## 2. Primitive Binary Encodings (all little-endian)
- `u8`, `u16`, `u32`, `u64`, `i64`, `u128` (16 bytes LE)
- `bytes`: `len: u32` + `[u8; len]`
- `str`: `len: u32` + UTF-8 `[u8; len]`
- `opt_bytes`: `tag: u8` (`0` = None, `1` = Some followed by `bytes`)
- `opt_str`: `tag: u8` (`0` = None, `1` = Some followed by `str`)
- `opt_i64`: `tag: u8` (`0` = None, `1` = Some followed by `i64`)
- `opt_u64`: `tag: u8` (`0` = None, `1` = Some followed by `u64`)

## 3. Status Codes (`u16`)

The outcome column says what a response with that status means for a mutating request: the request was **applied**, **not applied**, or its outcome is **unknown** (it may have been applied, now or after the server restarts). `Timeout` is the only status whose outcome is unknown. For a ring read that can move a cursor, `Timeout` means the cursor may already have moved.

| code | status | payload | outcome | what a client may do |
|---:|---|---|---|---|
| `0` | `Ok` | the opcode's response | applied | |
| `1` | `InvalidFrame` | `msg: str` | not applied | fix the request |
| `2` | `InvalidArgument` | `msg: str` | not applied | fix the request |
| `3` | `NotFound` | `msg: str` | not applied | |
| `4` | `KindMismatch` | `msg: str` | not applied | |
| `5` | `AlreadyExists` | `msg: str` | not applied | |
| `6` | `RingLagged` | `requested_seq: u64, earliest_seq: u64, tail_seq: u64, msg: str` | not applied (a read) | seek forward and fetch again |
| `7` | `LockContended` | `current_token: u64, expires_at_ms: u64, msg: str` | not applied | acquire again later; also the answer when `wait_ms` ran out |
| `8` | `LockExpired` | `expired_at_ms: u64, last_token: u64, msg: str` | not applied | |
| `9` | `LockTaken` | `current_token: u64, current_holder: str, msg: str` | not applied | |
| `10` | `LockNotHeld` | `msg: str` | not applied | |
| `11` | `FutureAlreadyResolved` | `msg: str` | not applied | |
| `12` | `Unauthorized` | `msg: str` | not applied | |
| `13` | `CasMismatch` | `msg: str` | not applied | |
| `14` | `BoundViolated` | `current_value: i64, min_val: opt_i64, max_val: opt_i64, msg: str` | not applied | |
| `15` | `TxConflict` | `msg: str` | not applied | re-read and retry the transaction |
| `16` | `Timeout` | `msg: str` | **unknown** | read the object back before resending; never resend a non-idempotent request (`CounterAdd`, `RingAppend`, `QueuePut`, `LockAcquire`, ...) blindly |
| `17` | `Cancelled` | `msg: str` | not applied | also a waiting `LockAcquire` whose lock was deleted, reaped or replaced meanwhile |
| `18` | `NotLeader` | `leader_addr: str, msg: str` | not applied | resend to `leader_addr` (section 6) |
| `19` | `InternalError` | `msg: str` | not applied | a server whose WAL failed refuses every write until it is restarted; resend after that |
| `20` | `Draining` | `msg: str` | not applied | resend to another member, or after the restart (section 8) |
| `21` | `FencingTokenStale` | `msg: str` | not applied | placement epoch or session was superseded by a higher epoch; do not retry with stale credentials |

A connection that fails after a request was sent and before its response arrived is **unknown**, like `Timeout`. The Rust client says which errors are unknown with `DataError::outcome_unknown()`.

`Timeout` is unknown in every case so that one rule is enough, although some of its causes are definite: a server that timed out reading a request never ran it, and a mutation that only observed the local catalog changed nothing even if its leadership barrier failed (section 6). A `LockAcquire` whose `wait_ms` ran out granted nothing and answers `LockContended`; the wait itself never answers `Timeout`. In Raft mode an unconfirmed `LockContended` gives the leadership barrier's error, or `NotLeader` if the barrier succeeds and the admission term no longer stands. The unknown causes:

- **Raft mode:** a proposal that failed after it reached Raft (section 6). A writer that resumes after final shutdown discarded its receipt also receives `Timeout`. Its write may already have committed. A linearizable `RingSeek` or named-reader `RingFetch` that moved a local cursor answers `Timeout` if its admission term no longer stands. A local `QueueNack` or an empty `QueuePut` answers `Timeout` if its leadership barrier fails. A `QueueGet` that reaped (expired or requeued) a message while selecting or waiting also answers `Timeout` if one of its own later steps is refused or the confirmation of its answer fails. After the home region answers a Global create-or-open, failure to publish, attach, log, or confirm the local proxy also gives `Timeout`. In each case the request may already have had an effect.
- **Durable object operations:** a retry of a queue ack can time out while a preceding removal still pins its delivery. Local session close can time out after deleting some objects. Retrying close continues with the remaining attachments. A panic while a committed object write is applied (a pipelined or serial apply, or a record replayed at open or on a follower) aborts the process. The connection closes and the outcome of an in-flight request is unknown.
- **Forwarded request:** a mutating request on a `Global` object, sent to a region that is not the object's home and forwarded there, when the exchange with the home region failed after the request was written to it: the connection closed, the answer was cut short or malformed, or it did not arrive in time. The home region may have applied it. When the home region could not be connected to (a TLS handshake that timed out included) or is in blackout, nothing was sent and the forwarding region answers `InternalError`. An error status that the home region itself sent is passed on unchanged. After the home region answers a Global create-or-open, any local failure while opening, attaching, logging, or confirming the local proxy gives `Timeout`. `RingSeek` and a `RingFetch` move a reader's cursor and count as mutating here; pure reads are retried once and never answer `Timeout` for a lost answer.
- **Worker relay and warden:** a guest's request passes through its warden and the worker's data relay (`rvisor-warden-data`, `rvisor-worker-data`) before it reaches this server. Either hop answers `Timeout` in this server's place when it handed a mutating request on and lost the answer: the relay wrote the request to this server and the connection failed, timed out, or returned something that is not a response frame or a response frame with another opcode or stream id (`RVDR` status 11 from the relay; a refusal for another request says nothing about this one, and the relay does not resend on it; the stream-0 `Draining` frame of section 8 is the one exception and is taken as `Draining` for the outstanding request), or the warden put the request on its ring to the relay and the ring failed before an answer was read. When the request was never handed on (no relay, no connection to any member, a write to this server that failed part-way) the guest gets `InternalError`. Neither hop automatically resends a mutation whose outcome is unknown.
- **Local counters:** a durable counter write can answer `Timeout` when its record is in the WAL but an unlogged write used the headroom it needed (section 5, Counter). A live read can omit a write that returns on reopen.
- **Local WAL (`--durability fdatasync`):** a write or `fdatasync` of the WAL failed and the batch could not be removed from the file. The server first truncates the file back to the length of its last successful sync and syncs that; when both succeed, the batch can never be replayed and its writers get `InternalError` (not applied). If repair also fails, that submission gets `Timeout`. Its records may still be in the file, and a restart replays whatever of them is there. A page Linux failed to write back may be marked clean and stay readable from the page cache without being on disk, so a restart within the same boot can replay a batch that a power loss would then drop. Treat a state directory that produced this `Timeout` as suspect until its device has been checked.

- **Local WAL (`--durability buffered`):** an acknowledged write survives a process restart but can be lost in a machine crash. On a mid-batch write failure, the server truncates the WAL file back to before the batch and verifies the resulting length; when that succeeds, none of the batch remains in the file and every frame receives `InternalError` (not applied). If truncation fails, frames whose records may already have been written receive `Timeout` (outcome unknown, as a restart may replay them) and later frames receive `InternalError` (not applied).

Requests refused after the WAL has failed (anything written once the server has poisoned its log) get `InternalError` and were never written.

## 4. Shared Enums (`u8`)
- `ObjectKind`: `1 = Ring`, `2 = Queue`, `3 = Dict`, `4 = Counter`, `5 = Lock`, `6 = RLock`, `7 = RWLock`, `8 = Future`
- `Consistency`: `0 = Regional`, `1 = Global`
- `LockMode`: `1 = Exclusive`, `2 = Reentrant`, `3 = Shared`

## 5. Opcodes (`u16`)

### Control / Session / Catalog (`0x00xx`)
- `0x0001` `Hello`:
  - Req: `min_ver: u16, max_ver: u16, client_name: str`
  - Resp: `negotiated_ver: u16, region_id: u32, region_name: str, server_id: u64, max_frame_bytes: u32`
- `0x0002` `Ping`:
  - Req: `nonce: u64`
  - Resp: `nonce: u64, server_time_ms: u64`
- `0x0003` `OpenSession`:
  - Req: `ttl_ms: u64, label: str`
  - Resp: `session_id: u64, expires_at_ms: u64`
  - On a local log, an ordinary session ends at restart and a fenced session survives. Log order identifies the owner of a session-bound object. Recovery attaches it to the session open at its CREATE. Replay from index 1, from the record immediately after a restored snapshot, or from where an earlier replay in order ended identifies objects with no open session of their number at CREATE. A restore clears earlier candidates. The first server to take the service logs one DELETE for each candidate still present. A later OPEN can reuse the number (#2276). The same recovery rule applies to WALs written before this change.
- `0x0004` `HeartbeatSession`:
  - Req: `session_id: u64, ttl_ms: u64`
  - Resp: `expires_at_ms: u64`
- `0x0005` `CloseSession`:
  - Req: `session_id: u64`
  - Resp: `reaped_objects: u32`
- `0x0006` `CreateOrOpenObject`:
  - Req: `kind: u8, namespace: str, name: str` (empty `name` => ephemeral), `session_id: u64` (owner session if ephemeral; `0` allowed for standalone ephemeral with server default TTL), `consistency: u8, durable_default: u8, capacity: u64` (`0` = server default 65536), `max_bytes: u64` (`0` = server default 64 MiB), `ttl_ms: u64` (default lock/visibility TTL, `0` = server default 30_000), `obj_flags: u32` (bit 0 = `OBJ_FLAG_SINGLE_READER` (`0x0000_0001`) for `Queue`; bit 1 = `OBJ_FLAG_ENCRYPTED` (`0x0000_0002`) for `Dict`; unknown bits or mismatched object kinds are rejected with `InvalidArgument`), `min_val: opt_i64, max_val: opt_i64` (Counter bounds), `home_region: str` (empty = local region)
  - Resp: `object_id: u64, created: u8, kind: u8, consistency: u8, read_token: u128, write_token: u128`
  - **Encrypted dicts (`OBJ_FLAG_ENCRYPTED = 0x0000_0002`):** valid only on `ObjectKind::Dict` and fails closed with `InvalidArgument` unless the server is configured with an encryption key ring (`--encryption-key-file`). Reopening an existing named `Dict` with a mismatched `OBJ_FLAG_ENCRYPTED` bit fails closed with `InvalidArgument`. Every value is sealed before spilling to `rvisor-blob`, WAL append, Raft replication, or `RVDS` snapshotting using the canonical `RVSE` v1 binary envelope (`magic = "RVSE" (4 B) || version = 1 (u16 LE) || key_id (u32 LE, non-zero) || nonce (12 B CSPRNG) || AES-256-GCM ciphertext || 16 B tag`, 38 B overhead) with length-prefixed AAD `b"rvisor.sealed.dict.v1" || u32_le(namespace.len()) || namespace || u32_le(object_name.len()) || object_name || u32_le(key.len()) || key` so ciphertext cannot be transplanted across namespaces, objects, or keys. Maximum plaintext value size is `MAX_SINGLE_ITEM_PAYLOAD_LEN - 38`. On `SyncDictDelta` targeting an encrypted `Dict`, every incoming present value is authenticated against the target AAD before applying.
  - If creation of the name is in flight, a caller allowed to create waits at the object's gate for the request that is creating it and never logs the creation itself. If the name is still not logged once it has had the gate, it is refused with `NotLeader` ("the object's creation is not confirmed"), which says nothing about the log and can be retried; on a local log an entry whose creation failed answers its `NotFound`. A job grant uses the `OpenObject` lookup: for a name the grant names it waits only while the creating request holds the gate, within one proposal timeout of the request's own dispatch, and a name still not logged is absent.
  - An opener that requested another kind answers `KindMismatch` only once the creation is logged, where the creation needs a record here (a proxy for a `Global` object homed in another region needs none). If the publisher's gate or append fails, the publisher answers `Timeout` when CREATE is known to be logged or an append of it timed out. The publisher keeps a known logged entry and rolls back its own unconfirmed entry. If that CREATE commits later, a named open can find the object once the serving catalog reflects the commit.
- `0x0007` `DeleteObject`:
  - Req: `object_id: u64`
  - Resp: `deleted: u8`
- `0x0008` `ListObjects`:
  - Req: `namespace: str, kind_filter: u8` (`0` = all)
  - Resp: `count: u32` + `count * (object_id: u64, kind: u8, ephemeral: u8, consistency: u8, namespace: str, name: str)`
  - Unpaged: returns the entire matching set in one frame (silently truncated at `MAX_DATA_FRAME_LEN`) by scanning every object across every namespace; use `ObjectScan` (`0x000D`) for paged, prefix-filtered listing of a namespace.
  - A name whose creation needs a record here and has not been logged is omitted. If the listing met one whose creating request holds the object's gate (its CREATE may already be committed), it waits for that request outside the catalog lock, until at most one proposal timeout after the listing's own dispatch (its leadership barrier included) over all such names, and reads the listing again once if any was logged meanwhile. If a creation is still unlogged and its gate still held at that deadline the answer is `Timeout`. `ObjectScan` does the same for the names its page examined.
- `0x0009` `CancelStream`:
  - Req: `target_stream_id: u64`
  - Resp: `cancelled: u8`
- `0x000A` `BlobRoots` (section 9):
  - Req: `after: blob_id` (33 bytes: `tag: u8, digest: [u8; 32]`; all zero = from the start), `limit: u32` (`0` or more than `65536` = `65536`)
  - Resp: `done: u8, count: u32` + `count * blob_id`, ascending, every one greater than `after`; `done = 1` when nothing above the last one remains
- `0x000B` `SessionOpenFenced`:
  - Req: `ttl_ms: u64, job_shard: u32, job_seq: u64, incarnation: u64, placement_epoch: u64`
  - Resp: `session_id: u64, expires_at_ms: u64` (or `FencingTokenStale` when `(incarnation, placement_epoch)` is below the job's fence)
  - A job's fence is the highest `(incarnation, placement_epoch)` recorded for it, compared in that order. Atomically raises it via WAL/Raft, revokes all active sessions owned by `job_id` below the new fence (deleting their ephemeral objects and releasing their `"session:<id>"`-bound locks), and opens a new session bound to the job at that pair. A grant presented for the job raises the same fence (section 11).
- `0x000C` `OpenObject`:
  - Req: `namespace: str, name: str, kind: u8` (`0` = any kind)
  - Resp: `object_id: u64, created: u8` (always `0`), `kind: u8, consistency: u8, read_token: u128, write_token: u128` (same layout as `CreateOrOpenObject`).
  - Resolves an existing named object without creating, writing, or forwarding: answers `NotFound` when absent, `KindMismatch` when `kind != 0` and differs, `InvalidArgument` when `name` is empty or `kind` is invalid. For a `Global` object homed in another region that this region has never opened, the local catalog does not know it, so `OpenObject` does not forward and answers `NotFound`. A name whose creation record is not yet logged is absent (a creation that needs a record here; a proxy for a `Global` object homed in another region needs none), with one wait first: if the open finds the request that is creating it holding the object's gate (its CREATE may already be committed), it waits until that request has logged the creation or let go of the gate, for at most one proposal timeout after its own dispatch (its leadership barrier included), and then looks the name up: the id if the creation is logged by then, `NotFound` if not. If the creation is still unlogged and the gate still held at that deadline the answer is `Timeout`. A later writer holding the gate of an object whose creation is logged does not make the open wait. The open does not wait for a creating request that has not taken the gate yet, or that takes it after the open found it free. Under a job grant that does not name the object the answer is `NotFound` without waiting. Pure read (sections 6 and 10). For a `Future`, `write_token` is `0` when the caller may read but not write in the object's namespace (`autoscaler` in a reserved namespace, section 10, or a job grant without `DATA_GRANT_OP_WRITE`); under a job grant, `read_token` is likewise `0` without `DATA_GRANT_OP_READ` (bit 0), while non-job callers allowed to read receive `read_token`.
- `0x000D` `ObjectScan`:
  - Req: `namespace: str` (non-empty; empty returns `InvalidArgument`), `kind_filter: u8` (`0` = all), `name_prefix: str`, `after_name: opt_str`, `limit: u32` (`0` = server max `200`; values above `200` are clamped to `200`).
  - Resp: `done: u8, cursor: str, count: u32` + `count * (object_id: u64, kind: u8, consistency: u8, name: str, count: u64)`.
  - Lists named objects in `namespace` whose UTF-8 `name` starts with `name_prefix` and is strictly greater than `after_name` in byte order, ascending by name. Ephemeral (unnamed) objects are not listed. Pending names are hidden; see `ListObjects` for a name whose creation is being logged.
  - **Paging:** each hold of the catalog read lock examines at most `4096` names (`MAX_OBJECT_SCAN_EXAMINED`), including pending names. When the budget is exhausted after a visible name was examined, the service checks the last ID in the prefix to determine whether the page is complete. The page also stops before the next visible row would exceed `limit` (at most `200`) or `MAX_DATA_FRAME_LEN` (16 MiB). The caller passes `cursor` back as `after_name` while `done = 0`. The cursor is the last visible name examined, even if rejected by `kind_filter`, so a page can be short or empty with `done = 0`. If the budget is exhausted before any visible name was examined (a run of pending names), the service releases the lock and continues after the last name examined, so a reply with `done = 0` always carries a cursor past `after_name`. Pending names stay out of both the rows and the reply cursor. Once the scan has examined the entire remaining suffix, including a suffix of pending names, `done = 1`.
  - **Per-row `count`:** Dict: live keys; Queue: waiting plus in-flight messages (on a leader or standalone node, excluding unswept expired waiting messages and expired visibility leases whose `max_wait_ms` also elapsed; on a Raft follower answering under `FLAG_STALE_OK`, all entries in its applied state without evaluating local clock expiry, matching `QueueStats` and `QueuePeek`); Ring: retained entries; all other kinds: `0`. Each count is read after releasing the catalog lock, holding only that object's own lock, and mutates nothing in the object (no expiry sweep, timer update, or index build). The count is this region's local state and nothing is forwarded: for a `Global` object homed in another region a Queue or Ring reports `0`, and a Dict the number of keys this region has cached from forwarded calls (`0` until one is made).
  - **Walk guarantee:** across a walk using returned cursors, every named object that exists for the entire walk appears exactly once; an object created or deleted during the walk may or may not appear; none appears twice. Pure read (sections 6 and 10).
- `0x000E` `GrantPresent`:
  - Req: the signed grant, the whole payload (`rvisor_protocol::DataGrant`, `RVDG` version 2, at most 1,404 bytes). `FLAG_GRANT` is malformed on this opcode.
  - Resp: `grant_handle: u32`, valid on this connection only.
  - Answered for a `worker` peer on a node that was given grant keys; section 11 has the checks and the refusals.

### Ring (`0x01xx`)
- `0x0101` `RingAppend`:
  - Req: `object_id: u64, count: u32` + `count * bytes`
  - Resp: `first_seq: u64, last_seq: u64, tail_seq: u64` (if `count == 0`, `first_seq = tail_seq, last_seq = tail_seq`)
- `0x0102` `RingFetch`:
  - Req: `object_id: u64, reader_id: str, from_seq: u64` (`u64::MAX` = use server-stored reader cursor), `max_items: u32` (`0` = unlimited up to frame/byte budget), `max_bytes: u32` (`0` = default 4 MiB), `wait_ms: u32`
  - Resp: `next_seq: u64, tail_seq: u64, count: u32` + `count * (seq: u64, payload: bytes)`
  - Error `RingLagged` when requested cursor `< earliest_seq`
- `0x0103` `RingSeek`:
  - Req: `object_id: u64, reader_id: str, target_seq: u64` (`u64::MAX` = tail, `u64::MAX - 1` = earliest)
  - Resp: `new_cursor: u64, earliest_seq: u64, tail_seq: u64`
- `0x0104` `RingStats`:
  - Req: `object_id: u64`
  - Resp: `earliest_seq: u64, tail_seq: u64, len: u64, total_bytes: u64, capacity: u64`

### Queue (`0x02xx`)
- `0x0201` `QueuePut`:
  - Req: `object_id: u64, max_wait_ms: u64, count: u32` + `count * bytes` (`max_wait_ms == 0` means no limit; applies to every message in the batch)
  - Resp: `first_seq: u64, last_seq: u64, backlog: u64`
- `0x0202` `QueueGet`:
  - Req: `object_id: u64, consumer_id: str, max_items: u32, wait_ms: u32, visibility_timeout_ms: u64` (`0` = queue default), `auto_ack: u8`, optional trailing `max_bytes: u32` (`0` or omitted = `MAX_DATA_FRAME_LEN`)
  - Resp: `count: u32` + `count * (delivery_id: u64, seq: u64, attempts: u32, payload: bytes)` (`delivery_id == 0` when auto-acked or `single_reader` fast path)
  - **Response byte budget (`max_bytes`):** the response payload length is `4 + sum(24 + payload.len())` bytes and is capped at `min(max_bytes, MAX_DATA_FRAME_LEN)` (or `MAX_DATA_FRAME_LEN` when `max_bytes` is `0` or omitted; a non-zero `max_bytes < 4` is refused with `InvalidFrame`). On both the one-call (`single_reader` / `auto_ack`, durable or non-durable) path and the visibility-lease claim path, the server packs the longest fitting prefix up to `max_items` and leaves remaining items queued in order. If the first live item alone exceeds the budget (including after resolving a spilled blob), the server leaves it in the queue untouched (no removal, no lease, no attempt increment, no WAL ack) and answers `InvalidFrame` immediately without waiting, so a consumer with a larger buffer can still receive it. The same-worker shared-memory queue fast path in `rvisor-warden-data` automatically bounds claims to the ring's frame limit and refuses an explicit non-zero `max_bytes` override with `InvalidArgument`.
  - For a durable auto-ack or single-reader long poll, cancellation and queue close wake a get waiting for an earlier put at its poll deadline. Close ends that wait empty, and a selection made after the close takes nothing. The get checks cancellation under the object gate before each selection and answers `Cancelled` if set.
  - A failed ACK that releases a refused lease checks the message's maximum wait at release, using the queue's monotonic clock floor. An expired message counts once in `total_expired` and adds zero to `total_redelivered`.
- `0x0203` `QueueAck`:
  - Req: `object_id: u64, count: u32` + `count * delivery_id: u64`
  - Resp: `acked: u32`
- `0x0204` `QueueNack`:
  - Req: `object_id: u64, count: u32` + `count * delivery_id: u64`
  - Resp: `requeued: u32`
- `0x0206` `QueueStats`:
  - Req: `object_id: u64`
  - Resp: `queued: u64, in_flight: u64, total_enqueued: u64, total_acked: u64, total_redelivered: u64, single_reader: u8, oldest_queued_age_ms: opt_u64, total_expired: u64`
  - (History: `0x0206` was originally allocated as `QueueStatsV2` alongside an earlier `0x0205` `QueueStats`; `0x0205` was removed in `RVDT` v2 and `0x0206` took the unversioned `QueueStats` name.)
  - **Maximum wait (`max_wait_ms`):**
    - When `QueuePut` commits with `max_wait_ms > 0`, the answering node converts it into an absolute expiry time on its own millisecond clock (`expire_at_ms = clock.now_ms() + max_wait_ms`, saturating; `0` = no limit). The absolute expiry time (not the relative wait) is written to the WAL record and to queue snapshots, so a restart or leader change does not restart a message's wait.
    - **Waiting expiry:** an expired message (`expire_at_ms <= T` for the serving leader's or standalone node's clock `T`, guarded monotonically against backwards clock steps) is never delivered by `QueueGet` on any path (single-reader fast path, auto-ack, or visibility leases), does not count in `queued`, the put response's `backlog`, or `oldest_queued_age_ms`, and is counted once in `total_expired`. Expiry is evaluated on demand on `QueueGet`, `QueueStats`, `QueuePut`, and the periodic tick on the leader (or a standalone node) rather than relying on the tick alone.
    - **In-flight messages:** a message already in flight when its wait runs out is not recalled — `QueueAck` still acks it. If it would be redelivered (via `QueueNack` or a visibility timeout) at or after `expire_at_ms`, it is dropped instead and counted in `total_expired`, not `total_redelivered`.
    - **Clock:** expiry is judged by the current serving leader's millisecond clock, so a leader change can shift an expiry deadline by the clock skew between data nodes (the same model as Dict TTLs and session/lock leases).
    - **Replication:** for WAL-tracked/replicated queues, the leader replicates drops in batched `WAL_CMD_QUEUE_EXPIRE_SEQS` records (from the periodic tick or piggybacked on a durable `QueuePut`, durable fast-path `QueueGet`, or durable `QueueAck`, without adding a WAL commit to non-durable or visibility-lease `QueueGet`). Correctness does not depend on when the drop record commits: if a leader dies before committing it, the new leader restores the message with its original `expire_at_ms`, finds it expired, and drops and counts it once. Each node maintains a single monotonic `total_expired` counter incremented once when a message expires locally on the leader (plus a pending set for WAL-tracked queues awaiting `WAL_CMD_QUEUE_EXPIRE_SEQS` commit); replaying `WAL_CMD_QUEUE_EXPIRE_SEQS` removes and counts each live message (from `ready` or a deposed leader's `in_flight`), deduplicates sequences already expired locally in the pending set, and ignores unknown sequences (so on a queue that mixes durable and non-durable puts, a `WAL_CMD_QUEUE_EXPIRE_SEQS` record naming a sequence whose put was never written to the WAL is harmless on replay).
    - **Followers (`FLAG_STALE_OK`):** a Raft follower never expires messages or mutates queue state from its own clock. `QueueStats`, `QueuePeek`, and `ObjectScan` on a follower report counts solely from the log the follower has applied (enqueued, acked, and expired by the leader), so `total_enqueued == queued + in_flight + total_acked + total_expired` holds on every read and `total_acked` and `total_expired` never decrease. (One exception, which lasts until the node's next snapshot restore: a node that was leader, expired a message on its own clock (a waiting message, or one in flight whose redelivery fell past its wait) and lost leadership before that expiry reached the log, keeps its count in `total_expired`; if the new leader's record for the message is an ack it is counted in `total_acked` as well, and the restore then lowers `total_expired`.) A waiting message past its `max_wait_ms` remains reported as queued until the leader's `WAL_CMD_QUEUE_EXPIRE_SEQS` (from the leader's 25 ms tick or a piggybacked write) or `WAL_CMD_QUEUE_ACK_SEQS` record is applied on the follower; `oldest_queued_age_ms` is measured over those reported queued messages against the follower's clock (subject to the under-reporting rule below).
  - `oldest_queued_age_ms` is how long the oldest live queued message has been waiting. It is the signal the autoscaler sizes a function's pool from.
    - **Absent** when `queued == 0`: the queue is empty, or every message is in flight.
    - **A message's wait** starts when its `QueuePut` is applied on the answering node (the node reads its clock under the queue's lock, so put times follow queue order) and does not start again on redelivery: a message returned by `QueueNack` or by its visibility timeout has waited since it was first put, its time in flight included.
    - **Never-delivered messages** are delivered in put order, so the oldest of them is the first. With `single_reader` or `auto_ack` a message leaves the queue when it is delivered, so these are the only kind.
    - **Redelivered messages** return to the head in the order they came back, which need not be put order. The age reported is the longest wait among all of them and the first never-delivered message. Finding it costs one step per redelivered message waiting.
    - **Clock:** the server's millisecond clock, the one visibility deadlines use. Each message keeps the low 32 bits of its put time in memory on the node that applied it. The time is in no WAL record, snapshot or Raft entry, so nothing replicated depends on it.
    - **Under-reporting:** the age is measured from when the answering node built the message, so it starts again from zero for every message the node rebuilds from the log: at start-up (WAL replay), when a Raft member takes over as leader (section 6), and on a follower answering under `FLAG_STALE_OK`, each time it finds newly committed entries. A follower rebuilds every queue from the state snapshot at each of those reads, so while puts keep arriving the age it reports with `FLAG_STALE_OK` is about zero whatever the real wait. An autoscaler must read the age from the leader, without `FLAG_STALE_OK`. It is `0` when the clock has stepped back past the put time, and for a message that has waited more than 2^31 ms (24.8 days) on one node it is less than the wait.
    - **Over-reporting:** only when the clock steps forward, which adds the step to every age just as it brings every visibility deadline closer.
- `0x0207` `QueuePeek`:
  - Req: `object_id: u64, after_seq: opt_u64, limit: u32, preview_bytes: u32`
  - Resp: `done: u8, queued: u64, in_flight: u64, count: u32` + `count * (seq: u64, state: u8, attempts: u32, age_ms: opt_u64, expire_at_ms: u64, visible_at_ms: u64, consumer_id: str, body_len: u64, preview: bytes)`
  - Non-consuming paginated read of waiting and in-flight messages in ascending `seq` (put) order, returning messages with `seq > after_seq` (all messages when `after_seq` is absent). The cursor for the next page is the last `seq` returned. `done = 1` when no live message with a greater `seq` remained when the page was built; `done = 0` otherwise (including when stopped early by `limit`, the frame budget, or the per-page lock examination cap).
  - **Fields:**
    - `state`: `1` = waiting (a consumer could receive it now, including an in-flight entry whose visibility lease has already elapsed and whose maximum wait has not), `2` = in flight (visibility lease running, or pinned by a committing durable `QueueAck`).
    - `attempts`: deliveries so far, as the service counts them.
    - `age_ms`: how long the message has waited on the answering node, under the same rule as `QueueStats`'s `oldest_queued_age_ms` (measured since put/replay/restore on this node; restarts when a member rebuilds the queue; `0` on backwards clock step or past 2^31 ms; absent when the node cannot say).
    - `expire_at_ms`: absolute maximum-wait expiry timestamp (`0` = no limit).
    - `visible_at_ms` and `consumer_id`: visibility deadline and consumer id when `state == 2` (`0` and empty string otherwise).
    - `body_len`: full payload byte length. `preview`: first `min(preview_bytes, body_len)` bytes; spilled bodies are read by range (`BlobStore::get_range`) after releasing the queue lock, never whole.
  - **Maxima and frame cap:** `limit == 0` uses the server maximum `MAX_QUEUE_PEEK_LIMIT` (`200`); larger values are clamped to `200`. `preview_bytes` is clamped to `MAX_QUEUE_PEEK_PREVIEW_BYTES` (`4096`). If adding the next message would exceed `MAX_DATA_FRAME_LEN` (16 MiB), the page stops early with `done = 0` (if the first message alone exceeds the frame limit, the server answers `InvalidFrame`).
  - **Unswept expiry and non-interference:** on a leader or standalone node, a message whose maximum wait has elapsed (`expire_at_ms <= T`) and which is waiting (or whose visibility lease has also elapsed) is neither returned nor counted in `queued`/`in_flight`, even if no expiry sweep has run yet (followers under `FLAG_STALE_OK` do not evaluate local clock expiry; see below). `QueuePeek` sweeps nothing, expires nothing, writes no WAL or Raft record, touches no counter or timer, and changes no structure read by consumers or the expiry sweep.
  - **Guarantees:** across a cursor walk, every message that stays in the queue (waiting or in flight) for the whole walk is returned exactly once; a message put, acknowledged, or expired during the walk may or may not appear; none is returned twice. A consumer running after any number of peeks receives the exact same messages, in the exact same order, with the exact same attempt counts, as without them.
  - **Work bounded under the lock:**
    - **Ascending suffix (`ready[front_unsorted..]`):** binary search (`O(log(ready.len() - front_unsorted))`) for the first entry with `seq > after_seq`.
    - **Out-of-order front (`ready[..front_unsorted]`):** no front index is maintained; every page does one direct `O(front_unsorted)` pass over the front keeping the `limit + 1` smallest live `seq > after_seq` in a bounded max-heap (`O(limit log limit)` sort, at most 201 entries, so `done` stays exact). A redelivered message that returns below the entry at the front keeps `ready` ascending and is not counted, which is the usual case: messages are delivered oldest first and a batch is returned highest `seq` first. Only a message that returns above one still waiting is counted, and every message returned to the front after it, until consumers drain the front and `front_unsorted` is back at `0`.
    - **In-flight (`in_flight`):** up to `256` entries (`PEEK_INDEX_BUILD_THRESHOLD`), one `O(in_flight.len())` pass keeping the `limit + 1` smallest live `seq > after_seq`. Above `256`, the first `QueuePeek` builds an on-demand `BTreeMap<u64, u64>` (`seq -> delivery_id`), and subsequent pages iterate `range((Excluded(after_seq), Unbounded))` in `O(log(in_flight) + limit)`.
    - **In-flight index lifetime and cost:** never allocated until a `QueuePeek` sees `in_flight.len() > 256` (queues nobody peeks pay no allocation and no `BTreeMap` updates). While the index exists, it holds one `(u64, u64)` entry per in-flight delivery and adds one `BTreeMap::insert` on `QueueGet` claim and one `BTreeMap::remove` on `QueueAck`/`QueueNack`/visibility expiry (`O(log(in_flight))`). It is dropped immediately when `in_flight` empties, on snapshot restore, or once `30_000 ms` (`PEEK_INDEX_IDLE_MS`) pass without a `QueuePeek` (checked on `tick`, `put`, `nack` and a multi-reader `get` that claims messages). A peek only moves the recorded peek time forward. If a check finds the clock more than one idle period before the recorded time, the idle period counts from that check; otherwise the index lives until the clock reaches the recorded time plus the idle period, which is at most two idle periods after the clock steps back and under three since the last peek.
    - **Merge cap, overdue counts, and I/O:** one lock hold examines at most `4096` candidate entries during the 3-way merge (`done = 0` when hit after selecting at least one message; if a contiguous run of `> 4096` dead entries immediately follows `after_seq`, the lock is released and re-acquired every `4096` entries so writers and consumers are not starved and the cursor still advances). Counting unswept overdue entries inspects only the overdue prefix of `wait_expirations` and `expirations`, once per page on its last lock hold: `O(1)` when nothing is overdue, otherwise proportional to the entries that are overdue and not yet swept (on a leader, what expired since the last 25 ms tick). A page that crosses a run of dead entries in several lock holds repeats the pass over the front on each. Payload bytes and spilled range reads run after releasing the lock.
    - **Worst cases (measured on a shared 32-core/64-thread x86-64 Linux host, `BENCHMARKS.md`):**
      - *Large redelivered front out of put order:* at `10,000` shuffled redelivered messages on a 1,000,000-message queue, idle page p50 is `45.6–69.5 µs` when warm (`332–386 µs` during shared-host scheduler pauses); at `100,000` shuffled redelivered messages, idle page p50 is `544.6–816.9 µs` (`p99` `723–1266 µs`) at `cursor = start` and `267.7–591.6 µs` at `middle`/`end`.
      - *First peek building the in-flight index:* at `100,000` in-flight messages, the first page that builds `in_flight_by_seq` takes `4.41–5.28 ms` (subsequent pages use the index; under 4P+4C traffic with 100,000 long-lease in-flight messages, a continuous viewer keeps throughput at `0.75x–0.87x` with viewer p50 `58.2–62.5 µs`).
      - *Mixed durable and non-durable put race (non-Raft `durable_default = false` queue):* if a non-durable `QueuePut` appends a higher `seq` while a durable `QueuePut` is syncing to the WAL, the late `commit_put_batch` expands `front_unsorted` to `ready.len()`, so subsequent pages scan that prefix directly until those pre-commit entries drain.
      - *Contiguous dead/unswept-expired wall:* bounded to `4096` candidate examinations per lock hold, yielding between holds.
  - **Followers (`FLAG_STALE_OK`):** served like `QueueStats` (leader after a `ReadIndex` round in Raft mode; `Global` objects forward to the home region; a follower refuses without `FLAG_STALE_OK` with `NotLeader` and serves from its applied state with `FLAG_STALE_OK`). Because delivery state (`in_flight`, `consumer_id`, `attempts`, `visible_at_ms`) stays on the leader only, a follower answering with `FLAG_STALE_OK` reports `in_flight = 0` and every retained message as `state = 1` (waiting) with `attempts = 0`, `visible_at_ms = 0`, empty `consumer_id`, and `age_ms` reset whenever it rebuilds from newly applied entries. A follower does not evaluate local clock expiry or visibility timeouts: every message still present in its applied state is returned and counted (matching `QueueStats` and `ObjectScan`) until the leader's ack or expire record is applied. (A deposed leader that has not yet replaced its live state from a snapshot reports any not-yet-acked, not-yet-expired leftover deliveries from its prior term as `state = 2`, matching its `QueueStats` `in_flight` count, and removes them when the new leader's ack or expire record is applied.)

### Dict (`0x03xx`)
- `0x0301` `DictGet`:
  - Req: `object_id: u64, count: u32` + `count * key: bytes`
  - Resp: `count: u32` + `count * (present: u8, [if present == 1: version: u64, value: bytes])`
- `0x0302` `DictPut`:
  - Req: `object_id: u64, count: u32` + `count * (key: bytes, value: bytes)`
  - Resp: `version: u64, written: u32`
- `0x0303` `DictDelete`:
  - Req: `object_id: u64, count: u32` + `count * key: bytes`
  - Resp: `deleted: u32, version: u64`
- `0x0304` `DictCas`:
  - Req: `object_id: u64, key: bytes, expected: opt_bytes, new_value: opt_bytes`
  - Resp: `swapped: u8, version: u64, current: opt_bytes`
- `0x0305` `DictKeys`:
  - Req: `object_id: u64, prefix: bytes, cursor: u64, limit: u32`
  - Resp: `next_cursor: u64, done: u8, total_len: u64, count: u32` + `count * key: bytes`
- `0x0306` `DictTx`:
  - Req: `object_id: u64, read_check_count: u32` + `read_check_count * (key: bytes, expected_version: u64)` (`0` = must be absent), `write_count: u32` + `write_count * (op: u8 /* 1=put, 2=del */, key: bytes, [if op==1: value: bytes])`
  - Resp: `committed: u8, new_version: u64` (or `TxConflict`)
- `0x0307` `DictLen`:
  - Req: `object_id: u64`
  - Resp: `len: u64`
- `0x0308` `DictClear`:
  - Req: `object_id: u64`
  - Resp: `cleared: u64, version: u64`
- `0x0309` `DictScan`:
  - Req: `object_id: u64, prefix: bytes, after_key: opt_bytes, limit: u32, preview_bytes: u32`
  - Resp: `done: u8, dict_version: u64, live_len: u64, count: u32` + `count * (key: bytes, version: u64, value_len: u64, preview: bytes)`
  - Returns live keys (no tombstones) starting with `prefix` and strictly greater than `after_key` in ascending byte order, up to `limit`. `done` is `1` when no matching live key remains after the last entry returned. `value_len` is the full byte length of the value; `preview` is its first `min(preview_bytes, value_len)` bytes (spilled values read only that prefix range via `BlobStore::get_range`). For encrypted dicts (`OBJ_FLAG_ENCRYPTED`), `preview` is always redacted to empty (`[]`) regardless of the requested `preview_bytes`, while `key`, `version`, and `value_len` (ciphertext length) remain available for listing.
  - **Maxima:** `limit = 0` selects the server maximum (`200`), and values above `200` are clamped to `200`. `preview_bytes` is clamped to `4096` (`0` returns empty previews). A page that would exceed `MAX_DATA_FRAME_LEN` (16 MiB) stops early with `done = 0`.
  - **Walk guarantee:** across a walk starting with `after_key` absent and passing the last returned key as `after_key` on each next page until `done = 1`, every matching key that remains live for the entire walk is returned exactly once; a key written or deleted during the walk may or may not be returned; no key is returned twice.
  - **Locking / cost / memory:** the first `DictScan` on a dict without an index builds a derived ordered `BTreeSet<Box<[u8]>>` of its live keys: one pass under the read lock copies live keys into a contiguous buffer, sorting and `BTreeSet` construction run outside any lock while concurrent key-set mutations are buffered in a delta log, and a brief write lock replays that delta and installs the index (if a snapshot restore races the build, or more than 500,000 key-set changes arrive during it, the index is built under the write lock instead). Later pages perform a range read from `max(prefix, after_key)` stopping at the first key without `prefix` under the read lock, examining at most `limit + 1` keys (only live keys are indexed, so tombstones are never scanned); spilled preview range reads run after releasing the read lock. While the index exists, mutations that add or remove a live key update it under the write lock (overwriting an existing live key does not touch it), and the periodic reaper drops it after `60 s` without a `DictScan` (deallocating outside the write lock). A scan only moves the recorded scan time forward. If a tick finds the clock more than one idle period before the recorded time, the idle period counts from that tick; otherwise the index lives until the clock reaches the recorded time plus the idle period, which is at most two idle periods after the clock steps back and under three since the last scan. The index is node-local derived state (never in the WAL, snapshots, or Raft; followers build and drop their own under `FLAG_STALE_OK`). While live, it holds a second copy of each live key: `16 B` fat pointer per slot inside `BTreeSet` nodes (~`28–40 B` per key including B-tree node fill and internal nodes) plus the key's heap allocation (`aligned(key.len())`, e.g. ~`32 B` for a 24-byte key under glibc malloc), roughly `60–72 B` per 24-byte live key (~`60–72 MiB` per 1,000,000 live keys).
- `0x030B` `DictDebit`:
  - Req: `object_id: u64, count: u32` (`count <= 4096`) + `count * (account_key: bytes, amount: i64, floor: i64, debit_id: u128, flags: u8)`
    - `account_key`: non-empty, `<= 4096` bytes.
    - `amount`: `> 0` debits, `< 0` credits/tops up, `0` queries/touches.
    - `floor`: minimum allowed balance for debits (typically `0`).
    - `debit_id`: `0` skips the idempotency log; non-zero keys exact-once deduplication by `(account_key, debit_id)`.
    - `flags`: bit `0` (`0x01` `SATURATING`) clamps debits that would drop below `floor` to `floor` (or leaves balance unchanged if already `<= floor`) instead of returning `Insufficient`; bit `1` (`0x02` `CREATE_IF_MISSING`) initializes an absent account as `(balance = 0, total_debited = 0)` instead of returning `Missing`. Unknown bits are rejected with `InvalidArgument`.
  - Resp: `version: u64, count: u32` + `count * (status: u8, deduplicated: u8, crossed_floor: u8, exhausted: u8, prev_balance: i64, new_balance: i64, actual_debited: i64, total_debited: u64)`
    - `status`: `0 = Applied`, `1 = Insufficient`, `2 = Missing`, `3 = Overflow`.
    - `crossed_floor`: `1` iff an applied debit transitioned `prev_balance > floor && new_balance <= floor` (one-shot preemption edge trigger).
    - `exhausted`: `1` iff the account exists after the item and `new_balance <= floor`.
  - **Canonical value encoding:** each account is stored directly as a normal 16-byte little-endian `Dict` value (`balance: i64` LE `||` `total_debited: u64` LE), so `DictGet`, `DictKeys`, `DictScan`, and `DictCas` interoperate on the same dictionary. If any existing key touched by a batch does not hold a 16-byte value, the entire batch fails atomically with `InvalidArgument` before any mutation or WAL append.
  - **Bounded idempotency ring:** only `Applied` outcomes with `debit_id != 0` are retained in a per-dict FIFO ring (default capacity `65_536`, lazily allocated so normal dicts pay zero overhead). `Missing`, `Insufficient`, and `Overflow` outcomes are not cached so retries after account creation or top-up succeed cleanly. The dedup ring is persisted in `RVDS` v5 snapshots and cleared by `DictClear`.

### Counter (`0x04xx`)

On a local WAL, a counter write refused before append is definite. On a counter that also accepts unlogged writes, a durable add, Regional set or matched Regional CAS answers `Timeout` if the live counter refuses it after append. Replay checks the entire WAL record against the recovered counter, without the unlogged state. Consecutive same-sign adds can share that record.

- `0x0401` `CounterAdd`:
  - Req: `object_id: u64, delta: i64`
  - Resp: `value: i64` on success. A bound violation or Regional tally overflow at validation gives `BoundViolated` or `InvalidArgument`, respectively.
- `0x0402` `CounterGet`:
  - Req: `object_id: u64`
  - Resp: `value: i64`
- `0x0403` `CounterSet`:
  - Req: `object_id: u64, value: i64`
  - Resp: `prev_value: i64, value: i64` on success. A Regional tally overflow follows the rule above.
- `0x0404` `CounterCas`:
  - Req: `object_id: u64, expected: i64, new_value: i64`
  - Resp: `swapped: u8, current_value: i64`. A mismatch returns `swapped = 0` before append. A match logs a set on the durable path.

### Lock / RLock / RWLock (`0x05xx`)
- `0x0501` `LockAcquire`:
  - Req: `object_id: u64, holder_id: str, mode: u8, ttl_ms: u64` (`0` = object default), `wait_ms: u32`
  - Resp: `fencing_token: u64, expires_at_ms: u64, reentrant_depth: u32` (or `LockContended`, at once when `wait_ms` is `0` and otherwise when it ran out; `Cancelled` if the lock goes away during the wait; `Timeout` as for any mutating request, sections 3 and 6, never for the wait having run out)
- `0x0502` `LockRelease`:
  - Req: `object_id: u64, holder_id: str, fencing_token: u64`
  - Resp: `remaining_depth: u32` (or `LockExpired` / `LockTaken` / `LockNotHeld`)
- `0x0503` `LockRenew`:
  - Req: `object_id: u64, holder_id: str, fencing_token: u64, ttl_ms: u64`
  - Resp: `fencing_token: u64, expires_at_ms: u64` (or `LockExpired` / `LockTaken` / `LockNotHeld`)
- `0x0504` `LockCheck`:
  - Req: `object_id: u64, holder_id: str, fencing_token: u64`
  - Resp: `fencing_token: u64, expires_at_ms: u64, reentrant_depth: u32, recall_pending: u8` (or `LockExpired` / `LockTaken` / `LockNotHeld`)

### Future (`0x06xx`)
- `0x0601` `FutureResolve`:
  - Req: `object_id: u64, write_token: u128, is_error: u8, error_code: u32, payload: bytes`
  - Resp: `resolved_at_ms: u64` (or `FutureAlreadyResolved` / `Unauthorized`)
- `0x0602` `FutureAwait`:
  - Req: `object_id: u64, read_token: u128, wait_ms: u32`
  - Resp: `resolved: u8, is_error: u8, error_code: u32, payload: bytes`
- `0x0603` `FutureSubscribe`:
  - Req: `object_id: u64, read_token: u128, subscriber_id: str, wait_ms: u32`
  - Resp: `delivered: u8, delivery_id: u64, is_error: u8, error_code: u32, payload: bytes`
- `0x0604` `FutureAckNotification`:
  - Req: `object_id: u64, delivery_id: u64`
  - Resp: `acked: u8`

### Replication & Cross-Region Sync (`0x07xx`)
- `0x0701` `SyncDictDelta`:
  - Req: `namespace: str, name: str, source_region_id: u32, entry_count: u32` + `entry_count * (key: bytes, deleted: u8, hlc_ms: u64, logical: u32, region_id: u32, value: bytes)`
  - Resp: `merged_count: u32`
- `0x0702` `SyncCounterDelta`:
  - Req: `namespace: str, name: str, source_region_id: u32, slot_count: u32` + `slot_count * (region_id: u32, pos: u64, neg: u64)`
  - Resp: `merged_value: i64`
- `0x0703`: reserved. It was `ReplicateLogBatch`, the hand-rolled regional replication RPC, removed in favour of Raft (section 6); servers now reject it as an unknown opcode with `InvalidFrame`.

## 6. Regional Replication (Raft)

Replication within a region runs on `rvisor_infra_log::raft` over its own `RVRF` peer protocol on a separate listener (`--raft-listen`); none of it is carried in `RVDT`. A server started with `--node-id` is one member of a Raft group:

- Mutating opcodes (`OpenSession`, `SessionOpenFenced`, `HeartbeatSession`, `CloseSession`, `CreateOrOpenObject`, `DeleteObject`, `RingAppend`, `QueuePut`, `QueueGet`, `QueueAck`, `QueueNack`, `DictPut`, `DictDelete`, `DictCas`, `DictTx`, `DictClear`, `DictDebit`, `CounterAdd`, `CounterSet`, `CounterCas`, `LockAcquire`, `LockRelease`, `LockRenew`, `FutureResolve`, `FutureSubscribe`, `FutureAckNotification`, `SyncDictDelta`, `SyncCounterDelta`) succeed only on the leader and are acknowledged after the entry is committed by a majority, with or without `FLAG_DURABLE`. The exception is queue delivery state: an un-acked `QueueGet` delivery and `QueueNack` stay on the leader, so after a failover un-acked messages are ready again (at-least-once).
- Writes to one object from several connections do not wait for one another to commit. `RingAppend`, `QueuePut`, `QueueAck`, a `QueueGet` that acknowledges in the same call, `DictPut`, `DictDelete` and `CounterAdd` on a counter without bounds take their places in the log one after another and commit together. Each is applied in log order and acknowledged after it is applied, so no request is answered before a request ahead of it on the same object has been applied. The other mutating opcodes on an object (`DictCas`, `DictTx`, `DictClear`, `DictDebit`, `CounterSet`, `CounterCas`, `CounterAdd` on a bounded counter, locks, futures) decide on the applied state: each waits for the writes ahead of it and commits alone. A read without `FLAG_STALE_OK` waits for the writes to its object that were submitted before it.
- Sessions are replicated. Each `HeartbeatSession` costs one quorum commit, and a heartbeat never shortens the current expiry. An ephemeral object is committed when it is created. It stays attached to its session across a failover, and the current leader reaps it when the session closes or lapses. Only a leader that has synced its term runs the reaper.
- Session expiry, standalone ephemeral TTLs, lock TTLs, and queue message `expire_at_ms` deadlines are absolute times on the wall clock of the leader that wrote them, and are compared against the current leader's wall clock. Clock skew between members shifts every deadline by that skew after a failover.
- A `QueueGet` that hands out a lease confirms its admission term with a leadership barrier before replying. If confirmation fails it gives the deliveries back to the issuing queue. On failed confirmation, a get that reaped a message reports `Timeout`. Otherwise it passes through the barrier's error, or reports `NotLeader` if the term comparison fails. If an ACK already holds a delivery pinned, a committed ACK removes the message and a failed ACK completes the giveback when it releases the pin. A giveback after the maximum wait counts as expiry at release (section 5).
- A message's put time, which `QueueStats` measures `oldest_queued_age_ms` from, is like delivery state: it stays on the node. A leader stamps a message when the put commits. A member that takes over builds its queues from the committed log and stamps every message with its own clock at that moment, so after a failover the age starts again from zero and under-reports until the messages queued before it are gone. A follower serving `QueueStats` under `FLAG_STALE_OK` restamps every message whenever it resyncs, so its age is about zero under a steady put stream: read the age from the leader without `FLAG_STALE_OK`.
- Versions: every member of a Raft group must run the same build. An older member cannot apply entries it does not know and diverges silently, so upgrade the whole group together. Wire protocol (`RVDT` v2), snapshots (`RVDS` v5), and local WAL files (`RVDW` v3) accept only their current versions and reject older versions (`RVDT` v1 is refused at `Hello`, `RVDS` v1 to v4 snapshots and `RVDW` v1/v2 WAL files are rejected on open/restore, and retired WAL command `4` is refused as an unknown command).
- Reads (`ListObjects`, `OpenObject`, `ObjectScan`, `RingFetch`, `RingSeek`, `RingStats`, `QueueStats`, `QueuePeek`, `DictGet`, `DictKeys`, `DictScan`, `DictLen`, `CounterGet`, `LockCheck`, `FutureAwait`) use a leadership barrier, satisfied by a valid leader lease or a quorum read. If a parked write still lacks a receipt, the read needs a fresh actor round even with a valid lease. A replicated adapter that cannot order the receipt against the read returns `Timeout`. The first request after a leader takes over a term also resyncs from the committed state. With `FLAG_STALE_OK` the leader skips the leadership barrier, and a follower serves the read from its local applied state; either may then be stale. A linearizable read can still answer `NotLeader` after computing its answer if the term it was admitted in no longer stands. For a read that moved a local ring cursor the answer is `Timeout` (section 3).
- Lock and future operations, object create and delete, and session open, heartbeat and close propose synchronously. A timed-out proposal can commit later. Before recovery an intervening request can succeed from state that the recovered leader subsequently reverses.
- A mutation that only observed local state confirms its answer with a leadership barrier and then compares its admission term with both the Raft term and the synchronized catalog term. The barrier passes through its own error, including `Timeout` or `Draining`. A failed term comparison gives `NotLeader`. Examples include a CAS mismatch, an empty queue get that reaped nothing, a counter bound rejection, and opening an already logged name. A local nack keeps its count after a successful barrier, even in a later term. Failure to confirm an unlogged effect gives `Timeout` (section 3).
- A refused `SyncCounterDelta` or `SyncDictDelta` may have created its object before the merge was refused. When the target object is busy with an in-flight or parked durable write, a logged `SyncDictDelta` or `SyncCounterDelta` (or an empty replicated `SyncCounterDelta`) answers `TxConflict` immediately instead of blocking; the regional sender keeps the object's dirty generation and retries on the next pass without counting the reply as lost connectivity. Both merges are idempotent.
- After the required barrier succeeds, a same-term recovery that temporarily clears the synchronized catalog term preserves a read or mutation handler's `InvalidArgument` or `InvalidFrame` validation error. A change in the Raft term still fences either status because it can depend on object state. A mutation handler's `Timeout` is final.
- A change of term in the forwarding region does not by itself invalidate a reply passed through from the object's home region. A forwarded mutation with a successful home reply still runs a local leadership barrier. Create-or-open and delete construct their replies locally.
- A follower answers those mutating opcodes, and those reads without `FLAG_STALE_OK`, with `NotLeader`; `GrantPresent` and grant-bearing cancellation also require the leader (section 11). `leader_addr` is the leader's client address as configured through `--raft-peer <id>=<raft>,<client>`, empty while no leader is known, or `node-<id>` when the leader's client address was not configured. The request was not applied, so a client may resend it to `leader_addr`.
- A `NotLeader` is a clean rejection. Any failure of a proposal after it reached Raft is reported as `Timeout`, because it may still commit. A dropped connection or `Timeout` after a non-idempotent request (`CounterAdd`, `RingAppend`, `QueuePut`, `LockAcquire`, ...) was sent is ambiguous: the write may have committed. Clients must not resend such a request blindly (section 3).
- Lock fencing tokens are part of the replicated state, so a grant after a leader change is fenced strictly above every grant before it. A lease that was live at failover stays held until it expires.
- Known gap:
  - **CRDT sync deltas.** `SyncDictDelta` and `SyncCounterDelta` are admitted by the leader like any other mutation and proposed to Raft for every object, `durable_default` or not; a follower answers `NotLeader`. A delta that changes nothing writes no record. Both are max-merge CRDTs, so a delta sent again merges to the same state.
  - **Ring reader cursors.** `RingFetch` and `RingSeek` are treated as reads (`is_replicated_read_opcode`), not Raft proposals, so server-stored reader cursors (`from_seq = u64::MAX`) live in the leader's memory and are not replicated. After a leader change, a reader relying on the stored cursor restarts from the earliest retained entry (`earliest_seq`). A reader needing a stable position across failover passes an explicit `from_seq`.

## 7. `RVRP` v2 mapping (`src/rpc.rs`, not served by the binary yet)

`DataRpcServer` serves the same payloads over `rvisor_rpc::RvrpServer`; the binary still speaks `RVDT` v2 (see `BENCHMARKS.md`, decision 4 of `docs/roadmap/data.md`).

- Transport: `RVRP` v2 `HELLO` handshake, then one unary call per stream: `OPEN | FLAG_HALF_CLOSE | FLAG_NO_META` carrying the request payload of section 5, answered by `DATA | FLAG_END_STREAM` (status `0`) carrying the response payload, or `END_STREAM` with an error.
- Method id: `0x1000 | opcode` (`rvisor_rpc::data_method_id`).
- Flags: `FLAG_DURABLE` → `RVRP` `0x08`, `FLAG_STALE_OK` → `RVRP` `0x10`. `FLAG_CANCEL` has no equivalent, and an `RVRP` `CANCEL` frame only stops a parked call that has not started yet. `CancelStream` (`target_stream_id` = the `RVRP` stream id) always runs inline and wakes the target once it is waiting; a cancel that overtakes a still-queued call is lost (open gap), and so is one aimed at a durable write held for a burst in the same read chunk: that write commits. An `RVRP` `CANCEL` of a held burst write does stop it.
- Errors: `END_STREAM.aux` carries the `RVRP` status (`InvalidFrame`/`InvalidArgument` → `InvalidArgument`, `Unauthorized` → `PermissionDenied`, `Timeout` → `DeadlineExceeded`, `InternalError` → `Internal`, the others by name, domain codes `256..=266`); `details` carries the section 3 error payload unchanged. The mapping is one-to-one for every status but `InvalidFrame`, so the outcomes of section 3 hold over `RVRP` too: `DeadlineExceeded` is unknown.
- Single frame only: a unary call opened without `FLAG_HALF_CLOSE` (request body in later `DATA` frames) is rejected with `InvalidArgument`. `RvrpServer` would run it on its own thread, outside the connection's order and `CancelStream` scope.
- Ordering: a connection executes its calls in order. Burst-eligible writes with `FLAG_DURABLE` on the wire wait on the connection thread and commit together at the end of their read chunk, before any later call on the connection runs; a burst shares one `fdatasync` at best, and takes more when it reaches 64 writes or 4 MiB, when the chunk is cut (`PING`, reply-buffer cap), or when it holds writes the burst path runs one by one. Those one-by-one writes, including a durable write to a remote `Global` object, run on the connection thread, as in `RVDT`. Other calls that may block run on a per-connection worker; once one is queued, later calls on that connection queue behind it. Replies may arrive in any order; clients match them by stream id.

## 8. Shutdown

SIGTERM or SIGINT to the `rvisor-infra-data` binary starts a drain bounded by `--shutdown-timeout-ms` (default 3000). The handlers are installed before the address is published (`--addr-file`, stdout), so a signal sent as soon as the address is known is a drain too.

- `Draining` means one thing: this server is shutting down, and the request it answers was not applied. A client may send the request again to another member, non-idempotent requests included. A client told `Draining`, or whose connect to a member is refused, should leave that member's `NotLeader` hints alone for about a second: until the election ends, the other members keep naming it. The only other source is a member whose Raft node has stopped on its own, which is as good as gone too. A `LockAcquire` whose lock goes away while it waits answers `Cancelled`, not `Draining`.
- From the signal on, a request that has not started executing is answered `Draining`, `Ping` and `Hello` included: a liveness probe during the drain learns that this member is going away. A request already executing is completed and answered as usual.
- Waits are woken: a parked `RingFetch`, `QueueGet` or `FutureAwait` answers as if its wait had run out (no items, not resolved), and a waiting `LockAcquire` answers `Draining`.
- Once the last request a connection executes is answered, the server sends a frame with status `Draining`, opcode `Ping` and stream id `0`, unsolicited. A client that has a request outstanding on that connection takes it as the answer: that request did not run. The frames that follow on that connection are stale, so the client closes it (the Rust `DataClient` does, and refuses later calls on it with `Draining` without sending them). Frames the client still sends are answered `Draining` on their own stream ids until it has been quiet for 50 ms (at most 1 s), then the connection is closed. At the start of the drain the server takes every connection already in its listen backlog (each gets the stream-0 frame and the same refusals) and closes the listener, so a connect after that is refused (`ECONNREFUSED`) before anything is sent.
- A client can still see its connection reset, with unread data on the server side, in these cases. In each the stream-0 frame was sent before the reset, so nothing the client sent after the last answer it read was applied:
  - it is still sending when the 1 s refusal limit is reached;
  - it had sent only part of a frame header when the connection noticed the stop.
- One reset comes without the stream-0 frame: a connect that the kernel completes in the instant between the server's last `accept` and the listener's close at the start of the drain is reset by the kernel. The server never saw that connection, so nothing it sent was applied, but the client cannot tell this from a crash.
- A connection still open at the timeout is reset when the process exits. Typically it belongs to a client that does not read its answers, which can lose the answer to a request that did run. On a forced exit (below) every open connection is reset, and a request executing then ends with an unknown outcome.
- In Raft mode (section 6) a member stops its Raft node once no connection is dispatching a request and the session reaper has stopped, so no proposal is cut off by the stop. A connection blocked writing to a client that does not read, or waiting for a request, does not hold the stop. A line on stderr says how far into the drain the Raft node was stopped. If requests are still dispatching at the timeout, the node is stopped anyway, those requests may end with an unknown outcome, and one more line on stderr says how many there were, their opcodes and how long the stop waited. A leader does not hand leadership over: the other members elect a successor after their election timeout, and until then they answer `NotLeader` naming the stopping leader, which refuses the connect, or answers `Draining` on a connection that is still open. Sessions are not tied to connections, so a member's restart does not close a session or delete its ephemeral objects; a client heartbeats them through another member.
- The WAL is synced (`fdatasync`) before the process exits. In `buffered` mode each record is written to the WAL file before the write is acknowledged, so no process exit loses an acknowledged write, a SIGKILL included. Only a host crash before the kernel writes the page cache back loses one, at any moment, and the final sync of a clean stop rules that out for every write before it. With `fdatasync` an acknowledgement already waits for the disk. The exit status is `0` when every connection has closed in time.
- When connections are still open at the timeout (a client that does not read, for example), the server syncs the WAL anyway and exits `1`; a request still executing then may end with an unknown outcome. One second after the timeout, or on a second signal, the process exits `1` at once (a forced exit), without the final sync.
- A supervisor's grace between SIGTERM and SIGKILL must therefore exceed `--shutdown-timeout-ms` plus one second for the final sync to be certain.

## 9. Blob GC roots (`BlobRoots`)

A value larger than `--blob-spill-threshold` is written to the blob store (`--blob-dir`) and the state keeps its id. A collector that sweeps that store, such as the registry's `GarbageCollector`, must treat those ids as roots. `BlobRoots` lists them: the ids that Dict values, Ring and Queue entries (queued and in flight) and Future results reference in this server's state at the moment the page is built.

- **Not safe on a shared directory yet.** Until issue 484 is fixed, a `LocalDirStore` directory is unsafe whenever more than one `LocalDirStore` instance writes or deletes in it: a conditional delete through one instance is not atomic against a rename of the same id through another, so a sweep can delete a blob that a put has just written again and the state references. `BlobRoots` alone does not make such a layout safe. Safe today only when the collector and every data-service writer use one store instance, in one process.
- **Paging:** the collector starts from `after` = all zero, then sends the last id of each page until `done = 1`. Pages are built independently. An id that stays referenced the whole time appears exactly once; an id that is dropped or first referenced during the walk may or may not appear. The client rejects a page that is not strictly ascending above `after` or longer than the limit, and a walk longer than the caller's cap (`blob_roots(max_total)`, default `DEFAULT_MAX_BLOB_ROOTS_TOTAL` = 2^24 ids), with `InvalidFrame`.
- **Cost:** each page walks every object's state and builds the whole root set, then keeps the 65536 smallest ids above `after`. A walk over N roots costs `ceil(N / 65536)` such passes, about `N^2 / 65536` id visits, and allocates about 33 bytes per root per page. It runs inline on the connection.
- **New blobs:** a value is written to the store before the state references it (and, for durable writes, before the WAL record naming it is committed), so a walk may miss a blob that is in the store. The collector must spare blobs younger than its grace period, as the registry's `GcConfig::grace_period_g_ms` does. A put of an existing id rewrites the blob and refreshes its timestamp, so a value that reuses an old blob is younger than the grace period once the put returns. A conditional delete that read the old version before that put fails with `VersionMismatch` only if the store makes the delete atomic against the put; `LocalDirStore` does so within one instance only (issue 484).
- **Failure:** a collector that cannot finish the walk on every member must not delete anything.
- **Raft:** `BlobRoots` is not leader-checked. Every member answers from its own applied state, so the collector asks every member that writes to the store and takes the union. A member that is behind lists the blobs its state still references, which its `FLAG_STALE_OK` reads need. Raft entries and snapshots carry spilled values inline, and a member writes each value to the store again when it applies one, so anything it references after catching up or restarting is fresh. Every member is a writer, so on a `LocalDirStore` directory the group is safe today only if all members and the collector share one store instance in one process (see the first bullet); members in separate processes on one directory are not, until issue 484 is fixed.
- **Operator requirements:**
  - The collector's member list is static: it must name every data-service process that writes to the store, including learners and members added later. A writer missing from the list is not protected, and fail-closed does not cover it.
  - The grace period must exceed the longest time from a blob write to the reference being applied (the WAL commit, or the Raft proposal and apply). Nothing enforces that bound: a write that stalls longer is not rewritten.
  - The collector's cap on one walk must exceed the live spilled values of every member. A member that references more blobs than the cap makes every mark fail closed, so nothing in the store is collected until the cap is raised.
- **Access:** on an mTLS listener `BlobRoots` answers only an `api` identity and peer data nodes (section 10). On a listener without TLS, and over `RVRP` (method `0x100A`), it answers anyone who can connect. It reveals the content hash of every spilled value, including Future results that otherwise need a `read_token`, so it confirms a guessed value of more than the spill threshold, and anyone who can also read the blob store by id gets the bytes. Only the collector may call it, and the data service's listener must not be reachable by tenants. The network path between the collector and the members must be trusted too: the client cannot detect an omission, so a member or anyone on the path who answers `done = 1` with a subset gets live blobs deleted.

## 10. Namespace Authorization (mTLS)

A listener without TLS (plaintext TCP or Unix domain socket) carries no peer identity and applies no role check; the state rules for reserved namespaces below still apply to every caller.

On a TLS 1.3 mTLS listener, each connection keeps the verified SPIFFE identity presented at the handshake. A peer presenting `SvidRole::Log` on the configured data shard (`--tls-shard`, default `"data"` in the binary) in the verified trust domain is a peer data node (cross-region sync and `Global` forwarding) and is allowed every opcode on every namespace. Every other peer is classified by its SPIFFE role:

- **Reserved namespaces (`rvisor.*`):**
  - `api`: every opcode.
  - `autoscaler`: pure read opcodes only (`ListObjects`, `OpenObject`, `ObjectScan`, `RingFetch` with an empty `reader_id`, `RingStats`, `QueueStats`, `QueuePeek`, `DictGet`, `DictKeys`, `DictScan`, `DictLen`, `CounterGet`, `LockCheck`, `FutureAwait`). `RingSeek` and `RingFetch` with a non-empty `reader_id` mutate server-stored reader cursors and count as modifying, so `autoscaler` is refused with `Unauthorized` on both.
  - every other role (`worker`, `switch`, `edge`, `scheduler`, non-data `log`, `membership`): refused.
- **All other namespaces:** allowed for every admitted role.
- **State rules in reserved namespaces (every caller, after the role rule):**
  - `CreateOrOpenObject` with an empty `name` (an ephemeral object, whether attached to a `session_id` or standalone with `session_id = 0`) in a namespace starting with `rvisor.` is refused with `InvalidArgument` (status `2`), including for callers without TLS and peer data nodes.
  - `LockAcquire` on a lock (`Lock`, `RLock`, or `RWLock`) in a reserved namespace with a session-bound `holder_id` (`"session:<id>"` or `"session:<id>:<suffix>"`) is refused with `InvalidArgument` (status `2`), including for callers without TLS and peer data nodes.
  - Because neither ephemeral objects nor session-bound locks can exist in a reserved namespace, no session ever owns reserved state.
- **Refusal and non-existence:** calls that carry a namespace (`CreateOrOpenObject`, `OpenObject`, `ObjectScan`, `ListObjects` with a reserved namespace) and modifying calls by `autoscaler` against a reserved `object_id` (including `RingSeek`, `RingFetch` with a non-empty `reader_id`, and `DeleteObject`) return status `12` (`Unauthorized`, not applied) naming the role and that the namespace is reserved, without echoing any object name. Callers without read access to reserved namespaces (`worker`, etc.) receive the same answer as for a missing id on `object_id` lookups (`NotFound`, status `3`, before kind checks or waits), `deleted = 0` on `DeleteObject`, and have reserved objects omitted from `ListObjects("")` (with counts adjusted), so guessing sequential ids does not reveal whether a reserved object exists. In Raft mode, refusals happen on the leader before any proposal (leaving commit index and last log index unchanged). Followers answer `NotLeader` for the section 6 replicated mutating opcodes and non-`FLAG_STALE_OK` replicated reads regardless of caller role, and enforce the same role rule on `FLAG_STALE_OK` reads.
- **Cross-region CRDT sync (`SyncDictDelta`, `SyncCounterDelta`):** on an mTLS listener, `SyncDictDelta` and `SyncCounterDelta` are permitted **only** for peer data nodes (`SvidRole::Log` on the configured data shard in the verified trust domain) across every namespace (both `rvisor.*` and ordinary namespaces). Every other SPIFFE role (including `api`, `autoscaler`, `worker`, `switch`, `edge`, `scheduler`, non-data `log`, and `membership`) and every job grant is refused with status `12` (`Unauthorized`) before any object creation or catalog mutation. Unauthenticated listeners (without TLS) continue to allow both opcodes.
- **`BlobRoots`** (section 9) lists content hashes for every namespace, so on an mTLS listener it answers only `api` (the identity the registry's collector presents) and peer data nodes; every other role gets `Unauthorized`.
- **Session lifecycle opcodes (`OpenSession`, `SessionOpenFenced`, `HeartbeatSession`, `CloseSession`):** on an mTLS listener, session lifecycle opcodes are permitted only for `api`, `worker`, `scheduler`, and peer data nodes (`SvidRole::Log` on the configured data shard). Read-only or non-session roles (`autoscaler`, `edge`, `switch`, non-data `log`, `membership`) and job grants are refused with status `12` (`Unauthorized`). Unauthenticated listeners (without TLS) continue to allow session opcodes.
- **Not covered:**
  - Among the session-permitted roles (`api`, `worker`, `scheduler`, peer data nodes), any caller that knows a session id can heartbeat or close it, and `SessionOpenFenced` at a higher epoch revokes a job's earlier sessions. This is safe for reserved namespaces because they admit no ephemeral objects and no session-bound lock holders.
  - The `RVRP` handler (`DataRpcHandler`, section 7) carries no peer identity (`Caller::None`), so it must not be served on a listener that tenants or workers can reach.
  - Object and session ids come from shared monotonic counters across all namespaces, so a caller that creates objects or opens sessions can tell how many were created in between, though not where or what.
  - A peer data node (`SvidRole::Log` on the configured data shard) from any region in the trust domain is trusted in full, and `--tls-shard` must not be a shard name used by another `log`-role service (such as `rvisor-infra-log` or `rvisor-infra-volume`).
  - A library user of `DataServer::bind_tcp_tls` gets no data-node peers by default (every `SvidRole::Log` peer is treated as `Caller::Role(Log)` and refused on reserved namespaces) unless it calls `with_tls_peer_identity`.
  - Roles are admitted at the TLS handshake by `--tls-client-roles` as before; the rules in this section apply after handshake admission.

## 11. Job Grants

A node started with `--data-grant-keys <file>` (one `<kid>:<64 hex>` Ed25519 public key per line; requires `--tls-*`) holds a `worker` peer to the grants of the jobs it acts for. Without the flag nothing in this section applies and `GrantPresent` answers `InvalidArgument` to a `worker` peer and `Unauthorized` to any other.

- **Presenting.** A `worker` peer sends `GrantPresent` with the signed bytes. The node refuses with `InvalidArgument` bytes that do not decode (unknown version, trailing bytes, entries out of order), and with `Unauthorized` an unknown `kid`, a signature that does not verify, a grant past `not_after_unix_ms` on the node's clock, an `audience` other than `<--tls-trust-domain>/<--tls-shard>`, and a namespace that starts with `rvisor.`. Any other peer is refused with `Unauthorized`. The answer is a handle, an index local to the connection.
  - A grant presented again for a job the connection already holds a grant for takes that handle when its `(incarnation, epoch)` is not lower, and is refused with `FencingTokenStale` when it is. A connection holds at most 4,096 grants. At capacity a different job is refused before admission can change its fence. Setting `FLAG_GRANT` on `GrantPresent` returns `InvalidFrame`.
  - **The holder.** A grant names the worker it was issued to: `holder` is that worker's SPIFFE URI with its trust domain (`rvisor-protocol`, `RVDG` version 2). The node compares it byte for byte with the URI of the verified peer certificate of the connection that presents it, and refuses with `Unauthorized` when they differ, before the fence is read or raised. So a grant is of no use to another worker, in the same region or with the same id in another, and the comparison is with the identity and not the certificate: the holder presents the same bytes again on a connection made with its next certificate.
  - **The fence.** A grant whose `(incarnation, epoch)` is below its job's fence (`SessionOpenFenced`, section 2) is refused with `FencingTokenStale`. One above it raises the fence before the handle is answered: the raise is committed like a fenced open (on the leader only in a Raft group, so a follower answers `NotLeader`), and it revokes the job's sessions below it. One equal to it commits nothing. Every presentation in a Raft group, including an equal pair, goes to the leader. A follower replies `NotLeader` with the leader address when known. After syncing for its term, the leader needs a valid lease or a successful ReadIndex before comparing the fence.
  - The grant's `worker_id` is not compared with the peer yet: a worker's SVID names its instance, not its worker id (#2116).
- **Using.** A request under a grant sets `FLAG_GRANT` and appends the handle to its payload. An unknown handle is `Unauthorized`. At dispatch the node checks expiry on its own clock. The grant is live through `not_after_unix_ms`, with no allowance after it.
- **Across regions.** If a request under a grant would be forwarded to another region, the proxy returns `Unauthorized` and names the home region before sending a frame. This includes reads. The home region cannot yet verify the job's grant and placement. Previously, a forwarded strong read such as `CounterGet` reached the home with `FLAG_GRANT` but without the connection-local handle, and the home returned `Unauthorized` for an unknown handle.
- **What a grant allows.** An operation on an object needs an entry `(object_id, kind)` whose `kind` is the object's kind and whose object is in the grant's `namespace`. Without one the request answers `NotFound`, exactly as for an id that does not exist (`DeleteObject` answers `removed = 0`). With one, it needs the operation's bit, or it answers `Unauthorized`:

  | bit | opcodes |
  |---|---|
  | 0 | `RingFetch`, `RingSeek`, `QueueGet`, `QueueAck`, `QueueNack`, `QueuePeek`, `DictGet`, `DictKeys`, `DictScan`, `DictLen`, `CounterGet`, `LockCheck`, `FutureAwait`, `FutureSubscribe`, `FutureAckNotification` |
  | 1 | `RingAppend`, `QueuePut`, `DictPut`, `DictDelete`, `DictCas`, `DictTx`, `DictClear`, `DictDebit`, `CounterAdd`, `CounterSet`, `CounterCas`, `LockAcquire`, `LockRelease`, `LockRenew`, `FutureResolve` |
  | 0 or 1 | `RingStats`, `QueueStats` |
  | 2 | `DeleteObject` |

  - `CreateOrOpenObject` with a name and `OpenObject` answer the id of an object the grant names, with any bit, and `NotFound` for every other name; under a grant neither creates. `CreateOrOpenObject` without a name is `Unauthorized`. A `Future`'s write token is answered only with bit 1.
  - `Hello` and `Ping` are connection housekeeping. With a recognized, unexpired handle they work across a placement change. `Hello` returns the negotiated version, region, server id and maximum frame size. `Ping` returns the caller's nonce and the node's clock. Neither accesses objects.
  - `CancelStream` needs no object entry. It returns a boolean, wakes waiters and removes asynchronous Ring waiters for the target stream on the same connection. With `FLAG_GRANT` it requires a current handle, including when cancellation is requested with `FLAG_CANCEL`.
  - Refused under any grant with `Unauthorized`: `OpenSession`, `SessionOpenFenced`, `HeartbeatSession`, `CloseSession`, `ListObjects`, `ObjectScan`, `BlobRoots`, `SyncDictDelta`, `SyncCounterDelta`.
- **The superseded placement.** Once the service has checked the handle, expiry and opcode permission, it compares the placement with the job fence for every operation except `Hello` and `Ping`. A lower placement is refused with `FencingTokenStale`. A follower can answer an explicitly stale read using its local committed state. On the log that holds the job fence, a logged job mutation checks expiry and compares its placement again under the job's ordering lock when it hands a record to the log, and in Raft mode pins its proposal to the term it was admitted in so a proposal paused across loss and reacquisition of leadership is rejected rather than appending in a later term. If a fence-raise append ends in an ambiguous `Timeout`, the member raises its local serving fence and marks it unconfirmed before returning `Timeout`: lower placements are refused immediately, while a retry of the same placement still proposes the raise record before succeeding. A write already ordered before the raise can deliver its reply afterwards. Its writer may also still be applying it in memory when the raise is answered: after its sync with local group commit, after its commit on a replicated log. A request under a grant therefore waits, the first time it reaches an object after its job's fence rose on this node, until every record the log took for that object before the raise has been applied, so the new placement's first read sees them. A caller without a grant does not wait. When a local change writes no record, the service checks the grant at the change, under the primitive's lock (the catalog lock for an unlogged deletion). This includes ring cursor updates, queue removals and visibility claims, even an explicit-acknowledge claim with `FLAG_DURABLE`.
- **Completing a wait.** The thread serving a waiting lock acquire or queue get must still hold a live, current grant to grant the lock, remove a message or claim it for later acknowledgement. A producer, release or reaper wakes the waiters. A refused waiter takes nothing, so another caller can acquire the lock or receive the message immediately. A ring fetch checks after waiting and before advancing a named cursor after blob I/O. A waiting future await or subscription checks before returning its result. At dispatch, WAL handoff, an unlogged change and wait completion, expiry answers `Unauthorized` and a superseded placement answers `FencingTokenStale`. The node counts one refusal for the reason it returns.
- **A worker without a grant.** On a node with grant keys, a `worker` peer's request without `FLAG_GRANT` is refused with `Unauthorized` unless it is `Hello`, `Ping`, `CancelStream` or `GrantPresent`. Other roles are unaffected, and so is a listener without TLS, where no grant can be presented.
- **Limits of this version.** Sessions and unnamed objects cannot be opened or created under a grant (`OpenSession`, `SessionOpenFenced`, `HeartbeatSession`, `CloseSession` are refused with `Unauthorized`), though a `LockAcquire` under a grant can still pass a `holder_id` naming an externally opened session. Nothing but a higher grant or a fenced session for the job revokes a grant before its expiry. The node counts the presentations and requests it refused for an expired grant and for a fenced one (`DataService::grant_refusals`); nothing answers them over the wire yet. A frame with `FLAG_GRANT` is never batched into a durable burst.

## 12. Durability (`durable_default` vs Raft) and Worker-Local SHM Relay Semantics

### `durable_default = false` vs Raft-mode `FLAG_DURABLE` override

- **Standalone (non-Raft) server:** An object's effective durability default is `req.durable_default || req.kind.always_durable()` (Locks and Futures are always durable). For other primitives (`Ring`, `Queue`, `Dict`, `Counter`), a mutation is persisted through the local WAL when `FLAG_DURABLE` is set on the request frame **or** `durable_default = true` on the object; when both are `false`, mutations apply directly in memory without waiting for local WAL `fdatasync`.
- **Raft-replicated server (`--node-id`):** Replicated mutating opcodes commit through Raft quorum **regardless** of `durable_default` or whether `FLAG_DURABLE` is set on the frame (`durable_flag = (flags & FLAG_DURABLE) != 0 || log.is_replicated()`). Setting `durable_default = false` on an object in Raft mode does not bypass Raft replication or quorum commit. The only exceptions are leader-local states that are intentionally not replicated through Raft (section 6): un-acked `QueueGet` delivery leases and `QueueNack` (at-least-once redelivery on failover), `QueueStats` put timestamps (`oldest_queued_age_ms`), and server-stored `RingFetch`/`RingSeek` reader cursors (`from_seq = u64::MAX`).

### Worker-local SHM relay (`rvisor-warden-data::WorkerRelayDataFile`) vs regional `RVDT` v2

When a sandbox opens `/run/rvisor/data` backed by `WorkerRelayDataFile`, non-local primitives (`Dict`, `Counter`, `Lock`, `Future`, durable/regional objects, and any opcode routed to the regional service) are forwarded as raw `RVDT` v2 frames to `rvisor-infra-data` with full upstream semantics. For same-worker `Ring` and `Queue` objects served directly over `rvisor_ring::RingPair` shared memory by `WorkerDataDaemon`, the following intentional local-SHM boundary divergences apply:

- **`wait_ms`:** Parsed for wire compatibility and ignored on local `RingFetch` and `QueueGet`; local SHM calls execute synchronously and never long-poll (upstream-forwarded calls honor `wait_ms`).
- **`FLAG_CANCEL`:** Accepted in the frame flag mask and ignored for local SHM calls, which complete immediately without an in-flight server wait (upstream-forwarded calls honor `FLAG_CANCEL`).
- **`RingFetch` (`from_seq` and cursors):** Reader cursors for local rings live in `WorkerDataDaemon` rather than upstream `rvisor-infra-data`; passing an explicit `from_seq > tail_seq` (`from_seq != u64::MAX`) returns `InvalidArgument` rather than returning an empty batch or waiting.
- **`QueuePut` `max_wait_ms`:** Non-zero `max_wait_ms` is rejected with `InvalidArgument` on the local SHM fast path (supported on upstream `rvisor-infra-data`).
- **`CreateOrOpenObject` `created` bit:** Reflects per-sandbox grant tracking (whether this sandbox had opened the object) rather than daemon-wide creation.
