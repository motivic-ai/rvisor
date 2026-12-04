"""Unit tests for `@rvisor.batched` dynamic request batching in `rvisor.replica` (#2899)."""

from __future__ import annotations

import pickle
import threading
import time
import unittest
from unittest import mock

import rvisor
from rvisor import DataClient, Future, Queue, RvisorError, replica
from rvisor.replica import BatchedConfig, batched, batched_config, encode_call, decode_result, load_entry, run_batch, serve

from test_data import _MockRvdtServer


def _make_call(
    future_name: str,
    args: tuple = (),
    kwargs: dict | None = None,
    *,
    deadline_in: float = 30.0,
    call_id: str = "c",
) -> bytes:
    return encode_call(
        call_id=call_id,
        future=future_name,
        args=pickle.dumps((args, {} if kwargs is None else kwargs), protocol=pickle.HIGHEST_PROTOCOL),
        deadline_unix_ms=int((time.time() + deadline_in) * 1000),
    )


class _FakeMessage:
    def __init__(self, value: bytes, *, attempts: int = 1) -> None:
        self.value = value
        self.attempts = attempts
        self.acked = 0
        self.nacked = 0

    def ack(self) -> int:
        self.acked += 1
        return 1

    def nack(self) -> int:
        self.nacked += 1
        return 1


class _FakeQueue:
    """Minimal queue stub for deterministic `serve()` batching tests."""

    def __init__(self, steps: list[_FakeMessage | None | Exception]) -> None:
        self._steps = list(steps)
        self.get_calls: list[dict] = []

    def get(
        self,
        *,
        block: bool = True,
        timeout: float | None = None,
        visibility_timeout: float | None = None,
    ) -> _FakeMessage | None:
        self.get_calls.append(
            {"block": block, "timeout": timeout, "visibility_timeout": visibility_timeout}
        )
        if not self._steps:
            return None
        nxt = self._steps.pop(0)
        if isinstance(nxt, Exception):
            raise nxt
        return nxt


class BatchedDecoratorTests(unittest.TestCase):
    def test_exported_in_rvisor_all(self) -> None:
        self.assertIn("batched", rvisor.__all__)
        self.assertIs(rvisor.batched, batched)

    def test_bare_and_parameterized_decorator_and_local_calls(self) -> None:
        @rvisor.batched
        def double_default(items: list[int]) -> list[int]:
            """Double each item."""
            return [x * 2 for x in items]

        @rvisor.batched(max_batch_size=8, wait_ms=5)
        def triple_custom(items: list[int]) -> list[int]:
            return [x * 3 for x in items]

        @rvisor.batched(16, 0)
        def positional_cfg(items: list[int]) -> list[int]:
            return list(items)

        self.assertEqual(batched_config(double_default), BatchedConfig(max_batch_size=32, wait_ms=20.0))
        self.assertEqual(double_default.__name__, "double_default")
        self.assertEqual(double_default.__doc__, "Double each item.")
        self.assertEqual(double_default([1, 2, 3]), [2, 4, 6])

        self.assertEqual(batched_config(triple_custom), BatchedConfig(max_batch_size=8, wait_ms=5.0))
        self.assertEqual(triple_custom([1, 2]), [3, 6])

        self.assertEqual(batched_config(positional_cfg), BatchedConfig(max_batch_size=16, wait_ms=0.0))
        self.assertEqual(positional_cfg([7]), [7])

        self.assertIsNone(batched_config(lambda x: x))

    def test_validation_rejects_invalid_arguments(self) -> None:
        for bad_size in (0, -1, -100):
            with self.assertRaises(ValueError, msg=f"max_batch_size={bad_size!r}"):
                rvisor.batched(max_batch_size=bad_size)
        for bad_size in (True, False, 1.5, "8", None):
            with self.assertRaises(TypeError, msg=f"max_batch_size={bad_size!r}"):
                rvisor.batched(max_batch_size=bad_size)  # type: ignore[arg-type]

        for bad_wait in (-0.1, -10, float("nan"), float("inf"), float("-inf")):
            with self.assertRaises(ValueError, msg=f"wait_ms={bad_wait!r}"):
                rvisor.batched(wait_ms=bad_wait)
        for bad_wait in (True, False, "20", None):
            with self.assertRaises(TypeError, msg=f"wait_ms={bad_wait!r}"):
                rvisor.batched(wait_ms=bad_wait)  # type: ignore[arg-type]

        with self.assertRaises(TypeError):
            rvisor.batched(max_batch_size=4)(123)  # type: ignore[arg-type]

    def test_stacking_with_app_function_both_orders_and_load_entry(self) -> None:
        app = rvisor.App("batch-stack-test")

        @app.function()
        @rvisor.batched(max_batch_size=12, wait_ms=7.5)
        def inner_batched(items: list[int]) -> list[int]:
            return [x + 1 for x in items]

        @rvisor.batched(max_batch_size=6, wait_ms=2.5)
        @app.function()
        def outer_batched(items: list[int]) -> list[int]:
            return [x + 2 for x in items]

        self.assertEqual(batched_config(inner_batched), BatchedConfig(max_batch_size=12, wait_ms=7.5))
        self.assertEqual(batched_config(inner_batched._fn), BatchedConfig(max_batch_size=12, wait_ms=7.5))
        self.assertEqual(batched_config(outer_batched), BatchedConfig(max_batch_size=6, wait_ms=2.5))
        self.assertEqual(batched_config(outer_batched._fn), BatchedConfig(max_batch_size=6, wait_ms=2.5))

        source = (
            "import rvisor\n"
            "app = rvisor.App('deployed-batch')\n\n"
            "@app.function()\n"
            "@rvisor.batched(max_batch_size=10, wait_ms=5)\n"
            "def f1(items):\n"
            "    return [x * 2 for x in items]\n\n"
            "@rvisor.batched(max_batch_size=4, wait_ms=0)\n"
            "@app.function()\n"
            "def f2(items):\n"
            "    return [x * 3 for x in items]\n"
        )
        fn1 = load_entry(source, "f1", "batch-fn1")
        fn2 = load_entry(source, "f2", "batch-fn2")
        self.assertEqual(batched_config(fn1), BatchedConfig(max_batch_size=10, wait_ms=5.0))
        self.assertEqual(fn1([2, 3]), [4, 6])
        self.assertEqual(batched_config(fn2), BatchedConfig(max_batch_size=4, wait_ms=0.0))
        self.assertEqual(fn2([2, 3]), [6, 9])


class BatchedExecutionTests(unittest.TestCase):
    def setUp(self) -> None:
        self.srv = _MockRvdtServer()
        self.addCleanup(self.srv.close)
        self.data = DataClient(self.srv.url)
        self.addCleanup(self.data.close)
        self.ns = "tenant-batch"

    def _future(self, name: str) -> Future:
        return Future(name, namespace=self.ns, codec="bytes", data_client=self.data)

    def _get_result(self, fut: Future) -> dict:
        return decode_result(fut.get(timeout=5.0))

    def test_coalescing_up_to_max_batch_size_and_splitting_overflow(self) -> None:
        seen_batches: list[list[int]] = []

        @rvisor.batched(max_batch_size=3, wait_ms=50)
        def predict(items: list[int]) -> list[int]:
            seen_batches.append(list(items))
            return [x * 10 for x in items]

        q = Queue("q-split", namespace=self.ns, codec="bytes", data_client=self.data)
        futures: list[Future] = []
        for i in range(5):
            fname = f"split-{i}"
            futures.append(self._future(fname))
            q.put(_make_call(fname, (i + 1,), call_id=f"c{i}"))

        stop_after = [False]
        orig_predict = predict

        @rvisor.batched(max_batch_size=3, wait_ms=50)
        def tracked(items: list[int]) -> list[int]:
            res = orig_predict(items)
            if sum(len(b) for b in seen_batches) >= 5:
                stop_after[0] = True
            return res

        served = serve(tracked, q, namespace=self.ns, job_id="job-split", stopped=lambda: stop_after[0], data_client=self.data)
        self.assertEqual(served, 5)
        self.assertEqual(seen_batches, [[1, 2, 3], [4, 5]])
        for i, fut in enumerate(futures):
            ans = self._get_result(fut)
            self.assertTrue(ans["ok"])
            self.assertEqual(pickle.loads(ans["payload"]), (i + 1) * 10)
            self.assertEqual(ans["job_id"], "job-split")
            self.assertEqual(ans["attempts"], 1)

    def test_wait_ms_coalesces_arriving_items_and_flushes_promptly_when_idle(self) -> None:
        seen_batches: list[list[int]] = []
        stop_flag = [False]

        @rvisor.batched(max_batch_size=4, wait_ms=80)
        def predict(items: list[int]) -> list[int]:
            seen_batches.append(list(items))
            stop_flag[0] = True
            return [x + 100 for x in items]

        q = Queue("q-wait", namespace=self.ns, codec="bytes", data_client=self.data)
        f1 = self._future("wait-1")
        f2 = self._future("wait-2")
        q.put(_make_call("wait-1", (1,)))

        def enqueue_second() -> None:
            time.sleep(0.025)
            q.put(_make_call("wait-2", (2,)))

        t = threading.Thread(target=enqueue_second, daemon=True)
        t.start()
        start = time.monotonic()
        served = serve(predict, q, namespace=self.ns, job_id="job-wait", stopped=lambda: stop_flag[0], data_client=self.data)
        elapsed = time.monotonic() - start
        t.join(timeout=2.0)

        self.assertEqual(served, 2)
        self.assertEqual(seen_batches, [[1, 2]])
        # Must flush after ~wait_ms (80ms), well before _POLL_SECONDS (1.0s).
        self.assertLess(elapsed, 0.5)
        self.assertEqual(pickle.loads(self._get_result(f1)["payload"]), 101)
        self.assertEqual(pickle.loads(self._get_result(f2)["payload"]), 102)

    def test_wait_ms_zero_drains_ready_items_without_blocking(self) -> None:
        seen_batches: list[list[int]] = []
        stop_flag = [False]

        @rvisor.batched(max_batch_size=4, wait_ms=0)
        def predict(items: list[int]) -> list[int]:
            seen_batches.append(list(items))
            stop_flag[0] = True
            return [x * 2 for x in items]

        f1 = self._future("z-1")
        f2 = self._future("z-2")
        m1 = _FakeMessage(_make_call("z-1", (10,)))
        m2 = _FakeMessage(_make_call("z-2", (20,)))
        fq = _FakeQueue([m1, m2, None])

        served = serve(predict, fq, namespace=self.ns, job_id="job-z", stopped=lambda: stop_flag[0], data_client=self.data)  # type: ignore[arg-type]
        self.assertEqual(served, 2)
        self.assertEqual(seen_batches, [[10, 20]])
        # First get is blocking poll, subsequent drains are non-blocking (`block=False`).
        self.assertTrue(fq.get_calls[0]["block"])
        self.assertFalse(fq.get_calls[1]["block"])
        self.assertFalse(fq.get_calls[2]["block"])
        self.assertEqual((m1.acked, m1.nacked, m2.acked, m2.nacked), (1, 0, 1, 0))
        self.assertEqual(pickle.loads(self._get_result(f1)["payload"]), 20)
        self.assertEqual(pickle.loads(self._get_result(f2)["payload"]), 40)

    def test_transient_queue_error_during_batch_fill_flushes_held_items(self) -> None:
        stop_flag = [False]

        @rvisor.batched(max_batch_size=4, wait_ms=50)
        def predict(items: list[int]) -> list[int]:
            stop_flag[0] = True
            return [x + 1 for x in items]

        f1 = self._future("errfill-1")
        m1 = _FakeMessage(_make_call("errfill-1", (41,)))
        fq = _FakeQueue([m1, RvisorError("transient blip")])

        served = serve(predict, fq, namespace=self.ns, job_id="job-ef", stopped=lambda: stop_flag[0], data_client=self.data)  # type: ignore[arg-type]
        self.assertEqual(served, 1)
        self.assertEqual((m1.acked, m1.nacked), (1, 0))
        self.assertEqual(pickle.loads(self._get_result(f1)["payload"]), 42)

    def test_multi_arg_kwargs_and_mismatched_arity_sub_batches(self) -> None:
        calls: list[tuple[tuple, dict]] = []

        def compute(*args, **kwargs):
            calls.append((args, kwargs))
            if len(args) == 2 and set(kwargs) == {"scale"}:
                xs, ys = args
                scales = kwargs["scale"]
                return [(x + y) * s for x, y, s in zip(xs, ys, scales)]
            if len(args) == 1 and not kwargs:
                (xs,) = args
                return [x * 10 for x in xs]
            if len(args) == 0 and not kwargs:
                return ["zero-arg"]
            raise TypeError("unexpected signature")

        f1 = self._future("ma-1")
        f2 = self._future("ma-2")
        f3 = self._future("ma-3")
        f4 = self._future("ma-4")
        f5 = self._future("ma-5")

        items = [
            (_make_call("ma-1", (1, 2), {"scale": 10}), 1),
            (_make_call("ma-2", (5,)), 1),
            (_make_call("ma-3", (3, 4), {"scale": 2}), 2),
            (_make_call("ma-4", (6,)), 1),
            (_make_call("ma-5", ()), 1),
        ]
        served, failed = run_batch(compute, items, namespace=self.ns, job_id="job-ma", data_client=self.data)
        self.assertEqual((served, failed), (5, set()))
        self.assertEqual(len(calls), 3)
        self.assertEqual(pickle.loads(self._get_result(f1)["payload"]), 30)
        self.assertEqual(pickle.loads(self._get_result(f2)["payload"]), 50)
        self.assertEqual(pickle.loads(self._get_result(f3)["payload"]), 14)
        self.assertEqual(self._get_result(f3)["attempts"], 2)
        self.assertEqual(pickle.loads(self._get_result(f4)["payload"]), 60)
        self.assertEqual(pickle.loads(self._get_result(f5)["payload"]), "zero-arg")

    def test_malformed_expired_and_bad_args_pickle_isolated(self) -> None:
        seen: list[list[int]] = []

        def fn(items: list[int]) -> list[int]:
            seen.append(list(items))
            return [x * 2 for x in items]

        f_expired = self._future("iso-expired")
        f_bad_args = self._future("iso-bad-args")
        f_ok1 = self._future("iso-ok1")
        f_ok2 = self._future("iso-ok2")

        bad_args_raw = encode_call(
            call_id="bad",
            future="iso-bad-args",
            args=b"not-a-valid-pickle",
            deadline_unix_ms=int((time.time() + 30) * 1000),
        )
        items = [
            (b"completely malformed queue payload", 1),
            (_make_call("iso-expired", (99,), deadline_in=-1.0), 1),
            (bad_args_raw, 1),
            (_make_call("iso-ok1", (3,)), 1),
            (_make_call("iso-ok2", (4,)), 1),
        ]
        served, failed = run_batch(fn, items, namespace=self.ns, job_id="job-iso", data_client=self.data)
        # 1 bad-args + 2 valid = 3 served; malformed and expired dropped without counting.
        self.assertEqual((served, failed), (3, set()))
        self.assertEqual(seen, [[3, 4]])

        with self.assertRaises(rvisor.RvisorTimeoutError):
            f_expired.get(timeout=0.1)

        bad_res = self._get_result(f_bad_args)
        self.assertFalse(bad_res["ok"])
        self.assertEqual(pickle.loads(self._get_result(f_ok1)["payload"]), 6)
        self.assertEqual(pickle.loads(self._get_result(f_ok2)["payload"]), 8)

    def test_batch_exception_fans_out_to_all_callers(self) -> None:
        def boom(items: list[int]) -> list[int]:
            raise RuntimeError(f"failed batch of {len(items)}")

        f1 = self._future("boom-1")
        f2 = self._future("boom-2")
        items = [(_make_call("boom-1", (1,)), 1), (_make_call("boom-2", (2,)), 2)]
        served, failed = run_batch(boom, items, namespace=self.ns, job_id="job-boom", data_client=self.data)
        self.assertEqual((served, failed), (2, set()))

        for fut, expected_attempts in ((f1, 1), (f2, 2)):
            ans = self._get_result(fut)
            self.assertFalse(ans["ok"])
            self.assertIn(b"RuntimeError: failed batch of 2", ans["payload"])
            self.assertEqual((ans["job_id"], ans["attempts"]), ("job-boom", expected_attempts))

    def test_return_length_mismatch_and_non_sequence_return_fan_out_value_error(self) -> None:
        # 1. Length mismatch
        f1 = self._future("len-1")
        f2 = self._future("len-2")
        served, failed = run_batch(
            lambda items: [1],
            [(_make_call("len-1", (1,)), 1), (_make_call("len-2", (2,)), 1)],
            namespace=self.ns,
            job_id="job-len",
            data_client=self.data,
        )
        self.assertEqual((served, failed), (2, set()))
        for fut in (f1, f2):
            ans = self._get_result(fut)
            self.assertFalse(ans["ok"])
            self.assertIn(b"ValueError:", ans["payload"])
            self.assertIn(b"returned 1 results for a batch of 2", ans["payload"])

        # 2. Non-sequence return (a str whose len matches the batch size!)
        f3 = self._future("str-1")
        f4 = self._future("str-2")
        served, failed = run_batch(
            lambda items: "ab",
            [(_make_call("str-1", (1,)), 1), (_make_call("str-2", (2,)), 1)],
            namespace=self.ns,
            job_id="job-str",
            data_client=self.data,
        )
        self.assertEqual((served, failed), (2, set()))
        for fut in (f3, f4):
            ans = self._get_result(fut)
            self.assertFalse(ans["ok"])
            self.assertIn(b"ValueError:", ans["payload"])
            self.assertIn(b"list or tuple", ans["payload"])

    def test_per_item_unpicklable_return_isolated(self) -> None:
        def mixed(items: list[int]) -> list[object]:
            return [items[0] * 10, lambda x: x, items[2] * 10]

        f1 = self._future("pick-1")
        f2 = self._future("pick-2")
        f3 = self._future("pick-3")
        items = [
            (_make_call("pick-1", (1,)), 1),
            (_make_call("pick-2", (2,)), 1),
            (_make_call("pick-3", (3,)), 1),
        ]
        served, failed = run_batch(mixed, items, namespace=self.ns, job_id="job-pick", data_client=self.data)
        self.assertEqual((served, failed), (3, set()))

        self.assertEqual(pickle.loads(self._get_result(f1)["payload"]), 10)
        ans2 = self._get_result(f2)
        self.assertFalse(ans2["ok"])
        self.assertEqual(pickle.loads(self._get_result(f3)["payload"]), 30)

    def test_future_resolution_rvisor_error_nacks_only_failed_message(self) -> None:
        stop_flag = [False]

        @rvisor.batched(max_batch_size=3, wait_ms=0)
        def predict(items: list[int]) -> list[int]:
            stop_flag[0] = True
            return [x + 1 for x in items]

        f1 = self._future("nack-1")
        self._future("nack-2")
        f3 = self._future("nack-3")

        m1 = _FakeMessage(_make_call("nack-1", (1,)))
        m2 = _FakeMessage(_make_call("nack-2", (2,)))
        m3 = _FakeMessage(_make_call("nack-3", (3,)))
        fq = _FakeQueue([m1, m2, m3, None])

        orig_result = Future.result

        def flaky_result(self_fut: Future, value: bytes) -> None:
            if self_fut.name == "nack-2":
                raise RvisorError("data server busy")
            return orig_result(self_fut, value)

        with mock.patch.object(Future, "result", autospec=True, side_effect=flaky_result):
            served = serve(predict, fq, namespace=self.ns, job_id="job-nack", stopped=lambda: stop_flag[0], data_client=self.data)  # type: ignore[arg-type]

        self.assertEqual(served, 2)
        self.assertEqual((m1.acked, m1.nacked), (1, 0))
        self.assertEqual((m2.acked, m2.nacked), (0, 1))
        self.assertEqual((m3.acked, m3.nacked), (1, 0))
        self.assertEqual(pickle.loads(self._get_result(f1)["payload"]), 2)
        self.assertEqual(pickle.loads(self._get_result(f3)["payload"]), 4)

    def test_future_open_rvisor_error_nacks_only_failed_message(self) -> None:
        stop_flag = [False]

        @rvisor.batched(max_batch_size=2, wait_ms=0)
        def predict(items: list[int]) -> list[int]:
            stop_flag[0] = True
            return [x * 3 for x in items]

        f1 = self._future("open-1")
        m1 = _FakeMessage(_make_call("open-1", (4,)))
        m2 = _FakeMessage(_make_call("open-2", (5,)))
        fq = _FakeQueue([m1, m2, None])

        orig_future = Future

        def flaky_future(name: str, *args: object, **kwargs: object) -> Future:
            if name == "open-2":
                raise RvisorError("create_or_open_object unavailable")
            return orig_future(name, *args, **kwargs)  # type: ignore[arg-type]

        with mock.patch("rvisor.replica.Future", side_effect=flaky_future):
            served = serve(predict, fq, namespace=self.ns, job_id="job-open", stopped=lambda: stop_flag[0], data_client=self.data)  # type: ignore[arg-type]

        self.assertEqual(served, 1)
        self.assertEqual((m1.acked, m1.nacked), (1, 0))
        self.assertEqual((m2.acked, m2.nacked), (0, 1))
        self.assertEqual(pickle.loads(self._get_result(f1)["payload"]), 12)

    def test_non_string_kwargs_keys_isolated_to_caller(self) -> None:
        def inc(items: list[int]) -> list[int]:
            return [x + 1 for x in items]

        f_bad = self._future("badkw-1")
        f_good = self._future("badkw-2")
        bad_raw = encode_call(
            call_id="c-badkw",
            future="badkw-1",
            args=pickle.dumps(((), {1: "a", "b": 2}), protocol=pickle.HIGHEST_PROTOCOL),
            deadline_unix_ms=int((time.time() + 60.0) * 1000),
        )
        items = [(bad_raw, 1), (_make_call("badkw-2", (9,)), 1)]
        served, failed = run_batch(inc, items, namespace=self.ns, job_id="job-badkw", data_client=self.data)
        self.assertEqual((served, failed), (2, set()))
        bad_ans = self._get_result(f_bad)
        self.assertFalse(bad_ans["ok"])
        self.assertIn(b"TypeError:", bad_ans["payload"])
        self.assertEqual(pickle.loads(self._get_result(f_good)["payload"]), 10)

    def test_in_flight_deadline_interrupts_batch_and_acks(self) -> None:
        stop_flag = [False]

        @rvisor.batched(max_batch_size=2, wait_ms=0)
        def slow(items: list[int]) -> list[int]:
            stop_flag[0] = True
            time.sleep(2.0)
            return items

        self._future("slow-1")
        m1 = _FakeMessage(_make_call("slow-1", (1,), deadline_in=0.15))
        fq = _FakeQueue([m1, None])
        served = serve(slow, fq, namespace=self.ns, job_id="job-slow", stopped=lambda: stop_flag[0], data_client=self.data)  # type: ignore[arg-type]
        self.assertEqual(served, 1)
        self.assertEqual((m1.acked, m1.nacked), (1, 0))


if __name__ == "__main__":
    unittest.main()
