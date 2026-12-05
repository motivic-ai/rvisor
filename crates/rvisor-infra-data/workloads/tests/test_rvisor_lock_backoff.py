"""Unit tests for `_RvisorLock.acquire` contention backoff behavior."""

from __future__ import annotations

import sys
import types
import unittest
from pathlib import Path
from unittest import mock

_WORKLOADS_ROOT = Path(__file__).resolve().parents[1]
if str(_WORKLOADS_ROOT) not in sys.path:
    sys.path.insert(0, str(_WORKLOADS_ROOT))

from data_workloads import rvisor_adapter  # noqa: E402


class _FakeLockContendedError(Exception):
    pass


class _FakeLockMode:
    EXCLUSIVE = 1


class _FakeGrant:
    def __init__(self, fencing_token: int) -> None:
        self.fencing_token = fencing_token


class _FakeAdapter:
    def __init__(self, client: object, *, max_wait_ms: int = 50) -> None:
        self._rvisor = types.SimpleNamespace(LockMode=_FakeLockMode)
        self._errors = types.SimpleNamespace(LockContendedError=_FakeLockContendedError)
        self._data_client = types.SimpleNamespace(
            LockMode=_FakeLockMode,
            MAX_LONG_POLL_WAIT_MS=max_wait_ms,
        )
        self._client = client

    def _current_target(self) -> tuple[int, object]:
        return 0, self._client


class _FakeClock:
    def __init__(self, start: float = 100.0) -> None:
        self.now = start
        self.sleeps: list[float] = []

    def monotonic(self) -> float:
        return self.now

    def sleep(self, secs: float) -> None:
        self.sleeps.append(secs)
        self.now += secs


class RvisorLockBackoffTests(unittest.TestCase):
    def test_no_extra_sleep_when_lock_acquire_waited_full_wait_ms(self) -> None:
        clock = _FakeClock()
        calls: list[int] = []

        class _Client:
            def lock_acquire(self, object_id, holder_id, mode, *, ttl_ms, wait_ms):
                calls.append(wait_ms)
                # Server waited the full wait_ms before returning LockContendedError.
                clock.now += wait_ms / 1000.0
                if len(calls) == 1:
                    raise _FakeLockContendedError()
                return _FakeGrant(42)

        adapter = _FakeAdapter(_Client(), max_wait_ms=50)
        lock = rvisor_adapter._RvisorLock(adapter, "l", 1, "h1")
        with (
            mock.patch.object(rvisor_adapter.time, "monotonic", side_effect=clock.monotonic),
            mock.patch.object(rvisor_adapter.time, "sleep", side_effect=clock.sleep),
        ):
            tok = lock.acquire(ttl=5.0, timeout=0.12)

        self.assertEqual(tok, 42)
        self.assertEqual(calls, [50, 50])
        self.assertEqual(clock.sleeps, [])

    def test_early_contended_backs_off_bounded_by_remaining_deadline(self) -> None:
        clock = _FakeClock()
        calls: list[int] = []

        class _Client:
            def lock_acquire(self, object_id, holder_id, mode, *, ttl_ms, wait_ms):
                calls.append(wait_ms)
                # First call returns immediately (early) with > 5ms remaining -> sleeps 5ms.
                if len(calls) == 1:
                    raise _FakeLockContendedError()
                # Second call advances close to deadline (2ms remaining) -> sleeps 2ms.
                if len(calls) == 2:
                    clock.now += 0.003
                    raise _FakeLockContendedError()
                # Third call hits deadline -> returns None without sleeping.
                raise _FakeLockContendedError()

        adapter = _FakeAdapter(_Client(), max_wait_ms=50)
        lock = rvisor_adapter._RvisorLock(adapter, "l", 1, "h1")
        with (
            mock.patch.object(rvisor_adapter.time, "monotonic", side_effect=clock.monotonic),
            mock.patch.object(rvisor_adapter.time, "sleep", side_effect=clock.sleep),
        ):
            tok = lock.acquire(ttl=5.0, timeout=0.01)

        self.assertIsNone(tok)
        self.assertEqual(len(calls), 2)
        self.assertEqual(len(clock.sleeps), 2)
        self.assertAlmostEqual(clock.sleeps[0], 0.005, places=6)
        self.assertAlmostEqual(clock.sleeps[1], 0.002, places=6)

    def test_zero_timeout_returns_none_without_sleep(self) -> None:
        clock = _FakeClock()

        class _Client:
            def lock_acquire(self, object_id, holder_id, mode, *, ttl_ms, wait_ms):
                raise _FakeLockContendedError()

        adapter = _FakeAdapter(_Client(), max_wait_ms=50)
        lock = rvisor_adapter._RvisorLock(adapter, "l", 1, "h1")
        with (
            mock.patch.object(rvisor_adapter.time, "monotonic", side_effect=clock.monotonic),
            mock.patch.object(rvisor_adapter.time, "sleep", side_effect=clock.sleep),
        ):
            tok = lock.acquire(ttl=5.0, timeout=0.0)

        self.assertIsNone(tok)
        self.assertEqual(clock.sleeps, [])


if __name__ == "__main__":
    unittest.main()
