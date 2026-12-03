"""Unit and end-to-end tests for the parity Modal adapter and open-loop driver."""

from __future__ import annotations

from collections import deque
import contextlib
import io
import json
import os
from pathlib import Path
import queue as std_queue
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import types
from typing import Any
import unittest
from unittest import mock

_PARITY_DIR = Path(__file__).resolve().parent
_WORKLOADS_DIR = Path(__file__).resolve().parents[2] / "rvisor-infra-data" / "workloads"
for _p in (_PARITY_DIR, _WORKLOADS_DIR):
    _s = str(_p)
    if _s not in sys.path:
        sys.path.insert(0, _s)

from data_workloads.checker import is_linearizable_reads
from data_workloads.ports import Adapter, Ambiguous, CAP_DICT, CAP_QUEUE, DictPort, QueuePort, Rejected
from data_workloads.workloads import (
    DictHotClient,
    DictRwClient,
    QueueConsumerClient,
    QueueProducerClient,
    QueueRevisionsConsumerClient,
    QueueRevisionsProducerClient,
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_DICT_HOT,
    WORKLOAD_DICT_RW,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_QUEUE_REVISIONS,
    WORKLOAD_RING_FANOUT,
    WorkloadConfig,
    validate_capabilities,
)
import driver
from modal_adapter import (
    MAX_OBJECT_NAME_LEN,
    ModalAdapter,
    ModalObjectNotFoundError,
    map_object_name,
    workload_objects,
)
from shared_memory_adapter import (
    FAULT_CLIENT_FATAL,
    FAULT_DROP_ACKED_QUEUE_ITEM,
    FAULT_FUTURE_LOSE_WAKE,
    FAULT_REJECT_GET,
    FAULT_STALE_DICT_VALUE,
    FAULT_STUCK_CALL,
)

_APP_ID_RE = re.compile(r"^ap-[a-zA-Z0-9]{22}$")
_VALID_NAME_RE = re.compile(r"^[a-zA-Z0-9-_.]+$")


def _assert_valid_modal_name(name: str) -> None:
    if len(name) > 64 or _VALID_NAME_RE.match(name) is None or _APP_ID_RE.match(name) is not None:
        raise ValueError(f"invalid modal object name: {name!r}")


def _pop_fault(slot: Any) -> BaseException | None:
    if slot is None:
        return None
    if isinstance(slot, deque):
        return slot.popleft() if slot else None
    if isinstance(slot, list):
        return slot.pop(0) if slot else None
    if isinstance(slot, BaseException):
        return slot
    return None


def _build_fake_modal() -> tuple[types.ModuleType, dict[str, Any]]:
    """Build an in-memory fake `modal` module faithful to Modal 1.7.0 semantics.

    - `from_name` hydrates lazily on first RPC (or explicit `.hydrate()`), raising
      `NotFoundError` there when `create_if_missing=False` and the object is absent.
    - Stores dicts and queues scoped by `environment_name` and records `environment_name`
      and `client` kwargs on every manager/handle call.
    - Honours `block` and `timeout` on queue puts (with optional `queue_maxsize`) and gets.
    """
    lock = threading.RLock()
    state: dict[str, Any] = {
        "dicts": {},  # (env_key, name) -> dict[Any, Any]
        "queues": {},  # (env_key, name) -> (deque[Any], threading.Condition)
        "created_dicts": [],
        "created_queues": [],
        "deleted_dicts": [],
        "deleted_queues": [],
        "create_calls": [],
        "delete_calls": [],
        "from_name_calls": [],
        "put_calls": [],
        "get_calls": [],
        "list_calls": 0,
        "dict_calls": 0,
        "queue_calls": 0,
        "queue_maxsize": None,
        "fail_dict_create": None,
        "fail_queue_create": None,
        "fail_dict_delete": None,
        "fail_queue_delete": None,
        "fail_dict_put": None,
        "fail_dict_get": None,
        "fail_queue_put": None,
        "fail_queue_put_many": None,
        "fail_queue_get": None,
        "fail_queue_get_many": None,
        "return_dict_get": None,
        "return_queue_get": None,
        "return_queue_get_many": None,
    }

    exc_mod = types.ModuleType("modal.exception")

    class Error(Exception):
        pass

    class AlreadyExistsError(Error):
        pass

    class AuthError(Error):
        pass

    class NotFoundError(Error):
        pass

    class InvalidError(Error):
        pass

    class ServiceError(Error):
        pass

    class TimeoutError(Error):  # noqa: A001 - matches modal.exception.TimeoutError
        pass

    class ConnectionError(Error):  # noqa: A001 - matches modal.exception.ConnectionError
        pass

    class RequestSizeError(Error):
        pass

    exc_mod.Error = Error  # type: ignore[attr-defined]
    exc_mod.AlreadyExistsError = AlreadyExistsError  # type: ignore[attr-defined]
    exc_mod.AuthError = AuthError  # type: ignore[attr-defined]
    exc_mod.NotFoundError = NotFoundError  # type: ignore[attr-defined]
    exc_mod.InvalidError = InvalidError  # type: ignore[attr-defined]
    exc_mod.ServiceError = ServiceError  # type: ignore[attr-defined]
    exc_mod.TimeoutError = TimeoutError  # type: ignore[attr-defined]
    exc_mod.ConnectionError = ConnectionError  # type: ignore[attr-defined]
    exc_mod.RequestSizeError = RequestSizeError  # type: ignore[attr-defined]

    def _env_key(environment_name: str | None) -> str:
        return environment_name or ""

    class _FakeDictManager:
        def create(
            self,
            name: str,
            *,
            allow_existing: bool = False,
            environment_name: str | None = None,
            client: Any = None,
        ) -> None:
            _assert_valid_modal_name(name)
            with lock:
                state["create_calls"].append(
                    {
                        "kind": "dict",
                        "name": name,
                        "allow_existing": allow_existing,
                        "environment_name": environment_name,
                        "client": client,
                    }
                )
                fault = _pop_fault(state["fail_dict_create"])
                if fault is not None:
                    raise fault
                key = (_env_key(environment_name), name)
                if key in state["dicts"]:
                    if not allow_existing:
                        raise AlreadyExistsError(f"dict {name!r} exists")
                    return
                state["dicts"][key] = {}
                state["created_dicts"].append(name)

        def list(self, **_kwargs: Any) -> list[Any]:
            with lock:
                state["list_calls"] += 1
            return []

        def delete(
            self,
            name: str,
            *,
            allow_missing: bool = False,
            environment_name: str | None = None,
            client: Any = None,
        ) -> None:
            with lock:
                state["delete_calls"].append(
                    {
                        "kind": "dict",
                        "name": name,
                        "allow_missing": allow_missing,
                        "environment_name": environment_name,
                        "client": client,
                    }
                )
                fault = _pop_fault(state["fail_dict_delete"])
                if fault is not None:
                    raise fault
                key = (_env_key(environment_name), name)
                if key not in state["dicts"]:
                    if not allow_missing:
                        raise NotFoundError(f"dict {name!r} missing")
                    return
                del state["dicts"][key]
                state["deleted_dicts"].append(name)

    class _FakeDict:
        objects = _FakeDictManager()

        def __init__(
            self,
            name: str,
            *,
            environment_name: str | None = None,
            create_if_missing: bool = False,
            client: Any = None,
        ) -> None:
            self._name = name
            self._environment_name = environment_name
            self._create_if_missing = create_if_missing
            self._client = client
            self._is_hydrated = False

        @staticmethod
        def from_name(
            name: str,
            *,
            environment_name: str | None = None,
            create_if_missing: bool = False,
            client: Any = None,
        ) -> _FakeDict:
            _assert_valid_modal_name(name)
            with lock:
                state["from_name_calls"].append(
                    {
                        "kind": "dict",
                        "name": name,
                        "environment_name": environment_name,
                        "create_if_missing": create_if_missing,
                        "client": client,
                    }
                )
            # Faithful to Modal 1.7.0: lazy handle, no existence check until first RPC / hydrate().
            return _FakeDict(
                name,
                environment_name=environment_name,
                create_if_missing=create_if_missing,
                client=client,
            )

        def hydrate(self, client: Any = None) -> _FakeDict:
            if client is not None:
                self._client = client
            with lock:
                key = (_env_key(self._environment_name), self._name)
                if key not in state["dicts"]:
                    if self._create_if_missing:
                        state["dicts"][key] = {}
                    else:
                        raise NotFoundError(f"dict {self._name!r} not found")
                self._is_hydrated = True
            return self

        def _store(self) -> dict[Any, Any]:
            if not self._is_hydrated:
                self.hydrate()
            key = (_env_key(self._environment_name), self._name)
            if key not in state["dicts"]:
                raise NotFoundError(f"dict {self._name!r} not found")
            return state["dicts"][key]

        def put(self, key: Any, value: Any, *, skip_if_exists: bool = False) -> bool:
            with lock:
                state["dict_calls"] += 1
                fault = _pop_fault(state["fail_dict_put"])
                if fault is not None:
                    raise fault
                store = self._store()
                if skip_if_exists and key in store:
                    return False
                store[key] = value
                return True

        def get(self, key: Any, default: Any = None) -> Any:
            with lock:
                state["dict_calls"] += 1
                fault = _pop_fault(state["fail_dict_get"])
                if fault is not None:
                    raise fault
                if state["return_dict_get"] is not None:
                    return state["return_dict_get"]
                return self._store().get(key, default)

    class _FakeQueueManager:
        def create(
            self,
            name: str,
            *,
            allow_existing: bool = False,
            environment_name: str | None = None,
            client: Any = None,
        ) -> None:
            _assert_valid_modal_name(name)
            with lock:
                state["create_calls"].append(
                    {
                        "kind": "queue",
                        "name": name,
                        "allow_existing": allow_existing,
                        "environment_name": environment_name,
                        "client": client,
                    }
                )
                fault = _pop_fault(state["fail_queue_create"])
                if fault is not None:
                    raise fault
                key = (_env_key(environment_name), name)
                if key in state["queues"]:
                    if not allow_existing:
                        raise AlreadyExistsError(f"queue {name!r} exists")
                    return
                state["queues"][key] = (deque(), threading.Condition(lock))
                state["created_queues"].append(name)

        def list(self, **_kwargs: Any) -> list[Any]:
            with lock:
                state["list_calls"] += 1
            return []

        def delete(
            self,
            name: str,
            *,
            allow_missing: bool = False,
            environment_name: str | None = None,
            client: Any = None,
        ) -> None:
            with lock:
                state["delete_calls"].append(
                    {
                        "kind": "queue",
                        "name": name,
                        "allow_missing": allow_missing,
                        "environment_name": environment_name,
                        "client": client,
                    }
                )
                fault = _pop_fault(state["fail_queue_delete"])
                if fault is not None:
                    raise fault
                key = (_env_key(environment_name), name)
                if key not in state["queues"]:
                    if not allow_missing:
                        raise NotFoundError(f"queue {name!r} missing")
                    return
                _q, cond = state["queues"].pop(key)
                cond.notify_all()
                state["deleted_queues"].append(name)

    class _FakeQueue:
        objects = _FakeQueueManager()

        def __init__(
            self,
            name: str,
            *,
            environment_name: str | None = None,
            create_if_missing: bool = False,
            client: Any = None,
        ) -> None:
            self._name = name
            self._environment_name = environment_name
            self._create_if_missing = create_if_missing
            self._client = client
            self._is_hydrated = False

        @staticmethod
        def from_name(
            name: str,
            *,
            environment_name: str | None = None,
            create_if_missing: bool = False,
            client: Any = None,
        ) -> _FakeQueue:
            _assert_valid_modal_name(name)
            with lock:
                state["from_name_calls"].append(
                    {
                        "kind": "queue",
                        "name": name,
                        "environment_name": environment_name,
                        "create_if_missing": create_if_missing,
                        "client": client,
                    }
                )
            return _FakeQueue(
                name,
                environment_name=environment_name,
                create_if_missing=create_if_missing,
                client=client,
            )

        def hydrate(self, client: Any = None) -> _FakeQueue:
            if client is not None:
                self._client = client
            with lock:
                key = (_env_key(self._environment_name), self._name)
                if key not in state["queues"]:
                    if self._create_if_missing:
                        state["queues"][key] = (deque(), threading.Condition(lock))
                    else:
                        raise NotFoundError(f"queue {self._name!r} not found")
                self._is_hydrated = True
            return self

        def _entry(self) -> tuple[deque[Any], threading.Condition]:
            if not self._is_hydrated:
                self.hydrate()
            key = (_env_key(self._environment_name), self._name)
            if key not in state["queues"]:
                raise NotFoundError(f"queue {self._name!r} not found")
            return state["queues"][key]

        def _put_impl(self, items: list[Any], block: bool, timeout: float | None) -> None:
            q, cond = self._entry()
            maxsize = state["queue_maxsize"]
            if maxsize is not None and len(items) > maxsize:
                raise std_queue.Full("batch exceeds fake queue capacity")
            deadline = None if (not block or timeout is None) else (time.monotonic() + max(0.0, timeout))
            while maxsize is not None and len(q) + len(items) > maxsize:
                if not block:
                    raise std_queue.Full("fake queue is full")
                if deadline is not None:
                    rem = deadline - time.monotonic()
                    if rem <= 0.0:
                        raise std_queue.Full("fake queue put timed out")
                    cond.wait(timeout=rem)
                else:
                    cond.wait(timeout=0.05)
                key = (_env_key(self._environment_name), self._name)
                if key not in state["queues"]:
                    raise NotFoundError(f"queue {self._name!r} not found")
            for item in items:
                q.append(item)
            cond.notify_all()

        def put(
            self,
            v: Any,
            block: bool = True,
            timeout: float | None = None,
            *,
            partition: str | None = None,
            partition_ttl: int = 24 * 3600,
        ) -> None:
            del partition, partition_ttl
            with lock:
                state["queue_calls"] += 1
                state["put_calls"].append({"method": "put", "block": block, "timeout": timeout})
                fault = _pop_fault(state["fail_queue_put"])
                if fault is not None:
                    raise fault
                self._put_impl([v], block, timeout)

        def put_many(
            self,
            vs: list[Any],
            block: bool = True,
            timeout: float | None = None,
            *,
            partition: str | None = None,
            partition_ttl: int = 24 * 3600,
        ) -> None:
            del partition, partition_ttl
            with lock:
                state["queue_calls"] += 1
                state["put_calls"].append({"method": "put_many", "block": block, "timeout": timeout})
                fault = _pop_fault(state["fail_queue_put_many"])
                if fault is not None:
                    raise fault
                self._put_impl(list(vs), block, timeout)

        def _get_impl(self, n_values: int, block: bool, timeout: float | None) -> list[Any]:
            q, cond = self._entry()
            deadline = None if (not block or timeout is None) else (time.monotonic() + max(0.0, timeout))
            while not q:
                if not block:
                    return []
                if deadline is not None:
                    rem = deadline - time.monotonic()
                    if rem <= 0.0:
                        raise std_queue.Empty()
                    cond.wait(timeout=rem)
                else:
                    cond.wait(timeout=0.05)
                key = (_env_key(self._environment_name), self._name)
                if key not in state["queues"]:
                    raise NotFoundError(f"queue {self._name!r} not found")
            out: list[Any] = []
            while q and len(out) < n_values:
                out.append(q.popleft())
            cond.notify_all()
            return out

        def get(
            self,
            block: bool = True,
            timeout: float | None = None,
            *,
            partition: str | None = None,
        ) -> Any | None:
            del partition
            with lock:
                state["queue_calls"] += 1
                state["get_calls"].append({"method": "get", "block": block, "timeout": timeout})
                fault = _pop_fault(state["fail_queue_get"])
                if fault is not None:
                    raise fault
                if state["return_queue_get"] is not None:
                    return state["return_queue_get"]
                vals = self._get_impl(1, block, timeout)
                return vals[0] if vals else None

        def get_many(
            self,
            n_values: int,
            block: bool = True,
            timeout: float | None = None,
            *,
            partition: str | None = None,
        ) -> list[Any]:
            del partition
            with lock:
                state["queue_calls"] += 1
                state["get_calls"].append(
                    {"method": "get_many", "n": n_values, "block": block, "timeout": timeout}
                )
                fault = _pop_fault(state["fail_queue_get_many"])
                if fault is not None:
                    raise fault
                if state["return_queue_get_many"] is not None:
                    return state["return_queue_get_many"]
                return self._get_impl(n_values, block, timeout)

    modal_mod = types.ModuleType("modal")
    modal_mod.Dict = _FakeDict  # type: ignore[attr-defined]
    modal_mod.Queue = _FakeQueue  # type: ignore[attr-defined]
    modal_mod.exception = exc_mod  # type: ignore[attr-defined]
    modal_mod.Error = Error  # type: ignore[attr-defined]
    return modal_mod, state


class ModalAdapterTests(unittest.TestCase):
    def setUp(self) -> None:
        self._prev_modal = sys.modules.get("modal")
        self._prev_modal_exc = sys.modules.get("modal.exception")
        self.fake_modal, self.state = _build_fake_modal()
        sys.modules["modal"] = self.fake_modal
        sys.modules["modal.exception"] = self.fake_modal.exception

    def tearDown(self) -> None:
        if self._prev_modal is None:
            sys.modules.pop("modal", None)
        else:
            sys.modules["modal"] = self._prev_modal
        if self._prev_modal_exc is None:
            sys.modules.pop("modal.exception", None)
        else:
            sys.modules["modal.exception"] = self._prev_modal_exc

    def test_capabilities_labels_and_ports_only_dict_and_queue(self) -> None:
        adapter = ModalAdapter("run-1", owner=True)
        try:
            self.assertIsInstance(adapter, Adapter)
            self.assertEqual(adapter.capabilities(), frozenset({CAP_DICT, CAP_QUEUE}))
            labels = adapter.labels()
            self.assertEqual(labels["runtime"], "modal")
            self.assertEqual(labels["durability"], "provider")
            self.assertFalse(is_linearizable_reads(labels))

            for wl in (WORKLOAD_DICT_RW, WORKLOAD_DICT_HOT, WORKLOAD_QUEUE_MPMC, WORKLOAD_QUEUE_REVISIONS):
                validate_capabilities(adapter, wl)
            for wl in (WORKLOAD_COUNTER_CONTEND, WORKLOAD_LOCK_FENCING, WORKLOAD_RING_FANOUT):
                with self.assertRaises(ValueError):
                    validate_capabilities(adapter, wl)
            for attr in ("open_counter", "open_lock", "open_ring", "open_future"):
                self.assertFalse(hasattr(adapter, attr))

            d = adapter.open_dict("d1")
            q = adapter.open_queue("q1")
            self.assertIsInstance(d, DictPort)
            self.assertIsInstance(q, QueuePort)
            self.assertEqual(q.visibility_timeout_s, 0.0)
        finally:
            adapter.close()

    def test_dict_and_queue_round_trips_empty_and_partial_get_many(self) -> None:
        adapter = ModalAdapter("run-rt", owner=True)
        try:
            d = adapter.open_dict("parity:dict_rw")
            self.assertIsNone(d.get("missing"))
            d.put("k1", b"v1")
            self.assertEqual(d.get("k1"), b"v1")
            d.put("k1", b"v2")
            self.assertEqual(d.get("k1"), b"v2")

            q = adapter.open_queue("fnq:parity@1")
            # Empty queue: both non-blocking and blocking (catching queue.Empty) return None / [].
            self.assertIsNone(q.get(timeout=0.0))
            self.assertIsNone(q.get(timeout=0.02))
            self.assertEqual(q.get_many(3, timeout=0.0), [])
            self.assertEqual(q.get_many(3, timeout=0.02), [])
            self.assertEqual(q.get_many(0, timeout=0.0), [])

            q.put(b"a")
            q.put_many([b"b", b"c"])
            q.put_many([])
            self.assertEqual(q.get(timeout=0.0), b"a")
            # Request 5 when only 2 remain -> returns fewer (2).
            self.assertEqual(q.get_many(5, timeout=0.02), [b"b", b"c"])
            self.assertIsNone(q.get(timeout=0.0))
        finally:
            adapter.close()

    def test_failure_mapping_rejected_locally_and_ambiguous_post_send_no_retry(self) -> None:
        adapter = ModalAdapter("run-fail", owner=True)
        try:
            d = adapter.open_dict("d")
            q = adapter.open_queue("q")

            # Local argument validation raises Rejected without calling provider.
            with self.assertRaises(Rejected):
                adapter.open_dict("")
            with self.assertRaises(Rejected):
                adapter.open_queue("")
            with self.assertRaises(Rejected):
                d.put(123, b"v")  # type: ignore[arg-type]
            with self.assertRaises(Rejected):
                d.put("k", "not-bytes")  # type: ignore[arg-type]
            with self.assertRaises(Rejected):
                d.get(123)  # type: ignore[arg-type]
            with self.assertRaises(Rejected):
                q.put("not-bytes")  # type: ignore[arg-type]
            with self.assertRaises(Rejected):
                q.put_many(b"raw-bytes")  # type: ignore[arg-type]
            with self.assertRaises(Rejected):
                q.put_many([b"ok", "bad"])  # type: ignore[list-item]
            with self.assertRaises(Rejected):
                q.get(timeout=-0.1)
            with self.assertRaises(Rejected):
                q.get(timeout=float("nan"))
            with self.assertRaises(Rejected):
                q.get(timeout=True)  # type: ignore[arg-type]
            with self.assertRaises(Rejected):
                q.get_many(-1)
            with self.assertRaises(Rejected):
                q.get_many(True)  # type: ignore[arg-type]
            self.assertEqual(self.state["dict_calls"], 0)
            self.assertEqual(self.state["queue_calls"], 0)

            # Provider exceptions map to Ambiguous with zero retries; queue get/get_many set items=None.
            exc_mod = self.fake_modal.exception
            for exc_obj in (
                exc_mod.ServiceError("unavailable"),
                exc_mod.TimeoutError("rpc timeout"),
                exc_mod.ConnectionError("reset"),
                exc_mod.RequestSizeError("too large"),
                std_queue.Full("queue full"),
            ):
                self.state["dict_calls"] = 0
                self.state["fail_dict_put"] = exc_obj
                with self.assertRaises(Ambiguous):
                    d.put("k", b"v")
                self.assertEqual(self.state["dict_calls"], 1)
                self.state["fail_dict_put"] = None

                self.state["dict_calls"] = 0
                self.state["fail_dict_get"] = exc_obj
                with self.assertRaises(Ambiguous):
                    d.get("k")
                self.assertEqual(self.state["dict_calls"], 1)
                self.state["fail_dict_get"] = None

                self.state["queue_calls"] = 0
                self.state["fail_queue_put"] = exc_obj
                with self.assertRaises(Ambiguous):
                    q.put(b"v")
                self.assertEqual(self.state["queue_calls"], 1)
                self.state["fail_queue_put"] = None

                self.state["queue_calls"] = 0
                self.state["fail_queue_put_many"] = exc_obj
                with self.assertRaises(Ambiguous):
                    q.put_many([b"v"])
                self.assertEqual(self.state["queue_calls"], 1)
                self.state["fail_queue_put_many"] = None

                self.state["queue_calls"] = 0
                self.state["fail_queue_get"] = exc_obj
                with self.assertRaises(Ambiguous) as cm_get:
                    q.get(timeout=0.01)
                self.assertIsNone(cm_get.exception.items)
                self.assertEqual(self.state["queue_calls"], 1)
                self.state["fail_queue_get"] = None

                self.state["queue_calls"] = 0
                self.state["fail_queue_get_many"] = exc_obj
                with self.assertRaises(Ambiguous) as cm_gm:
                    q.get_many(2, timeout=0.01)
                self.assertIsNone(cm_gm.exception.items)
                self.assertEqual(self.state["queue_calls"], 1)
                self.state["fail_queue_get_many"] = None

            # Unexpected non-bytes payloads from provider also map to Ambiguous.
            self.state["return_dict_get"] = "not-bytes"
            with self.assertRaises(Ambiguous):
                d.get("k")
            self.state["return_dict_get"] = None

            self.state["return_queue_get"] = 42
            with self.assertRaises(Ambiguous) as cm_nb:
                q.get(timeout=0.0)
            self.assertIsNone(cm_nb.exception.items)
            self.state["return_queue_get"] = None

            self.state["return_queue_get_many"] = [b"ok", 42]
            with self.assertRaises(Ambiguous) as cm_nb2:
                q.get_many(2, timeout=0.0)
            self.assertIsNone(cm_nb2.exception.items)
            self.state["return_queue_get_many"] = None
        finally:
            adapter.close()

    def test_name_mapping_constraints_stability_and_distinctness(self) -> None:
        samples = [
            ("run-1", "fnq:parity@1"),
            ("run-1", "fnq:parity@2"),
            ("run-1", "parity:dict_rw"),
            ("run-1", "a:b"),
            ("run-1", "a@b"),
            ("ap", "x" * 22),
            ("very-long-namespace-" + "z" * 60, "very:long@workload/name:" + "y" * 200),
            ("!!!", "@@@"),
        ]
        mapped_values: list[str] = []
        for ns, raw in samples:
            m1 = map_object_name(ns, raw)
            m2 = map_object_name(ns, raw)
            self.assertEqual(m1, m2)
            self.assertLessEqual(len(m1), MAX_OBJECT_NAME_LEN)
            self.assertIsNotNone(_VALID_NAME_RE.match(m1))
            self.assertIsNone(_APP_ID_RE.match(m1))
            mapped_values.append(m1)
        self.assertEqual(len(set(mapped_values)), len(mapped_values))

    def test_shared_namespace_and_owner_close_idempotency(self) -> None:
        # Pre-existing object must NOT be deleted by owner.close().
        pre_dict_name = map_object_name("ns-shared", "preexisting")
        self.fake_modal.Dict.objects.create(pre_dict_name)

        owner = ModalAdapter("ns-shared", owner=True)
        peer = ModalAdapter("ns-shared", owner=False)
        try:
            d_owner = owner.open_dict("parity:dict_rw")
            d_peer = peer.open_dict("parity:dict_rw")
            d_owner.put("k", b"hello")
            self.assertEqual(d_peer.get("k"), b"hello")

            q_owner = owner.open_queue("fnq:parity@1")
            q_peer = peer.open_queue("fnq:parity@1")
            q_owner.put(b"msg-1")
            self.assertEqual(q_peer.get(timeout=0.0), b"msg-1")

            # Opening pre-existing dict reaches it, does not claim ownership.
            d_pre = owner.open_dict("preexisting")
            d_pre.put("x", b"1")
            self.assertEqual(d_pre.get("x"), b"1")

            # Non-owner close deletes nothing.
            peer.close()
            self.assertIn(("", map_object_name("ns-shared", "parity:dict_rw")), self.state["dicts"])
            self.assertIn(("", map_object_name("ns-shared", "fnq:parity@1")), self.state["queues"])

            # Owner close deletes only what it created, never pre-existing objects.
            owner.close()
            self.assertNotIn(("", map_object_name("ns-shared", "parity:dict_rw")), self.state["dicts"])
            self.assertNotIn(("", map_object_name("ns-shared", "fnq:parity@1")), self.state["queues"])
            self.assertIn(("", pre_dict_name), self.state["dicts"])

            deleted_dicts_after_first = list(self.state["deleted_dicts"])
            deleted_queues_after_first = list(self.state["deleted_queues"])
            # Second close is idempotent.
            owner.close()
            self.assertEqual(self.state["deleted_dicts"], deleted_dicts_after_first)
            self.assertEqual(self.state["deleted_queues"], deleted_queues_after_first)
        finally:
            peer.close()
            owner.close()

    def test_non_owner_cannot_create_and_not_found_is_not_ambiguous(self) -> None:
        # Finding 2: non-owner opens with create_if_missing=False (lazy hydration in Modal 1.7.0);
        # missing objects surface NotFoundError at the first RPC and map to ModalObjectNotFoundError
        # (NOT Ambiguous, NOT Rejected) without silently creating anything.
        peer = ModalAdapter("ns-missing", owner=False)
        try:
            d = peer.open_dict("parity:dict_rw")
            q = peer.open_queue("parity:queue_mpmc")

            # Lazy from_name passes create_if_missing=False and creates nothing.
            self.assertEqual(len(self.state["from_name_calls"]), 2)
            for call in self.state["from_name_calls"]:
                self.assertFalse(call["create_if_missing"])
            self.assertEqual(self.state["dicts"], {})
            self.assertEqual(self.state["queues"], {})

            for fn in (
                lambda: d.put("k", b"v"),
                lambda: d.get("k"),
                lambda: q.put(b"item"),
                lambda: q.put_many([b"item"]),
                lambda: q.get(timeout=0.0),
                lambda: q.get_many(2, timeout=0.0),
            ):
                with self.assertRaises(ModalObjectNotFoundError) as cm:
                    fn()
                self.assertNotIsInstance(cm.exception, Ambiguous)
                self.assertNotIsInstance(cm.exception, Rejected)

            # Still nothing silently created on the provider.
            self.assertEqual(self.state["dicts"], {})
            self.assertEqual(self.state["queues"], {})
        finally:
            peer.close()

    def test_workload_objects_matches_real_workload_clients(self) -> None:
        # Finding 2: verify pre-open list matches every object opened by each comparable workload.
        class _RecordingAdapter:
            name = "rec"

            def __init__(self) -> None:
                self.opened: set[tuple[str, str]] = set()

            def capabilities(self) -> frozenset[str]:
                return frozenset({CAP_DICT, CAP_QUEUE})

            def labels(self) -> dict[str, str]:
                return {"runtime": "rec", "consistency": "linearizable", "durability": "memory"}

            def open_dict(self, name: str) -> Any:
                self.opened.add(("dict", name))
                return object()

            def open_queue(self, name: str) -> Any:
                self.opened.add(("queue", name))
                return object()

            def close(self) -> None:
                pass

        cfg = WorkloadConfig(name_prefix="parity", num_clients=4)

        rec_dict = _RecordingAdapter()
        DictRwClient(rec_dict, cfg, "dict-c0", 0)
        self.assertEqual(rec_dict.opened, set(workload_objects(WORKLOAD_DICT_RW, "parity")))

        rec_hot = _RecordingAdapter()
        DictHotClient(rec_hot, cfg, "hot-c0", 0)
        self.assertEqual(rec_hot.opened, set(workload_objects(WORKLOAD_DICT_HOT, "parity")))

        rec_qmpmc = _RecordingAdapter()
        QueueProducerClient(rec_qmpmc, cfg, "q-p0", 0)
        QueueConsumerClient(rec_qmpmc, cfg, "q-c1", 1)
        self.assertEqual(rec_qmpmc.opened, set(workload_objects(WORKLOAD_QUEUE_MPMC, "parity")))

        rec_qrev = _RecordingAdapter()
        QueueRevisionsProducerClient(rec_qrev, cfg, "qrev-p0", 0)
        QueueRevisionsConsumerClient(rec_qrev, cfg, "qrev-c1", 1)
        self.assertEqual(
            rec_qrev.opened, set(workload_objects(WORKLOAD_QUEUE_REVISIONS, "parity"))
        )
        self.assertEqual(len(workload_objects(WORKLOAD_QUEUE_REVISIONS, "parity")), 2)

    def test_owner_close_retries_transient_delete_failure(self) -> None:
        # Finding 5: close() removes a name only after its delete succeeds so a second close()
        # retries only what failed.
        owner = ModalAdapter("ns-retry-close", owner=True)
        owner.open_dict("parity:dict_rw")
        owner.open_queue("parity:queue_mpmc")

        mapped_dict = map_object_name("ns-retry-close", "parity:dict_rw")
        mapped_queue = map_object_name("ns-retry-close", "parity:queue_mpmc")

        self.state["fail_dict_delete"] = deque([self.fake_modal.exception.ServiceError("transient")])

        with self.assertRaises(self.fake_modal.exception.ServiceError):
            owner.close()

        # Queue succeeded and was forgotten; dict failed and remains retained.
        self.assertNotIn(("", mapped_queue), self.state["queues"])
        self.assertIn(("", mapped_dict), self.state["dicts"])
        self.assertEqual(owner.created_objects(), [("dict", mapped_dict)])

        # Second close retries ONLY the dict and succeeds.
        delete_calls_before = len(self.state["delete_calls"])
        owner.close()
        self.assertNotIn(("", mapped_dict), self.state["dicts"])
        self.assertEqual(owner.created_objects(), [])
        new_deletes = self.state["delete_calls"][delete_calls_before:]
        self.assertEqual([(c["kind"], c["name"]) for c in new_deletes], [("dict", mapped_dict)])

        # Third close is a no-op.
        delete_calls_after = len(self.state["delete_calls"])
        owner.close()
        self.assertEqual(len(self.state["delete_calls"]), delete_calls_after)

    def test_fake_modal_honours_block_timeout_and_env_client_kwargs(self) -> None:
        # Finding 7: fake honours environment_name, client, block on bounded puts, and timeout on gets.
        sentinel_client = object()
        owner = ModalAdapter(
            "ns-opts",
            owner=True,
            environment_name="staging",
            client=sentinel_client,
        )
        peer_other_env = ModalAdapter("ns-opts", owner=False, environment_name="prod")
        peer_same_env = ModalAdapter(
            "ns-opts",
            owner=False,
            environment_name="staging",
            client=sentinel_client,
        )
        try:
            d_owner = owner.open_dict("parity:dict_rw")
            q_owner = owner.open_queue("parity:queue_mpmc")
            d_owner.put("k", b"v1")

            # Same environment sees the object; different environment gets NotFoundError.
            self.assertEqual(peer_same_env.open_dict("parity:dict_rw").get("k"), b"v1")
            with self.assertRaises(ModalObjectNotFoundError):
                peer_other_env.open_dict("parity:dict_rw").get("k")

            # Verify create and from_name forwarded environment_name and client.
            for call in self.state["create_calls"]:
                self.assertEqual(call["environment_name"], "staging")
                self.assertIs(call["client"], sentinel_client)
            owner_from_names = [
                c for c in self.state["from_name_calls"] if c["environment_name"] == "staging"
            ]
            self.assertGreaterEqual(len(owner_from_names), 3)
            for call in owner_from_names:
                self.assertIs(call["client"], sentinel_client)

            # Bounded queue honours block=False -> raises queue.Full immediately -> Ambiguous.
            self.state["queue_maxsize"] = 2
            q_owner.put(b"one")
            q_owner.put(b"two")
            t0 = time.monotonic()
            with self.assertRaises(Ambiguous):
                q_owner.put(b"three")
            self.assertLess(time.monotonic() - t0, 0.2)
            self.assertEqual(self.state["put_calls"][-1]["block"], False)

            # put_many exceeding remaining capacity also raises queue.Full -> Ambiguous.
            self.assertEqual(q_owner.get(timeout=0.0), b"one")
            with self.assertRaises(Ambiguous):
                q_owner.put_many([b"a", b"b"])
            self.assertEqual(self.state["put_calls"][-1]["block"], False)

            # Drain remaining item; verify timeout on get actually waits then returns None.
            self.assertEqual(q_owner.get(timeout=0.0), b"two")
            t_wait = time.monotonic()
            self.assertIsNone(q_owner.get(timeout=0.06))
            elapsed = time.monotonic() - t_wait
            self.assertGreaterEqual(elapsed, 0.04)
            self.assertEqual(self.state["get_calls"][-1]["block"], True)
            self.assertAlmostEqual(self.state["get_calls"][-1]["timeout"], 0.06, places=3)

            # Blocking get wakes early when another thread puts an item.
            def _delayed_put() -> None:
                time.sleep(0.02)
                q_owner.put(b"late-arrival")

            bg = threading.Thread(target=_delayed_put)
            bg.start()
            try:
                t_wake = time.monotonic()
                got = q_owner.get(timeout=1.0)
                wake_elapsed = time.monotonic() - t_wake
            finally:
                bg.join(timeout=2.0)
            self.assertEqual(got, b"late-arrival")
            self.assertLess(wake_elapsed, 0.5)
        finally:
            peer_other_env.close()
            peer_same_env.close()
            owner.close()

        # Verify delete forwarded environment_name and client.
        self.assertEqual(len(self.state["delete_calls"]), 2)
        for call in self.state["delete_calls"]:
            self.assertEqual(call["environment_name"], "staging")
            self.assertIs(call["client"], sentinel_client)


class LinePipeReaderTests(unittest.TestCase):
    def test_wait_line_zero_timeout_polls_data_and_eof(self) -> None:
        # Finding 1: wait_line(timeout=0.0) must perform a non-blocking poll and observe
        # both ready lines (e.g. DRAIN) and parent EOF.
        r_fd, w_fd = os.pipe()
        try:
            reader = driver._LinePipeReader(r_fd)
            # Empty open pipe -> None immediately.
            self.assertIsNone(reader.wait_line(timeout=0.0))

            # Ready line -> returned immediately on timeout=0.0.
            os.write(w_fd, b"DRAIN\n")
            self.assertEqual(reader.wait_line(timeout=0.0), "DRAIN")
            self.assertIsNone(reader.wait_line(timeout=0.0))

            # Closed write end -> EOF ('') observed immediately on timeout=0.0.
            os.close(w_fd)
            w_fd = -1
            self.assertEqual(reader.wait_line(timeout=0.0), "")
        finally:
            if w_fd >= 0:
                os.close(w_fd)
            os.close(r_fd)


class OpenLoopScheduleTests(unittest.TestCase):
    def test_intended_times_and_no_shift_after_late_step(self) -> None:
        t0_ns = 1_000_000_000
        phase_ns = 25_000_000  # 25 ms
        rate = 10.0  # 100 ms interval
        now = [t0_ns]

        def clock_ns() -> int:
            return now[0]

        def sleep_fn(secs: float) -> None:
            now[0] += max(1, int(round(secs * 1_000_000_000.0)))

        seen_intended: list[int] = []
        seen_actual: list[int] = []

        def step_fn(intended_ns: int) -> None:
            idx = len(seen_intended)
            seen_intended.append(intended_ns)
            seen_actual.append(now[0])
            # Step 0 stalls 250 ms -> steps 1 and 2 are late and sent immediately without shifting step 3.
            if idx == 0:
                now[0] += 250_000_000

        sched = driver.OpenLoopSchedule(t0_ns, rate, phase_ns=phase_ns, duration_s=0.5)
        lateness = sched.run(step_fn, clock_ns=clock_ns, sleep_fn=sleep_fn)

        expected_intended = [t0_ns + phase_ns + k * 100_000_000 for k in range(5)]
        self.assertEqual(seen_intended, expected_intended)
        self.assertEqual(
            seen_actual,
            [
                t0_ns + 25_000_000,   # k=0 on time
                t0_ns + 275_000_000,  # k=1 sent immediately (150ms late)
                t0_ns + 275_000_000,  # k=2 sent immediately (50ms late)
                t0_ns + 325_000_000,  # k=3 back on unshifted grid
                t0_ns + 425_000_000,  # k=4 back on unshifted grid
            ],
        )
        self.assertEqual(lateness, [0, 150_000_000, 50_000_000, 0, 0])


class DriverModalLifecycleTests(unittest.TestCase):
    def setUp(self) -> None:
        self._prev_modal = sys.modules.get("modal")
        self._prev_modal_exc = sys.modules.get("modal.exception")
        self.fake_modal, self.state = _build_fake_modal()
        sys.modules["modal"] = self.fake_modal
        sys.modules["modal.exception"] = self.fake_modal.exception

    def tearDown(self) -> None:
        if self._prev_modal is None:
            sys.modules.pop("modal", None)
        else:
            sys.modules["modal"] = self._prev_modal
        if self._prev_modal_exc is None:
            sys.modules.pop("modal.exception", None)
        else:
            sys.modules["modal.exception"] = self._prev_modal_exc

    def test_modal_driver_logs_created_deleted_left_and_cleanup_namespace(self) -> None:
        # Finding 3: driver logs NAMESPACE + CREATED before spawning clients, logs DELETED / LEFT
        # at teardown, and --cleanup-namespace deletes by recomputed names without listing.
        ns = "ns-lifecycle-1"
        q1 = map_object_name(ns, "fnq:parity@1")
        q2 = map_object_name(ns, "fnq:parity@2")

        # 1) Simulate a run where Popen fails after pre-open so we verify CREATED was printed
        #    before Popen, and DELETED + LEFT are printed in teardown when one delete fails.
        self.state["fail_queue_delete"] = deque(
            [self.fake_modal.exception.ServiceError("delete failed")]
        )
        seen_stdout_before_popen: list[str] = []
        buf_out = io.StringIO()
        buf_err = io.StringIO()

        def _failing_popen(*_args: Any, **_kwargs: Any) -> Any:
            seen_stdout_before_popen.append(buf_out.getvalue())
            raise OSError("synthetic spawn failure")

        with (
            contextlib.redirect_stdout(buf_out),
            contextlib.redirect_stderr(buf_err),
            mock.patch.object(driver.subprocess, "Popen", side_effect=_failing_popen),
        ):
            rc = driver.main(
                [
                    "--adapter", "modal",
                    "--workload", "queue_revisions",
                    "--namespace", ns,
                    "--clients", "2",
                    "--duration", "0.2",
                ]
            )
        self.assertEqual(rc, 3)
        self.assertEqual(len(seen_stdout_before_popen), 1)
        pre_lines = seen_stdout_before_popen[0].splitlines()
        self.assertIn(f"NAMESPACE {ns}", pre_lines)
        self.assertIn(f"CREATED {q1}", pre_lines)
        self.assertIn(f"CREATED {q2}", pre_lines)

        all_lines = buf_out.getvalue().splitlines()
        first_sorted, second_sorted = sorted([q1, q2])
        self.assertIn(f"LEFT {first_sorted}: delete failed", all_lines)
        self.assertIn(f"DELETED {second_sorted}", all_lines)
        self.assertIn(("", first_sorted), self.state["queues"])
        self.assertNotIn(("", second_sorted), self.state["queues"])

        # 2) Run --cleanup-namespace: deletes leftover first_sorted, reports NOT_FOUND for
        #    second_sorted, makes zero list() calls, and exits 0.
        buf_clean_out = io.StringIO()
        buf_clean_err = io.StringIO()
        with contextlib.redirect_stdout(buf_clean_out), contextlib.redirect_stderr(buf_clean_err):
            rc_clean = driver.main(
                [
                    "--cleanup-namespace", ns,
                    "--adapter", "modal",
                    "--workload", "queue_revisions",
                ]
            )
        self.assertEqual(rc_clean, 0, f"stderr: {buf_clean_err.getvalue()}")
        clean_lines = buf_clean_out.getvalue().splitlines()
        self.assertIn(f"NAMESPACE {ns}", clean_lines)
        self.assertIn(f"DELETED {first_sorted}", clean_lines)
        self.assertIn(f"NOT_FOUND {second_sorted}", clean_lines)
        self.assertEqual(self.state["list_calls"], 0)
        self.assertEqual(self.state["queues"], {})

    def test_modal_dict_hot_preopen_and_cleanup(self) -> None:
        ns = "ns-dict-hot"
        d_hot = map_object_name(ns, "parity:dict_hot")
        buf_out = io.StringIO()
        buf_err = io.StringIO()
        with (
            contextlib.redirect_stdout(buf_out),
            contextlib.redirect_stderr(buf_err),
            mock.patch.object(driver.subprocess, "Popen", side_effect=OSError("stop")),
        ):
            rc = driver.main(
                [
                    "--adapter", "modal",
                    "--workload", "dict_hot",
                    "--hot-keys", "4",
                    "--namespace", ns,
                    "--clients", "2",
                    "--duration", "0.2",
                ]
            )
        self.assertEqual(rc, 3)
        lines = buf_out.getvalue().splitlines()
        self.assertIn(f"CREATED {d_hot}", lines)
        self.assertIn(f"DELETED {d_hot}", lines)
        self.assertEqual(self.state["dicts"], {})

    def test_setup_failures_exit_2_or_3_never_1(self) -> None:
        # Finding 4: pre-run failures (missing dependency, auth, object creation, socket error)
        # must exit 2 or 3 (never 1) with one clear line on stderr.

        # 1) Missing modal dependency -> exit 2, one clear stderr line.
        buf_out = io.StringIO()
        buf_err = io.StringIO()
        with (
            mock.patch.dict(sys.modules, {"modal": None, "modal.exception": None}),
            contextlib.redirect_stdout(buf_out),
            contextlib.redirect_stderr(buf_err),
        ):
            rc_imp = driver.main(["--adapter", "modal", "--workload", "dict_rw", "--duration", "0.2"])
        self.assertEqual(rc_imp, 2)
        err_lines = [ln for ln in buf_err.getvalue().splitlines() if ln.strip()]
        self.assertEqual(len(err_lines), 1, f"expected 1 stderr line, got {err_lines!r}")
        self.assertIn("missing dependency", err_lines[0].lower())

        # 2) Provider authentication failure on object create -> exit 3, one clear stderr line.
        self.state["fail_dict_create"] = self.fake_modal.exception.AuthError("missing token")
        buf_out = io.StringIO()
        buf_err = io.StringIO()
        with contextlib.redirect_stdout(buf_out), contextlib.redirect_stderr(buf_err):
            rc_auth = driver.main(["--adapter", "modal", "--workload", "dict_rw", "--duration", "0.2"])
        self.state["fail_dict_create"] = None
        self.assertEqual(rc_auth, 3)
        err_lines = [ln for ln in buf_err.getvalue().splitlines() if ln.strip()]
        self.assertEqual(len(err_lines), 1, f"expected 1 stderr line, got {err_lines!r}")
        self.assertIn("missing token", err_lines[0])

        # 3) Socket bind failure -> exit 3, one clear stderr line.
        import shared_memory_adapter

        buf_out = io.StringIO()
        buf_err = io.StringIO()
        with (
            mock.patch.object(
                shared_memory_adapter.SharedMemoryServer,
                "start",
                side_effect=OSError("bind denied"),
            ),
            contextlib.redirect_stdout(buf_out),
            contextlib.redirect_stderr(buf_err),
        ):
            rc_sock = driver.main(
                ["--adapter", "memory-shared", "--workload", "dict_rw", "--duration", "0.2"]
            )
        self.assertEqual(rc_sock, 3)
        err_lines = [ln for ln in buf_err.getvalue().splitlines() if ln.strip()]
        self.assertEqual(len(err_lines), 1, f"expected 1 stderr line, got {err_lines!r}")
        self.assertIn("bind denied", err_lines[0])


class DriverEndToEndTests(unittest.TestCase):
    def _run_driver_cli(
        self,
        extra_args: list[str],
        *,
        timeout_s: float = 30.0,
        tmpdir_override: Path | None = None,
    ) -> tuple[int, str, str]:
        """Run `driver.py` in its own session and assert zero leaked children and temp dirs."""
        owned_tmpdir = tmpdir_override is None
        test_tmpdir = (
            Path(tempfile.mkdtemp(prefix="rvp-test-tmp-"))
            if tmpdir_override is None
            else tmpdir_override
        )
        env = dict(os.environ)
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        env["TMPDIR"] = str(test_tmpdir)
        cmd = [sys.executable, str(_PARITY_DIR / "driver.py"), *extra_args]
        proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
            start_new_session=True,
        )
        pgid = proc.pid
        try:
            stdout, stderr = proc.communicate(timeout=timeout_s)
            rc = proc.returncode
        finally:
            if proc.poll() is None:
                try:
                    os.killpg(pgid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait(timeout=5.0)
            # Assert no child process remains in the driver's process group.
            leaked_children = False
            try:
                os.killpg(pgid, 0)
                leaked_children = True
                os.killpg(pgid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except PermissionError:
                leaked_children = True
            leftovers = [p.name for p in test_tmpdir.iterdir()]
            if owned_tmpdir:
                shutil.rmtree(test_tmpdir, ignore_errors=True)
        self.assertFalse(leaked_children, f"driver leaked child process(es) in pgid {pgid}")
        self.assertEqual(leftovers, [], f"driver left temp files/dirs behind: {leftovers}")
        return rc, stdout, stderr

    @staticmethod
    def _parse_result_line(stdout: str) -> dict[str, str]:
        lines = [ln.strip() for ln in stdout.splitlines() if ln.strip().startswith("RESULT ")]
        if len(lines) != 1:
            raise AssertionError(f"expected exactly 1 RESULT line, got {lines!r}\nstdout={stdout!r}")
        out: dict[str, str] = {}
        for tok in lines[0].split()[1:]:
            k, v = tok.split("=", 1)
            out[k] = v
        return out

    def test_dict_rw_clean_and_mid_run_sigkill(self) -> None:
        out_dir = Path(tempfile.mkdtemp(prefix="rvp-out-dict-"))
        try:
            rc, stdout, stderr = self._run_driver_cli(
                [
                    "--adapter", "memory-shared",
                    "--workload", "dict_rw",
                    "--clients", "4",
                    "--rate", "40",
                    "--duration", "2.0",
                    "--seed", "7",
                    "--out", str(out_dir),
                ]
            )
            self.assertEqual(rc, 0, f"stderr:\n{stderr}")
            row = self._parse_result_line(stdout)
            self.assertEqual(row["workload"], "dict_rw")
            self.assertEqual(row["runtime"], "memory-shared")
            self.assertEqual(row["consistency"], "linearizable")
            self.assertEqual(row["violations"], "0")
            self.assertGreater(int(row["ok"]), 0)
            self.assertIn("lateness_p99_ms", row)
            self.assertIn("intended_latency_p99_ms", row)
            summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
            self.assertTrue(summary["ok"])
        finally:
            shutil.rmtree(out_dir, ignore_errors=True)

        # Same workload with client 1 SIGKILLed mid-run still exits 0.
        rc_k, stdout_k, stderr_k = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "dict_rw",
                "--clients", "4",
                "--rate", "40",
                "--duration", "2.0",
                "--seed", "8",
                "--kill-client", "1",
                "--kill-after", "0.7",
            ]
        )
        self.assertEqual(rc_k, 0, f"stderr:\n{stderr_k}")
        row_k = self._parse_result_line(stdout_k)
        self.assertEqual(row_k["violations"], "0")

    def test_dict_hot_clean_sigkill_and_stale_fault(self) -> None:
        rc, stdout, stderr = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "dict_hot",
                "--hot-keys", "2",
                "--clients", "4",
                "--rate", "40",
                "--duration", "1.5",
                "--seed", "19",
            ]
        )
        self.assertEqual(rc, 0, f"stderr:\n{stderr}")
        row = self._parse_result_line(stdout)
        self.assertEqual(row["workload"], "dict_hot")
        self.assertEqual(row["violations"], "0")
        self.assertGreater(int(row["ok"]), 0)

        rc_k, stdout_k, stderr_k = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "dict_hot",
                "--hot-keys", "1",
                "--clients", "4",
                "--rate", "40",
                "--duration", "1.5",
                "--seed", "20",
                "--kill-client", "1",
                "--kill-after", "0.5",
            ]
        )
        self.assertEqual(rc_k, 0, f"stderr:\n{stderr_k}")
        self.assertEqual(self._parse_result_line(stdout_k)["violations"], "0")

        rc_f, stdout_f, stderr_f = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "dict_hot",
                "--hot-keys", "1",
                "--clients", "4",
                "--rate", "40",
                "--duration", "1.0",
                "--seed", "23",
                "--shared-fault", FAULT_STALE_DICT_VALUE,
            ]
        )
        self.assertEqual(rc_f, 1, f"stdout:\n{stdout_f}\nstderr:\n{stderr_f}")
        self.assertGreater(int(self._parse_result_line(stdout_f)["violations"]), 0)

    def test_queue_mpmc_clean_and_mid_run_sigkill(self) -> None:
        rc, stdout, stderr = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "queue_mpmc",
                "--clients", "4",
                "--rate", "40",
                "--duration", "2.0",
                "--seed", "11",
            ]
        )
        self.assertEqual(rc, 0, f"stderr:\n{stderr}")
        row = self._parse_result_line(stdout)
        self.assertEqual(row["workload"], "queue_mpmc")
        self.assertEqual(row["violations"], "0")
        self.assertGreater(int(row["ok"]), 0)

        # Kill producer 0 mid-run: still exits 0.
        rc_p, stdout_p, stderr_p = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "queue_mpmc",
                "--clients", "4",
                "--rate", "40",
                "--duration", "2.0",
                "--seed", "12",
                "--kill-client", "0",
                "--kill-after", "0.7",
            ]
        )
        self.assertEqual(rc_p, 0, f"stderr:\n{stderr_p}")
        self.assertEqual(self._parse_result_line(stdout_p)["violations"], "0")

        # Kill consumer 2 mid-run: surviving consumer drains, unmatched get is ambiguous -> exits 0.
        rc_c, stdout_c, stderr_c = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "queue_mpmc",
                "--clients", "4",
                "--rate", "40",
                "--duration", "2.0",
                "--seed", "13",
                "--kill-client", "2",
                "--kill-after", "0.7",
            ]
        )
        self.assertEqual(rc_c, 0, f"stderr:\n{stderr_c}")
        self.assertEqual(self._parse_result_line(stdout_c)["violations"], "0")

    def test_late_consumer_queue_mpmc_completes_cleanly(self) -> None:
        # Finding 1: consumers permanently behind schedule (rate 50000) still observe DRAIN,
        # complete cleanly, and pass the checker.
        rc, stdout, stderr = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "queue_mpmc",
                "--clients", "4",
                "--rate", "50000",
                "--duration", "0.3",
                "--seed", "31",
            ],
            timeout_s=15.0,
        )
        self.assertEqual(rc, 0, f"stderr:\n{stderr}")
        row = self._parse_result_line(stdout)
        self.assertEqual(row["workload"], "queue_mpmc")
        self.assertEqual(row["violations"], "0")
        self.assertGreater(int(row["ok"]), 0)

    def test_worker_exits_when_parent_dies_no_orphan(self) -> None:
        # Finding 1: if the driver parent dies with SIGKILL mid-run (even when clients are
        # permanently behind schedule with a long duration), every worker exits by itself.
        test_tmpdir = Path(tempfile.mkdtemp(prefix="rvp-orphan-tmp-"))
        out_dir = Path(tempfile.mkdtemp(prefix="rvp-orphan-out-"))
        env = dict(os.environ)
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        env["TMPDIR"] = str(test_tmpdir)
        cmd = [
            sys.executable,
            str(_PARITY_DIR / "driver.py"),
            "--adapter", "memory-shared",
            "--workload", "queue_mpmc",
            "--clients", "4",
            "--rate", "50000",
            "--duration", "30.0",
            "--out", str(out_dir),
        ]
        proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
            start_new_session=True,
        )
        pgid = proc.pid
        try:
            # Wait until all 4 clients have started writing histories.
            ready_deadline = time.monotonic() + 10.0
            while time.monotonic() < ready_deadline:
                if proc.poll() is not None:
                    self.fail(f"driver exited unexpectedly early with {proc.returncode}")
                if all(
                    (out_dir / f"client-{i}.jsonl").exists()
                    and (out_dir / f"client-{i}.jsonl").stat().st_size > 0
                    for i in range(4)
                ):
                    break
                time.sleep(0.05)
            else:
                self.fail("timed out waiting for clients to start recording")

            # SIGKILL only the driver parent (not the process group).
            os.kill(proc.pid, signal.SIGKILL)
            proc.wait(timeout=5.0)

            # All workers in the process group must exit on their own promptly.
            orphan_deadline = time.monotonic() + 6.0
            still_alive = True
            while time.monotonic() < orphan_deadline:
                try:
                    os.killpg(pgid, 0)
                except ProcessLookupError:
                    still_alive = False
                    break
                time.sleep(0.05)
            self.assertFalse(still_alive, "worker process(es) outlived SIGKILLed parent")
        finally:
            try:
                os.killpg(pgid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            if proc.poll() is None:
                proc.wait(timeout=5.0)
            if proc.stdout is not None:
                proc.stdout.close()
            if proc.stderr is not None:
                proc.stderr.close()
            shutil.rmtree(test_tmpdir, ignore_errors=True)
            shutil.rmtree(out_dir, ignore_errors=True)

    def test_queue_revisions_clean(self) -> None:
        rc, stdout, stderr = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "queue_revisions",
                "--clients", "4",
                "--rate", "40",
                "--duration", "1.5",
                "--seed", "14",
            ]
        )
        self.assertEqual(rc, 0, f"stderr:\n{stderr}")
        row = self._parse_result_line(stdout)
        self.assertEqual(row["workload"], "queue_revisions")
        self.assertEqual(row["violations"], "0")

    def test_long_tmpdir_uses_short_socket_dir(self) -> None:
        # Finding 4: a >=150-byte TMPDIR must not break AF_UNIX bind and must clean up.
        base = Path(tempfile.mkdtemp(prefix="rvp-long-"))
        try:
            long_dir = base
            while len(str(long_dir)) < 158:
                seg_len = min(30, 158 - len(str(long_dir)) - 1)
                long_dir = long_dir / ("a" * max(1, seg_len))
            long_dir.mkdir(parents=True, exist_ok=True)
            self.assertGreaterEqual(len(str(long_dir)), 150)

            sock_p, extra_dir = driver._allocate_socket_path(long_dir)
            try:
                self.assertIsNotNone(extra_dir)
                self.assertLessEqual(len(os.fsencode(str(sock_p))), driver._MAX_UNIX_SOCK_BYTES)
            finally:
                if extra_dir is not None:
                    shutil.rmtree(extra_dir, ignore_errors=True)

            rc, stdout, stderr = self._run_driver_cli(
                [
                    "--adapter", "memory-shared",
                    "--workload", "dict_rw",
                    "--clients", "2",
                    "--rate", "30",
                    "--duration", "0.4",
                ],
                tmpdir_override=long_dir,
            )
            self.assertEqual(rc, 0, f"stderr:\n{stderr}")
            self.assertEqual(self._parse_result_line(stdout)["violations"], "0")
        finally:
            shutil.rmtree(base, ignore_errors=True)

    def test_lossy_queue_and_stale_dict_exit_1(self) -> None:
        rc_q, stdout_q, stderr_q = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "queue_mpmc",
                "--clients", "4",
                "--rate", "40",
                "--duration", "1.0",
                "--seed", "21",
                "--shared-fault", FAULT_DROP_ACKED_QUEUE_ITEM,
            ]
        )
        self.assertEqual(rc_q, 1, f"stdout:\n{stdout_q}\nstderr:\n{stderr_q}")
        self.assertGreater(int(self._parse_result_line(stdout_q)["violations"]), 0)

        rc_d, stdout_d, stderr_d = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "dict_rw",
                "--clients", "4",
                "--rate", "40",
                "--duration", "1.0",
                "--seed", "22",
                "--shared-fault", FAULT_STALE_DICT_VALUE,
            ]
        )
        self.assertEqual(rc_d, 1, f"stdout:\n{stdout_d}\nstderr:\n{stderr_d}")
        self.assertGreater(int(self._parse_result_line(stdout_d)["violations"]), 0)

    def test_client_exception_and_drain_timeout_exit_3(self) -> None:
        rc_err, _out, _err = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "dict_rw",
                "--clients", "4",
                "--rate", "40",
                "--duration", "1.0",
                "--shared-fault", FAULT_CLIENT_FATAL,
            ]
        )
        self.assertEqual(rc_err, 3)

        rc_to, _out2, _err2 = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "queue_mpmc",
                "--clients", "2",
                "--rate", "20",
                "--duration", "0.4",
                "--drain-timeout", "0.4",
                "--shared-fault", FAULT_REJECT_GET,
            ]
        )
        self.assertEqual(rc_to, 3)

    def test_stuck_provider_call_hits_hard_wall_clock_limit_exit_3(self) -> None:
        # Hard wall-clock limit kills stuck clients and exits 3 with zero leaked children.
        rc, _out, err = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "dict_rw",
                "--clients", "2",
                "--rate", "20",
                "--duration", "0.2",
                "--drain-timeout", "0.2",
                "--hard-timeout-margin", "0.4",
                "--shared-fault", FAULT_STUCK_CALL,
            ],
            timeout_s=10.0,
        )
        self.assertEqual(rc, 3, f"stderr:\n{err}")
        self.assertIn("hard wall-clock limit", err)

    def test_kill_sole_consumer_rejected_exit_2(self) -> None:
        # Finding 6: killing the only consumer of a queue workload is rejected with exit 2.
        for wl in ("queue_mpmc", "queue_revisions"):
            rc, _out, err = self._run_driver_cli(
                [
                    "--adapter", "memory-shared",
                    "--workload", wl,
                    "--clients", "2",
                    "--kill-client", "1",
                    "--duration", "0.3",
                ]
            )
            self.assertEqual(rc, 2, f"workload={wl} stderr={err!r}")
            self.assertIn("only consumer", err)

        # With 3 clients (1 producer, 2 consumers), killing consumer 1 is allowed.
        rc_ok, out_ok, err_ok = self._run_driver_cli(
            [
                "--adapter", "memory-shared",
                "--workload", "queue_mpmc",
                "--clients", "3",
                "--rate", "30",
                "--duration", "0.5",
                "--kill-client", "1",
                "--kill-after", "0.2",
            ]
        )
        self.assertEqual(rc_ok, 0, f"stderr:\n{err_ok}")
        self.assertEqual(self._parse_result_line(out_ok)["violations"], "0")

    def test_driver_sigint_and_sigterm_exit_3_cleanly(self) -> None:
        # Finding 7: SIGINT and SIGTERM during a run exit 3 with zero leaked children and temp dirs.
        for sig in (signal.SIGINT, signal.SIGTERM):
            test_tmpdir = Path(tempfile.mkdtemp(prefix=f"rvp-sig-{sig.name}-"))
            out_dir = Path(tempfile.mkdtemp(prefix=f"rvp-sigout-{sig.name}-"))
            env = dict(os.environ)
            env["PYTHONDONTWRITEBYTECODE"] = "1"
            env["TMPDIR"] = str(test_tmpdir)
            cmd = [
                sys.executable,
                str(_PARITY_DIR / "driver.py"),
                "--adapter", "memory-shared",
                "--workload", "queue_mpmc",
                "--clients", "4",
                "--rate", "30",
                "--duration", "15.0",
                "--out", str(out_dir),
            ]
            proc = subprocess.Popen(
                cmd,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=env,
                start_new_session=True,
            )
            pgid = proc.pid
            try:
                deadline = time.monotonic() + 10.0
                while time.monotonic() < deadline:
                    if proc.poll() is not None:
                        self.fail(f"driver exited early before {sig.name}: rc={proc.returncode}")
                    if (out_dir / "client-0.jsonl").exists() and (
                        out_dir / "client-0.jsonl"
                    ).stat().st_size > 0:
                        break
                    time.sleep(0.05)
                else:
                    self.fail(f"timed out waiting for run to start before {sig.name}")

                os.kill(proc.pid, sig)
                _out, _err = proc.communicate(timeout=10.0)
                rc = proc.returncode
            finally:
                if proc.poll() is None:
                    try:
                        os.killpg(pgid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    proc.wait(timeout=5.0)
                leaked = False
                try:
                    os.killpg(pgid, 0)
                    leaked = True
                    os.killpg(pgid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                leftovers = [p.name for p in test_tmpdir.iterdir()]
                shutil.rmtree(test_tmpdir, ignore_errors=True)
                shutil.rmtree(out_dir, ignore_errors=True)

            self.assertEqual(rc, 3, f"expected exit 3 on {sig.name}, got {rc}")
            self.assertFalse(leaked, f"leaked child process(es) after {sig.name}")
            self.assertEqual(leftovers, [], f"left temp files after {sig.name}: {leftovers}")

    def test_bad_args_and_non_empty_out_dir_exit_2(self) -> None:
        out_dir = Path(tempfile.mkdtemp(prefix="rvp-nonempty-"))
        try:
            (out_dir / "existing.txt").write_text("hi\n", encoding="utf-8")
            rc, _out, _err = self._run_driver_cli(
                ["--adapter", "memory-shared", "--workload", "dict_rw", "--out", str(out_dir)]
            )
            self.assertEqual(rc, 2)
        finally:
            shutil.rmtree(out_dir, ignore_errors=True)

        rc_rv, _out2, _err2 = self._run_driver_cli(
            ["--adapter", "rvisor", "--workload", "dict_rw"]
        )
        self.assertEqual(rc_rv, 2)

        rc_cln, _out3, _err3 = self._run_driver_cli(
            ["--cleanup-namespace", "ns-x", "--adapter", "memory-shared"]
        )
        self.assertEqual(rc_cln, 2)

    _FUTURE = ["--adapter", "memory-shared", "--workload", "future_wakeup"]

    def test_future_wakeup_delivers_to_every_waiter_at_1_8_64(self) -> None:
        out_dir = Path(tempfile.mkdtemp(prefix="rvp-out-future-"))
        try:
            rc, stdout, stderr = self._run_driver_cli(
                [*self._FUTURE, "--out", str(out_dir)], timeout_s=90.0
            )
            self.assertEqual(rc, 0, f"stderr:\n{stderr}")
            row = self._parse_result_line(stdout)
            fields = ("waiter_counts", "successful_wakeups", "timeouts", "errors", "violations")
            self.assertEqual([row[k] for k in fields], ["1,8,64", "73", "0", "0", "0"])
            fanout = [ln.split()[1] for ln in stdout.splitlines() if ln.startswith("FANOUT ")]
            self.assertEqual(fanout, ["waiters=1", "waiters=8", "waiters=64"])

            summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
            rows = summary["workloads"]["future_wakeup"]["metrics"]["by_waiter_count"]
            for count in (1, 8, 64):
                self.assertEqual(rows[str(count)]["successful_wakeups"], count)
                self.assertEqual(rows[str(count)]["resolve_to_wake_ms"]["count"], count)

            # One history per process, each client in one file, the command and placement in each.
            histories = sorted(out_dir.glob("client-*.jsonl"))
            self.assertEqual(len(histories), 65)
            clients: list[str] = []
            starts: dict[str, dict[str, list[int]]] = {}
            for path in histories:
                meta, *records = (
                    json.loads(ln) for ln in path.read_text(encoding="utf-8").splitlines()
                )
                self.assertEqual(meta["extra"]["command"][:1], ["driver.py"])
                self.assertEqual(meta["extra"]["placement"], summary["driver"]["placement"])
                self.assertIn("64 waiter processes", meta["extra"]["placement"])
                in_file = {rec["client"] for rec in records}
                self.assertEqual(len(in_file), 1, path.name)
                clients.extend(in_file)
                for rec in records:
                    if rec["type"] == "start":
                        ops = starts.setdefault(rec["key"], {})
                        ops.setdefault(rec["op"], []).append(rec["start_ns"])
            self.assertEqual(len(set(clients)), 65)
            # The resolve is sent only after every waiter of the round has started its wait.
            self.assertEqual(sorted(len(ops["wait"]) for ops in starts.values()), [1, 8, 64])
            for key, ops in starts.items():
                self.assertEqual(len(ops["resolve"]), 1, key)
                self.assertLess(max(ops["wait"]), ops["resolve"][0], key)
        finally:
            shutil.rmtree(out_dir, ignore_errors=True)

    def test_future_wakeup_rounds_and_a_lost_wake(self) -> None:
        rc, stdout, stderr = self._run_driver_cli(
            [*self._FUTURE, "--waiter-counts", "2,3", "--rounds", "2"]
        )
        self.assertEqual(rc, 0, f"stderr:\n{stderr}")
        row = self._parse_result_line(stdout)
        self.assertEqual(
            (row["rounds"], row["successful_wakeups"], row["violations"]), ("2", "10", "0")
        )

        rc_f, stdout_f, stderr_f = self._run_driver_cli(
            [
                *self._FUTURE,
                "--waiter-counts", "2",
                "--future-wait-timeout", "0.3",
                "--shared-fault", FAULT_FUTURE_LOSE_WAKE,
            ]
        )
        self.assertEqual(rc_f, 1, f"stderr:\n{stderr_f}")
        row_f = self._parse_result_line(stdout_f)
        self.assertEqual((row_f["successful_wakeups"], row_f["timeouts"]), ("0", "2"))
        self.assertEqual(row_f["violations"], "2")
        self.assertIn("future_missed_wake", stderr_f)

    def test_future_wakeup_incomplete_runs_print_no_result(self) -> None:
        # A waiter and then the resolver fail outright.
        rc, stdout, stderr = self._run_driver_cli(
            [*self._FUTURE, "--waiter-counts", "1", "--shared-fault", FAULT_CLIENT_FATAL]
        )
        self.assertEqual(rc, 3)
        self.assertIn("injected fatal error", stderr)
        self.assertNotIn("RESULT", stdout)

        # The resolver's call never returns: the round's deadline ends the run.
        started = time.monotonic()
        rc_s, stdout_s, stderr_s = self._run_driver_cli(
            [
                *self._FUTURE,
                "--waiter-counts", "1",
                "--future-wait-timeout", "0.3",
                "--timeout", "0.2",
                "--hard-timeout-margin", "0.5",
                "--shared-fault", FAULT_STUCK_CALL,
            ]
        )
        self.assertEqual(rc_s, 3)
        self.assertIn("did not answer", stderr_s)
        self.assertNotIn("RESULT", stdout_s)
        self.assertLess(time.monotonic() - started, 15.0)

        # A history file that is gone is reported before any result is read.
        out_dir = Path(tempfile.mkdtemp(prefix="rvp-out-future-"))
        victim = out_dir / "client-1.jsonl"

        def remove_once_written() -> None:
            deadline = time.monotonic() + 20.0
            while time.monotonic() < deadline:
                try:
                    victim.unlink()
                    return
                except FileNotFoundError:
                    time.sleep(0.01)

        remover = threading.Thread(target=remove_once_written)
        remover.start()
        try:
            rc_m, stdout_m, stderr_m = self._run_driver_cli(
                [
                    *self._FUTURE,
                    "--waiter-counts", "1",
                    "--future-wait-timeout", "1.0",
                    "--shared-fault", FAULT_FUTURE_LOSE_WAKE,
                    "--out", str(out_dir),
                ]
            )
        finally:
            remover.join()
            shutil.rmtree(out_dir, ignore_errors=True)
        self.assertEqual(rc_m, 3)
        self.assertIn("incomplete collection: missing history file(s) ['client-1.jsonl']", stderr_m)
        self.assertNotIn("RESULT", stdout_m)

    def test_future_wakeup_refuses_what_it_cannot_run(self) -> None:
        rc, _out, err = self._run_driver_cli(["--adapter", "modal", "--workload", "future_wakeup"])
        self.assertEqual(rc, 2)
        self.assertIn("no modal column", err)
        for bad in (["--kill-client", "0"], ["--rounds", "0"], ["--waiter-counts", "0"]):
            rc_b, _out_b, _err_b = self._run_driver_cli([*self._FUTURE, *bad])
            self.assertEqual(rc_b, 2, bad)

    def test_waits_short_names_the_waiter_count_with_missing_waits(self) -> None:
        rows = {
            "1": {"successful_wakeups": 1, "timeouts": 0, "errors": 0},
            "8": {"successful_wakeups": 6, "timeouts": 1, "errors": 1},
        }
        self.assertIsNone(driver._waits_short(rows, {1: 1, 8: 8}))
        self.assertEqual(
            driver._waits_short(rows, {1: 1, 8: 16}),
            "8 of 16 waits at 8 waiter(s) are in the histories",
        )
        self.assertEqual(
            driver._waits_short({}, {1: 1}), "0 of 1 waits at 1 waiter(s) are in the histories"
        )


if __name__ == "__main__":
    unittest.main()
