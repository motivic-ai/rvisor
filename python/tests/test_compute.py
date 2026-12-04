"""Comprehensive tests for Issue #210 / #212 compute primitives in the Python SDK.

Exercises `Function`, `Workflow`, `Step`, `Cron`, `JobTier.BATCH` + `within`,
`ServiceSpec` / `@app.server`, and `ImageBuildRecipe` against an in-process binary
`RVDT` v2 server (`_MockRvdtServer`) so tests are 100% hermetic and fast.
"""

from __future__ import annotations

import asyncio
from concurrent.futures import ThreadPoolExecutor
import datetime as _dt
import os
import threading
import time
import unittest

from typing import Any

import rvisor
from rvisor import Cron, RetryPolicy
from rvisor.compute import (
    AuthMode,
    BalancingPolicy,
    ExposureMode,
    ScaleFromZeroConfig,
    ServiceSpec,
    resolve_effective_tier,
    validate_tier,
)
from rvisor.data import reset_default_data_client
from rvisor.errors import FutureError
from rvisor.types import JobRuntime, JobTier
from test_data import _MockRvdtServer


class TestComputeSpecsCronBatchServiceAndImageBuild(unittest.TestCase):
    def test_job_tier_ladder_and_batch_within_promotion(self) -> None:
        self.assertEqual(JobTier.coerce("on-demand"), JobTier.ON_DEMAND)
        self.assertEqual(JobTier.coerce("spot"), JobTier.SPOT)
        self.assertEqual(JobTier.coerce("batch"), JobTier.BATCH)
        with self.assertRaises(ValueError):
            JobTier.coerce("general")

        # `within` is only valid with tier='batch' and > 0.
        self.assertEqual(
            validate_tier("batch", within=60.0),
            (JobTier.BATCH, 60.0),
        )
        with self.assertRaises(ValueError):
            validate_tier("spot", within=60.0)
        with self.assertRaises(ValueError):
            validate_tier("batch", within=0.0)
        with self.assertRaises(ValueError):
            validate_tier("batch", within=-5.0)

        # Batch job promotes to spot when `within` expires while fleet is busy.
        t0 = 1_000.0
        self.assertEqual(
            resolve_effective_tier(
                "batch", within=30.0, submitted_at=t0, now=t0 + 10.0, fleet_busy=True
            ),
            JobTier.BATCH,
        )
        self.assertEqual(
            resolve_effective_tier(
                "batch", within=30.0, submitted_at=t0, now=t0 + 30.0, fleet_busy=True
            ),
            JobTier.SPOT,
        )
        self.assertEqual(
            resolve_effective_tier(
                "batch", within=30.0, submitted_at=t0, now=t0 + 60.0, fleet_busy=False
            ),
            JobTier.BATCH,
        )

    def test_job_runtime_validation(self) -> None:
        self.assertEqual(JobRuntime.coerce("rvisor"), JobRuntime.RVISOR)
        self.assertEqual(JobRuntime.coerce("vivid"), JobRuntime.VIVID)
        self.assertEqual(JobRuntime.coerce("bare"), JobRuntime.BARE)
        for bad in ("vm", "docker"):
            with self.assertRaises(ValueError):
                JobRuntime.coerce(bad)

    def test_cron_parsing_orthogonal_flags_and_firing_id(self) -> None:
        # All 4 combinations of orthogonal (at_least_once, cancel_existing_run) are valid.
        for alo in (True, False):
            for cer in (True, False):
                c = Cron("*/15 2-4 * * 1-5", at_least_once=alo, cancel_existing_run=cer)
                self.assertEqual(c.at_least_once, alo)
                self.assertEqual(c.cancel_existing_run, cer)
                rt = Cron.from_dict(c.to_dict())
                self.assertEqual(rt, c)

        # Next fire calculation (including Sunday=7 normalization and leap day).
        c_every5 = Cron("*/5 * * * *")
        base = int(_dt.datetime(2026, 11, 29, 10, 2, 30, tzinfo=_dt.timezone.utc).timestamp())
        nxt = c_every5.next_fire_after(base)
        self.assertEqual(
            _dt.datetime.fromtimestamp(nxt, tz=_dt.timezone.utc),
            _dt.datetime(2026, 11, 29, 10, 5, 0, tzinfo=_dt.timezone.utc),
        )

        c_sun7 = Cron("0 12 * * 7")
        self.assertTrue(c_sun7.matches(_dt.datetime(2026, 11, 29, 12, 0, tzinfo=_dt.timezone.utc)))
        self.assertFalse(c_sun7.matches(_dt.datetime(2026, 11, 30, 12, 0, tzinfo=_dt.timezone.utc)))

        # Deterministic firing ID depends strictly on (schedule_key, scheduled_unix_sec).
        f1 = Cron.firing_id("app.nightly", nxt)
        f2 = Cron.firing_id("app.nightly", nxt)
        f3 = Cron.firing_id("app.nightly", nxt + 300)
        self.assertEqual(f1, f2)
        self.assertNotEqual(f1, f3)

        # Invalid expressions rejected cleanly.
        for bad in ("", "* * *", "60 * * * *", "* 24 * * *", "*/0 * * * *", "5-2 * * * *"):
            with self.assertRaises(ValueError):
                Cron(bad)

    def test_service_spec_rejects_lambdas_and_matches_issue_212_seams(self) -> None:
        app = rvisor.App("inference")

        # Tenant Python lambdas are NEVER permitted as balancing policies.
        with self.assertRaises(TypeError):
            @app.server(port=8080, balancing=lambda reqs: 0)  # type: ignore[arg-type]
            def bad_srv() -> None:
                pass

        # bounded_consistent_hash requires a valid hash_key_source.
        with self.assertRaises(ValueError):
            ServiceSpec(name="bad", port=8080, balancing_policy=BalancingPolicy.BOUNDED_CONSISTENT_HASH)
        with self.assertRaises(ValueError):
            ServiceSpec(
                name="bad-key",
                port=8080,
                balancing_policy="bounded_consistent_hash",  # type: ignore[arg-type]
                hash_key_source="query:foo",
            )

        @app.server(
            port=8080,
            balancing=BalancingPolicy.BOUNDED_CONSISTENT_HASH,
            hash_key_source="header:x-tenant-key",
            load_factor_pct=125,
            exposure=ExposureMode.SHARED_PROXY,
            per_request_router=True,
            drain_timeout=15.0,
            scale_from_zero=ScaleFromZeroConfig(hold_timeout_ms=5_000, max_held_requests=128),
            auth=AuthMode.BEARER_TOKEN,
            min_replicas=0,
            max_replicas=8,
        )
        def api_server() -> str:
            return "serving"

        self.assertEqual(api_server(), "serving")
        self.assertFalse(api_server.spec.ephemeral)
        self.assertEqual(api_server.spec.app_name, "inference")
        d = api_server.spec.to_dict()
        self.assertEqual(d["balancing_policy"], "bounded_consistent_hash")
        self.assertEqual(d["balancing"]["key_source"], "header:x-tenant-key")
        self.assertEqual(d["balancing"]["load_factor_pct"], 125)
        self.assertEqual(d["exposure_mode"], "shared_proxy")
        self.assertEqual(d["auth_mode"], "bearer_token")
        self.assertEqual(d["drain_timeout_ms"], 15_000)
        self.assertEqual(d["scale_from_zero"]["hold_timeout_ms"], 5_000)

        # Bare `@rvisor.Server` is ephemeral.
        @rvisor.Server(port=9000, balancing="least_loaded_reported", exposure="public_ipv6")
        def eph_srv() -> str:
            return "ephemeral"

        self.assertTrue(eph_srv.spec.ephemeral)
        self.assertEqual(eph_srv.spec.balancing_policy, BalancingPolicy.LEAST_LOADED_REPORTED)
        self.assertEqual(eph_srv.spec.exposure_mode, ExposureMode.PUBLIC_IPV6)

    def test_image_build_recipe_delta_steps_and_full_final_image(self) -> None:
        img = (
            rvisor.Image.debian_slim("3.12")
            .pip_install("numpy", "requests")
            .env({"PYTHONUNBUFFERED": "1"})
            .run_commands("mkdir -p /app")
            .copy(".", "/app")
        )
        assert img.build_recipe is not None
        self.assertEqual(img.build_recipe.final_snapshot_mode, "full")
        self.assertEqual(len(img.build_recipe.steps), 4)
        self.assertTrue(all(s.snapshot_mode == "delta" for s in img.build_recipe.steps))
        df = img.build_recipe.to_dockerfile()
        self.assertIn("FROM python:3.12-slim", df)
        self.assertIn("RUN pip install --no-cache-dir numpy requests", df)
        self.assertIn("ENV PYTHONUNBUFFERED=1", df)
        self.assertIn("COPY . /app", df)

        from_df = rvisor.Image.from_dockerfile("FROM alpine:3.20\nRUN apk add curl\n", no_cache=True)
        assert from_df.build_recipe is not None
        self.assertEqual(from_df.build_recipe.base_image, "alpine:3.20")
        self.assertTrue(from_df.build_recipe.no_cache)
        self.assertEqual(len(from_df.build_recipe.steps), 1)


class TestFunctionsWorkflowsStepsAndCronOnRvdt(unittest.TestCase):
    def setUp(self) -> None:
        self._srv = _MockRvdtServer()
        self._old_data_url = os.environ.get("RVISOR_DATA_URL")
        os.environ["RVISOR_DATA_URL"] = self._srv.url
        reset_default_data_client()

    def tearDown(self) -> None:
        reset_default_data_client()
        if self._old_data_url is None:
            os.environ.pop("RVISOR_DATA_URL", None)
        else:
            os.environ["RVISOR_DATA_URL"] = self._old_data_url
        self._srv.close()

    def test_function_remote_spawn_await_map_bytes_and_external_worker(self) -> None:
        app = rvisor.App("fn-suite")

        @app.function(runtime="rvisor")
        def square(x: int, *, add: int = 0) -> int:
            return x * x + add

        # Functions default to tier='spot'.
        self.assertEqual(square.tier, JobTier.SPOT)
        self.assertFalse(square.ephemeral)

        @rvisor.Function(serialize="bytes")
        def reverse_bytes(payload: bytes) -> bytes:
            return payload[::-1]

        self.assertTrue(reverse_bytes.ephemeral)
        self.assertEqual(reverse_bytes.tier, JobTier.SPOT)

        @app.function(auto_worker=False)
        def external_add(a: int, b: int) -> int:
            return a + b

        @rvisor.Function()
        def boom(msg: str) -> None:
            raise RuntimeError(msg)

        with app.run():
            # Blocking .remote() and .with_options(...)
            self.assertEqual(square.remote(6, add=3), 39)
            self.assertEqual(
                square.with_options(timeout=5.0, tier="on-demand").remote(5, add=2),
                27,
            )

            # Non-blocking .spawn() -> awaitable FunctionCall backed by real FutureHandle
            call = square.spawn(7)
            self.assertEqual(asyncio.run(self._await_call(call)), 49)

            # Concurrent .map() fan-out preserving input order
            self.assertEqual(square.map([1, 2, 3, 4, 5]), [1, 4, 9, 16, 25])

            # Raw bytes codec (no pickle)
            self.assertEqual(reverse_bytes.remote(b"rvisor"), b"rosivr")
            with self.assertRaises(TypeError):
                reverse_bytes.remote("not-bytes")  # type: ignore[arg-type]

            # Explicit external worker draining real rvisor.Queue -> resolving real rvisor.Future
            ext_call = external_add.spawn(19, 23)
            self.assertFalse(ext_call.done())
            self.assertTrue(external_add.run_worker_once(timeout=2.0))
            self.assertEqual(ext_call.get(timeout=2.0), 42)

            # Remote exceptions surface cleanly as FutureError
            with self.assertRaises(FutureError) as exc_ctx:
                boom.remote("kaboom-fn")
            self.assertIn("kaboom-fn", exc_ctx.exception.message)

    @staticmethod
    async def _await_call(call: Any) -> Any:
        return await call

    def test_workflow_o1_status_durable_replay_retry_fanout_and_cas_first_commit_wins(self) -> None:
        app = rvisor.App("wf-suite")
        step_runs: dict[str, int] = {"fetch": 0, "flaky": 0, "combine": 0}
        flaky_fail_once = {"remaining": 2}

        @app.step()
        def fetch(item: int) -> int:
            step_runs["fetch"] += 1
            return item * 10

        @app.step(retry_policy=RetryPolicy(max_retries=3, initial_delay_s=0.005, max_delay_s=0.02))
        def flaky(val: int) -> int:
            step_runs["flaky"] += 1
            if flaky_fail_once["remaining"] > 0:
                flaky_fail_once["remaining"] -= 1
                raise ValueError("transient network hiccup")
            return val + 1

        @app.step()
        def combine(vals: list[int]) -> int:
            step_runs["combine"] += 1
            return sum(vals)

        @app.workflow()
        def pipeline(items: list[int]) -> int:
            # Parallel fan-out via step.spawn() + ordinary Python loop
            handles = [fetch.spawn(x, key=f"fetch-{i}") for i, x in enumerate(items)]
            fetched = [h.get(timeout=5.0) for h in handles]
            adjusted = [flaky(v, key=f"flaky-{i}") for i, v in enumerate(fetched)]
            return combine(adjusted, key="combine")

        # Workflows and steps default to tier='spot'.
        self.assertEqual(pipeline.tier, JobTier.SPOT)
        self.assertEqual(fetch.tier, JobTier.SPOT)

        with app.run():
            run = pipeline.start([1, 2, 3, 4], tier="batch", within=120.0)
            out = run.get(timeout=10.0)
            self.assertEqual(out, 11 + 21 + 31 + 41)
            waited_st = run.wait(timeout=10.0)
            self.assertEqual(waited_st.state, "completed")
            self.assertFalse(hasattr(waited_st, "future_read_token"))
            self.assertFalse(hasattr(waited_st, "future_write_token"))
            self.assertEqual(step_runs["fetch"], 4)
            self.assertEqual(step_runs["flaky"], 6)  # 4 items + 2 transient retries
            self.assertEqual(step_runs["combine"], 1)

            # Verify O(1) network calls for run.status() (EXACTLY 1 dict_get call for a 9-step run!).
            dc = run._data_client
            orig_dict_get = dc.dict_get
            call_count = 0

            def counting_dict_get(*args: Any, **kwargs: Any) -> Any:
                nonlocal call_count
                call_count += 1
                return orig_dict_get(*args, **kwargs)

            dc.dict_get = counting_dict_get  # type: ignore[method-assign]
            try:
                st = run.status()
            finally:
                dc.dict_get = orig_dict_get  # type: ignore[method-assign]

            self.assertEqual(call_count, 1)
            self.assertEqual(st.state, "completed")
            self.assertEqual(st.tier, "batch")
            self.assertEqual(st.within_s, 120.0)
            self.assertEqual(len(st.steps), 9)
            self.assertEqual(st.decode_output(), 104)

            # Journal Ring holds exactly 9 immutable step commit records.
            journal = pipeline.read_journal()
            self.assertEqual(len(journal), 9)

            # First-commit-wins CAS check: attempting to re-commit an already-committed step
            # returns the original winner and does NOT append a duplicate journal entry.
            import pickle

            winner = run._commit_step_result(
                step_key="combine",
                step_name="combine",
                attempt_count=2,
                result_bytes=pickle.dumps(999999),
            )
            self.assertEqual(pickle.loads(winner), 104)
            self.assertEqual(len(pipeline.read_journal()), 9)

    def test_workflow_pause_resume_fork_and_cancel(self) -> None:
        app = rvisor.App("wf-lifecycle")
        counts = {"s1": 0, "s2": 0, "s3": 0}
        gate_after_s1 = threading.Event()
        s1_done = threading.Event()

        @app.step()
        def s1(x: int) -> int:
            counts["s1"] += 1
            return x + 10

        @app.step()
        def s2(x: int) -> int:
            counts["s2"] += 1
            return x * 2

        @app.step()
        def s3(x: int) -> int:
            counts["s3"] += 1
            return x + 5

        @app.workflow()
        def three_step(x: int) -> int:
            a = s1(x, key="s1")
            s1_done.set()
            gate_after_s1.wait(timeout=5.0)
            b = s2(a, key="s2")
            return s3(b, key="s3")

        with app.run():
            run = three_step.start(5)
            self.assertTrue(s1_done.wait(timeout=5.0))
            # Cooperatively pause while blocked between s1 and s2, then release gate.
            paused_st = run.pause()
            self.assertEqual(paused_st.state, "paused")
            self.assertIn("s1", paused_st.steps)
            self.assertNotIn("s2", paused_st.steps)
            gate_after_s1.set()
            assert run._runner_threads
            for t in list(run._runner_threads):
                t.join(timeout=5.0)
            self.assertEqual(counts["s2"], 0)
            # Resuming must carry s1 forward from journal (never re-running s1) and finish s2+s3.
            run.resume()
            result = run.get(timeout=5.0)
            self.assertEqual(result, ((5 + 10) * 2) + 5)
            self.assertEqual(counts["s1"], 1)
            self.assertEqual(counts["s2"], 1)
            self.assertEqual(counts["s3"], 1)

            # Fork from s1: s1 MUST NOT re-execute; s2 and s3 run fresh!
            s1_before_fork = counts["s1"]
            s2_before_fork = counts["s2"]
            forked = run.fork(from_step="s1")
            fork_res = forked.get(timeout=5.0)
            self.assertEqual(fork_res, 35)
            self.assertEqual(forked.status().parent_run_id, run.run_id)
            self.assertEqual(counts["s1"], s1_before_fork)
            self.assertEqual(counts["s2"], s2_before_fork + 1)

            # Cancel a paused run cleanly.
            paused_run = three_step.start(1, start_paused=True)
            self.assertEqual(paused_run.status().state, "paused")
            cancelled_st = paused_run.cancel()
            self.assertEqual(cancelled_st.state, "cancelled")
            with self.assertRaises(FutureError):
                paused_run.get(timeout=2.0)

    def test_cron_orthogonal_at_least_once_and_cancel_existing_run(self) -> None:
        app = rvisor.App("wf-cron")
        hold_ev = threading.Event()
        entered_ev = threading.Event()

        @app.step()
        def slow_step(tag: str) -> str:
            entered_ev.set()
            hold_ev.wait(timeout=5.0)
            return f"done:{tag}"

        @app.workflow(schedule=Cron("*/5 * * * *", at_least_once=True, cancel_existing_run=True))
        def cancel_wf(tag: str) -> str:
            return slow_step(tag, key="slow")

        @app.workflow(schedule=Cron("*/5 * * * *", at_least_once=True, cancel_existing_run=False))
        def overlap_wf(tag: str) -> str:
            return f"ok:{tag}"

        with app.run():
            slot1 = 1_764_410_400
            slot2 = slot1 + 300

            # 1. at_least_once=True deduplicates identical firing slot -> same run_id!
            r1 = cancel_wf.trigger_cron(slot1, "slot1")
            r1_dup = cancel_wf.trigger_cron(slot1, "slot1")
            self.assertEqual(r1.run_id, r1_dup.run_id)
            self.assertTrue(entered_ev.wait(timeout=5.0))

            # 2. cancel_existing_run=True cancels still-running r1 when slot2 fires!
            r2 = cancel_wf.trigger_cron(slot2, "slot2")
            self.assertNotEqual(r2.run_id, r1.run_id)
            self.assertEqual(r1.status().state, "cancelled")
            hold_ev.set()
            self.assertEqual(r2.get(timeout=5.0), "done:slot2")

            # 3. cancel_existing_run=False lets distinct slots run independently.
            o1 = overlap_wf.trigger_cron(slot1, "a")
            o2 = overlap_wf.trigger_cron(slot2, "b")
            self.assertEqual(o1.get(timeout=5.0), "ok:a")
            self.assertEqual(o2.get(timeout=5.0), "ok:b")
            # Re-delivering slot1 still deduplicates because at_least_once=True!
            self.assertEqual(overlap_wf.trigger_cron(slot1, "a").run_id, o1.run_id)

    def test_pr222_review_regressions_concurrency_fencing_cron_and_image(self) -> None:
        # Blocking #7 + Nit #1: Cron Sunday-7 step syntax and leap-century Feb 29 (2096 -> 2104).
        c7_1 = Cron("0 0 * * 7/1")
        self.assertEqual(c7_1._dows, frozenset({0, 1, 2, 3, 4, 5, 6}))
        c7_2 = Cron("0 0 * * 7/2")
        self.assertEqual(c7_2._dows, frozenset({0, 2, 4, 6}))
        c_leap = Cron("0 0 29 2 *")
        after_2096 = _dt.datetime(2096, 3, 1, 0, 0, tzinfo=_dt.timezone.utc).timestamp()
        nxt_leap = _dt.datetime.fromtimestamp(c_leap.next_fire_after(after_2096), tz=_dt.timezone.utc)
        self.assertEqual((nxt_leap.year, nxt_leap.month, nxt_leap.day), (2104, 2, 29))

        # Nit #3: Image.pip_install quotes version specs & rejects embedded newlines.
        img = rvisor.Image.debian_slim().pip_install("numpy>=1.26", "requests<3")
        assert img.build_recipe is not None
        df_quoted = img.build_recipe.to_dockerfile()
        self.assertIn("'numpy>=1.26'", df_quoted)
        self.assertIn("'requests<3'", df_quoted)
        with self.assertRaises(ValueError):
            rvisor.Image.debian_slim().run_commands("echo ok\nRUN rm -rf /")
        with self.assertRaises(ValueError):
            rvisor.Image.debian_slim().env({"BAD\nKEY": "1"})
        with self.assertRaises(ValueError):
            rvisor.Image.debian_slim().copy("a.txt", "/app\nRUN bad")

        # Blocking #1 & #6: Concurrent Function.spawn spawns only one worker pool per frame key
        # and honors explicit App(data_url=...) even when RVISOR_DATA_URL is unset outside app.run().
        saved_env = os.environ.pop("RVISOR_DATA_URL", None)
        reset_default_data_client()
        app_direct = rvisor.App("fn-direct-url", data_url=self._srv.url)

        @app_direct.function(worker_concurrency=2)
        def double(x: int) -> int:
            return x * 2

        try:
            with ThreadPoolExecutor(max_workers=8) as pool:
                futs = [pool.submit(double.spawn, i) for i in range(16)]
                calls = [f.result(timeout=5.0) for f in futs]
            self.assertEqual(sorted(c.get(timeout=5.0) for c in calls), [i * 2 for i in range(16)])
            self.assertEqual(len(double._workers), 1)
            only_pool = next(iter(double._workers.values()))
            self.assertEqual(len(only_pool[1]), 2)
        finally:
            double.stop_worker()
            self.assertEqual(len(double._workers), 0)
            if saved_env is not None:
                os.environ["RVISOR_DATA_URL"] = saved_env
            reset_default_data_client()

        # Blocking #3 & #4: Pausing during a Step.spawn fan-out pauses cleanly (NOT state='failed'),
        # and cancelling a run prevents in-flight steps from mutating summary_dict or journal_ring.
        app_wf = rvisor.App("wf-fanout-pause")
        in_step = threading.Event()
        release_step = threading.Event()
        after_s1 = threading.Event()
        continue_after_s1 = threading.Event()

        @app_wf.step()
        def fan_step(v: int) -> int:
            in_step.set()
            release_step.wait(timeout=5.0)
            return v * 10

        @app_wf.workflow()
        def fan_wf() -> list[int]:
            h1 = fan_step.spawn(1, key="f1")
            h2 = fan_step.spawn(2, key="f2")
            return [h1.get(timeout=5.0), h2.get(timeout=5.0)]

        @app_wf.step()
        def gate_step() -> str:
            after_s1.set()
            continue_after_s1.wait(timeout=5.0)
            return "gated"

        @app_wf.workflow()
        def cancel_fenced_wf() -> str:
            return gate_step(key="only")

        with app_wf.run():
            run_p = fan_wf.start()
            self.assertTrue(in_step.wait(timeout=5.0))
            run_p.pause()
            release_step.set()
            # Give runner thread a brief moment to unwind cleanly on _WorkflowPausedSignal.
            for _ in range(50):
                if all(not t.is_alive() for t in list(run_p._runner_threads)):
                    break
                time.sleep(0.01)
            self.assertEqual(run_p.status().state, "paused")
            run_p.resume()
            self.assertEqual(run_p.get(timeout=5.0), [10, 20])
            self.assertEqual(run_p.status().state, "completed")

            # Blocking #2: journal_seq stays strictly monotonic even after a sparse-seq fork.
            st_p = run_p.status()
            first_key = min(st_p.steps.values(), key=lambda s: s.journal_seq).step_key
            forked_p = run_p.fork(from_step=first_key)
            self.assertEqual(forked_p.get(timeout=5.0), [10, 20])
            f_seqs = sorted(s.journal_seq for s in forked_p.status().steps.values())
            self.assertEqual(len(f_seqs), len(set(f_seqs)))
            self.assertGreater(f_seqs[-1], f_seqs[0])

            # Cancelled run: late-finishing step must NOT commit into summary_dict or journal_ring.
            j_before = len(cancel_fenced_wf.read_journal())
            run_c = cancel_fenced_wf.start()
            self.assertTrue(after_s1.wait(timeout=5.0))
            run_c.cancel()
            continue_after_s1.set()
            for _ in range(50):
                if all(not t.is_alive() for t in list(run_c._runner_threads)):
                    break
                time.sleep(0.01)
            st_c = run_c.status()
            self.assertEqual(st_c.state, "cancelled")
            self.assertEqual(len(st_c.steps), 0)
            self.assertEqual(len(cancel_fenced_wf.read_journal()), j_before)

        # Blocking #5: Concurrent same-slot trigger_cron (zero KeyError), no slot poisoning
        # on validation error, and cross-frame cancel_existing_run.
        app_cron = rvisor.App("wf-cron-race")
        cron_hold = threading.Event()
        cron_entered = threading.Event()

        @app_cron.step()
        def block_step(tag: str) -> str:
            cron_entered.set()
            cron_hold.wait(timeout=5.0)
            return f"ok:{tag}"

        @app_cron.workflow(schedule=Cron("*/5 * * * *", at_least_once=True, cancel_existing_run=True))
        def race_wf(tag: str) -> str:
            return block_step(tag, key="b")

        slot_bad = 1_764_420_000
        slot_race = 1_764_420_300
        slot_next = 1_764_420_600
        with app_cron.run():
            # Validation error (`within` is only allowed on `batch`) must NOT poison slot_bad.
            with self.assertRaises(ValueError):
                race_wf.trigger_cron(slot_bad, "x", tier="spot", within=60.0)
            cron_hold.set()
            good = race_wf.trigger_cron(slot_bad, "ok-after-err", tier="spot")
            self.assertEqual(good.get(timeout=5.0), "ok:ok-after-err")

            # Concurrent same-slot deliveries all resolve to the exact same run_id without KeyError.
            cron_hold.clear()
            cron_entered.clear()
            with ThreadPoolExecutor(max_workers=6) as pool:
                futs = [pool.submit(race_wf.trigger_cron, slot_race, "concurrent") for _ in range(6)]
                runs = [f.result(timeout=5.0) for f in futs]
            self.assertEqual(len({r.run_id for r in runs}), 1)
            first_rid = runs[0].run_id
            self.assertTrue(cron_entered.wait(timeout=5.0))
            # Even after closing local run cache (simulating a new app.run() frame / process),
            # cancel_existing_run=True cancels first_rid via cron_dict!
            race_wf.close_runs()
            r_next = race_wf.trigger_cron(slot_next, "next")
            self.assertNotEqual(r_next.run_id, first_rid)
            self.assertEqual(race_wf.get_run_status(first_rid).state, "cancelled")
            cron_hold.set()
            self.assertEqual(r_next.get(timeout=5.0), "ok:next")


if __name__ == "__main__":
    unittest.main()
