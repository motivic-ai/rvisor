"""Offline regression tests for the benchmark harness."""
from contextlib import nullcontext, redirect_stdout
import io
import json
import os
from pathlib import Path
import signal
import sys
import tempfile
import unittest
from unittest.mock import MagicMock, patch

import bench
import observer
import workload


class LifecycleTest(unittest.TestCase):
    def test_resource_scopes_reject_nested_or_duplicate_groups(self):
        with tempfile.TemporaryDirectory() as tmp:
            parent = Path(tmp)
            child = parent / "child"
            child.mkdir()
            for path in (parent, child):
                (path / "cpu.stat").write_text("usage_usec 2000\n")
                (path / "memory.current").write_text("1048576\n")
            self.assertEqual(observer.cpu_ms(parent), 2)
            self.assertEqual(observer.memory_mib({"p": parent}), {"p": 1})
            for conflicting in (parent, child):
                with self.assertRaises(ValueError):
                    observer.scopes({"scopes": {"a": str(parent), "b": str(conflicting)}})

    def test_report_excludes_incomplete_samples(self):
        rows = [dict(kind="phase", measurement="timing", run=run, platform="rvisor", phase=phase,
                     wall_ms=ms, client_cpu_core_ms=1, client_process_peak_rss_mib=2)
                for run, ms in ((1, 12), (2, 1555)) for phase in bench.PHASES]
        rows.append(dict(kind="complete", platform="rvisor", measurement="timing", run=1))
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(io.StringIO()) as out:
            path = Path(tmp) / "samples.jsonl"
            path.write_text("\n".join(map(json.dumps, rows)) + "\n")
            bench.report(path)
        self.assertIn("12.00..12.00", out.getvalue())
        self.assertNotIn("1555", out.getvalue())

    def test_failed_restored_challenge_cleans_up_every_handle(self):
        fake = MagicMock()
        source = fake.Sandbox.create.return_value
        restored = fake.Sandbox.clone.return_value
        snapshot = source.snapshot.return_value
        snapshot.manifest_digest = "ef" * 32
        source.id, restored.id = "source", "restored"
        old_handler = signal.signal(signal.SIGALRM, workload.timeout_handler)
        self.addCleanup(signal.signal, signal.SIGALRM, old_handler)
        with patch.dict(sys.modules, {"rvisor": fake}), patch.dict(os.environ, RVISOR_API_URL="http://localhost"), \
             patch.object(workload, "phase", return_value=nullcontext()), \
             patch.object(workload, "challenge", side_effect=[("a", "b"), ("c", "d")]), \
             patch.object(workload, "execute"), redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(RuntimeError, "checksum changed"):
                workload.lifecycle({"platform":"rvisor", "measurement":"timing", "run":1,
                                    "timeout":1, "rvisor_image":"image"}, None)
        source.terminate.assert_called_once_with(grace_ms=0)
        restored.terminate.assert_called_once_with(grace_ms=0)
        fake.Client.return_value.delete_snapshot.assert_called_once_with(snapshot.manifest_digest)


if __name__ == "__main__":
    unittest.main()
