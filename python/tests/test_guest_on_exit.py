"""Unit tests for rvisor.guest maintenance parsing and on_exit(reason) helper."""

from __future__ import annotations

import os
import signal
import tempfile
import unittest
from pathlib import Path

from rvisor.guest import (
    ExitReason,
    MaintenanceEvent,
    on_exit,
    parse_maintenance,
    parse_maintenance_all,
    read_exit_reason,
    read_maintenance,
)


class ParseMaintenanceTests(unittest.TestCase):
    def test_empty_and_whitespace_returns_none(self) -> None:
        self.assertIsNone(parse_maintenance(""))
        self.assertIsNone(parse_maintenance("   \n\t\n"))
        self.assertEqual(parse_maintenance_all("  \n\n"), [])

    def test_three_token_notice(self) -> None:
        ev = parse_maintenance("m-1 terminate 5000\n")
        self.assertEqual(
            ev,
            MaintenanceEvent(
                id="m-1",
                kind="terminate",
                remaining_ms=5000,
                reason=None,
            ),
        )

    def test_four_token_notices(self) -> None:
        for kind, reason in (
            ("terminate", "quota_exhausted"),
            ("terminate", "preempted"),
            ("pause", "idle_pause"),
            ("terminate", "user_terminate"),
        ):
            ev = parse_maintenance(f"evt-1 {kind} 1500 {reason}\n")
            self.assertEqual(
                ev,
                MaintenanceEvent(
                    id="evt-1",
                    kind=kind,
                    remaining_ms=1500,
                    reason=reason,
                ),
            )
            self.assertEqual(ev.reason, ExitReason(reason))

    def test_multiline_prefers_most_urgent_terminate(self) -> None:
        raw = (
            "m-1 migrate 1000 host_drain\n"
            "m-2 terminate 5000 preempted\n"
            "m-3 terminate 2000 quota_exhausted\n"
        )
        all_events = parse_maintenance_all(raw)
        self.assertEqual(len(all_events), 3)
        primary = parse_maintenance(raw)
        self.assertIsNotNone(primary)
        assert primary is not None
        self.assertEqual(primary.id, "m-3")
        self.assertEqual(primary.reason, "quota_exhausted")

    def test_rejects_malformed_token_counts(self) -> None:
        for bad in (
            "only-id\n",
            "m-1 terminate\n",
            "m-1 terminate 1000 quota_exhausted extra\n",
            "m-1 terminate 1000 a b c\n",
        ):
            with self.assertRaises(ValueError, msg=repr(bad)):
                parse_maintenance(bad)

    def test_rejects_negative_and_non_integer_remaining_ms(self) -> None:
        for bad in (
            "m-1 terminate -10\n",
            "m-1 terminate +10\n",
            "m-1 terminate nope\n",
            "m-1 terminate 1.5\n",
            "m-1 terminate 1_000\n",
        ):
            with self.assertRaises(ValueError, msg=repr(bad)):
                parse_maintenance(bad)

    def test_rejects_control_characters(self) -> None:
        for bad in (
            "m-1 terminate 1000 bad\x00reason\n",
            "m-1 terminate 1000 bad\x07reason\n",
            "m-1 terminate 1000 bad\x0breason\n",
            "m-1 terminate 1000 bad\x1breason\n",
            "m-1 terminate 1000 bad\x7freason\n",
            "m\x07-1 terminate 1000 quota_exhausted\n",
            "m-1 term\x07inate 1000 quota_exhausted\n",
        ):
            with self.assertRaises(ValueError, msg=repr(bad)):
                parse_maintenance(bad)


class ReadMaintenanceTests(unittest.TestCase):
    def test_missing_empty_and_valid_files(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-guest-py-") as tmp:
            guest_dir = Path(tmp)
            self.assertIsNone(read_maintenance(guest_dir))
            self.assertEqual(read_exit_reason(guest_dir), "unknown")
            self.assertEqual(read_exit_reason(guest_dir, default="sigterm"), "sigterm")

            maint_file = guest_dir / "maintenance"
            maint_file.write_text("", encoding="utf-8")
            self.assertIsNone(read_maintenance(guest_dir))
            self.assertEqual(read_exit_reason(guest_dir), "unknown")

            maint_file.write_text("m-1 terminate 3000\n", encoding="utf-8")
            self.assertEqual(read_exit_reason(guest_dir), "terminate")

            maint_file.write_text("m-2 terminate 3000 quota_exhausted\n", encoding="utf-8")
            ev = read_maintenance(guest_dir)
            self.assertEqual(
                ev,
                MaintenanceEvent(
                    id="m-2",
                    kind="terminate",
                    remaining_ms=3000,
                    reason="quota_exhausted",
                ),
            )
            self.assertEqual(read_exit_reason(guest_dir), "quota_exhausted")


class OnExitSignalTests(unittest.TestCase):
    def test_on_exit_four_token_quota_exhausted(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-guest-onexit-") as tmp:
            guest_dir = Path(tmp)
            (guest_dir / "maintenance").write_text(
                "evt-1 terminate 5000 quota_exhausted\n",
                encoding="utf-8",
            )
            received: list[str] = []
            prev_before = signal.getsignal(signal.SIGUSR1)
            with on_exit(
                received.append,
                guest_dir=guest_dir,
                signals=(signal.SIGUSR1,),
            ) as handle:
                self.assertTrue(handle.active)
                self.assertFalse(handle.fired)
                os.kill(os.getpid(), signal.SIGUSR1)
                self.assertTrue(handle.fired)
                self.assertEqual(handle.reason, "quota_exhausted")

            self.assertEqual(received, ["quota_exhausted"])
            self.assertFalse(handle.active)
            self.assertEqual(signal.getsignal(signal.SIGUSR1), prev_before)

    def test_on_exit_three_token_falls_back_to_kind(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-guest-onexit-") as tmp:
            guest_dir = Path(tmp)
            (guest_dir / "maintenance").write_text(
                "evt-2 terminate 2000\n",
                encoding="utf-8",
            )
            received: list[str] = []
            with on_exit(
                received.append,
                guest_dir=guest_dir,
                signals=(signal.SIGUSR1,),
            ) as handle:
                os.kill(os.getpid(), signal.SIGUSR1)
                self.assertEqual(handle.reason, "terminate")

            self.assertEqual(received, ["terminate"])

    def test_on_exit_missing_file_falls_back_to_signal_name(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-guest-onexit-") as tmp:
            guest_dir = Path(tmp)
            received: list[str] = []
            with on_exit(
                received.append,
                guest_dir=guest_dir,
                signals=(signal.SIGUSR1,),
            ) as handle:
                os.kill(os.getpid(), signal.SIGUSR1)
                self.assertEqual(handle.reason, "sigusr1")

            self.assertEqual(received, ["sigusr1"])

    def test_on_exit_multiple_signals_invokes_callback_once(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-guest-onexit-") as tmp:
            guest_dir = Path(tmp)
            (guest_dir / "maintenance").write_text(
                "evt-3 pause 4000 idle_pause\n",
                encoding="utf-8",
            )
            received: list[str] = []
            with on_exit(
                received.append,
                guest_dir=guest_dir,
                signals=(signal.SIGUSR1, signal.SIGUSR2),
            ):
                os.kill(os.getpid(), signal.SIGUSR1)
                os.kill(os.getpid(), signal.SIGUSR1)
                os.kill(os.getpid(), signal.SIGUSR2)

            self.assertEqual(received, ["idle_pause"])

    def test_unregister_and_chain_previous_handler(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-guest-onexit-") as tmp:
            guest_dir = Path(tmp)
            (guest_dir / "maintenance").write_text(
                "evt-4 terminate 1000 preempted\n",
                encoding="utf-8",
            )
            chained: list[int] = []
            orig = signal.getsignal(signal.SIGUSR1)

            def prior_handler(signum: int, _frame: object) -> None:
                chained.append(signum)

            signal.signal(signal.SIGUSR1, prior_handler)
            try:
                received: list[str] = []
                handle = on_exit(
                    received.append,
                    guest_dir=guest_dir,
                    signals=(signal.SIGUSR1,),
                    chain_previous=True,
                )
                os.kill(os.getpid(), signal.SIGUSR1)
                self.assertEqual(received, ["preempted"])
                self.assertEqual(chained, [int(signal.SIGUSR1)])

                handle.unregister()
                # Idempotent second call.
                handle.unregister()
                self.assertIs(signal.getsignal(signal.SIGUSR1), prior_handler)

                # After unregister, only prior_handler fires.
                os.kill(os.getpid(), signal.SIGUSR1)
                self.assertEqual(received, ["preempted"])
                self.assertEqual(chained, [int(signal.SIGUSR1), int(signal.SIGUSR1)])
            finally:
                signal.signal(signal.SIGUSR1, orig)


if __name__ == "__main__":
    unittest.main()
