"""`cross_host_run.py`: arguments it refuses, and how it maps the end of a run to its exit status.

The run against the real service is in `tests/python_workloads.rs`; here `ssh` runs the command
on this machine, the nodes are `sleep`, and the workload package is a stand-in that waits for the
mark and then ends the way the test asks.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

_SCRIPT = Path(__file__).resolve().parents[1] / "cross_host_run.py"
_NODES = ["--node", "a=10.0.0.1", "--node", "b=10.0.0.2", "--node", "c=10.0.0.3"]
_REST = ["--client", "c", "--node-bin", "/x", "--src", "/y"]


def _run(argv: list[str], **env: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-B", str(_SCRIPT), *argv],
        capture_output=True, text=True, timeout=60, env={**os.environ, **env},
    )


class CrossHostRunArgumentTests(unittest.TestCase):
    def test_bad_arguments_exit_2(self) -> None:
        for bad in (
            _NODES[:4] + _REST,
            _NODES[:4] + ["--node", "=10.0.0.3"] + _REST,
            _NODES[:4] + ["--node", "c"] + _REST,
            _NODES[:4] + ["--node", "c=::1"] + _REST,
            _NODES[:4] + ["--node", "-oProxyCommand=x=10.0.0.3"] + _REST,
            _NODES + _REST + ["--work-dir", ""],
            _NODES + _REST + ["--kill-after", "0"],
            _NODES + _REST + ["--after-kill", "nan"],
            _NODES + _REST + ["--drain-timeout", "-1"],
            _NODES + _REST + ["--clients", "0"],
        ):
            proc = _run(bad)
            self.assertEqual(proc.returncode, 2, msg=f"{bad}\n{proc.stderr}")
            self.assertIn("error:", proc.stderr, msg=str(bad))

    def test_a_missing_ssh_is_exit_2_not_a_traceback(self) -> None:
        proc = _run(_NODES + _REST, PATH="/nonexistent-dir")
        self.assertEqual(proc.returncode, 2, msg=proc.stderr)
        self.assertNotIn("Traceback", proc.stderr)


_FAKE_PACKAGE = {
    "__init__.py": 'ALL_WORKLOADS = ("w",)\n',
    "rvisor_adapter.py": """
class _Counter:
    def get(self):
        return 0

class RvisorAdapter:
    def __init__(self, urls, **_):
        if not urls[0].startswith("127.0.0.1:"):
            raise RuntimeError("not the leader")
    def open_counter(self, name):
        return _Counter()
    def close(self):
        pass
""",
    "__main__.py": """
import os, sys, time
while not os.path.exists("mark"):
    time.sleep(0.05)
if os.environ["FAKE_SUMMARY"]:
    os.makedirs("hist")
    with open("hist/summary.json", "w") as f:
        f.write(os.environ["FAKE_SUMMARY"])
print("RESULT workload=w")
sys.exit(int(os.environ["FAKE_EXIT"]))
""",
}


@unittest.skipUnless(sys.platform == "linux", "the script's remote side reads /proc")
class CrossHostRunExitStatusTests(unittest.TestCase):
    def test_exit_status_is_the_runs_only_when_the_run_happened_as_described(self) -> None:
        with tempfile.TemporaryDirectory(prefix="cross-host-run-") as tmp:
            root = Path(tmp)
            package = root / "src/crates/rvisor-infra-data/workloads/data_workloads"
            package.mkdir(parents=True)
            for name, text in _FAKE_PACKAGE.items():
                (package / name).write_text(text)
            (root / "bin").mkdir()
            for path, text in (
                (root / "bin/ssh", 'while [ "$1" != "--" ]; do shift; done\nshift 2\nexec sh -c "$*"\n'),
                (root / "node", "exec sleep 300\n"),
            ):
                path.write_text("#!/bin/sh\n" + text)
                path.chmod(0o755)

            def run(case: tuple[int, tuple[int, int] | None, int]) -> None:
                status, marks, want = case
                summary = "" if marks is None else json.dumps(
                    {"workloads": {"w": {"ok_before_mark": marks[0], "ok_after_mark": marks[1]}}}
                )
                proc = _run(
                    ["--node", "a=127.0.0.1", "--node", "b=127.0.0.2", "--node", "c=127.0.0.3",
                     "--client", "c", "--node-bin", str(root / "node"), "--src", str(root / "src"),
                     "--work-dir", str(root / f"work-{status}-{marks}"),
                     "--kill-after", "0.2", "--after-kill", "0.2"],
                    PATH=f"{root / 'bin'}:{os.environ['PATH']}", FAKE_EXIT=str(status), FAKE_SUMMARY=summary,
                )
                self.assertEqual(proc.returncode, want, msg=f"{case}\n{proc.stdout}\n{proc.stderr}")
                self.assertIn("RESULT workload=w", proc.stdout, msg=str(case))

            cases = [
                (0, (5, 5), 0),
                (1, (5, 5), 1),
                (3, (5, 0), 3),  # an incomplete run may have nothing acknowledged after the kill
                (0, (5, 0), 2),
                (0, (0, 5), 2),
                (1, None, 2),  # the client crashed
                (127, (5, 5), 2),
            ]
            with ThreadPoolExecutor(len(cases)) as pool:
                list(pool.map(run, cases))


if __name__ == "__main__":
    unittest.main()
