"""Unit tests for the monotonic sandbox-state helper used by `e2e/run_e2e.py`
(`rpc.http_rvrp_consistency`, Issue #1121).
"""

from __future__ import annotations

import importlib.util
from pathlib import Path
import sys
import unittest
from typing import Any

_REPO_ROOT = Path(__file__).resolve().parents[2]
_RUN_E2E_PATH = _REPO_ROOT / "e2e" / "run_e2e.py"


def _load_run_e2e() -> Any:
    mod_name = "rvisor_e2e_runner_rpc_consistency"
    existing = sys.modules.get(mod_name)
    if existing is not None:
        return existing
    spec = importlib.util.spec_from_file_location(mod_name, _RUN_E2E_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[mod_name] = mod
    spec.loader.exec_module(mod)
    return mod


class MonotonicStateOrderTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.e2e = _load_run_e2e()

    def test_equal_states_allowed(self) -> None:
        for state in (
            "pending",
            "placed",
            "running",
            "stopping",
            "exited",
            "stopped",
            "failed",
            "terminated",
        ):
            with self.subTest(state=state):
                self.e2e._assert_monotonic_state_order(state, state, "equal")

    def test_forward_and_cross_protocol_equivalent_transitions_allowed(self) -> None:
        valid_pairs = [
            # RVRP collapses JobState::Pending | JobState::Placed into "pending",
            # so HTTP("placed") -> RVRP("pending") and RVRP("pending") -> HTTP("placed")
            # are both valid observations of the same Placed state.
            ("placed", "pending"),
            ("pending", "placed"),
            # Forward lifecycle transitions between two sequential reads (#1121).
            ("pending", "running"),
            ("placed", "running"),
            ("pending", "stopping"),
            ("placed", "stopping"),
            ("pending", "exited"),
            ("placed", "exited"),
            ("running", "stopping"),
            ("running", "exited"),
            ("running", "stopped"),
            ("running", "failed"),
            ("running", "terminated"),
            ("stopping", "exited"),
            # Terminal cross-protocol equivalents (HTTP "stopped" vs RVRP "exited").
            ("stopped", "exited"),
            ("exited", "stopped"),
            # Case-insensitive normalization.
            ("Placed", "RUNNING"),
        ]
        for earlier, later in valid_pairs:
            with self.subTest(earlier=earlier, later=later):
                self.e2e._assert_monotonic_state_order(earlier, later, "forward")

    def test_regressions_rejected(self) -> None:
        invalid_pairs = [
            ("running", "placed"),
            ("running", "pending"),
            ("stopping", "running"),
            ("stopping", "placed"),
            ("stopping", "pending"),
            ("exited", "stopping"),
            ("exited", "running"),
            ("exited", "placed"),
            ("exited", "pending"),
            ("stopped", "running"),
            ("failed", "running"),
            ("terminated", "running"),
        ]
        for earlier, later in invalid_pairs:
            with self.subTest(earlier=earlier, later=later):
                with self.assertRaisesRegex(AssertionError, "regressed"):
                    self.e2e._assert_monotonic_state_order(earlier, later, "regression")

    def test_unknown_states_rejected(self) -> None:
        for earlier, later, expected in [
            ("bogus", "running", "unknown earlier state"),
            ("running", "bogus", "unknown later state"),
            ("", "running", "unknown earlier state"),
            ("running", "", "unknown later state"),
        ]:
            with self.subTest(earlier=earlier, later=later):
                with self.assertRaisesRegex(AssertionError, expected):
                    self.e2e._assert_monotonic_state_order(earlier, later, "unknown")


if __name__ == "__main__":
    unittest.main()
