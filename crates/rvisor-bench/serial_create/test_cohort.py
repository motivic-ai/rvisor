"""Local harness regressions; no remote SDK or sandbox is needed."""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock, patch

import cohort
import report


class Tests(unittest.TestCase):
    def test_failed_guest_proof_terminates_entire_retained_cohort(self):
        sdk = MagicMock()
        handles = []

        def create(**kwargs):
            handle = MagicMock()
            handle.exec.return_value = SimpleNamespace(
                stdout="wrong", stderr="", exit_code=7
            )
            handles.append(handle)
            return handle

        sdk.Sandbox.create.side_effect = create
        a = SimpleNamespace(
            platform="rvisor-ready",
            loop="create",
            probe_last_first=False,
            sizes=[3],
            runtime_cgroup=None,
            rvisor_image="fixture",
            cpu=1,
            memory_mib=512,
        )
        events = []
        with (
            patch.dict(sys.modules, {"rvisor": sdk}),
            patch.dict(os.environ, RVISOR_API_URL="http://localhost"),
            self.assertRaisesRegex(RuntimeError, "guest proof failed"),
        ):
            cohort.run(a, lambda **row: events.append(row))
        self.assertEqual(len(handles), 3)
        for handle in handles:
            handle.terminate.assert_called_once_with(grace_ms=0)
            handle.wait.assert_called_once()
        self.assertEqual(events[-1], {"kind": "cleanup", "created": 3, "errors": []})

    def test_last_created_is_probed_immediately_and_each_sandbox_is_checked_once(self):
        sdk = MagicMock()
        created, proved = [], []

        def create(**kwargs):
            marker = kwargs["argv"][-1]
            created.append(marker)
            handle = MagicMock()

            def prove(*args, **kwargs):
                proved.append(marker)
                return SimpleNamespace(stdout=marker, stderr="", exit_code=7)

            handle.exec.side_effect = prove
            return handle

        sdk.Sandbox.create.side_effect = create
        a = SimpleNamespace(
            platform="rvisor-ready",
            loop="create",
            sizes=[4],
            probe_last_first=True,
            runtime_cgroup=None,
            rvisor_image="fixture",
            cpu=1,
            memory_mib=512,
        )
        events = []
        with (
            patch.dict(sys.modules, {"rvisor": sdk}),
            patch.dict(os.environ, RVISOR_API_URL="http://localhost"),
        ):
            cohort.run(a, lambda **row: events.append(row))
        self.assertEqual(proved, [created[-1], *created[:-1]])
        batch = events[0]
        self.assertLess(batch["loop_ms"], batch["last_created_verified_ms"])
        self.assertLess(batch["last_created_verified_ms"], batch["all_verified_ms"])
        self.assertEqual(events[1], {"kind": "cleanup", "created": 4, "errors": []})

    def test_report_uses_count_over_time_and_refuses_incomplete_proofs(self):
        rows = [
            {
                "kind": "metadata",
                "platform": "p",
                "client": "x",
                "loop": "create",
                "sizes": [1, 3],
                "cpu": 1,
                "memory_mib": 512,
            },
            {
                "kind": "chunk",
                "count": 1,
                "loop_ms": 10,
                "create_ms": [10],
                "proof_ms": [1],
                "proof_count": 1,
            },
            {
                "kind": "chunk",
                "count": 2,
                "loop_ms": 50,
                "create_ms": [20, 30],
                "proof_ms": [1, 1],
                "proof_count": 2,
            },
            {"kind": "cleanup", "created": 3, "errors": []},
            {"kind": "complete", "count": 3},
        ]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "result"

            def save():
                path.write_text("\n".join(map(json.dumps, rows)))

            save()
            values = next(iter(report.summaries([path]).values()))
            self.assertEqual(values[0]["ops_per_sec"], 50)
            rows[1]["proof_count"] = 0
            save()
            with self.assertRaisesRegex(ValueError, "incomplete guest proofs"):
                report.summaries([path])
