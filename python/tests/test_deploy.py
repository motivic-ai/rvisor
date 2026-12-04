"""A deployed Function end to end without a control plane: `deploy_function` against a stand-in
API client and the in-process data server, a real `python -m rvisor.replica` process, and
`DeployedFunction` calling it."""

from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import pickle
import signal
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest

import rvisor
from rvisor import ApiError, Client, DataClient, NotFoundError, replica
from rvisor.deploy import DeployedFunction, FunctionCallError, FunctionDeadlineError, deploy_function
from rvisor.ids import format_workspace_id
from rvisor.transport import RawHttpResponse
from rvisor.types import FunctionAdmission

from test_data import _MockRvdtServer

MODULE = '''
import time

calls = 0


def add(a, b=0):
    return a + b


def count():
    global calls
    calls += 1
    return calls


def slow(seconds):
    time.sleep(seconds)
    return "done"


def boom():
    raise ValueError("no such thing")


def stubborn(seconds):
    try:
        time.sleep(seconds)
    except Exception:
        return "swallowed"
    return "done"


if __name__ == "__main__":
    raise SystemExit("the deploy script must not run in the replica")
'''
TENANT = 7


class _Api:
    """What `deploy_function` and `DeployedFunction` use of `rvisor.Client`."""

    def __init__(self) -> None:
        self.pool = None
        self.requests: list[tuple[str, dict]] = []
        self.admissions = 0
        self.refusals: list[ApiError] = []
        self.valid_for_ms = 60_000

    def quotas(self):
        return SimpleNamespace(workspace_id=format_workspace_id(TENANT))

    def get_function(self, name, **scope):
        if self.pool is None:
            raise NotFoundError(404, "function pool not found")
        return self.pool

    def _store(self, kind, name, fields):
        self.requests.append((kind, {"name": name, **fields}))
        revision = len(self.requests)
        queue_name = f"fn/{name}/rev/{revision}"
        self.pool = SimpleNamespace(name=name, revision=revision, queue_name=queue_name, **fields)
        return self.pool

    def create_function(self, name, **fields):
        return self._store("create", name, fields)

    def update_function(self, name, **fields):
        return self._store("update", name, fields)

    def admit_function(self, name, **scope):
        self.admissions += 1
        if self.refusals:
            raise self.refusals.pop(0)
        return FunctionAdmission(revision=self.pool.revision, queue_name=self.pool.queue_name,
                                 ready_replicas=1, starting_replicas=0, valid_for_ms=self.valid_for_ms)


class DeployedFunctionTests(unittest.TestCase):
    def setUp(self) -> None:
        self.srv = _MockRvdtServer()
        self.addCleanup(self.srv.close)
        self.data = DataClient(self.srv.url)
        self.addCleanup(self.data.close)
        self.tmp = Path(tempfile.mkdtemp(prefix="rvisor-deploy-"))
        self.addCleanup(lambda: __import__("shutil").rmtree(self.tmp, ignore_errors=True))
        (self.tmp / "userapp.py").write_text(MODULE, encoding="utf-8")
        spec = importlib.util.spec_from_file_location("userapp", self.tmp / "userapp.py")
        self.module = importlib.util.module_from_spec(spec)
        sys.modules["userapp"] = self.module
        self.addCleanup(sys.modules.pop, "userapp", None)
        spec.loader.exec_module(self.module)
        self.api = _Api()

    def deploy(self, fn, **kwargs):
        return deploy_function(fn, image="python", env={"EXTRA": "1"}, client=self.api, data_client=self.data, **kwargs)

    def start_replica(self, job_id: str = "job-replica-one") -> subprocess.Popen:
        env = {k: v for k, v in os.environ.items() if not k.startswith("RVISOR_")}
        env.update(self.api.requests[-1][1]["env"])
        env[replica.ENV_QUEUE] = self.api.pool.queue_name
        env.update(RVISOR_DATA_URL=self.srv.url, RVISOR_REPLICA_JOB_ID=job_id, PYTHONDONTWRITEBYTECODE="1",
                   PYTHONPATH=str(Path(rvisor.__file__).resolve().parents[1]))
        proc = subprocess.Popen([sys.executable, "-m", "rvisor.replica"], env=env, cwd=self.tmp,
                                stderr=subprocess.PIPE, text=True)

        def reap() -> None:
            if proc.poll() is None:
                proc.kill()
            proc.communicate()

        self.addCleanup(reap)
        return proc

    def function(self, name: str) -> DeployedFunction:
        return DeployedFunction(name, client=self.api, data_client=self.data)

    def test_deploy_writes_the_source_the_queue_and_the_pool(self) -> None:
        self.deploy(self.module.add, min_replicas=0, max_replicas=2)
        kind, sent = self.api.requests[-1]
        self.assertEqual((kind, sent["name"], sent["image"], sent["command"]), ("create", "add", "python", ["python3", "-m", "rvisor.replica"]))
        self.assertEqual((sent["min_replicas"], sent["max_replicas"]), (0, 2))
        self.assertNotIn("queue_object_id", sent)
        env = sent["env"]
        self.assertEqual((env["EXTRA"], env[replica.ENV_FUNCTION], env[replica.ENV_NAMESPACE], env[replica.ENV_ENTRY]),
                         ("1", "add", "tenant-7", "add"))
        self.assertNotIn(replica.ENV_QUEUE, env)
        self.assertNotIn("RVISOR_DATA_URL", env)
        source = rvisor.Dict(env[replica.ENV_SOURCE], namespace="tenant-7", codec="bytes", data_client=self.data).get(replica.SOURCE_KEY)
        self.assertEqual(bytes(source).decode(), MODULE)

        # The next deploy is an update checked against the pool's current revision, keeping
        # the same source object.
        self.deploy(self.module.add)
        kind, again = self.api.requests[-1]
        self.assertEqual((kind, again["expected_revision"]), ("update", 1))
        self.assertNotIn("queue_object_id", again)
        self.assertEqual(again["env"][replica.ENV_SOURCE], env[replica.ENV_SOURCE])

    def test_names_and_what_can_be_deployed(self) -> None:
        self.deploy(self.module.slow, name="slow-one")
        self.assertEqual(self.api.requests[-1][1]["name"], "slow-one")

        def nested():
            return 1

        with self.assertRaisesRegex(ValueError, "top level"):
            self.deploy(nested)
        # `@rvisor.Function()` leaves a handle under the name; the replica runs the function in it.
        fn = replica.load_entry("import rvisor\n\n\n@rvisor.Function()\ndef add(a, b=0):\n    return a + b\n", "add", "x")
        self.assertEqual((type(fn).__name__, fn(1, 2)), ("function", 3))
        with self.assertRaises(TypeError):
            replica.load_entry("add = 3\n", "add", "y")

    def test_calls_run_in_the_replica_and_say_which_job_ran_them(self) -> None:
        self.deploy(self.module.add)
        proc = self.start_replica()
        add = self.function("add")
        first = add.call(2, b=3)
        self.assertEqual((first.value, first.job_id, first.attempts), (5, "job-replica-one", 1))
        self.assertEqual(add.remote(40, 2), 42)
        # While the admission is valid a call does not ask again.
        self.assertEqual(self.api.admissions, 1)
        self.api.valid_for_ms = 0
        self.assertEqual(self.function("add").remote(1), 1)
        self.assertEqual(self.function("add").remote(1), 1)
        self.assertEqual(self.api.admissions, 3)
        proc.send_signal(signal.SIGTERM)
        self.assertEqual(proc.wait(timeout=10), 0)

    def test_the_replica_keeps_its_module_between_calls(self) -> None:
        self.deploy(self.module.count)
        self.start_replica()
        count = self.function("count")
        self.assertEqual([count.remote(), count.remote(), count.remote()], [1, 2, 3])

    def test_an_exception_reaches_the_caller_with_the_job(self) -> None:
        self.deploy(self.module.boom)
        self.start_replica()
        with self.assertRaises(FunctionCallError) as caught:
            self.function("boom").remote()
        self.assertIn("ValueError: no such thing", str(caught.exception))
        self.assertEqual((caught.exception.job_id, caught.exception.attempts), ("job-replica-one", 1))
        self.assertNotIsInstance(caught.exception, FunctionDeadlineError)

    def test_a_deadline_is_kept_by_the_caller_and_frees_the_replica(self) -> None:
        self.deploy(self.module.stubborn)
        self.start_replica()
        stubborn = self.function("stubborn")
        start = time.monotonic()
        with self.assertRaises(FunctionDeadlineError) as caught:
            stubborn.remote(30, _deadline=0.6)
        waited = time.monotonic() - start
        self.assertTrue(0.55 <= waited < 3.0, waited)
        self.assertIsInstance(caught.exception, rvisor.RvisorTimeoutError)
        self.assertIsInstance(caught.exception, TimeoutError)
        # The replica dropped the call at the same deadline, although the function catches
        # `Exception`, and takes the next one long before the first would have ended.
        self.assertEqual(stubborn.remote(0, _deadline=10), "done")
        self.assertLess(time.monotonic() - start, 12)
        with self.assertRaises(ValueError):
            stubborn.spawn(1, _deadline=0)
        with self.assertRaises(ValueError):
            stubborn.spawn(1, _deadline=replica.MAX_CALL_SECONDS + 1)

    def test_sigterm_lets_the_call_in_hand_finish(self) -> None:
        self.deploy(self.module.slow)
        proc = self.start_replica()
        slow = self.function("slow")
        slow.remote(0)
        call = slow.spawn(1.5, _deadline=20)
        time.sleep(0.5)
        proc.send_signal(signal.SIGTERM)
        self.assertEqual(call.result().value, "done")
        self.assertEqual(proc.wait(timeout=10), 0)
        self.assertIn("stopping after 2 calls", proc.stderr.read())

    def test_a_call_past_its_deadline_is_not_run_and_the_delivery_count_is_passed_on(self) -> None:
        ran: list[int] = []

        def run(deadline_in: float, attempts: int) -> tuple[bool, rvisor.Future]:
            name = f"call-{len(ran)}-{attempts}"
            handle = rvisor.Future(name, namespace="tenant-7", codec="bytes", data_client=self.data)
            raw = replica.encode_call(call_id="c", future=name, args=pickle.dumps(((1,), {})),
                                      deadline_unix_ms=int((time.time() + deadline_in) * 1000))
            done = replica.run_call(lambda x: ran.append(x) or x, raw, attempts=attempts, namespace="tenant-7",
                                    job_id="job-here", data_client=self.data)
            return done, handle

        done, handle = run(-1.0, 1)
        self.assertEqual((done, ran), (False, []))
        with self.assertRaises(rvisor.RvisorTimeoutError):
            handle.get(timeout=0.2)
        done, handle = run(10.0, 3)
        answer = replica.decode_result(handle.get(timeout=5))
        self.assertEqual((done, ran, answer["job_id"], answer["attempts"]), (True, [1], "job-here", 3))
        self.assertFalse(replica.run_call(lambda: 1, b"not a call", attempts=1, namespace="tenant-7", job_id="j",
                                          data_client=self.data))

    def test_a_refused_admission_is_asked_again_when_the_api_says_when_and_the_deadline_allows(self) -> None:
        self.deploy(self.module.add)
        self.start_replica()
        self.api.refusals = [ApiError(429, "full", code="queue_full", retry_after_s=0),
                             ApiError(503, "no slot", code="replica_spawn_exhausted", retry_after_s=0)]
        self.assertEqual(self.function("add").remote(1, 2), 3)
        self.assertEqual(self.api.admissions, 3)
        # Coming back would be after the deadline, the refusal says nothing about when, or it is
        # another refusal: the caller gets it at once.
        for refusal in (ApiError(429, "full", code="queue_full", retry_after_s=5),
                        ApiError(429, "full", code="queue_full"),
                        ApiError(409, "no spec", code="missing_spec_digest", retry_after_s=0)):
            self.api.refusals = [refusal]
            start = time.monotonic()
            with self.assertRaises(ApiError) as caught:
                self.function("add").remote(1, _deadline=2.0)
            self.assertIs(caught.exception, refusal)
            self.assertLess(time.monotonic() - start, 1.0)

        # The client reads the header off any refused request.
        def refused(headers: dict[str, str]) -> ApiError:
            with self.assertRaises(ApiError) as caught:
                Client._raise_api_error(RawHttpResponse(429, "Too Many Requests", headers, b'{"error":"queue_full","queued":6}'))
            return caught.exception

        self.assertEqual((refused({"retry-after": "1"}).code, refused({"retry-after": "1"}).retry_after_s), ("queue_full", 1))
        self.assertIsNone(refused({}).retry_after_s)

    def test_with_options_before_first_call(self) -> None:
        fn = self.function("add")
        updated = fn.with_options(timeout=5.5)
        self.assertEqual(updated._default_timeout, 5.5)
        self.assertEqual(updated._admitted_until, 0.0)
        self.assertEqual(fn._default_timeout, 30.0)

    def test_a_replica_without_its_environment_says_so(self) -> None:
        env = {k: v for k, v in os.environ.items() if not k.startswith("RVISOR_")}
        env["PYTHONPATH"] = str(Path(rvisor.__file__).resolve().parents[1])
        proc = subprocess.run([sys.executable, "-m", "rvisor.replica"], env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("RVISOR_FUNCTION_NAME is not set", proc.stderr)


if __name__ == "__main__":
    unittest.main()
