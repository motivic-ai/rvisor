"""Unit and end-to-end tests for the paired parity sweep (`sweep.py`) and driver additions."""

from __future__ import annotations

from dataclasses import fields
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
from typing import Any
import unittest

_PARITY_DIR = Path(__file__).resolve().parent
_WORKLOADS_DIR = Path(__file__).resolve().parents[2] / "rvisor-infra-data" / "workloads"
for _p in (_PARITY_DIR, _WORKLOADS_DIR):
    _s = str(_p)
    if _s not in sys.path:
        sys.path.insert(0, _s)

import driver
from shared_memory_adapter import (
    FAULT_CLIENT_FATAL,
    FAULT_DROP_ACKED_QUEUE_ITEM,
)
import sweep


def _run_cli_isolated(
    script: Path,
    args: list[str],
    *,
    timeout_s: float = 60.0,
) -> tuple[int, str, str]:
    """Run a parity script in its own session and verify no leaked children or temp files."""
    test_tmpdir = Path(tempfile.mkdtemp(prefix="rvp-sweep-tmp-"))
    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    env["TMPDIR"] = str(test_tmpdir)
    cmd = [sys.executable, "-B", str(script), *args]
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        start_new_session=True,
    )
    pgid = proc.pid
    leaked_children = False
    leftovers: list[str] = []
    try:
        stdout, stderr = proc.communicate(timeout=timeout_s)
        rc = int(proc.returncode)
    finally:
        if proc.poll() is None:
            try:
                os.killpg(pgid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait(timeout=5.0)
        try:
            os.killpg(pgid, 0)
            leaked_children = True
            os.killpg(pgid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        except PermissionError:
            leaked_children = True
        leftovers = [p.name for p in test_tmpdir.iterdir()]
        shutil.rmtree(test_tmpdir, ignore_errors=True)
    if leaked_children:
        raise AssertionError(f"{script.name} leaked child process(es) in pgid {pgid}")
    if leftovers:
        raise AssertionError(f"{script.name} left temp files/dirs behind: {leftovers}")
    return rc, stdout, stderr


def _parse_result_line(stdout: str) -> dict[str, str]:
    lines = [ln.strip() for ln in stdout.splitlines() if ln.strip().startswith("RESULT ")]
    if len(lines) != 1:
        raise AssertionError(f"expected 1 RESULT line, got {lines!r}\nstdout={stdout!r}")
    out: dict[str, str] = {}
    for tok in lines[0].split()[1:]:
        k, v = tok.split("=", 1)
        out[k] = v
    return out


_FAKE_DRIVER = """\
import argparse, json, sys
from pathlib import Path

p = argparse.ArgumentParser()
p.add_argument("--adapter", required=True)
p.add_argument("--workload", required=True)
p.add_argument("--clients", type=int, required=True)
p.add_argument("--rate", type=float, required=True)
p.add_argument("--duration", type=float, required=True)
p.add_argument("--payload-bytes", type=int, default=64)
p.add_argument("--seed", type=int, default=1)
p.add_argument("--out", required=True)
p.add_argument("--hot-keys", type=int, default=1)
p.add_argument("--queue-ack", default="auto")
p.add_argument("--shared-fault", default=None)
args, _ = p.parse_known_args()

out_dir = Path(args.out)
out_dir.mkdir(parents=True, exist_ok=True)
(out_dir / "argv.json").write_text(json.dumps(sys.argv[1:]), encoding="utf-8")

offered = args.clients * args.rate
achieved = offered
ok_share = 1.0
p99_ms = 5.0
violations = 0
queue_ack = args.queue_ack
# --shared-fault selects the synthetic provider's behaviour.
mode = args.shared_fault or "healthy"
if mode == "drop_at_20" and args.rate >= 20.0:
    achieved = offered * 0.80
elif mode == "refuse_most":
    ok_share = 0.10  # every step starts on time; nine in ten are refused
elif mode == "dip_seed_2" and args.seed == 2:
    ok_share = 0.80
elif mode == "full_seed_2" and args.seed != 2:
    ok_share = 0.80
elif mode == "other_queue_ack":
    queue_ack = "explicit" if args.queue_ack == "auto" else "auto"
elif mode == "lag_at_10" and args.rate >= 10.0:
    p99_ms = 120.0  # > 100 ms arrival interval at rate=10
elif mode == "fail_seed_2" and args.seed == 2:
    print("synthetic failure", file=sys.stderr)
    raise SystemExit(3)
elif mode == "violations_exit_0":
    violations = 3

summary = {
    "ok": True,
    "driver": {
        "op_latency_ms": {
            "get": {"count": 10, "p50_ms": 1.0, "p99_ms": 2.0, "max_ms": 3.0},
            "put": {"count": 10, "p50_ms": 1.5, "p99_ms": 2.5, "max_ms": 4.0},
        }
    },
    "workloads": {args.workload: {"metrics": {}}},
}
(out_dir / "summary.json").write_text(json.dumps(summary), encoding="utf-8")
if mode == "partial_result":
    print(f"RESULT workload={args.workload} clients={args.clients} violations=0")
    raise SystemExit(0)
line = (
    f"RESULT workload={args.workload} consistency=linearizable durability=memory "
    f"runtime=memory-shared clients={args.clients} duration_s={args.duration:.4f} "
    f"intended_rate={offered:.2f} achieved_rate={achieved:.2f} ok_rate={achieved * ok_share:.2f} "
    f"ok={round(100 * ok_share)} rejected={100 - round(100 * ok_share)} ambiguous=0 "
    f"violations={violations} "
    f"lateness_p50_ms=0.1000 lateness_p99_ms=0.5000 lateness_max_ms=1.0000 "
    f"intended_latency_p50_ms=1.0000 intended_latency_p99_ms={p99_ms:.4f} "
    f"intended_latency_max_ms={p99_ms:.4f}"
)
if args.workload.startswith("queue"):
    line += f" queue_ack={queue_ack}"
if mode == "two_results":
    print(line.replace("violations=0", "violations=7"))
print(line)
"""


def _write_fake_driver(tmp_dir: Path) -> Path:
    """A synthetic driver with no sleeps; it leaves the arguments it was given in `<out>/argv.json`."""
    path = tmp_dir / "fake_driver.py"
    path.write_text(_FAKE_DRIVER, encoding="utf-8")
    return path


def _read_records(out_dir: Path) -> list[dict[str, Any]]:
    return [
        json.loads(ln)
        for ln in (out_dir / "runs.jsonl").read_text(encoding="utf-8").splitlines()
        if ln.strip()
    ]


def _flag(argv: list[str], name: str) -> str | None:
    """The value the driver was given for `--name VALUE` or `--name=VALUE`."""
    for i, tok in enumerate(argv):
        if tok == name:
            return argv[i + 1]
        if tok.startswith(name + "="):
            return tok.split("=", 1)[1]
    return None


class ResultLineTests(unittest.TestCase):
    GOOD = (
        "RESULT workload=dict_rw consistency=linearizable clients=4 achieved_rate=20.00 ok_rate=19.50 ok=9 "
        "rejected=0 ambiguous=0 violations=0 intended_latency_p99_ms=3.5000"
    )

    def test_exactly_one_complete_result_line_is_required(self) -> None:
        result, problem = sweep.parse_result_line(f"noise\n{self.GOOD}\n")
        self.assertIsNone(problem)
        self.assertEqual(
            (result["achieved_rate"], result["ok_rate"], result["violations"], result["clients"]),
            (20.0, 19.5, 0, 4),
        )

        self.assertEqual(sweep.parse_result_line("nothing here\n"), ({}, "no RESULT line"))
        two = self.GOOD.replace("violations=0", "violations=7") + "\n" + self.GOOD + "\n"
        self.assertEqual(sweep.parse_result_line(two), ({}, "2 RESULT lines"))
        _partial, why = sweep.parse_result_line("RESULT workload=dict_rw clients=4 violations=0\n")
        self.assertEqual(
            why, "RESULT lacks achieved_rate, ok_rate, intended_latency_p99_ms, ok, rejected, ambiguous"
        )
        _nan, why_nan = sweep.parse_result_line(self.GOOD.replace("achieved_rate=20.00", "achieved_rate=nan"))
        self.assertEqual(why_nan, "RESULT lacks achieved_rate")
        _old, why_old = sweep.parse_result_line(self.GOOD.replace("ok_rate=19.50 ", ""))
        self.assertEqual(why_old, "RESULT lacks ok_rate")
        _text, why_text = sweep.parse_result_line(self.GOOD.replace("violations=0", "violations=none"))
        self.assertEqual(why_text, "RESULT lacks violations")

    def test_one_rule_says_whether_a_run_is_clean(self) -> None:
        good, _ = sweep.parse_result_line(self.GOOD)
        self.assertIsNone(sweep.run_problem(0, False, good, None))
        self.assertEqual(sweep.run_problem(0, True, good, None), "timed out")
        self.assertEqual(sweep.run_problem(3, False, {}, "no RESULT line"), "exit=3")
        self.assertEqual(sweep.run_problem(0, False, {}, "no RESULT line"), "exit=0 (no RESULT line)")
        bad = dict(good, violations=2)
        self.assertEqual(sweep.run_problem(1, False, bad, None), "exit=1 (violations=2)")
        self.assertEqual(sweep.run_problem(0, False, bad, None), "exit=0 (violations=2)")
        # The row's removal mode is the sweep's; the driver says which one it ran.
        ran_auto = dict(good, queue_ack="auto")
        self.assertIsNone(sweep.run_problem(0, False, ran_auto, None, "auto"))
        self.assertEqual(
            sweep.run_problem(0, False, ran_auto, None, "explicit"),
            "exit=0 (ran queue_ack=auto, the row is explicit)",
        )
        self.assertEqual(
            sweep.run_problem(0, False, good, None, "auto"), "exit=0 (ran queue_ack=None, the row is auto)"
        )


class ScenarioTableAndProviderSpecTests(unittest.TestCase):
    def test_scenario_table_shape_and_unknown_scenario_exit_2(self) -> None:
        expected_names = ("D1", "D2", "D3", "D4", "Q1", "Q2", "Q3", "Q4", "Q5")
        self.assertEqual(tuple(sweep.SCENARIOS.keys()), expected_names)

        # The rate a scenario inherits is kept per (scenario, clients): the scenario it comes
        # from may have only one series at that client count.
        for spec in sweep.SCENARIOS.values():
            if spec.inherit_sustained_from is not None:
                source = sweep.SCENARIOS[spec.inherit_sustained_from[0]]
                self.assertIn(spec.inherit_sustained_from[1], source.client_counts, spec.name)
                self.assertEqual((len(source.payload_bytes), len(source.hot_keys)), (1, 1), spec.name)

        required_fields = {f.name for f in fields(sweep.ScenarioSpec)}
        self.assertGreaterEqual(
            required_fields,
            {
                "name",
                "workload",
                "description",
                "client_counts",
                "payload_bytes",
                "hot_keys",
                "queue_ack_modes",
                "ladder",
                "start_rate",
                "rate_factor",
                "inherit_sustained_from",
                "not_run_reason",
            },
        )

        for name, spec in sweep.SCENARIOS.items():
            self.assertEqual(spec.name, name)
            self.assertIn(spec.workload, ("dict_rw", "dict_hot", "queue_mpmc", "queue_revisions"))
            self.assertTrue(spec.description)
            self.assertTrue(spec.client_counts and all(c >= 1 for c in spec.client_counts))
            self.assertTrue(spec.payload_bytes and all(b >= 8 for b in spec.payload_bytes))
            self.assertTrue(spec.hot_keys)
            self.assertGreater(spec.start_rate, 0.0)
            self.assertGreaterEqual(spec.rate_factor, 1.0)
            if spec.ladder:
                self.assertGreater(spec.rate_factor, 1.0)
            if spec.workload == "dict_hot":
                self.assertTrue(all(isinstance(hk, int) and hk >= 1 for hk in spec.hot_keys))
            else:
                self.assertEqual(spec.hot_keys, (None,))
            if spec.workload in ("queue_mpmc", "queue_revisions"):
                self.assertTrue(spec.queue_ack_modes)
            else:
                self.assertEqual(spec.queue_ack_modes, ())

        # Specific scenario properties from the data lead's table.
        self.assertEqual(sweep.SCENARIOS["D2"].client_counts, (4, 16, 64))
        self.assertEqual(sweep.SCENARIOS["D3"].payload_bytes, (4096, 262144))
        self.assertEqual(sweep.SCENARIOS["D4"].hot_keys, (1, 8))
        self.assertEqual(sweep.SCENARIOS["Q1"].queue_ack_modes, ("explicit", "auto"))
        self.assertEqual(sweep.SCENARIOS["Q2"].queue_ack_modes, ("explicit", "auto"))
        self.assertIsNotNone(sweep.SCENARIOS["Q3"].not_run_reason)
        self.assertIsNotNone(sweep.SCENARIOS["Q4"].not_run_reason)
        for runnable in ("D1", "D2", "D3", "D4", "Q1", "Q2", "Q5"):
            self.assertIsNone(sweep.SCENARIOS[runnable].not_run_reason)

        # Provider removal-mode expansion: rvisor runs explicit+auto on Q1/Q2; single-mode runs once.
        p_rv = sweep.parse_provider_spec("rvisor:--urls=127.0.0.1:4001")
        p_mod = sweep.parse_provider_spec("modal:--modal-environment=main")
        p_mem = sweep.parse_provider_spec("memory-shared")
        rv_q1 = sweep.variants_for_provider(sweep.SCENARIOS["Q1"], p_rv)
        self.assertEqual([(v.queue_ack, v.pass_queue_ack_flag) for v in rv_q1], [("explicit", True), ("auto", True)])
        mod_q1 = sweep.variants_for_provider(sweep.SCENARIOS["Q1"], p_mod)
        self.assertEqual([(v.queue_ack, v.pass_queue_ack_flag) for v in mod_q1], [("auto", False)])
        mem_q1 = sweep.variants_for_provider(sweep.SCENARIOS["Q1"], p_mem)
        self.assertEqual([(v.queue_ack, v.pass_queue_ack_flag) for v in mem_q1], [("auto", False)])
        # Q5 too: a provider with both removal modes is measured in both.
        rv_q5 = sweep.variants_for_provider(sweep.SCENARIOS["Q5"], p_rv)
        self.assertEqual([v.queue_ack for v in rv_q5], ["explicit", "auto"])

        # Named in any order, scenarios run in table order: D3 takes its rate from D2.
        self.assertEqual([s.name for s in sweep.parse_scenarios(["Q1,D3", "D2"])], ["D2", "D3", "Q1"])

        # Unknown scenario name -> exit 2.
        out_dir = Path(tempfile.mkdtemp(prefix="rvp-badsc-"))
        try:
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--provider", "a=memory-shared",
                    "--provider", "b=memory-shared",
                    "--scenarios", "NOPE",
                    "--out", str(out_dir / "out"),
                ],
            )
            self.assertEqual(rc, 2, f"stderr={err!r}")
            self.assertIn("unknown scenario", err.lower())

            # Non-empty --out -> exit 2.
            nonempty = out_dir / "nonempty"
            nonempty.mkdir()
            (nonempty / "file.txt").write_text("x\n", encoding="utf-8")
            rc2, _out2, err2 = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--provider", "a=memory-shared",
                    "--provider", "b=memory-shared",
                    "--scenarios", "D1",
                    "--out", str(nonempty),
                ],
            )
            self.assertEqual(rc2, 2, f"stderr={err2!r}")
            self.assertIn("empty", err2.lower())

            # Only one --provider -> exit 2.
            rc3, _out3, err3 = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--provider", "a=memory-shared",
                    "--scenarios", "D1",
                    "--out", str(out_dir / "out3"),
                ],
            )
            self.assertEqual(rc3, 2, f"stderr={err3!r}")
        finally:
            shutil.rmtree(out_dir, ignore_errors=True)

    def test_provider_spec_preserves_host_port_colons_and_no_provider_imports(self) -> None:
        rv = sweep.parse_provider_spec(
            "rvisor:--urls=127.0.0.1:4001,127.0.0.1:4002,127.0.0.1:4003:--no-durable:--timeout=15"
        )
        self.assertEqual(rv.name, "rvisor")
        self.assertEqual(rv.adapter, "rvisor")
        self.assertEqual(
            rv.extra_args,
            (
                "--urls=127.0.0.1:4001,127.0.0.1:4002,127.0.0.1:4003",
                "--no-durable",
                "--timeout=15",
            ),
        )

        mod = sweep.parse_provider_spec("modal:--modal-environment=prod")
        self.assertEqual(mod.name, "modal")
        self.assertEqual(mod.adapter, "modal")
        self.assertEqual(mod.extra_args, ("--modal-environment=prod",))

        p0, p1 = sweep.resolve_providers(["memory-shared", "memory-shared"])
        self.assertEqual((p0.name, p1.name), ("memory-shared-1", "memory-shared-2"))

        for bad in (
            "",
            "unknown-adapter",
            "rvisor:urls=127.0.0.1:4001",
            "rvisor:--workload=dict_rw",
            "rvisor:--queue-ack=auto",
            "rvisor:--seed=9",
            "rvisor:--namespace=shared",
            "rvisor:--drain-timeout=1",
            "rvisor:--kill-client=0",
            "rvisor:--kill-after=1",
            "rvisor:--workloads-dir=elsewhere",
            "bad name=memory-shared",
        ):
            with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                sweep.parse_provider_spec(bad)

        # Verify sweep.py itself never imports provider adapters or SDKs.
        sweep_src = (_PARITY_DIR / "sweep.py").read_text(encoding="utf-8")
        for forbidden in ("modal_adapter", "shared_memory_adapter", "rvisor_adapter", "import modal", "import rvisor"):
            self.assertNotIn(forbidden, sweep_src)


class DriverResultAndQueueAckTests(unittest.TestCase):
    def test_driver_result_line_hot_keys_and_queue_ack_fields(self) -> None:
        out_root = Path(tempfile.mkdtemp(prefix="rvp-res-fields-"))
        try:
            # dict_hot -> hot_keys=<n>, no queue_ack; summary.json includes per-op latency max_ms.
            hot_out = out_root / "dict_hot"
            rc, out, err = _run_cli_isolated(
                _PARITY_DIR / "driver.py",
                [
                    "--adapter", "memory-shared",
                    "--workload", "dict_hot",
                    "--hot-keys", "3",
                    "--clients", "2",
                    "--rate", "20",
                    "--duration", "0.3",
                    "--out", str(hot_out),
                ],
            )
            self.assertEqual(rc, 0, f"stderr:\n{err}")
            row_hot = _parse_result_line(out)
            self.assertEqual(row_hot.get("hot_keys"), "3")
            self.assertNotIn("queue_ack", row_hot)
            summary = json.loads((hot_out / "summary.json").read_text(encoding="utf-8"))
            op_lat = summary["driver"]["op_latency_ms"]
            self.assertIn("put", op_lat)
            self.assertIn("max_ms", op_lat["put"])

            # dict_rw -> neither hot_keys nor queue_ack.
            rc_rw, out_rw, err_rw = _run_cli_isolated(
                _PARITY_DIR / "driver.py",
                [
                    "--adapter", "memory-shared",
                    "--workload", "dict_rw",
                    "--clients", "2",
                    "--rate", "20",
                    "--duration", "0.3",
                ],
            )
            self.assertEqual(rc_rw, 0, f"stderr:\n{err_rw}")
            row_rw = _parse_result_line(out_rw)
            self.assertNotIn("hot_keys", row_rw)
            self.assertNotIn("queue_ack", row_rw)

            # queue_mpmc -> queue_ack=auto, no hot_keys.
            rc_q, out_q, err_q = _run_cli_isolated(
                _PARITY_DIR / "driver.py",
                [
                    "--adapter", "memory-shared",
                    "--workload", "queue_mpmc",
                    "--clients", "2",
                    "--rate", "20",
                    "--duration", "0.3",
                ],
            )
            self.assertEqual(rc_q, 0, f"stderr:\n{err_q}")
            row_q = _parse_result_line(out_q)
            self.assertEqual(row_q.get("queue_ack"), "auto")
            self.assertNotIn("hot_keys", row_q)

            # queue_revisions -> queue_ack=auto, no hot_keys.
            rc_qr, out_qr, err_qr = _run_cli_isolated(
                _PARITY_DIR / "driver.py",
                [
                    "--adapter", "memory-shared",
                    "--workload", "queue_revisions",
                    "--clients", "2",
                    "--rate", "20",
                    "--duration", "0.3",
                ],
            )
            self.assertEqual(rc_qr, 0, f"stderr:\n{err_qr}")
            row_qr = _parse_result_line(out_qr)
            self.assertEqual(row_qr.get("queue_ack"), "auto")
            self.assertNotIn("hot_keys", row_qr)
        finally:
            shutil.rmtree(out_root, ignore_errors=True)

        # Verify explicit/auto formatting for queue workloads directly via _format_result_line.
        dummy_info = {
            "labels": {"runtime": "rvisor", "consistency": "linearizable", "durability": "raft"},
            "outcomes": {"ok": 10, "rejected": 0, "ambiguous": 0},
            "violation_count": 0,
        }
        dummy_lat = {"p50_ms": 1.0, "p99_ms": 2.0, "max_ms": 3.0}
        line_exp = driver._format_result_line(
            "queue_mpmc",
            dummy_info,
            clients=4,
            duration_s=1.0,
            intended_rate=20.0,
            achieved_rate=20.0,
            ok_rate=12.5,
            lateness=dummy_lat,
            intended_latency=dummy_lat,
            queue_ack="explicit",
        )
        self.assertIn(" achieved_rate=20.00 ok_rate=12.50 ok=10 ", line_exp)
        self.assertIn("queue_ack=explicit", line_exp)
        self.assertNotIn("hot_keys=", line_exp)

    def test_queue_ack_refused_for_modal_and_memory_shared(self) -> None:
        for adapter in ("modal", "memory-shared"):
            for mode in ("auto", "explicit"):
                rc, _out, err = _run_cli_isolated(
                    _PARITY_DIR / "driver.py",
                    [
                        "--adapter", adapter,
                        "--workload", "queue_mpmc",
                        "--queue-ack", mode,
                        "--clients", "2",
                        "--duration", "0.2",
                    ],
                )
                self.assertEqual(rc, 2, f"adapter={adapter} mode={mode} stderr={err!r}")
                self.assertIn("--queue-ack", err)


class SweepEndToEndTests(unittest.TestCase):
    def test_pairing_and_order_alternation_in_runs_jsonl(self) -> None:
        out_root = Path(tempfile.mkdtemp(prefix="rvp-sweep-pair-"))
        sweep_out = out_root / "out"
        try:
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--provider", "mem-a=memory-shared",
                    "--provider", "mem-b=memory-shared",
                    "--scenarios", "D1,Q1",
                    "--repeats", "3",
                    "--duration", "0.4",
                    "--out", str(sweep_out),
                ],
            )
            self.assertEqual(rc, 0, f"stderr:\n{err}")

            jsonl_path = sweep_out / "runs.jsonl"
            table_path = sweep_out / "table.md"
            self.assertTrue(jsonl_path.is_file())
            self.assertTrue(table_path.is_file())

            records = [
                json.loads(ln)
                for ln in jsonl_path.read_text(encoding="utf-8").splitlines()
                if ln.strip()
            ]
            # D1 (1 rung × 3 reps × 2 providers) + Q1 (1 rung × 3 reps × 2 providers) = 12 runs.
            self.assertEqual(len(records), 12)

            for sc_idx, sc_name in enumerate(("D1", "Q1")):
                sc_recs = records[sc_idx * 6 : (sc_idx + 1) * 6]
                for rep in (1, 2, 3):
                    pair = sc_recs[(rep - 1) * 2 : rep * 2]
                    expected_provs = ("mem-a", "mem-b") if rep % 2 == 1 else ("mem-b", "mem-a")
                    self.assertEqual(tuple(r["provider"] for r in pair), expected_provs)
                    self.assertEqual([r["order"] for r in pair], [1, 2])
                    self.assertEqual([r["provider_turn"] for r in pair], ["first", "second"])
                    # Identical paired parameters across the two providers.
                    for key in ("scenario", "rung", "repeat", "seed", "clients", "payload_bytes", "rate_per_client", "configured_duration_s"):
                        self.assertEqual(pair[0][key], pair[1][key], f"mismatch on {key}")
                    self.assertEqual(pair[0]["scenario"], sc_name)
                    self.assertEqual(pair[0]["seed"], rep)

            for rec in records:
                self.assertEqual(rec["exit_status"], 0)
                self.assertEqual(rec["violations"], 0)
                self.assertEqual(rec["consistency"], "linearizable")
                self.assertEqual(rec["durability"], "memory")
                self.assertTrue(rec["wall_start"].endswith("Z"))
                self.assertTrue(rec["wall_end"].endswith("Z"))
                self.assertTrue((sweep_out / rec["driver_out_dir"]).is_dir())
                self.assertGreater(rec["achieved_rate"], 0.0)
                self.assertTrue(rec["op_latency_ms"])
                for stats in rec["op_latency_ms"].values():
                    self.assertIn("p50_ms", stats)
                    self.assertIn("p99_ms", stats)
                    self.assertIn("max_ms", stats)
                if rec["scenario"] == "Q1":
                    self.assertEqual(rec["queue_ack"], "auto")
                else:
                    self.assertIsNone(rec["queue_ack"])

            table_md = table_path.read_text(encoding="utf-8")
            self.assertIn("## D1", table_md)
            self.assertIn("## Q1", table_md)
            self.assertIn("consistency=linearizable, durability=memory", table_md)
            self.assertIn("excused_missing=0", table_md)
            self.assertIn("3/3", table_md)
            self.assertIn("## Not Run", table_md)
            self.assertIn("| Q3 |", table_md)
            self.assertIn("| Q4 |", table_md)
            self.assertIn("not run:", table_md)
        finally:
            shutil.rmtree(out_root, ignore_errors=True)

    def test_stop_rule_rate_p99_rung_cap_and_d3_inherit_with_fake_driver(self) -> None:
        """Drive sweep.py with a fast synthetic driver (no sleeps) to verify all ladder stop rules."""
        tmp_dir = Path(tempfile.mkdtemp(prefix="rvp-sweep-fake-"))
        try:
            fake_driver = _write_fake_driver(tmp_dir)

            # 1) Stop on achieved rate < 95% of offered at rung 3 (rate=20); also check D3 inherits rate=10.
            out_rate = tmp_dir / "out_rate"
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(fake_driver),
                    "--provider", "fast=memory-shared",
                    "--provider", "slow=memory-shared:--shared-fault=drop_at_20",
                    "--scenarios", "D2,D3",
                    "--repeats", "3",
                    "--duration", "0.1",
                    "--max-rungs", "5",
                    "--out", str(out_rate),
                ],
            )
            self.assertEqual(rc, 0, f"stderr:\n{err}")
            recs_rate = [
                json.loads(ln)
                for ln in (out_rate / "runs.jsonl").read_text(encoding="utf-8").splitlines()
                if ln.strip()
            ]
            d2_c4 = [r for r in recs_rate if r["scenario"] == "D2" and r["clients"] == 4]
            # Stopped at rung 3 (rates 5, 10, 20), never climbed to rung 4 (rate 40).
            self.assertEqual([r["rung"] for r in d2_c4], [1] * 6 + [2] * 6 + [3] * 6)
            self.assertEqual(sorted({r["rate_per_client"] for r in d2_c4}), [5.0, 10.0, 20.0])
            # D3 inherited D2's 16-client sustained rate (10.0, from rung 2).
            d3_recs = [r for r in recs_rate if r["scenario"] == "D3"]
            self.assertTrue(d3_recs)
            self.assertEqual({r["rate_per_client"] for r in d3_recs}, {10.0})
            self.assertEqual({r["payload_bytes"] for r in d3_recs}, {4096, 262144})

            table_rate = (out_rate / "table.md").read_text(encoding="utf-8")
            self.assertIn("`slow` — last sustained: rung 2 (4×10 = 40.00 steps/s); first not sustained: rung 3", table_rate)
            self.assertIn("`fast` — last sustained: rung 3 (4×20 = 80.00 steps/s); first not sustained: not reached (stopped by slow)", table_rate)
            self.assertIn("inherited from D2 (16 clients) sustained rate (10 steps/s per client)", table_rate)

            # 2) Stop on scheduled-step p99 > arrival interval at rung 2 (rate=10, interval=100ms, p99=120ms).
            out_p99 = tmp_dir / "out_p99"
            rc2, _out2, err2 = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(fake_driver),
                    "--provider", "fast=memory-shared",
                    "--provider", "laggy=memory-shared:--shared-fault=lag_at_10",
                    "--scenarios", "D2",
                    "--repeats", "2",
                    "--duration", "0.1",
                    "--max-rungs", "5",
                    "--out", str(out_p99),
                ],
            )
            self.assertEqual(rc2, 0, f"stderr:\n{err2}")
            recs_p99 = [
                json.loads(ln)
                for ln in (out_p99 / "runs.jsonl").read_text(encoding="utf-8").splitlines()
                if ln.strip()
            ]
            d2_c4_p99 = [r for r in recs_p99 if r["clients"] == 4]
            self.assertEqual(sorted({r["rung"] for r in d2_c4_p99}), [1, 2])
            table_p99 = (out_p99 / "table.md").read_text(encoding="utf-8")
            self.assertIn("`laggy` — last sustained: rung 1 (4×5 = 20.00 steps/s); first not sustained: rung 2", table_p99)
            self.assertIn("p99 120.00 ms > 100.00 ms interval", table_p99)

            # 3) Rung cap ends ladder when neither provider saturates.
            out_cap = tmp_dir / "out_cap"
            rc3, _out3, err3 = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(fake_driver),
                    "--provider", "a=memory-shared",
                    "--provider", "b=memory-shared",
                    "--scenarios", "D2",
                    "--repeats", "1",
                    "--duration", "0.1",
                    "--max-rungs", "3",
                    "--out", str(out_cap),
                ],
            )
            self.assertEqual(rc3, 0, f"stderr:\n{err3}")
            table_cap = (out_cap / "table.md").read_text(encoding="utf-8")
            self.assertIn("not reached (cap 3 rungs)", table_cap)

            # 4) Mixed rung (1 clean + 1 non-zero exit): failing repeat kept on its own row,
            #    not averaged into clean repeat, and sweep exits 1.
            out_mix = tmp_dir / "out_mix"
            rc4, _out4, err4 = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(fake_driver),
                    "--provider", "ok=memory-shared",
                    "--provider", "flaky=memory-shared:--shared-fault=fail_seed_2",
                    "--scenarios", "D1",
                    "--repeats", "2",
                    "--duration", "0.1",
                    "--out", str(out_mix),
                ],
            )
            self.assertEqual(rc4, 1, f"stderr:\n{err4}")
            table_mix = (out_mix / "table.md").read_text(encoding="utf-8")
            self.assertIn("| 1 | flaky | 20.00 (4×5) | 20.00 (20.00–20.00) |", table_mix)
            self.assertIn("| 1/2 | not sustained (failed repeats: 1 of 2) |", table_mix)
            self.assertIn("| 1 (rep 2, seed 2) | flaky |", table_mix)
            self.assertIn("| failed | exit=3 |", table_mix)
            self.assertIn("`flaky` — last sustained: none; first not sustained: rung 1", table_mix)
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_every_provider_of_a_pair_is_given_the_same_load(self) -> None:
        """What the drivers were started with, not what the sweep wrote down about it."""
        tmp_dir = Path(tempfile.mkdtemp(prefix="rvp-sweep-argv-"))
        try:
            out = tmp_dir / "out"
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(_write_fake_driver(tmp_dir)),
                    "--provider", "rv=rvisor:--urls=127.0.0.1:1",
                    "--provider", "mo=modal",
                    "--scenarios", "D1,D4,Q1",
                    "--repeats", "2",
                    "--duration", "0.1",
                    "--max-rungs", "2",
                    "--out", str(out),
                ],
            )
            self.assertEqual(rc, 0, f"stderr:\n{err}")
            groups: dict[tuple[Any, ...], list[tuple[dict[str, Any], list[str]]]] = {}
            for rec in _read_records(out):
                argv = json.loads((out / rec["driver_out_dir"] / "argv.json").read_text(encoding="utf-8"))
                key = (rec["scenario"], rec["series"], rec["rung"], rec["repeat"])
                groups.setdefault(key, []).append((rec, argv))
            # D1: 1 series; D4: 2 client counts x 2 hot-key counts, 2 rungs; Q1: 1 series. Two repeats each.
            self.assertEqual(len(groups), (1 + 4 * 2 + 1) * 2)

            out_dirs: set[str] = set()
            for (scenario, _series, _rung, repeat), members in groups.items():
                self.assertEqual(len(members), 3 if scenario == "Q1" else 2)
                for flag in ("--workload", "--seed", "--clients", "--payload-bytes", "--rate", "--duration", "--hot-keys"):
                    values = {_flag(argv, flag) for _rec, argv in members}
                    self.assertEqual(len(values), 1, f"{flag} differs within a pair: {values}")
                self.assertEqual(_flag(members[0][1], "--seed"), str(repeat))
                for rec, argv in members:
                    self.assertEqual(_flag(argv, "--seed"), str(rec["seed"]))
                    self.assertEqual(float(_flag(argv, "--rate")), rec["rate_per_client"])
                    self.assertEqual(int(_flag(argv, "--clients")), rec["clients"])
                    self.assertEqual(int(_flag(argv, "--payload-bytes")), rec["payload_bytes"])
                    self.assertEqual(_flag(argv, "--adapter"), rec["adapter"])
                    # Every run names its own objects: no namespace is passed, so the driver draws one.
                    self.assertIsNone(_flag(argv, "--namespace"))
                    self.assertNotIn(_flag(argv, "--out"), out_dirs)
                    out_dirs.add(_flag(argv, "--out"))
                    if scenario == "Q1" and rec["adapter"] == "rvisor":
                        self.assertEqual(_flag(argv, "--queue-ack"), rec["queue_ack"])
                    else:
                        self.assertIsNone(_flag(argv, "--queue-ack"))
                if scenario == "Q1":
                    self.assertEqual(
                        sorted((rec["provider"], rec["queue_ack"]) for rec, _argv in members),
                        [("mo", "auto"), ("rv", "auto"), ("rv", "explicit")],
                    )
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_a_rung_with_a_failed_repeat_is_not_sustained_and_feeds_nothing(self) -> None:
        tmp_dir = Path(tempfile.mkdtemp(prefix="rvp-sweep-mixed-"))
        try:
            fake_driver = _write_fake_driver(tmp_dir)
            out = tmp_dir / "out"
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(fake_driver),
                    "--provider", "ok=memory-shared",
                    "--provider", "flaky=memory-shared:--shared-fault=fail_seed_2",
                    "--scenarios", "D3,D2",
                    "--repeats", "3",
                    "--duration", "0.1",
                    "--max-rungs", "4",
                    "--out", str(out),
                ],
            )
            self.assertEqual(rc, 1, f"stderr:\n{err}")
            records = _read_records(out)
            # One of three repeats fails on every rung: no ladder climbs, and D3 has no rate to run at.
            self.assertEqual({r["scenario"] for r in records}, {"D2"})
            self.assertEqual({r["rung"] for r in records}, {1})
            table = (out / "table.md").read_text(encoding="utf-8")
            self.assertIn("| 2/3 | first not sustained (failed repeats: 1 of 3) |", table)
            self.assertIn("`flaky` — last sustained: none; first not sustained: rung 1", table)
            self.assertIn("`ok` — last sustained: rung 1 (16×5 = 80.00 steps/s); first not sustained: not reached (stopped by flaky)", table)
            self.assertNotIn("## D3", table)
            self.assertIn(
                "| D3 (clients=16, payload=4 KiB) | `dict_rw` | not run: D2 at 16 clients had no rung that every "
                "provider sustained, so there is no rate to run it at |",
                table,
            )
            self.assertIn("| D3 (clients=16, payload=256 KiB) |", table)

            # Without D2 in the sweep, D3 runs at the rate the sweep chose, and says so.
            out_alone = tmp_dir / "out_alone"
            rc2, _out2, err2 = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(fake_driver),
                    "--provider", "a=memory-shared",
                    "--provider", "b=memory-shared",
                    "--scenarios", "D3",
                    "--repeats", "1",
                    "--duration", "0.1",
                    "--out", str(out_alone),
                ],
            )
            self.assertEqual(rc2, 0, f"stderr:\n{err2}")
            self.assertEqual({r["rate_per_client"] for r in _read_records(out_alone)}, {10.0})
            self.assertIn(
                "- Rate source: 10 steps/s per client, chosen by the sweep (D2 is not in this sweep",
                (out_alone / "table.md").read_text(encoding="utf-8"),
            )
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_a_provider_that_refuses_its_steps_does_not_sustain_the_rung(self) -> None:
        tmp_dir = Path(tempfile.mkdtemp(prefix="rvp-sweep-refuse-"))
        try:
            # The synthetic provider starts every step on time and refuses nine in ten, exit 0.
            out = tmp_dir / "out"
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(_write_fake_driver(tmp_dir)),
                    "--provider", "a=memory-shared:--shared-fault=refuse_most",
                    "--provider", "b=memory-shared",
                    "--scenarios", "D2,D3",
                    "--repeats", "3",
                    "--duration", "0.1",
                    "--max-rungs", "4",
                    "--out", str(out),
                ],
            )
            self.assertEqual(rc, 0, f"stderr:\n{err}")
            records = _read_records(out)
            self.assertEqual({r["problem"] for r in records}, {None})
            self.assertEqual({(r["scenario"], r["rung"]) for r in records}, {("D2", 1)})
            table = (out / "table.md").read_text(encoding="utf-8")
            self.assertIn(
                "| 1 | a | 20.00 (4×5) | 20.00 (20.00–20.00) | 2.00 (2.00–2.00) | 5.00 / 200.00 |", table
            )
            self.assertIn(
                "| 270 (90.0%) | 0 (0.0%) | violations=0 (consistency=linearizable, durability=memory) | 3/3 | "
                "first not sustained (median ok 2.00 < 19.00 (95% of 20.00)) |",
                table,
            )
            self.assertIn("| 1 | b | 20.00 (4×5) | 20.00 (20.00–20.00) | 20.00 (20.00–20.00) |", table)
            self.assertIn("`a` — last sustained: none; first not sustained: rung 1", table)
            self.assertIn("| D3 (clients=16, payload=4 KiB) | `dict_rw` | not run: D2 at 16 clients had no rung", table)
            self.assertNotIn("Left behind", table)

            # The same through the real driver: a provider that refuses every dict write.
            out_real = tmp_dir / "out_real"
            rc2, _out2, err2 = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--provider", "full=memory-shared:--shared-fault=reject_dict_put",
                    "--provider", "open=memory-shared",
                    "--scenarios", "D1",
                    "--repeats", "2",
                    "--duration", "0.5",
                    "--out", str(out_real),
                ],
            )
            self.assertEqual(rc2, 0, f"stderr:\n{err2}")
            for rec in _read_records(out_real):
                self.assertIsNone(rec["problem"])
                self.assertEqual(rec["violations"], 0)
                if rec["provider"] == "full":
                    self.assertGreater(rec["rejected"], 0)
                    self.assertGreater(rec["achieved_rate"], 0.95 * rec["offered_steps_s"])
                    self.assertLess(rec["ok_rate"], 0.95 * rec["offered_steps_s"])
                else:
                    self.assertEqual(rec["rejected"], 0)
                    self.assertEqual(rec["ok_rate"], rec["achieved_rate"])
                summary = json.loads(
                    (out_real / rec["driver_out_dir"] / "summary.json").read_text(encoding="utf-8")
                )
                self.assertAlmostEqual(summary["driver"]["ok_rate"], rec["ok_rate"], places=2)
            table_real = (out_real / "table.md").read_text(encoding="utf-8")
            self.assertRegex(table_real, r"\| 1 \| full \|[^\n]*\| 2/2 \| not sustained \(median ok ")
            self.assertRegex(table_real, r"\| 1 \| open \|[^\n]*\| 2/2 \| sustained \|")
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_the_rate_rule_reads_the_median_of_a_rungs_repeats(self) -> None:
        tmp_dir = Path(tempfile.mkdtemp(prefix="rvp-sweep-median-"))
        try:
            fake_driver = _write_fake_driver(tmp_dir)
            tables: dict[str, str] = {}
            for mode in ("dip_seed_2", "full_seed_2"):
                out = tmp_dir / mode
                rc, _out, err = _run_cli_isolated(
                    _PARITY_DIR / "sweep.py",
                    [
                        "--driver", str(fake_driver),
                        "--provider", f"uneven=memory-shared:--shared-fault={mode}",
                        "--provider", "even=memory-shared",
                        "--scenarios", "D1",
                        "--repeats", "3",
                        "--duration", "0.1",
                        "--out", str(out),
                    ],
                )
                self.assertEqual(rc, 0, f"{mode}: stderr:\n{err}")
                tables[mode] = (out / "table.md").read_text(encoding="utf-8")
            # One repeat of three below the line: the median is above it, the minimum is not.
            self.assertIn("| 20.00 (20.00–20.00) | 20.00 (16.00–20.00) |", tables["dip_seed_2"])
            self.assertRegex(tables["dip_seed_2"], r"\| 1 \| uneven \|[^\n]*\| 3/3 \| sustained \|")
            # Two of three below it: the median is below, the maximum is not.
            self.assertIn("| 20.00 (20.00–20.00) | 16.00 (16.00–20.00) |", tables["full_seed_2"])
            self.assertRegex(
                tables["full_seed_2"],
                r"\| 1 \| uneven \|[^\n]*\| 3/3 \| not sustained \(median ok 16\.00 < 19\.00 \(95% of 20\.00\)\) \|",
            )
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_a_rung_cut_short_is_not_judged_and_a_rung_recorded_twice_is_refused(self) -> None:
        tmp_dir = Path(tempfile.mkdtemp(prefix="rvp-sweep-short-"))
        try:
            out = tmp_dir / "out"
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(_write_fake_driver(tmp_dir)),
                    "--provider", "a=memory-shared",
                    "--provider", "b=memory-shared",
                    "--scenarios", "D2",
                    "--repeats", "3",
                    "--duration", "0.1",
                    "--max-rungs", "2",
                    "--out", str(out),
                ],
            )
            self.assertEqual(rc, 0, f"stderr:\n{err}")
            jsonl_path = out / "runs.jsonl"
            lines = jsonl_path.read_text(encoding="utf-8").splitlines()
            whole_table = (out / "table.md").read_bytes()

            # Rung 1 whole (three repeats of two providers), then rung 2 stopped inside its second
            # repeat, which `b` starts.
            jsonl_path.write_text("\n".join(lines[:9]) + "\n", encoding="utf-8")
            rc2, _out2, err2 = _run_cli_isolated(_PARITY_DIR / "sweep.py", ["--render", str(out)])
            self.assertEqual(rc2, 0, f"stderr:\n{err2}")
            table = (out / "table.md").read_text(encoding="utf-8")
            self.assertRegex(table, r"\| 1 \| a \|[^\n]*\| 3/3 \| sustained \|")
            self.assertRegex(table, r"\| 2 \| a \|[^\n]*\| 1/1 \| not judged \(stopped after 1 of 3 repeats\) \|")
            self.assertRegex(table, r"\| 2 \| b \|[^\n]*\| 2/2 \| not judged \(stopped after 2 of 3 repeats\) \|")
            for name in ("a", "b"):
                self.assertIn(
                    f"`{name}` — last sustained: rung 1 (4×5 = 20.00 steps/s); first not sustained: "
                    "not reached (rung 2 was cut short and is not judged)",
                    table,
                )
            self.assertNotIn("first not sustained: rung", table)
            self.assertNotIn("first not sustained (", table)

            # A provider with no record at all on the rung reads the same way.
            jsonl_path.write_text("\n".join(lines[:7]) + "\n", encoding="utf-8")
            rc3, _out3, err3 = _run_cli_isolated(_PARITY_DIR / "sweep.py", ["--render", str(out)])
            self.assertEqual(rc3, 0, f"stderr:\n{err3}")
            self.assertRegex(
                (out / "table.md").read_text(encoding="utf-8"),
                r"\| 2 \| b \|[^\n]*\| 0/0 \| not judged \(stopped after 0 of 3 repeats\) \|",
            )

            # Two sweeps' records in one file are not one sweep with twice the repeats.
            jsonl_path.write_text("\n".join(lines + lines) + "\n", encoding="utf-8")
            (out / "table.md").write_bytes(whole_table)
            rc4, _out4, err4 = _run_cli_isolated(_PARITY_DIR / "sweep.py", ["--render", str(out)])
            self.assertEqual(rc4, 2)
            self.assertIn("6 records for one rung", err4)
            self.assertIn("the sweep ran 3 repeats", err4)
            self.assertEqual((out / "table.md").read_bytes(), whole_table)
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_a_run_in_another_removal_mode_than_its_row_is_a_failed_run(self) -> None:
        tmp_dir = Path(tempfile.mkdtemp(prefix="rvp-sweep-mode-"))
        try:
            out = tmp_dir / "out"
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(_write_fake_driver(tmp_dir)),
                    "--provider", "rv=rvisor:--urls=127.0.0.1:1",
                    "--provider", "drifted=modal:--shared-fault=other_queue_ack",
                    "--scenarios", "D1,Q1,Q5",
                    "--repeats", "1",
                    "--duration", "0.1",
                    "--out", str(out),
                ],
            )
            self.assertEqual(rc, 1, f"stderr:\n{err}")
            problems = {(r["scenario"], r["provider"], r["queue_ack"]): r["problem"] for r in _read_records(out)}
            drifted = "exit=0 (ran queue_ack=explicit, the row is auto)"
            self.assertEqual(
                problems,
                {
                    ("D1", "rv", None): None,
                    ("D1", "drifted", None): None,
                    ("Q1", "rv", "explicit"): None,
                    ("Q1", "rv", "auto"): None,
                    ("Q1", "drifted", "auto"): drifted,
                    ("Q5", "rv", "explicit"): None,
                    ("Q5", "rv", "auto"): None,
                    ("Q5", "drifted", "auto"): drifted,
                },
            )
            table = (out / "table.md").read_text(encoding="utf-8")
            # One object per run, and two queues for each run of Q5.
            self.assertIn("The 5 `rvisor` runs here left 7 dicts and queues", table)
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_exit_0_without_one_complete_clean_result_is_a_failed_run(self) -> None:
        tmp_dir = Path(tempfile.mkdtemp(prefix="rvp-sweep-result-"))
        try:
            fake_driver = _write_fake_driver(tmp_dir)
            for mode, problem in (
                ("two_results", "exit=0 (2 RESULT lines)"),
                (
                    "partial_result",
                    "exit=0 (RESULT lacks achieved_rate, ok_rate, intended_latency_p99_ms, ok, rejected, ambiguous)",
                ),
                ("violations_exit_0", "exit=0 (violations=3)"),
            ):
                out = tmp_dir / mode
                rc, _out, err = _run_cli_isolated(
                    _PARITY_DIR / "sweep.py",
                    [
                        "--driver", str(fake_driver),
                        "--provider", "good=memory-shared",
                        "--provider", f"odd=memory-shared:--shared-fault={mode}",
                        "--scenarios", "D2",
                        "--repeats", "2",
                        "--duration", "0.1",
                        "--out", str(out),
                    ],
                )
                self.assertEqual(rc, 1, f"{mode}: stderr:\n{err}")
                records = _read_records(out)
                self.assertEqual({r["rung"] for r in records}, {1}, mode)
                self.assertEqual({r["problem"] for r in records if r["provider"] == "odd"}, {problem})
                self.assertEqual({r["problem"] for r in records if r["provider"] == "good"}, {None})
                table = (out / "table.md").read_text(encoding="utf-8")
                self.assertIn(f"| failed | {problem} |", table)
                self.assertIn("| 0/2 | first not sustained (failed repeats: 2 of 2) |", table)
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_table_is_rendered_from_the_two_recorded_files(self) -> None:
        tmp_dir = Path(tempfile.mkdtemp(prefix="rvp-sweep-render-"))
        try:
            fake_driver = _write_fake_driver(tmp_dir)
            out = tmp_dir / "out"
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--driver", str(fake_driver),
                    "--provider", "fast=rvisor:--urls=127.0.0.1:1:--timeout=3",
                    "--provider", "slow=modal:--shared-fault=drop_at_20",
                    "--scenarios", "D2,D3,Q2,Q5",
                    "--repeats", "2",
                    "--duration", "0.1",
                    "--max-rungs", "4",
                    "--out", str(out),
                ],
            )
            self.assertEqual(rc, 0, f"stderr:\n{err}")
            config = json.loads((out / "sweep.json").read_text(encoding="utf-8"))
            self.assertEqual(
                config["providers"],
                [
                    {"name": "fast", "adapter": "rvisor", "extra_args": ["--urls=127.0.0.1:1", "--timeout=3"]},
                    {"name": "slow", "adapter": "modal", "extra_args": ["--shared-fault=drop_at_20"]},
                ],
            )
            self.assertEqual(config["scenarios"], ["D2", "D3", "Q2", "Q5"])
            self.assertEqual(
                (config["repeats"], config["duration_s"], config["max_rungs"], config["keepup_threshold"]),
                (2, 0.1, 4, 0.95),
            )
            self.assertEqual((config["interrupted"], config["exit_status"], config["skipped"]), (False, 0, []))
            self.assertTrue(config["test_driver"])
            self.assertEqual(config["driver"], str(fake_driver.resolve()))
            self.assertTrue(config["started"] <= config["ended"])

            table_path = out / "table.md"
            first = table_path.read_bytes()
            text = first.decode("utf-8")
            self.assertIn("**Not a measurement:** the runs came from a substitute driver", text)
            self.assertIn("Chosen by the sweep, not by the scenario's author", text)
            for chosen in sweep.CHOSEN_BY_SWEEP:
                self.assertIn(f"- {chosen}\n", text)
            self.assertIn('- 5 steps/s per client as "light"', text)
            self.assertIn("- 95% of offered", text)
            self.assertIn("- Rate source: 5 steps/s per client, chosen by the sweep for the first rung", text)
            self.assertIn("## Not Reported", text)
            self.assertIn("- Q2: the backlog at the end of a step", text)
            self.assertIn("- Q5: the latency of the first read after the revision switch", text)
            self.assertIn("Sched p99, median of runs / interval ms", text)
            self.assertIn("median of runs' p50 / median of runs' p99 / max of runs' max", text)
            self.assertIn("| 1 | fast (explicit/claim_ack) |", text)
            self.assertIn("| 1 | fast (auto/one_call) |", text)
            self.assertIn("## Q5", text)

            table_path.write_text("stale\n", encoding="utf-8")
            rc2, _out2, err2 = _run_cli_isolated(_PARITY_DIR / "sweep.py", ["--render", str(out)])
            self.assertEqual(rc2, 0, f"stderr:\n{err2}")
            self.assertEqual(table_path.read_bytes(), first)

            # A sweep that never wrote its end record renders with a warning instead of looking finished.
            config.update(ended=None, interrupted=None, exit_status=None)
            (out / "sweep.json").write_text(json.dumps(config), encoding="utf-8")
            rc3, _out3, _err3 = _run_cli_isolated(_PARITY_DIR / "sweep.py", ["--render", str(out)])
            self.assertEqual(rc3, 0)
            self.assertIn("**Warning:** the sweep did not finish", table_path.read_text(encoding="utf-8"))

            rc4, _out4, err4 = _run_cli_isolated(_PARITY_DIR / "sweep.py", ["--render", str(tmp_dir / "absent")])
            self.assertEqual(rc4, 2, f"stderr:\n{err4}")
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_failing_run_kept_and_exit_1(self) -> None:
        out_root = Path(tempfile.mkdtemp(prefix="rvp-sweep-fail-"))
        sweep_out = out_root / "out"
        try:
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--provider", "good=memory-shared",
                    "--provider", f"bad=memory-shared:--shared-fault={FAULT_CLIENT_FATAL}",
                    "--scenarios", "D1",
                    "--repeats", "2",
                    "--duration", "0.4",
                    "--out", str(sweep_out),
                ],
            )
            self.assertEqual(rc, 1, f"expected exit 1, got {rc}; stderr:\n{err}")

            records = [
                json.loads(ln)
                for ln in (sweep_out / "runs.jsonl").read_text(encoding="utf-8").splitlines()
                if ln.strip()
            ]
            self.assertEqual(len(records), 4)
            good_recs = [r for r in records if r["provider"] == "good"]
            bad_recs = [r for r in records if r["provider"] == "bad"]
            self.assertEqual([r["exit_status"] for r in good_recs], [0, 0])
            self.assertEqual([r["exit_status"] for r in bad_recs], [3, 3])

            table_md = (sweep_out / "table.md").read_text(encoding="utf-8")
            self.assertIn("| 1 | good |", table_md)
            self.assertIn("2/2", table_md)
            self.assertIn("| 1 (rep 1, seed 1) | bad |", table_md)
            self.assertIn("| 1 (rep 2, seed 2) | bad |", table_md)
            self.assertIn("exit=3", table_md)
            self.assertIn("| failed | exit=3 |", table_md)
            self.assertIn("| 0/2 | not sustained (failed repeats: 2 of 2) |", table_md)
        finally:
            shutil.rmtree(out_root, ignore_errors=True)

    def test_injected_checker_violation_shown_in_table_and_exit_1(self) -> None:
        out_root = Path(tempfile.mkdtemp(prefix="rvp-sweep-viol-"))
        sweep_out = out_root / "out"
        try:
            rc, _out, err = _run_cli_isolated(
                _PARITY_DIR / "sweep.py",
                [
                    "--provider", "clean=memory-shared",
                    "--provider", f"lossy=memory-shared:--shared-fault={FAULT_DROP_ACKED_QUEUE_ITEM}",
                    "--scenarios", "Q1",
                    "--repeats", "2",
                    "--duration", "0.6",
                    "--out", str(sweep_out),
                ],
            )
            self.assertEqual(rc, 1, f"expected exit 1, got {rc}; stderr:\n{err}")

            records = [
                json.loads(ln)
                for ln in (sweep_out / "runs.jsonl").read_text(encoding="utf-8").splitlines()
                if ln.strip()
            ]
            self.assertEqual(len(records), 4)
            lossy_recs = [r for r in records if r["provider"] == "lossy"]
            self.assertEqual(len(lossy_recs), 2)
            self.assertTrue(all(r["exit_status"] == 1 for r in lossy_recs))
            self.assertTrue(all(int(r["violations"]) > 0 for r in lossy_recs))

            table_md = (sweep_out / "table.md").read_text(encoding="utf-8")
            self.assertIn("violations=0 (consistency=linearizable, durability=memory", table_md)
            self.assertIn("exit=1 (violations=", table_md)
            self.assertIn("(not averaged)", table_md)
            for rec in lossy_recs:
                self.assertIn(
                    f"violations={rec['violations']} (consistency=linearizable, durability=memory",
                    table_md,
                )
        finally:
            shutil.rmtree(out_root, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
