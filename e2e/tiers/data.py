"""Data tier: binary RVDT v2 primitives (Ring, Queue, Dict, Counter, Lock, RLock, RWLock, Future)."""

from __future__ import annotations

import asyncio
import secrets
import threading
import time
from typing import Any

from harness import CaseResult, _run_case, _safe_data_url, rvisor
from rvisor.data import ABSENT
from rvisor.data_client import StatusCode
from rvisor.errors import (
    BoundViolationError,
    FutureError,
    FutureResolvedError,
    LockExpiredError,
    LockTakenError,
    RingLaggedError,
    TxConflictError,
)

def run_data_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []
    if not _safe_data_url():
        detail = "RVISOR_DATA_URL not set and no runnable rvisor-infra-data binary found"
        status = "fail" if strict else "skip"
        return [
            CaseResult(
                tier="data",
                name="data_service_available",
                status=status,
                duration_ms=0.0,
                detail=detail,
            )
        ]

    tag = secrets.token_hex(4)

    def case_ring_batch_multi_reader_lag_and_seek() -> str:
        with rvisor.Ring(capacity=8) as ring:
            s0 = ring.append("item-0")
            if s0 != 0:
                raise AssertionError(f"expected first seq 0, got {s0}")
            batch = ring.append_many(["item-1", "item-2", "item-3"])
            if (batch.first_seq, batch.last_seq, batch.tail_seq) != (1, 3, 4):
                raise AssertionError(f"unexpected batch result: {batch}")

            r1 = ring.read(reader="r1")
            if [e.value for e in r1] != ["item-0", "item-1", "item-2", "item-3"]:
                raise AssertionError(f"unexpected r1 entries: {r1}")
            if ring.read(reader="r1") != []:
                raise AssertionError("expected empty read after catching up to tail")

            # Independent reader starts from beginning.
            r2 = ring.read(reader="r2", from_seq=0, max_items=2)
            if [e.value for e in r2] != ["item-0", "item-1"]:
                raise AssertionError(f"unexpected r2 entries: {r2}")

            # Overflow ring past capacity=8 so r2 falls behind earliest_seq.
            ring.append_many([f"item-{i}" for i in range(4, 16)])
            try:
                ring.read(reader="r2")
                raise AssertionError("expected RingLaggedError for lagged reader r2")
            except RingLaggedError as exc:
                if exc.earliest_seq <= exc.requested_seq or exc.tail_seq < exc.earliest_seq:
                    raise AssertionError(f"unexpected RingLaggedError bounds: {exc}")

            seek_res = ring.seek_earliest(reader="r2")
            recovered = ring.read(reader="r2")
            if not recovered or recovered[0].seq != seek_res.earliest_seq:
                raise AssertionError(f"seek recovery mismatch: {seek_res}, {recovered}")

            st = ring.stats()
            if st.capacity != 8 or st.length > 8:
                raise AssertionError(f"unexpected ring stats: {st}")
            return f"tail={st.tail_seq}, earliest={st.earliest_seq}, recovered={len(recovered)}"

    def case_queue_single_reader_and_competing_ack_nack() -> str:
        # 1. Single-reader fast path
        with rvisor.Queue(single_reader=True) as sq:
            sq.put("fast-0")
            sq.put_many(["fast-1", "fast-2"])
            m0 = sq.get()
            if m0 is None or m0.value != "fast-0" or m0.delivery_id != 0:
                raise AssertionError(f"unexpected single-reader message: {m0}")
            rest = sq.get_many(10)
            if [m.value for m in rest] != ["fast-1", "fast-2"]:
                raise AssertionError(f"unexpected single-reader batch: {rest}")
            if not sq.stats().single_reader:
                raise AssertionError("expected stats().single_reader == True")

        # 2. Competing multi-reader claim + nack redelivery + ack
        with rvisor.Queue(visibility_timeout=5.0) as mq:
            mq.put_many(["job-1", "job-2", "job-3"])
            if mq.backlog() != 3 or mq.len() != 3:
                raise AssertionError(f"expected backlog=3, got {mq.backlog()}")
            age_ms = mq.stats().oldest_queued_age_ms
            if age_ms is None or not 0 <= age_ms < 60_000:
                raise AssertionError(f"expected a small oldest_queued_age_ms, got {age_ms}")
            c1 = mq.get_many(2, consumer="worker-1")
            c2 = mq.get_many(2, consumer="worker-2")
            if len(c1) != 2 or len(c2) != 1:
                raise AssertionError(f"unexpected competing claims: {c1}, {c2}")
            st = mq.stats()
            if st.in_flight != 3 or st.queued != 0 or st.oldest_queued_age_ms is not None:
                raise AssertionError(f"unexpected stats during in-flight: {st}")

            requeued = mq.nack(c1[0].delivery_id)
            if requeued != 1:
                raise AssertionError(f"expected nack requeued=1, got {requeued}")
            redel = mq.get(consumer="worker-2")
            if redel is None or redel.value != c1[0].value or redel.attempts < 2:
                raise AssertionError(f"unexpected redelivery after nack: {redel}")

            acked = mq.ack(redel.delivery_id, c1[1].delivery_id, c2[0].delivery_id)
            if acked != 3 or mq.backlog() != 0:
                raise AssertionError(f"expected acked=3 & backlog=0, got acked={acked} backlog={mq.backlog()}")
            return f"single_reader=ok, competing acked={acked}, redelivered_attempts={redel.attempts}"

    def case_dict_crud_batch_keys_cas_tx_and_named_persistence() -> str:
        dict_name = f"e2e-dict-{tag}"
        d = rvisor.Dict(dict_name)
        try:
            d["k1"] = {"hello": 1}
            if d["k1"] != {"hello": 1} or "k1" not in d or len(d) != 1:
                raise AssertionError("basic dict CRUD mismatch")
            if d.get("missing", "fallback") != "fallback":
                raise AssertionError("dict default fallback mismatch")
            del d["k1"]
            if "k1" in d:
                raise AssertionError("dict delete failed")

            d.put_many({"pfx:a": 1, "pfx:b": 2, "other": 3})
            got = d.get_many(["pfx:a", "pfx:b", "missing"])
            if got != {"pfx:a": 1, "pfx:b": 2}:
                raise AssertionError(f"get_many mismatch: {got}")
            pfx_keys = set(d.keys(prefix="pfx:"))
            if pfx_keys != {"pfx:a", "pfx:b"}:
                raise AssertionError(f"keys(prefix='pfx:') mismatch: {pfx_keys}")
            if d.delete_many(["other"]) != 1:
                raise AssertionError("delete_many expected 1")

            if not d.cas("cas-k", ABSENT, "v1"):
                raise AssertionError("insert-if-absent CAS failed")
            bad = d.cas("cas-k", "wrong", "v2")
            if bad or bad.current != "v1":
                raise AssertionError(f"mismatched CAS expected False & current='v1', got {bad}")
            if not d.cas("cas-k", "v1", "v2"):
                raise AssertionError("matching CAS failed")

            ver = d.version("cas-k")
            new_ver = d.transaction({"cas-k": ver, "absent-k": 0}, {"cas-k": "v3", "tx-k": 99})
            if new_ver <= ver:
                raise AssertionError(f"expected new_ver > {ver}, got {new_ver}")
            try:
                d.transaction({"cas-k": ver}, {"cas-k": "stale"})
                raise AssertionError("expected TxConflictError on stale version")
            except TxConflictError:
                pass

            # Named persistence across handles.
            d2 = rvisor.Dict(dict_name)
            if d2["cas-k"] != "v3" or d2["tx-k"] != 99:
                raise AssertionError("named dict did not persist across handles")
            cleared = d2.clear()
            if cleared < 2 or len(d2) != 0:
                raise AssertionError(f"clear mismatch: cleared={cleared}, len={len(d2)}")
            return f"named={dict_name}, tx_ver={new_ver}, cleared={cleared}"
        finally:
            try:
                d.destroy()
            except rvisor.RvisorError:
                pass

    def case_counter_ops_global_bounds_and_cas() -> str:
        with rvisor.Counter(consistency="global", min_value=0, max_value=10) as c:
            if c.get() != 0:
                raise AssertionError(f"expected initial 0, got {c.get()}")
            if c.inc() != 1 or c.inc(4) != 5 or c.dec(2) != 3 or c.add(7) != 10:
                raise AssertionError(f"unexpected counter arithmetic: {c.get()}")
            try:
                c.inc(1)
                raise AssertionError("expected BoundViolationError above max_value=10")
            except BoundViolationError as exc:
                if exc.current_value != 10 or exc.min_value != 0 or exc.max_value != 10:
                    raise AssertionError(f"unexpected upper BoundViolationError: {exc}")

            if c.set(2) != 2:
                raise AssertionError("counter.set(2) failed")
            try:
                c.dec(5)
                raise AssertionError("expected BoundViolationError below min_value=0")
            except BoundViolationError as exc:
                if exc.current_value != 2 or exc.min_value != 0 or exc.max_value != 10:
                    raise AssertionError(f"unexpected lower BoundViolationError: {exc}")

            if c.cas(999, 5) is not False:
                raise AssertionError("counter CAS mismatch should return False")
            if c.cas(2, 6) is not True or c.get() != 6:
                raise AssertionError("counter CAS match should update to 6")
            return "bounds=[0, 10], cas=ok, final=6"

    def case_lock_rlock_rwlock_and_ttl_lease_check() -> str:
        lk_name = f"e2e-lock-{tag}"
        rl_name = f"e2e-rlock-{tag}"
        rw_name = f"e2e-rwlock-{tag}"
        ttl_name = f"e2e-ttl-lock-{tag}"

        lk1 = rvisor.Lock(lk_name, ttl=5.0)
        lk2 = rvisor.Lock(lk_name, ttl=5.0)
        rl1 = rvisor.RLock(rl_name, ttl=5.0)
        rl2 = rvisor.RLock(rl_name, ttl=5.0)
        rw = rvisor.RWLock(rw_name, ttl=5.0)
        short1 = rvisor.Lock(ttl_name, ttl=0.15)
        short2 = rvisor.Lock(ttl_name, ttl=5.0)
        try:
            # Exclusive Lock + monotonic fencing token
            with lk1:
                t1 = lk1.fence
                if t1 is None or t1 <= 0:
                    raise AssertionError(f"expected positive fence, got {t1}")
                if lk2.try_acquire() is not None:
                    raise AssertionError("second holder acquired exclusive lock while held")
                info = lk1.check()
                if info.fence != t1:
                    raise AssertionError(f"check token mismatch: {info}")
            with lk2:
                t2 = lk2.fence
                if t2 is None or t2 <= t1:
                    raise AssertionError(f"fencing token not monotonic: {t2} <= {t1}")

            # Reentrant RLock
            with rl1:
                if rl1.depth != 1:
                    raise AssertionError(f"expected depth 1, got {rl1.depth}")
                with rl1:
                    if rl1.depth != 2:
                        raise AssertionError(f"expected depth 2, got {rl1.depth}")
                    if rl2.try_acquire() is not None:
                        raise AssertionError("other holder acquired held RLock")
                if rl1.depth != 1 or rl2.try_acquire() is not None:
                    raise AssertionError("RLock released prematurely after inner exit")
            h_rl2 = rl2.try_acquire()
            if h_rl2 is None:
                raise AssertionError("rl2 should acquire after rl1 outer release")
            rl2.release()

            # Shared/Exclusive RWLock
            with rw.read_lock() as r1:
                with rw.read_lock() as r2:
                    if r1.fence <= 0 or r2.fence <= 0:
                        raise AssertionError("expected valid reader tokens")
                    if rw.try_acquire_write() is not None:
                        raise AssertionError("writer acquired RWLock while readers held it")
            with rw.write_lock():
                if rw.try_acquire_read() is not None:
                    raise AssertionError("reader acquired RWLock while writer held it")
                if rw.try_acquire_write() is not None:
                    raise AssertionError("second writer acquired RWLock while writer held it")

            # TTL expiry -> LockExpiredError -> takeover -> LockTakenError
            h_short1 = short1.acquire(ttl=0.15)
            time.sleep(0.22)
            try:
                short1.check()
                raise AssertionError("expected LockExpiredError after TTL expiry")
            except LockExpiredError as exc:
                if exc.last_token != h_short1.fence:
                    raise AssertionError(f"unexpected LockExpiredError: {exc}")

            h_short2 = short2.acquire(ttl=5.0)
            try:
                short1.check()
                raise AssertionError("expected LockTakenError after another holder acquired lock")
            except LockTakenError as exc:
                if exc.current_token != h_short2.fence or exc.current_holder != short2.holder_id:
                    raise AssertionError(f"unexpected LockTakenError: {exc}")
            short2.release()

            return f"tokens={t1}->{t2}, rlock=reentrant, rwlock=ok, lease_expiry_takeover=ok"
        finally:
            for obj in (lk1, rl1, rw, short1):
                try:
                    obj.delete()
                except rvisor.RvisorError:
                    pass

    def case_future_handle_control_asyncio_error_and_fanout() -> str:
        fut = rvisor.Future()
        f_err = rvisor.Future()
        f_fan = rvisor.Future()
        try:
            if fut.poll() is not None or fut.done():
                raise AssertionError("fresh future should be pending")
            blob = fut.read_handle().serialize()
            reconstituted = rvisor.Future.from_handle(blob)

            def resolver() -> None:
                time.sleep(0.03)
                fut.result({"answer": 42})

            t = threading.Thread(target=resolver, daemon=True)
            t.start()

            async def await_it() -> Any:
                return await reconstituted

            val = asyncio.run(await_it())
            t.join(timeout=2.0)
            if val != {"answer": 42}:
                raise AssertionError(f"unexpected future value: {val!r}")

            try:
                fut.result("second")
                raise AssertionError("expected FutureResolvedError on double resolve")
            except FutureResolvedError:
                pass

            # Error resolution
            f_err.err(RuntimeError("boom-e2e"))
            try:
                f_err.get(timeout=2.0)
                raise AssertionError("expected FutureError on error-resolved future")
            except FutureError as exc:
                if "boom-e2e" not in exc.message:
                    raise AssertionError(f"unexpected FutureError message: {exc}")
            try:
                f_err.err("second-err")
                raise AssertionError("expected FutureResolvedError on second err()")
            except FutureResolvedError:
                pass

            # At-least-once fanout subscribe + ack
            f_fan.result("fanout-msg")
            n1 = f_fan.subscribe("sub-1", timeout=2.0)
            n2 = f_fan.subscribe("sub-2", timeout=2.0)
            if n1 is None or n2 is None:
                raise AssertionError(f"missing fanout notifications: n1={n1}, n2={n2}")
            if n1.value != "fanout-msg" or n2.value != "fanout-msg":
                raise AssertionError(f"fanout payload mismatch: {n1}, {n2}")
            if not f_fan.ack(n1.delivery_id) or not n2.ack():
                raise AssertionError("fanout notification ack failed")

            return "await=ok, serialize=ok, error=ok, fanout_subs=2"
        finally:
            for obj in (fut, f_err, f_fan):
                try:
                    obj.destroy()
                except rvisor.RvisorError:
                    pass

    def case_ephemeral_vs_named_lifetimes() -> str:
        app = rvisor.App(f"e2e-life-{tag}")
        named_name = f"e2e-persist-{tag}"
        ephemeral_id = 0
        try:
            with app.run():
                eph = rvisor.Dict()
                eph["tmp"] = "ephemeral-val"
                ephemeral_id = eph.object_id

                named = app.dict(named_name)
                named["keep"] = "persisted-val"

            # Named object MUST survive app.run() exit.
            reopened = app.dict(named_name)
            if reopened["keep"] != "persisted-val":
                raise AssertionError("named dict did not survive app.run() exit")

            # Ephemeral object MUST be automatically reaped on app.run() exit.
            with rvisor.DataClient() as dc:
                try:
                    dc.dict_len(ephemeral_id)
                    raise AssertionError(f"ephemeral object {ephemeral_id} was not reaped on app.run() exit")
                except rvisor.DataError as exc:
                    if exc.status_code != int(StatusCode.NOT_FOUND):
                        raise AssertionError(
                            f"expected NotFound (3) for reaped ephemeral object, got {exc}"
                        )
            return f"reaped ephemeral_id={ephemeral_id}, persisted={named_name}"
        finally:
            try:
                app.dict(named_name).destroy()
            except rvisor.RvisorError:
                pass

    for name, fn in [
        ("ring_batch_multi_reader_lag_and_seek", case_ring_batch_multi_reader_lag_and_seek),
        ("queue_single_reader_and_competing_ack_nack", case_queue_single_reader_and_competing_ack_nack),
        ("dict_crud_batch_keys_cas_tx_and_named_persistence", case_dict_crud_batch_keys_cas_tx_and_named_persistence),
        ("counter_ops_global_bounds_and_cas", case_counter_ops_global_bounds_and_cas),
        ("lock_rlock_rwlock_and_ttl_lease_check", case_lock_rlock_rwlock_and_ttl_lease_check),
        ("future_handle_control_asyncio_error_and_fanout", case_future_handle_control_asyncio_error_and_fanout),
        ("ephemeral_vs_named_lifetimes", case_ephemeral_vs_named_lifetimes),
    ]:
        results.append(_run_case("data", name, fn, strict=strict))
    return results


