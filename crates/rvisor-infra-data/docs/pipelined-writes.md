# Pipelined Durable Writes per Object

This note designs pipelined durable writes for `rvisor-infra-data` in both replicated Raft mode and single-node `fdatasync` WAL mode. The durability and acknowledgment boundary does not change: a durable write returns `Ok` to its client only after its Raft quorum commit (with each member's `fdatasync` intact) or local WAL `fdatasync`, and mutations to one object still apply to in-memory state in exact log order. Pipelined paths hold `ObjectEntry::durable_gate` during preparation and submission. A pipelined writer reserves an ordered apply slot before submitting to the actor and releases the gate before waiting for the commit. Serial counter and dict writes use the same reservation and keep the gate through the wait. Their regional merge operations also use this path.

### Operations outside the pipeline

Lock and future operations, object create and delete, and session open (including fenced open), heartbeat and close still propose synchronously. If a proposal times out and later commits, the leader can answer an intervening request from state that recovery later reverses. In a three-voter test, resolving a future to `one` timed out and then committed. The same leader accepted a second resolve to `two` and returned `two` to a reader. After transfer the next leader returned `one`, the first resolution in the log. This remains part of #1991. Concurrent session-bound create and close, and renewal after a tick selects an expired session, are tracked in #2184.

---

## 1. Inventory of `durable_gate` and Log-Commit Sites

All references below are in `crates/rvisor-infra-data/src/service.rs` unless noted.

### 1.1 Durable Write Paths

| # | Function | Operation | Reads under gate to validate / build WAL | Applies after commit | Class & Disposition |
|---:|---|---|---|---|---|
| 1 | `flush_queue_expired_seqs` | Reaper expiry flush (`WAL_CMD_QUEUE_EXPIRE_SEQS`) | `queue.try_claim_pending_expired_seqs(...)` (claims at most one in-flight expiry flush at a time) | `queue.commit_expire_seqs_and_unclaim(&seqs)` | **Class 2** (guarded by `expire_flush_in_flight`). Pipelined in both modes; does not stall active queue writers across a commit, except in the wait that follows a refusal (section 2.2). |
| 2 | `commit_ordered_durable_prefixed` (replicated branch) | Shared helper for `RingAppend`, `DictPut` and `DictDelete` | None beyond `ensure_object_logged` | Caller closure (`ring.append_batch`, `dict.put_batch`, `dict.delete_batch`) | **Class 1**. Unified with site #3 onto one pipelined path for both Raft and local WAL. |
| 3 | `commit_ordered_durable_prefixed` (local WAL branch) | Same as #2 | Same as #2 | Same as #2 | **Class 1**. Already pipelined on local `WalFdatasyncGroupCommit`; unified with #2. |
| 4 | `enqueue_same_object_burst_run` (queue encode branch) | Local-WAL single-connection burst (`QueuePut` + optional `QueueExpire`) | `queue.reserve_put`, guarded `try_claim_pending_expired_seqs` | `queue.commit_put_batch`, `queue.commit_expire_seqs_and_unclaim` | **Class 1 / 2** (local WAL only, `is_durable_burst_candidate` returns `false` in Raft mode). Already pipelined; adopts the expiry-flush guard so burst puts and concurrent single-frame queue ops do not duplicate expiry records. |
| 5 | `enqueue_same_object_burst_run` (non-queue branch) | Local-WAL single-connection burst (`CounterAdd`, `DictPut`, `DictDelete`, `RingAppend`) | None beyond `ensure_object_logged` | `counter.add`, `dict.put_batch`, `dict.delete_batch`, `ring.append_batch` | **Class 1** (local WAL only). Already pipelined. |
| 6 | `handle_queue_put_owned` | `QueuePut` (`WAL_CMD_QUEUE_PUT_V2`, wrapped in `WAL_CMD_QUEUE_WITH_EXPIRY` when needed) | `queue.reserve_put` (monotonically advances `next_seq` and computes `expire_at_ms`), guarded `try_claim_pending_expired_seqs` | `queue.commit_put_batch`, optional `queue.commit_expire_seqs_and_unclaim` | **Class 1** (reserved sequence numbers). Pipelined in both Raft and local WAL modes. |
| 7 | `handle_queue_get` (`fast_acked && durable`) | One-call `QueueGet` (`single_reader` or `auto_ack`; `WAL_CMD_QUEUE_ACK_SEQS`, wrapped in `WAL_CMD_QUEUE_WITH_EXPIRY` when needed) | `queue.peek_fast_path_into_writer` (pins selected sequences in `pinned_ready_seqs`, removing their `wait_expirations`), guarded `try_claim_pending_expired_seqs` | `queue.commit_fast_path_seqs` (unpins and pops from `ready`), optional `commit_expire_seqs_and_unclaim` | **Class 2** (disjoint sequences pinned via `OwnedFastPathPin`). Pipelined in both Raft and local WAL modes. A get checks for pending applies under the gate before peeking. If it saw any and the peek finds nothing, it releases the gate, waits for in-flight applies once, and peeks again: at once when it has no wait, and at its deadline otherwise. |
| 8 | `handle_queue_ack` | `QueueAck` (`WAL_CMD_QUEUE_ACK_SEQS`, wrapped in `WAL_CMD_QUEUE_WITH_EXPIRY` when needed) | `queue.peek_ack_seqs` (pins matched `delivery_id`s in `pinned_in_flight_dids`, removing their `expirations`), guarded `try_claim_pending_expired_seqs` | `queue.commit_ack_dids_and_seqs_raw`, optional `commit_expire_seqs_and_unclaim` | **Class 2** (disjoint deliveries pinned via `OwnedAckPin`). Pipelined in both Raft and local WAL modes. An empty selection records whether it skipped a requested pin under the queue lock. If it did, the retry waits for overlapping pins to clear and selects again under the gate. A pin still outstanding at the proposal deadline yields `Timeout`. |
| 9 | `handle_dict_cas` | `DictCas` (`WAL_CMD_DICT_PUT` / `WAL_CMD_DICT_DELETE`) | `dict.preview_cas` against applied state | `dict.apply_cas_swap` | **Class 3**. Waits `pending_applies.wait_empty()` under `durable_gate` before `preview_cas`; holds gate across commit so conflicting CASes serialize strictly. |
| 10 | `handle_dict_tx` | `DictTx` (`WAL_CMD_DICT_TX`) | `dict.validate_tx` against applied key versions | `dict.apply_prepared_tx` | **Class 3**. Waits `pending_applies.wait_empty()` under `durable_gate`; holds gate across commit. |
| 11 | `handle_dict_clear` | `DictClear` (`WAL_CMD_DICT_CLEAR`) | `dict.is_empty()` / `dict.version()` to skip WAL when already empty | `dict.clear` | **Class 3**. Waits `pending_applies.wait_empty()` under `durable_gate`; holds gate across commit (rare admin/reset op; avoids no-op WAL records). |
| 12 | `handle_counter_add` (non-pipelined fallback) | Bounded or near-overflow `CounterAdd` (`WAL_CMD_COUNTER_ADD`) | `counter.validate_add(delta)` against applied bounds/overflow | `counter.add(delta)` | **Class 3**. Unbounded far-from-overflow `CounterAdd` (checked *under* `durable_gate` against current value, delta cap, and pending count to eliminate TOCTOU with `CounterSet` and concurrent overflow) uses the pipelined path in both Raft and local WAL modes; bounded or near-overflow falls back here with `pending_applies.wait_empty()` under gate. |
| 13 | `handle_counter_set` | `CounterSet` (`WAL_CMD_COUNTER_SET`) | `counter.validate_set(value)` against applied bounds/regional slot limits | `counter.set(value)` | **Class 3**. Waits `pending_applies.wait_empty()` under `durable_gate`; holds gate across commit (must see applied value for `prev` and regional diff, and fences pipelined `CounterAdd`s). |
| 14 | `handle_counter_cas` | `CounterCas` (`WAL_CMD_COUNTER_SET`) | `counter.preview_cas(expected, new_value)` against applied value | `counter.set(checked)` | **Class 3**. Waits `pending_applies.wait_empty()` under `durable_gate`; holds gate across commit. |
| 15 | `handle_lock_acquire` | `LockAcquire` (`WAL_CMD_LOCK_GRANT`) | `sessions.validate_active_session` (under `fenced_session_gate`), `lock.preview_acquire` | `lock.commit_acquire`, `sessions.attach_lock` | **Class 3**. Must observe exact applied grant/holder/fencing state and hold `fenced_session_gate`; locks never enqueue to `pending_applies`. Kept serial under gate. |
| 16 | `handle_lock_release` | `LockRelease` (`WAL_CMD_LOCK_RELEASE`) | `sessions.validate_active_session`, `lock.preview_release` | `lock.commit_release`, `sessions.detach_lock` | **Class 3**. Must observe applied grant and fencing token. Kept serial under gate. |
| 17 | `handle_lock_renew` | `LockRenew` (`WAL_CMD_LOCK_RENEW`) | `sessions.validate_active_session`, `lock.preview_renew` | `lock.commit_renew` | **Class 3**. Must observe applied grant and fencing token. Kept serial under gate. |
| 18 | `handle_future_resolve` | `FutureResolve` (`WAL_CMD_FUTURE_RESOLVE`) | `fut.validate_resolve(write_token)` (single-assignment check) | `fut.commit_resolve` (wakes waiters) | **Class 3**. Single-shot state transition; kept serial under gate. |
| 19 | `handle_future_subscribe` | `FutureSubscribe` (`WAL_CMD_FUTURE_SUBSCRIBE`) | `fut.plan_subscriber` (idempotent dedup by `subscriber_id`) | `fut.commit_subscriber` | **Class 3**. Must check applied subscriber table before proposing; kept serial under gate. |
| 20 | `handle_future_ack_notification` | `FutureAckNotification` (`WAL_CMD_FUTURE_ACK`) | `fut.can_ack_notification(delivery_id)` | `fut.ack_notification` | **Class 3**. Must check applied subscriber delivery state; kept serial under gate. |
| 21 | `handle_sync_dict_delta` | `SyncDictDelta` (`WAL_CMD_DICT_MERGE_DELTA`) | `dict.would_merge_any(&deltas)` to avoid redundant WAL writes | `dict.merge_delta` | **Class 3**. A durable-default or replicated dict drains earlier applies under the gate before deciding whether the merge needs a record. |
| 22 | `handle_sync_counter_delta` | `SyncCounterDelta` (`WAL_CMD_COUNTER_MERGE_DELTA`) | None (PN-Counter max-merge CRDT, unconditional) | `counter.merge_delta` | **Class 3**. A durable-default or replicated counter drains earlier applies under the gate before logging and applying a nonempty delta. |

### 1.2 Other `commit_wal_bytes` / `commit_wal_batch` / `commit_ordered_durable*` Callers

| Function | Caller of | Gate held? | Class & Disposition |
|---|---|---|---|
| `handle_ring_append_owned` | `commit_ordered_durable_prefixed` / `commit_ordered_durable` | Inside helper (#2/#3) | **Class 1**. Pipelined in both Raft and local WAL modes automatically via unified `commit_ordered_durable_prefixed`. |
| `handle_dict_put` | `commit_ordered_durable` | Inside helper (#2/#3) | **Class 1**. Pipelined in both modes automatically. |
| `handle_dict_delete` | `commit_ordered_durable` | Inside helper (#2/#3) | **Class 1**. Pipelined in both modes automatically. |
| `handle_counter_add` (fast path) | `enqueue_pipelined_under_gate` | In the counter handler (#12) | **Class 1**. Pipelined in both modes when unbounded and safely away from overflow. |
| `ensure_object_logged` | `commit_wal_bytes` (`WAL_CMD_CREATE_OBJECT`) | Called under `durable_gate`, including during create, and serialized by `entry.wal_create_mu` | **Class 3** (one-time per object lifetime). Must commit before any mutation to the object is logged; kept synchronous. |
| `persist_delete_if_logged` | `commit_wal_bytes` (`WAL_CMD_DELETE_OBJECT`) | Takes `durable_gate`, drains pending applies, then reads `wal_create_mu` and commits | **Class 3**. Draining `pending_applies` before committing `WAL_CMD_DELETE_OBJECT` guarantees all prior pipelined writes on the object complete before deletion. Before releasing the gate it retires the entry as deleted. A writer that already holds the entry receives `NotFound`. |
| `handle_open_session` | `commit_wal_bytes` (`WAL_CMD_SESSION_OPEN`) | None (session table, not per-object) | Not per-object; kept synchronous. |
| `handle_session_open_fenced` | `commit_wal_bytes` (`WAL_CMD_SESSION_OPEN_FENCED`) | `fenced_session_gate` | **Class 3** (fenced epoch advance + revocation); kept synchronous. |
| `handle_heartbeat_session` | `commit_wal_bytes` (`WAL_CMD_SESSION_HEARTBEAT`) | None (session table) | Not per-object; kept synchronous. |
| `close_session` | `commit_wal_bytes` (`WAL_CMD_SESSION_CLOSE`) | None (session table) | Not per-object; kept synchronous. |

---

## 2. A Place in the Raft Log Without Waiting

### 2.1 Splitting `RaftNode::propose_batch_with_timeout` (`rvisor-infra-log`)

In `crates/rvisor-infra-log/src/raft/node.rs`, `RaftNode::propose_batch_with_timeout` currently performs two phases back to back:
1. Checks `self.stopped`, handles empty `payloads`, creates an `mpsc::sync_channel(1)`, and sends `ActorEvent::Cmd(NodeCmd::ProposeBatch { payloads, expected_term, unless_refused_since, reply })` onto `self.event_tx`.
2. Calls `reply_rx.recv_timeout(timeout)`, translating `Timeout` to `RaftError::Timeout` and `Disconnected` to `RaftError::OutcomeUnknown { leader_hint: None, current_term }`.

We split this into:
- `pub struct PendingProposal` (re-exported from `rvisor_infra_log::raft`) holding either a queued `(reply_rx, current_term, default_timeout)` or an already-resolved `Result<Vec<CommitReceipt>, RaftError>`, with `PendingProposal::ready`, `PendingProposal::wait(self)`, and `PendingProposal::wait_timeout(self, timeout)`.
- `RaftNode::submit_batch(&self, payloads: Vec<Vec<u8>>, expected_term: LeaderTerm) -> Result<PendingProposal, RaftError>`: performs phase 1 and returns `PendingProposal` as soon as the command is in `self.event_tx`. The term is required: a caller that submits without waiting has to say which term its sequence belongs to.
- `ReplicatedLog::submit_batch(&self, payloads: Vec<Vec<u8>>, expected_term: LeaderTerm) -> Result<PendingProposal, RaftError>`: the default compares `self.leader_term()` with `expected_term`, then calls the synchronous `self.propose_batch(payloads)` and wraps the result in `PendingProposal::ready(...)`. Nothing fences between the comparison and the proposal, so the default is for logs with no queue of their own (test doubles such as `ScriptedProposeLog`); `impl<S: StateMachine> ReplicatedLog for RaftNode<S>` overrides it with `RaftNode::submit_batch`.
- `RaftNode::propose_batch_with_timeout` becomes `self.submit(payloads, expected_term, None)?.wait_timeout(timeout)` (the private `submit` takes the optional term the blocking calls always had), keeping `propose`, `propose_with_timeout`, `propose_batch`, and `propose_batch_with_timeout` unchanged in signature and behavior.

### 2.2 Proof of Ordering in `RaftActor`

Suppose submission `P1` returns from `submit_batch` before submission `P2` calls `submit_batch` (whether on one thread or across two threads synchronized by `ObjectEntry::durable_gate`):
1. `RaftNode::event_tx` / `RaftActor::event_rx` is a FIFO `std::sync::mpsc::channel`. Because `P1`'s `event_tx.send(...)` happens-before `P2`'s `event_tx.send(...)`, `P1` precedes `P2` in `event_rx`.
2. In `RaftActor::run` (`crates/rvisor-infra-log/src/raft/node.rs`), the actor receives `first = self.event_rx.recv_timeout(wait)` and drains all ready events with `while let Ok(ev) = self.event_rx.try_recv() { drained.push(ev); }`, preserving channel FIFO order.
3. Every `NodeCmd::ProposeBatch` in `drained` is pushed onto `queued_proposes` in FIFO order.
4. `RaftActor::handle_coalesced_proposals` iterates `proposals` in FIFO order, appending accepted payloads into `flat_payloads` and flushing chunks at `MAX_APPEND_ENTRIES_BYTES` via `submit_coalesced_chunk` in FIFO order.
5. `RaftCore::propose_batch` (`crates/rvisor-infra-log/src/raft/core.rs`) iterates `payloads` in order, assigning strictly increasing log indices `self.last_log_index() + 1` and pushing onto `self.log`.
6. If `P1` and `P2` are drained in different actor loop iterations, `P1` is appended to `self.log` before the next iteration drains and appends `P2`.

Therefore, whenever both `P1` and `P2` are accepted in the same leader term, `index(P1) < index(P2)` holds unconditionally.

A submission may also depend on the node's refusal generation. The actor increments this counter for each proposal it refuses before append for a cause of its own: a stale term, an oversized entry, a transfer. It checks the dependency in the same FIFO pass that accepts proposals. A mismatch returns `NotLeader` with the current leader hint and is not counted: the refusal it follows from already was, and the slots behind it carry the same generation, so they are refused without it.

The writer reads the generation under the object gate before selecting messages or deliveries: that of the oldest still-waiting slot, or the log's current one when no slot is waiting. It stores the generation on its slot. It sends it with the proposal as a dependency only when a slot was waiting: a write with nothing ahead of it on its object depends on nothing. Reading before selection covers a waiter that releases its pin between selection and enqueue.

If B selects past A's pin and the actor accepts B, nothing was refused since A's generation was read. A was appended first, and in one term B cannot commit unless A does. This also protects batch acks that skip an earlier pinned delivery. A refusal anywhere on the node refuses the submissions that had a predecessor in flight when it happened, on every object; during a transfer those ordinarily face the same refusal anyway. It goes no further: those refusals are not counted, so a chain that started after it is not refused for them, and a submission without a predecessor is not affected by a refusal on another object.

A slot enqueued behind a refused one inherits its generation and is refused too, so on an object that always has a write in flight the refusals would not stop by themselves. The writer that is told `NotLeader` for its slot therefore marks the object's queue, and the next writer to take the gate waits under it for the queue to empty before it samples the generation. On one object, a refusal reaches the writes that were in flight behind it and no later ones.

### 2.3 Failure Outcomes from Submit and Wait

- **At `submit_batch`:**
  - Node already stopped (`self.stopped == true`) or actor channel closed (`event_tx.send` fails): returns `Err(RaftError::NodeStopped)` immediately; nothing enters the actor or log.
- **At `PendingProposal::wait` / `wait_timeout`:**
  - Actor not leader or leadership transfer in progress (`!core.is_leader() || core.is_transferring_leadership()`), or a mismatched refusal generation: `Err(RaftError::NotLeader { leader_hint, current_term })` before append.
  - Term mismatch (`expected_term != Some(cur_term)`): `Err(RaftError::StaleLeaderTerm { expected, actual })` before append.
  - Payload exceeds `MAX_PROPOSAL_BYTES` (16 MiB): `Err(RaftError::Wire(...))` before append. `RaftDataLog` refuses such an entry itself with `InvalidArgument` before it submits, so the data service never sees this one.
  - Actor torn down before draining `queued_proposes`: `Err(fatal)` or `Err(RaftError::NodeStopped)`.
  - Note on configuration change: `RaftCore::propose_batch` does **not** reject normal proposals while a `ConfChange` is in flight; `RaftError::ConfChangeInProgress` is returned only by `propose_conf_change`.
  - Leadership lost after append (`RaftEffect::LeadershipLost`), local snapshot install covering the waiter (`fail_waiters_up_to`), actor crash/teardown while in `batch_waiters`, or `reply_rx` disconnected: `Err(RaftError::OutcomeUnknown { leader_hint, current_term })`.
  - Entry overwritten at same index by a different term: `Err(RaftError::NotLeader { .. })` if none of the batch's entries applied, or `Err(RaftError::OutcomeUnknown { .. })` if partially applied.
  - Timeout waiting for commit: `Err(RaftError::Timeout)`.

### 2.4 `RaftDataLog` Enqueue / Wait, `DurableApplyQueue` Order Key, Term Fencing, and `applied_index`

1. **`RaftDataLog` pending table (`crates/rvisor-infra-data/src/raft_log.rs`):**
   - `RaftDataLog` holds `next_pending_token: AtomicU64` (starting at `1`, so every Raft token is `>= 1`, distinguishing it from local WAL's `sync_tok == 0` immediate path) and `pending_proposals: Mutex<HashMap<u64, PendingProposal>>`.
   - The three `*_for_term` enqueue methods check leadership and size, then pass the expected term and optional refusal generation to `submit_batch_unless_refused_since`. Each stores the pending proposal under a new opaque token. Raft returns zero for each enqueue-time index because the actor assigns the index later. Only the token goes to the waiter.
   - The ordinary enqueue methods leave both fences unspecified. The adapter samples the current term when the caller supplies none.
   - `wait_synced_index` takes the proposal from the pending table and calls `wait_or_keep`. A receipt supplies the committed index. A terminal Raft error spends the handle. If the receive deadline expires first, the adapter puts the handle back under the same token and returns `Timeout`. Polling can then observe a later receipt or a terminal error.
   - `RaftDataLog::synced_token()` continues to return `None` because Raft pending tokens do not imply monotonic durability across independent tokens (e.g. a batch rejected pre-append or a different object's proposal does not imply an earlier token committed).

2. **Per-object order key in `DurableApplyQueue`:**
   - Because the Raft log index is not known at submit time, `DurableApplyQueue` assigns its own strictly monotonic per-object `order_key: u64` inside `ApplyQueueInner` under `ObjectEntry::durable_gate`.
   - In Raft mode, the slot is inserted into `DurableApplyQueue` **before** calling `self.log.append_enqueue*` (still under `durable_gate`). If `append_enqueue*` returns `Err`, the slot is immediately marked `Failed` via `mark_and_drain_nonblocking(order_key, false)` (dropping the closure and any pins without blocking under `durable_gate`).
   - A queue put or removal that claims expirations encodes both changes in one `WAL_CMD_QUEUE_WITH_EXPIRY` record. Replay decodes the entire operation before applying both changes under the queue mutex. Existing single-command records retain their encoding. A writer claims only as many expirations as fit alongside the primary command.
   - A reservation owns cleanup until the receipt waiter takes responsibility. An unwind before submit fails the empty reservation. After Raft submit the guard parks the handle so another drainer can finish it. A submitted local WAL burst owns the same reservation until its shared sync hands off the receipt. On unwind it settles its own token, preserving apply order.
   - Because every pipelined write to an object acquires `durable_gate`, allocates `order_key`, and submits to `RaftNode::event_tx` before releasing `durable_gate`, `order_key` order is strictly identical to Raft log index order (and to WAL index order on `LocalWalDataLog`).

3. **Term fencing and catalog replacement**
   - Dispatch records the term confirmed by `ensure_leader_synced` before a replicated mutation prepares its data, and the serial proposals of that request use that term too. The reaper's tick and a create called without dispatch record the term they synchronized in the same way, for as long as they run. A write made with no term recorded (a caller outside these three) is not pinned. A linearizable read on the leader records the term it synchronized as well: if the leader's term or the synchronized term is another by the time the read has its answer, the answer is dropped and the read is refused `NotLeader`, because a barrier that succeeded in a later term says nothing for a catalog synchronized in an earlier one. That holds for an error as for a value: "not found" from the earlier catalog is as stale as a number from it. A linearizable read that found the member a follower is refused there, even if an election has made the member the leader by the time it looks again; only the leader's branch synchronizes a term and takes a barrier.
   - A mutation that only observed the catalog (a CAS mismatch, a contended lock, opening an existing object) confirms its answer with a barrier and the admission term. A queue delivery confirms the same way and gives its messages back on failure. If an ACK holds a pin on a refused delivery, a failed ACK finishes the giveback when it releases the pin. A request that proposed keeps its proposal outcome, including an opener that logged CREATE. A validation error survives a catalog rebuild in the same Raft term.
   - A local nack keeps its count when the barrier succeeds, even in a later term. A failed confirmation after an unlogged effect gives `Timeout`. This includes a nack, a read that moved a local ring cursor, and a Global create-or-open that reached its home and needs to publish or confirm a local proxy.
   - A reply passed through from the home region can stand across a change in the forwarding member's term. A forwarded mutation with a successful home reply still runs the forwarding member's own barrier (#2292). Create-or-open constructs a local handle, and delete reports whether it unlinked the local entry.
   - A snapshot-capable log gives each entry the term of its creation or restoration. A pipelined proposal uses that entry term. The gate rejects an entry incompatible with the admitted request.
   - The binary wraps its Raft node in a snapshot-capable `RaftDataLog` and passes it the configured proposal timeout. A replicated log without snapshots is a test double. Its entries survive a takeover, so dispatch pins the proposal to the admission term even when the entry was built in an earlier term. A fresh request can write through that same entry. An internal expiry flush with no request term uses the entry term when available and otherwise lets the log sample the term at submit.
   - A stale read that first observed a follower rechecks the role under `failover_sync_mu`. If the node now leads, the read synchronizes that leadership under the same lock. On step-down the first follower sync forces a refresh.
   - A forced sync clears the synced term and collects live entry handles under the catalog read lock. This includes an entry unlinked by session close while a writer still holds it. It releases the catalog lock before taking any gate. For each entry it takes the gate, retires it for replacement if the log provides snapshots, and waits for all pending applies. It polls parked heads in order, publishes each successful index before running its closure, and drops closures for lost receipts. A timeout aborts the sync before it reads a snapshot or replays. Only then does it take the applied-index lock and read the snapshot or replay the tail. Serial writers can therefore finish publishing their indices while the settler waits. A retained handle to a replaced entry answers `NotLeader` with a resync diagnostic. A deleted entry keeps its `NotFound` refusal.
   - Creation uses the term its request was admitted in and checks it against the synchronized term while holding the catalog write lock, so a create prepared before a forced sync cannot publish between the catalog walk and replacement, nor under a later term. Initial persistence takes the new entry's gate. The entry is in the catalog while its `WAL_CMD_CREATE_OBJECT` is in flight, but its id is handed to nobody until that record is in the log: a later request carries the number alone, and the number of a creation that did not commit is given to the next one. A create-or-open that finds such an entry waits at its gate, and logs the creation itself if it gets the gate first; `OpenObject`, `ListObjects` and `ObjectScan` do not see the entry. If the create fails, the rollback retires the entry under its gate before it unlinks it, and a request waiting there is refused `NotLeader` without an id; if that request got the gate first and logged the object itself, the object exists and the rollback leaves it. Internal writes also check that the catalog is synchronized when they take a gate.

4. **Applied index**
   - The waiter publishes the committed Raft index before marking its slot ready to drain. A settler that sees an empty queue can then also see its committed index. With no snapshots it leaves entries live and replays from the next index. The waiter and replay cannot both apply the same settled record.
   - A snapshot-capable log restores the entire catalog from the state machine and replays the tail after its snapshot index on forced sync. A higher completion index on another object cannot hide a record covered by the snapshot.

---

## 3. Failure Analysis, Case by Case

Per `WIRE_PROTOCOL.md` section 3, `NotLeader` (`18`), `InternalError` (`19`), and `Draining` (`20`) are clean rejections (**not applied**), and `Timeout` (`16`) is the sole status whose outcome is **unknown**.

| Failure Case | Client Status | What Happens to `DurableApplyQueue`, Pins, and Reservations | This Node's Memory & Convergence |
|---|---|---|---|
| **Pre-append rejection**: not leader, leadership transfer in progress, `StaleLeaderTerm`, `NodeStopped`, an entry over `MAX_PROPOSAL_BYTES` | `NotLeader` for not leader, a transfer in progress and a stale term. `InvalidArgument` for an entry over the limit, which `RaftDataLog` refuses before it submits. `Timeout` for `NodeStopped` and for the node's own `Wire`: nothing was appended in these two cases, but the node reports both after an append as well, so the client is told the outcome is unknown. | If rejected synchronously at submission (`NodeStopped`, the size): `mark_and_drain_nonblocking(order_key, false)` runs immediately under `durable_gate`, dropping the closure and any `OwnedFastPathPin` / `OwnedAckPin` / `OwnedExpireFlushGuard`. If rejected asynchronously by `RaftActor` (`NotLeader`, `StaleLeaderTerm`, transfer): `wait_synced_index` returns `Err`, `mark_and_drain_nonblocking(order_key, false)` drops the closure and unpins immediately. | No mutation applied. A refusal does not mean leadership was lost: a transfer that is abandoned leaves this node leading in the same term, and fresh writes through the same entry can succeed after the old dependencies clear. What the refused write leaves is, for a `QueuePut`, the sequence numbers it reserved; the next put's record carries its own `first_seq`, so every member has the same gap. A refused removal released its pins and its messages go to the next removal. `raft_3node_writes_refused_during_an_abandoned_transfer_leave_the_queue_as_the_log_has_it` checks both against a follower. If this node is no longer leader, the next leader's `QueueObject` is built from `DataRaftStateMachine`, and this node's next takeover or follower `FLAG_STALE_OK` resync replaces `catalog` via `restore_snapshot_unlocked`. |
| **Leadership lost after several writes W1..Wk to one object were submitted** | Any `Wi` that committed before step-down returns `Ok` (after applying in `order_key` order). Any `Wj` still in `batch_waiters` receives `RaftError::OutcomeUnknown` -> `DataError::Timeout`. Any `Wm` still queued in `event_rx` when the actor steps down receives `RaftError::NotLeader` -> `DataError::NotLeader`. | Committed prefix `W1..Wc` applies in exact `order_key` order (`finish_and_drain(order_key, true)`). Failed tail `Wc+1..Wk` calls `mark_and_drain_nonblocking(order_key, false)`, immediately dropping closures and unpinning `OwnedFastPathPin`, `OwnedAckPin`, and `OwnedExpireFlushGuard`. No waiter blocks indefinitely because every `PendingProposal` resolves on `LeadershipLost` or teardown. | Followers and the new leader apply strictly from the committed Raft log via `DataRaftStateMachine`, so their state equals the log with zero leftover pins or reserved seqs. When the deposed leader rejoins and later leads (`ensure_leader_synced`), or serves a follower `FLAG_STALE_OK` read (`synced_leader_term.swap(0) != 0`), `sync_from_log_inner(true)` replaces `self.catalog` with brand-new `ObjectEntry`s from `DataRaftStateMachine`, after settling and retiring the old entries; straggling writers see the retirement under their gate. |
| The receive deadline expires with the actor still tracking the proposal | `Timeout` | The slot keeps the handle, closure, and pins in submission order. Parking wakes waiters so they can poll the head. | The actor may still be waiting to append, replicate or report this operation. |
| A parked receipt reports a commit | The original caller already received `Timeout`. | The drainer advances the applied index, then runs the closure once when its slot reaches the front. An empty queue leaves the parked registry. | A foreground drain or reaper tick can make the write visible and wake a waiting consumer. The reaper sleeps 25 ms after completing its work. |
| A parked receipt reports a refusal or loss of leadership | The original outcome remains unknown to the caller. | The drainer discards the closure and releases its pins. The next admission clears outstanding refusal dependencies under the gate. | Recovery reads the committed state when leadership changes. |
| A gate wait exhausts its proposal budget or observes shutdown | `Timeout` | The request releases the gate and leaves the unresolved predecessor in place. | Recovery can retry settling. A quorum that answers heartbeats can keep its leader while a disk stalls. |
| Graceful shutdown starts with admitted writes | Each committed writer can still return its result. | The service stops admission. Receipt waiters behind other active writers continue to drain in submission order. A pending parked predecessor can leave the outcome unknown. | Gate waiters wake and release the gate. |
| Final service shutdown | New requests receive `Draining`. An admitted writer whose receipt was discarded receives `Timeout`, even if its proposal has already committed. This also holds when discard ran before submission returned its token. | The service drops outstanding closures, frees pins and parked handles, and wakes waiters. | The next service recovers from the durable log. |
| **Single-node WAL poison rule (B3)** (`LocalWalDataLog`, `--durability fdatasync`) | Tokens `<= synced_seq` return `Ok`. Tokens in `(synced_seq, unknown_seq]` (only when truncate-and-sync repair also failed) return `Timeout`. Tokens `> unknown_seq` and all subsequent writes return `InternalError` (`DataError::Io`). | `LocalWalDataLog::GroupCommitQueue` sets `poisoned = Some(err)` on both `pending` and `sync`. Every synced slot applies in `order_key` order; every failed slot calls `mark_and_drain_nonblocking(order_key, false)`, dropping its closure and unpinning without mutating memory. Every subsequent `append_enqueue*` fails immediately under `durable_gate` before releasing it. | In-memory state never reflects a write whose `fdatasync` failed; subsequent writes are permanently rejected until restart, preserving B3 identically. |

A panic inside a durable apply closure aborts the process. The guard is around the apply closures of object writes and around record replay; the direct applications that follow a synchronous lock, future or session proposal are outside it (#1991). The connection closes with the request outcome unknown. On restart, recovery rebuilds the object from the committed log. A panic applying a record during replay also aborts the process. As on `main`, a snapshot of a serving service or a cross-region sync taken between two steps of one record's apply can carry only part of that record (#2301).

---

## 4. Reads (`ReadIndex` and `FLAG_STALE_OK`)

### 4.1 Linearizable Reads on the Leader (`!FLAG_STALE_OK`)

A write returns `Ok` to its client only after its `DurableApplyQueue` slot has finished executing. Therefore, any read that starts *after* a client receives `Ok` already observes that write in memory.

However, in Raft mode there is a cross-replica linearizability window if a read does not wait for in-flight applies:
1. Write $W$ commits in Raft at index $k$; `DataRaftStateMachine` applies $k$ on followers.
2. A client observes $W$ (e.g., via a `FLAG_STALE_OK` read on a follower).
3. Another client issues a linearizable read $R$ on the leader; `linearize_barrier()` (`ReadIndex`) succeeds at index $\ge k$, while $W$'s thread on the leader has not yet executed $W$'s `DurableApplyQueue` closure.
4. Without waiting, $R$ would read pre-$W$ memory from `DataService`, violating linearizability.

1. Each replicated writer inserts its slot before submitting. A read that passes its barrier can therefore find every slot whose commit the barrier covers.
2. `wait_in_flight` returns immediately for an empty queue. Otherwise it captures the current tail and waits for earlier writers. If a parked head still has no receipt, the reader releases the queue mutex and calls `actor_read_index`. The Raft adapter bypasses the leader lease for this round. A replicated adapter without a receipt-ordering implementation returns `Timeout`. The actor sends receipts for individual entries through that index before it answers the read. The reader polls again, applies the resolved prefix, and may return at a still-pending parked head. Each Raft slot covers exactly one index. Writes added after the captured tail cannot extend this wait.
3. Covered read paths (all per-object opcodes in `is_replicated_read_opcode` plus non-fast-path `QueueGet`):
   - `handle_counter_get` (`CounterGet`)
   - `handle_dict_get` (`DictGet`), `handle_dict_keys` (`DictKeys`), `handle_dict_scan` (`DictScan`), `handle_dict_len` (`DictLen`)
   - `handle_queue_stats` (`QueueStatsV2`), `handle_queue_peek` (`QueuePeek`), and `handle_queue_get` (non-fast-path claim path when `is_replicated()`; fast-path one-call `wait_ms == 0` empty-peek retry)
   - `handle_ring_fetch` (`RingFetch`, noting `try_ring_fetch_or_park` already falls back to worker for replicated `!stale_ok`), `handle_ring_seek` (`RingSeek`), `handle_ring_stats` (`RingStats`)
   - `handle_lock_check` (`LockCheck`) and `handle_future_await` (`FutureAwait`): locks and futures never enqueue to `pending_applies`, so `pending_count` is always `0`.
   - `ObjectScan` selects a page under the catalog lock, releases that lock, and waits on each selected object before reading its live count.
   - `ListObjects` and `OpenObject` read catalog metadata, and for a future `OpenObject` also reads its capability tokens, which never change after creation.

On single-node local WAL (`!self.log.is_replicated()`), no other replica can observe a write before its apply closure runs, and every acknowledged write has already applied before `Ok` is sent; skipping `wait_in_flight()` on single-node reads avoids stalling a reader behind a concurrent unacknowledged `fdatasync`.

### 4.2 `FLAG_STALE_OK` Reads

- **On a leader:** `FLAG_STALE_OK` skips `linearize_barrier()` and skips `wait_in_flight()`. It observes every write already applied to `DataService` (hence every write previously answered `Ok` on this leader) without blocking on concurrent in-flight Raft commits.
- **On a follower:** `FLAG_STALE_OK` rechecks the role under the sync lock and forces a refresh once on step-down, reading committed state from `DataRaftStateMachine` (which applies Raft commits sequentially and never uses `DurableApplyQueue`).

---

## 5. The Reaper and Expiry

`tick_reaper` polls parked queues on every node. In a replicated service, only a synced leader flushes durable expirations. The reaper sleeps for 25 ms after its work and any cross-region synchronization.

On local WAL, close and expiry keep the session in its table until they have deleted its attached objects. For each object the service waits under its gate, persists DELETE if the object was logged, retires the entry, then unlinks and detaches it. A gate timeout leaves that object attached. A retry or later expiry tick continues with the remaining objects. If a deletion or the session CLOSE fails after an earlier deletion succeeded, close returns `Timeout` because part of the request was applied. A local fenced session also persists CLOSE before its table entry and lock ownership are removed. Ordinary local sessions have no WAL open record. In Raft mode the single CLOSE record covers the objects.

On a local WAL, ordinary sessions end at restart. Recovery identifies a session-bound object's owner by log order, including for WALs written before this change. A fenced session owns objects created while it was open. If no session with that number was open at CREATE, recovery commits a DELETE for the surviving object before serving requests. A later OPEN can reuse the number (#2276).

The queue records the sequence numbers of expired messages, skipping pinned deliveries. A put, one-call removal or ack can claim some of these sequences and include them in its own WAL command. The claim is limited to the space left in that command. A standalone flush can claim sequences when no other operation holds a claim.

The apply slot owns the claim. On commit it removes the recorded sequences and clears the claim. On failure or final discard it releases the claim so a later write or tick can retry. A parked slot holds its claim until the log reports an outcome or the service shuts down.

---

## 6. Alternative Considered: Per-Object Batch Combiner in `rvisor-infra-data`

An alternative design leaves `rvisor-infra-log` untouched and adds a per-object batch combiner inside `rvisor-infra-data`: writers to one `ObjectEntry` validate/reserve/pin under `durable_gate`, append their WAL records and apply callbacks to an object-local pending queue, and elect one writer at a time to call `self.log.propose_batch(...)` for the accumulated batch and fan out results.

**Why the `rvisor-infra-log` submit/wait split is strictly better:**
1. **No per-object wave stall or coalesce timer:** A per-object combiner can have only one `propose_batch` in flight per object at a time. While wave 1 waits ~5 ms for Raft commit, wave 2 sits in `ObjectEntry`'s queue instead of entering `RaftActor`'s active replication batch; achieving high batching at moderate concurrency would require adding an artificial coalesce delay, hurting low-concurrency latency. With `submit_batch`, every writer enters `RaftActor::event_rx` immediately and shares `RaftActor::handle_coalesced_proposals` with both same-object and other-object writers, with zero extra timers.
2. **Simpler and unified across Raft and local WAL:** Splitting `RaftNode::propose_batch_with_timeout` into `submit_batch` + `PendingProposal::wait_timeout` is a ~50-line refactor with zero change to Raft consensus or wire logic. It lets `RaftDataLog` implement the existing `DataLog::append_enqueue*` / `wait_synced` interface so Raft and single-node `fdatasync` WAL share one `DurableApplyQueue` path, instead of maintaining a second batch-combiner state machine (leader election, error fan-out, cancellation, and poison handling) alongside `DurableApplyQueue`.
3. **Cleaner failure isolation:** With per-submission `PendingProposal` handles, each writer receives its own `Result` from `RaftActor` (e.g., one oversized payload does not fail unrelated writers batched into the same `propose_batch` call).
4. **Fixes single-node WAL queue serialization at the same time:** Moving `QueuePut`, one-call `QueueGet`, and `QueueAck` onto `append_enqueue*` + `DurableApplyQueue` removes the same `durable_gate` bottleneck on single-node `WalFdatasyncGroupCommit` with no extra code.

Conclusion: adopt the `rvisor-infra-log` submit/wait split.
