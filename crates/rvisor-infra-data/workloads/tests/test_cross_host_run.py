"""`cross_host_run.py` refuses a run it cannot carry out with exit status 2, before any ssh.

The run itself is exercised by `tests/python_workloads.rs` with every host being one machine.
"""

from __future__ import annotations

import os
import subprocess
import sys
import unittest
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


if __name__ == "__main__":
    unittest.main()
