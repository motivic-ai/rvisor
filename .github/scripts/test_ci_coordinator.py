import contextlib
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest.mock import patch

GITHUB = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(GITHUB / "modal"))
from heartbeat import CoordinatorHeartbeat


class CoordinatorTests(unittest.TestCase):
    def test_the_job_vm_and_the_shard_vms_get_the_same_machine_settings(self):
        wanted = ["chgrp runner /dev/net/tun", "chmod g+rw /dev/net/tun",
                  "sysctl -q -w net.ipv4.tcp_mem='92568 123424 185136'"]
        start = (GITHUB / "modal/start.sh").read_text().splitlines()
        self.assertEqual([line for line in start if line in wanted], wanted)
        self.assertLess(start.index(wanted[-1]), next(i for i, line in enumerate(start) if "Runner.Listener" in line))
        shards = (GITHUB / "modal/shard_bench.py").read_text().split("def devices(sb):")[1].split("\ndef ")[0]
        self.assertEqual([line for line in wanted if line in shards], wanted)
        self.assertIn("login=False", shards)  # as root, like start.sh

    def test_hosted_gate_uses_bounded_numeric_lease(self):
        workflow = (GITHUB / "workflows/ci-coordinator.yml").read_text()
        script = workflow.split("        shell: python\n        run: |\n")[1].splitlines()
        end = next((i for i, line in enumerate(script) if line.strip() and not line.startswith(" " * 10)), len(script))
        gate = textwrap.dedent("\n".join(script[:end]))
        # The run started at 1000. Judged at once, and judged after it waited ten minutes for the run before it.
        started = "1970-01-01T00:16:40Z"
        cases = [(1000, run, value, expected) for run in ("", started, "not a time")
                 for value, expected in [("", False), ("1e9", False), ("１２", False), ("3"*80, False),
                                         ("1001", False), ("1000", True), ("821", True), ("820", False)]]
        cases += [(1600, started, "820", False), (1600, started, "821", True), (1600, started, "1000", True),
                  (1600, started, "1300", True), (1600, started, "1600", True), (1600, started, "1601", False),
                  (1600, "", "1421", True), (1600, "", "1420", False), (1600, "not a time", "1000", False),
                  (900, started, "721", True), (900, started, "720", False), (900, started, "901", False)]
        with tempfile.TemporaryDirectory() as tmp:
            for now, run, value, expected in cases:
                output = Path(tmp) / "output"
                output.write_text("")
                with self.subTest(now=now, run=run, value=value), \
                        patch.dict(os.environ, HEARTBEAT=value, RUN_STARTED=run, GITHUB_OUTPUT=str(output)), \
                        patch("time.time", return_value=now), contextlib.redirect_stdout(io.StringIO()):
                    exec(compile(gate, "ci-coordinator.yml", "exec"), {})
                    self.assertEqual(output.read_text(), f"fresh={str(expected).lower()}\n")
        self.assertIn('RUN_STARTED: ${{ steps.run.outputs.started }}', workflow)
        self.assertIn('started=$(timeout 15 gh api ', workflow)
        self.assertIn('--jq .run_started_at) || started=', workflow)

    def test_only_fresh_seeds_publish_and_write_failures_are_rate_limited(self):
        with tempfile.TemporaryDirectory() as tmp:
            manifest = Path(tmp) / "warm.json"
            manifest.touch()
            now = int(manifest.stat().st_mtime)
            heartbeat = CoordinatorHeartbeat("owner/repo")
            with patch("time.time", return_value=now), patch("time.monotonic", side_effect=[0, 10, 60, 120]), \
                    patch.dict(os.environ, RVISOR_GH="/private/gh"), \
                    patch("subprocess.run", side_effect=[subprocess.TimeoutExpired("gh", 15),
                                                         subprocess.CompletedProcess([], 0)]) as invoke, \
                    contextlib.redirect_stdout(io.StringIO()):
                heartbeat.poll_succeeded(manifest)
                heartbeat.poll_succeeded(manifest)
                heartbeat.poll_succeeded(manifest)
                os.utime(manifest, (now-25*86400, now-25*86400))
                heartbeat.poll_succeeded(manifest)
                self.assertEqual(invoke.call_count, 2)
                self.assertEqual(invoke.call_args.args[0],
                                 ["/private/gh","variable","set","RVISOR_CI_HEARTBEAT",
                                  "--repo","owner/repo","--body",str(now)])


if __name__ == "__main__":
    unittest.main()
