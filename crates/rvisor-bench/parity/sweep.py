"""Paired parity sweep runner for comparable data-primitive workloads.

Runs `driver.py` as a child process once per `(scenario, rung, repeat, provider)`
without importing any provider adapter code, alternates provider order across
repeats, climbs offered-load ladders until either provider fails to keep up,
and writes `sweep.json`, `runs.jsonl` and `table.md`. `table.md` is always rendered
from the other two files, so `--render DIR` rewrites it without running anything.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import platform
import re
import signal
import statistics
import subprocess
import sys
import time
from typing import Any, Mapping, Sequence

EXIT_CLEAN = 0
EXIT_FAILED = 1
EXIT_BAD_ARGS = 2

RATE_KEEPUP_THRESHOLD = 0.95
DEFAULT_REPEATS = 3
DEFAULT_DURATION_S = 8.0
DEFAULT_MAX_RUNGS = 8
LIGHT_RATE = 5.0
D3_RATE_WITHOUT_D2 = 10.0

# Issue #1874 leaves these open. Every table prints them, so no reader takes them for the
# scenario author's.
CHOSEN_BY_SWEEP: tuple[str, ...] = (
    f'{LIGHT_RATE:g} steps/s per client as "light" (D1, Q1, Q5) and as the first rung of every ladder',
    f"{RATE_KEEPUP_THRESHOLD:.0%} of offered as the lowest rate of ok steps that counts as keeping up",
    f"{DEFAULT_MAX_RUNGS} rungs as the default cap of a ladder (`--max-rungs`)",
    f"{DEFAULT_DURATION_S:g} s of offered work per run as the default (`--duration`)",
    f"{D3_RATE_WITHOUT_D2:g} steps/s per client for D3 when D2 is not in the sweep",
    "the median over a rung's repeats as the figure the stop rule reads",
)

_PARITY_DIR = Path(__file__).resolve().parent
_DEFAULT_DRIVER = _PARITY_DIR / "driver.py"

_VALID_ADAPTERS: frozenset[str] = frozenset({"memory-shared", "modal", "rvisor"})
_PROVIDER_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
_RESERVED_DRIVER_FLAGS: frozenset[str] = frozenset(
    {
        "--adapter",
        "--workload",
        "--clients",
        "--rate",
        "--duration",
        "--seed",
        "--out",
        "--payload-bytes",
        "--hot-keys",
        "--queue-ack",
        "--cleanup-namespace",
        "--_worker-config",
        "--namespace",
        "--drain-timeout",
        "--kill-client",
        "--kill-after",
        "--workloads-dir",
    }
)

# Queue removal modes supported by each driver adapter. Adapters with only one
# mode run once per queue repeat without passing --queue-ack to driver.py.
ADAPTER_QUEUE_MODES: dict[str, tuple[str, ...]] = {
    "rvisor": ("explicit", "auto"),
    "modal": ("auto",),
    "memory-shared": ("auto",),
}

QUEUE_MODE_LABELS: dict[str, str] = {
    "explicit": "claim_ack",
    "auto": "one_call",
}

_INT_RESULT_KEYS: frozenset[str] = frozenset(
    {"clients", "ok", "rejected", "ambiguous", "violations", "hot_keys"}
)
_FLOAT_RESULT_KEYS: frozenset[str] = frozenset(
    {
        "duration_s",
        "intended_rate",
        "achieved_rate",
        "ok_rate",
        "lateness_p50_ms",
        "lateness_p99_ms",
        "lateness_max_ms",
        "intended_latency_p50_ms",
        "intended_latency_p99_ms",
        "intended_latency_max_ms",
    }
)
# A run without every one of these, as a finite number, is a failed run.
_REQUIRED_RESULT_KEYS: tuple[str, ...] = (
    "achieved_rate",
    "ok_rate",
    "intended_latency_p99_ms",
    "ok",
    "rejected",
    "ambiguous",
    "violations",
)

# Asked for by issue #1874 and absent from the table.
# Objects one driver run creates; every workload not listed creates one.
_OBJECTS_PER_RUN: dict[str, int] = {"queue_revisions": 2}

NOT_REPORTED: tuple[str, ...] = (
    "Q2: the backlog at the end of a step and the time to drain it (`driver.py` does not record them)",
    "Q5: the latency of the first read after the revision switch (`driver.py` does not record it)",
    "p99.9 per operation (`driver.py` records p50, p99 and max)",
)


@dataclass(frozen=True)
class ScenarioSpec:
    """Declarative definition of one parity scenario from issue #1874."""

    name: str
    workload: str
    description: str
    client_counts: tuple[int, ...]
    payload_bytes: tuple[int, ...]
    hot_keys: tuple[int | None, ...]
    queue_ack_modes: tuple[str, ...]
    ladder: bool
    start_rate: float
    rate_factor: float
    inherit_sustained_from: tuple[str, int] | None = None
    not_run_reason: str | None = None


# The data lead's scenario table from issue #1874. Where it leaves a figure open the number
# here is `LIGHT_RATE` or `D3_RATE_WITHOUT_D2`, both listed in `CHOSEN_BY_SWEEP`.
SCENARIOS: dict[str, ScenarioSpec] = {
    "D1": ScenarioSpec(
        name="D1",
        workload="dict_rw",
        description="Light-load Dict read/write latency at rest",
        client_counts=(4,),
        payload_bytes=(64,),
        hot_keys=(None,),
        queue_ack_modes=(),
        ladder=False,
        start_rate=LIGHT_RATE,
        rate_factor=1.0,
    ),
    "D2": ScenarioSpec(
        name="D2",
        workload="dict_rw",
        description="Dict read/write offered-load ladder (64 B)",
        client_counts=(4, 16, 64),
        payload_bytes=(64,),
        hot_keys=(None,),
        queue_ack_modes=(),
        ladder=True,
        start_rate=LIGHT_RATE,
        rate_factor=2.0,
    ),
    "D3": ScenarioSpec(
        name="D3",
        workload="dict_rw",
        description="Dict read/write larger payloads (4 KiB, 256 KiB) at sustained D2 16-client rate",
        client_counts=(16,),
        payload_bytes=(4096, 262144),
        hot_keys=(None,),
        queue_ack_modes=(),
        ladder=False,
        start_rate=D3_RATE_WITHOUT_D2,
        rate_factor=1.0,
        inherit_sustained_from=("D2", 16),
    ),
    "D4": ScenarioSpec(
        name="D4",
        workload="dict_hot",
        description="Contending hot-key Dict ladder (1 key and 8 keys)",
        client_counts=(16, 64),
        payload_bytes=(64,),
        hot_keys=(1, 8),
        queue_ack_modes=(),
        ladder=True,
        start_rate=LIGHT_RATE,
        rate_factor=2.0,
    ),
    "Q1": ScenarioSpec(
        name="Q1",
        workload="queue_mpmc",
        description="Light-load Queue MPMC (2 producers + 2 consumers)",
        client_counts=(4,),
        payload_bytes=(64,),
        hot_keys=(None,),
        queue_ack_modes=("explicit", "auto"),
        ladder=False,
        start_rate=LIGHT_RATE,
        rate_factor=1.0,
    ),
    "Q2": ScenarioSpec(
        name="Q2",
        workload="queue_mpmc",
        description="Queue MPMC offered-load ladder (4+4, 16+16, 64+64)",
        client_counts=(8, 32, 128),
        payload_bytes=(64,),
        hot_keys=(None,),
        queue_ack_modes=("explicit", "auto"),
        ladder=True,
        start_rate=LIGHT_RATE,
        rate_factor=2.0,
    ),
    "Q3": ScenarioSpec(
        name="Q3",
        workload="queue_mpmc",
        description="Batched Queue MPMC (put_many/get_many of 16, 16+16)",
        client_counts=(32,),
        payload_bytes=(64,),
        hot_keys=(None,),
        queue_ack_modes=("explicit", "auto"),
        ladder=True,
        start_rate=LIGHT_RATE,
        rate_factor=2.0,
        not_run_reason=(
            "driver.py does not yet expose configurable put_many/get_many batch size (16) "
            "for queue_mpmc"
        ),
    ),
    "Q4": ScenarioSpec(
        name="Q4",
        workload="queue_mpmc",
        description="Queue MPMC with one consumer SIGKILLed mid-run (4+4)",
        client_counts=(8,),
        payload_bytes=(64,),
        hot_keys=(None,),
        queue_ack_modes=("explicit", "auto"),
        ladder=False,
        start_rate=D3_RATE_WITHOUT_D2,
        rate_factor=1.0,
        inherit_sustained_from=("Q2", 8),
        not_run_reason=(
            "sweep does not yet schedule mid-run --kill-client consumer loss or report "
            "redelivery/drain-time metrics"
        ),
    ),
    "Q5": ScenarioSpec(
        name="Q5",
        workload="queue_revisions",
        description="Light-load Queue revision switch (4+4)",
        client_counts=(8,),
        payload_bytes=(64,),
        hot_keys=(None,),
        queue_ack_modes=("explicit", "auto"),
        ladder=False,
        start_rate=LIGHT_RATE,
        rate_factor=1.0,
    ),
}

RUNNABLE_SCENARIOS: tuple[str, ...] = tuple(
    name for name, spec in SCENARIOS.items() if spec.not_run_reason is None
)


@dataclass(frozen=True)
class ProviderSpec:
    """One provider side of a paired sweep."""

    name: str
    adapter: str
    extra_args: tuple[str, ...]
    explicit_name: bool = False


@dataclass(frozen=True)
class VariantSpec:
    """One executable `(provider, queue_ack)` row within a scenario."""

    provider: ProviderSpec
    queue_ack: str | None
    pass_queue_ack_flag: bool

    @property
    def key(self) -> tuple[str, str | None]:
        return (self.provider.name, self.queue_ack)

    @property
    def display_name(self) -> str:
        if self.queue_ack is None:
            return self.provider.name
        removal = QUEUE_MODE_LABELS.get(self.queue_ack, self.queue_ack)
        return f"{self.provider.name} ({self.queue_ack}/{removal})"


@dataclass(frozen=True)
class SeriesSpec:
    """One fixed `(clients, payload_bytes, hot_keys)` configuration inside a scenario."""

    scenario: ScenarioSpec
    clients: int
    payload_bytes: int
    hot_keys: int | None
    start_rate: float
    rate_source: str

    @property
    def series_id(self) -> str:
        parts = [f"c{self.clients}", f"b{self.payload_bytes}"]
        if self.hot_keys is not None:
            parts.append(f"hk{self.hot_keys}")
        return "_".join(parts)

    @property
    def label(self) -> str:
        parts = [f"clients={self.clients}", f"payload={_format_bytes(self.payload_bytes)}"]
        if self.hot_keys is not None:
            parts.append(f"hot_keys={self.hot_keys}")
        return ", ".join(parts)


@dataclass
class VariantRungOutcome:
    """Aggregated outcome for one provider variant on one rung."""

    variant: VariantSpec
    clean_runs: list[dict[str, Any]]
    failed_runs: list[dict[str, Any]]
    offered_steps_s: float
    rate_per_client: float
    arrival_interval_ms: float
    med_achieved: float | None
    min_achieved: float | None
    max_achieved: float | None
    med_ok: float | None
    min_ok: float | None
    max_ok: float | None
    med_p99_ms: float | None
    # False when the sweep stopped before every repeat of the rung had run: nothing is concluded.
    judged: bool
    kept_up: bool
    not_kept_up_reason: str | None


@dataclass
class RungOutcome:
    """All provider outcomes for a single rung."""

    rung: int
    rate_per_client: float
    offered_steps_s: float
    arrival_interval_ms: float
    variants: list[VariantRungOutcome]


@dataclass
class SeriesOutcome:
    """Completed results for one scenario series."""

    series: SeriesSpec
    variants: list[VariantSpec]
    rungs: list[RungOutcome]
    last_sustained: dict[tuple[str, str | None], RungOutcome | None]
    first_not_sustained: dict[tuple[str, str | None], tuple[RungOutcome, str] | None]
    stopped_by: list[str]
    hit_rung_cap: bool


def _format_bytes(num_bytes: int) -> str:
    if num_bytes >= 1024 and num_bytes % 1024 == 0:
        return f"{num_bytes // 1024} KiB"
    return f"{num_bytes} B"


def _format_rate(rate: float) -> str:
    if rate == int(rate):
        return str(int(rate))
    return f"{rate:.2f}".rstrip("0").rstrip(".")


def _utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


def parse_provider_spec(raw: str) -> ProviderSpec:
    """Parse `[NAME=]ADAPTER[:--FLAG[=VAL]...]` without splitting on host:port colons.

    Splitting only on `:` immediately followed by `--` preserves colons inside
    `host:port`, `rvdt://host:port`, and commas in `--urls=a:1,b:2`, while staying
    free of whitespace and shell metacharacters so specs survive sh/bash/zsh unquoted.
    """
    text = raw.strip()
    if not text:
        raise ValueError("empty --provider specification")
    parts = re.split(r":(?=--)", text)
    head = parts[0]
    extra_args = tuple(parts[1:])

    if ":" in head:
        raise ValueError(
            f"invalid --provider {raw!r}: driver flags after ':' must start with '--' "
            "(expected [NAME=]ADAPTER[:--FLAG[=VAL]...])"
        )

    explicit_name = False
    if "=" in head:
        name, adapter = head.split("=", 1)
        name = name.strip()
        adapter = adapter.strip()
        explicit_name = True
        if not name or _PROVIDER_NAME_RE.match(name) is None:
            raise ValueError(
                f"invalid provider name {name!r} in {raw!r}: use letters, digits, '.', '_', '-'"
            )
    else:
        adapter = head.strip()
        name = adapter

    if adapter not in _VALID_ADAPTERS:
        valid = ", ".join(sorted(_VALID_ADAPTERS))
        raise ValueError(f"unknown adapter {adapter!r} in --provider {raw!r} (valid: {valid})")

    for arg in extra_args:
        if not arg.startswith("--") or arg == "--":
            raise ValueError(f"invalid driver flag {arg!r} in --provider {raw!r}")
        flag_name = arg.split("=", 1)[0]
        if flag_name in _RESERVED_DRIVER_FLAGS:
            raise ValueError(
                f"provider flag {flag_name!r} in --provider {raw!r} is controlled by sweep.py"
            )

    return ProviderSpec(
        name=name,
        adapter=adapter,
        extra_args=extra_args,
        explicit_name=explicit_name,
    )


def resolve_providers(raw_specs: Sequence[str]) -> tuple[ProviderSpec, ProviderSpec]:
    if len(raw_specs) != 2:
        raise ValueError(f"exactly two --provider arguments are required, got {len(raw_specs)}")
    p0 = parse_provider_spec(raw_specs[0])
    p1 = parse_provider_spec(raw_specs[1])
    if p0.name == p1.name:
        if p0.explicit_name or p1.explicit_name:
            raise ValueError(
                f"duplicate provider name {p0.name!r}; use distinct NAME=ADAPTER labels"
            )
        p0 = ProviderSpec(
            name=f"{p0.adapter}-1",
            adapter=p0.adapter,
            extra_args=p0.extra_args,
            explicit_name=False,
        )
        p1 = ProviderSpec(
            name=f"{p1.adapter}-2",
            adapter=p1.adapter,
            extra_args=p1.extra_args,
            explicit_name=False,
        )
    return (p0, p1)


def parse_scenarios(raw_list: Sequence[str]) -> list[ScenarioSpec]:
    tokens: list[str] = []
    for item in raw_list:
        for tok in item.split(","):
            cleaned = tok.strip()
            if cleaned:
                tokens.append(cleaned)
    if not tokens:
        tokens = ["all"]

    seen: set[str] = set()
    for tok in tokens:
        if tok.lower() == "all":
            seen.update(RUNNABLE_SCENARIOS)
            continue
        key = tok.upper()
        if key not in SCENARIOS:
            known = ", ".join(SCENARIOS.keys())
            raise ValueError(f"unknown scenario {tok!r} (known: {known}, or 'all')")
        seen.add(key)
    # Table order, whatever order they were named in: D3 must follow the D2 it takes its rate from.
    return [spec for name, spec in SCENARIOS.items() if name in seen]


def variants_for_provider(spec: ScenarioSpec, provider: ProviderSpec) -> list[VariantSpec]:
    if not spec.queue_ack_modes:
        return [VariantSpec(provider=provider, queue_ack=None, pass_queue_ack_flag=False)]
    supported = ADAPTER_QUEUE_MODES[provider.adapter]
    if len(supported) == 1:
        return [VariantSpec(provider=provider, queue_ack=supported[0], pass_queue_ack_flag=False)]
    chosen = [mode for mode in spec.queue_ack_modes if mode in supported]
    if not chosen:
        chosen = [supported[0]]
    return [VariantSpec(provider=provider, queue_ack=mode, pass_queue_ack_flag=True) for mode in chosen]


def parse_result_line(stdout: str) -> tuple[dict[str, Any], str | None]:
    """Parse the one `RESULT k=v ...` line of a driver run.

    Returns the fields and, when the run cannot be scored from them, why.
    """
    lines = [ln.strip() for ln in stdout.splitlines() if ln.strip().startswith("RESULT ")]
    if not lines:
        return {}, "no RESULT line"
    if len(lines) > 1:
        return {}, f"{len(lines)} RESULT lines"
    out: dict[str, Any] = {}
    for tok in lines[0].split()[1:]:
        k, sep, raw_v = tok.partition("=")
        if not sep:
            continue
        try:
            if k in _INT_RESULT_KEYS:
                out[k] = int(raw_v)
            elif k in _FLOAT_RESULT_KEYS:
                out[k] = float(raw_v)
            else:
                out[k] = raw_v
        except ValueError:
            out[k] = raw_v
    missing = [
        k
        for k in _REQUIRED_RESULT_KEYS
        if not isinstance(out.get(k), (int, float)) or not math.isfinite(out[k])
    ]
    if missing:
        return out, f"RESULT lacks {', '.join(missing)}"
    return out, None


def run_problem(
    exit_status: int,
    timed_out: bool,
    result: Mapping[str, Any],
    result_problem: str | None,
    queue_ack: str | None = None,
) -> str | None:
    """Why a run is not clean, or None. The one rule for the table, the ladder and the exit status.

    `queue_ack` is the removal mode the row is labelled with; the driver reports the one it ran.
    """
    violations = result.get("violations")
    if timed_out:
        return "timed out"
    if exit_status != 0:
        if isinstance(violations, int) and violations:
            return f"exit={exit_status} (violations={violations})"
        return f"exit={exit_status}"
    if result_problem is not None:
        return f"exit=0 ({result_problem})"
    if violations != 0:
        return f"exit=0 (violations={violations})"
    if queue_ack is not None and result.get("queue_ack") != queue_ack:
        return f"exit=0 (ran queue_ack={result.get('queue_ack')}, the row is {queue_ack})"
    return None


def _extract_summary_details(
    run_out_dir: Path,
    workload: str,
) -> tuple[dict[str, dict[str, Any]], int | None, int | None]:
    """Read per-operation latency and queue budget metrics from `summary.json` if present."""
    summary_path = run_out_dir / "summary.json"
    if not summary_path.is_file():
        return {}, None, None
    try:
        data = json.loads(summary_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}, None, None

    op_latency: dict[str, dict[str, Any]] = {}
    driver_section = data.get("driver")
    if isinstance(driver_section, Mapping) and isinstance(driver_section.get("op_latency_ms"), Mapping):
        for op, stats in sorted(driver_section["op_latency_ms"].items()):
            if isinstance(stats, Mapping):
                op_latency[str(op)] = dict(stats)

    wl_section = data.get("workloads", {}).get(workload)
    if isinstance(wl_section, Mapping):
        if not op_latency and isinstance(wl_section.get("latency_ms"), Mapping):
            for op, stats in sorted(wl_section["latency_ms"].items()):
                if isinstance(stats, Mapping):
                    op_latency[str(op)] = dict(stats)
        metrics = wl_section.get("metrics")
        if isinstance(metrics, Mapping):
            excused_raw = metrics.get("excused_missing")
            budget_raw = metrics.get("ambig_get_unknown_budget")
            excused = int(excused_raw) if isinstance(excused_raw, (int, float)) else None
            budget = int(budget_raw) if isinstance(budget_raw, (int, float)) else None
            return op_latency, excused, budget
    return op_latency, None, None


def _reap_process_group(proc: subprocess.Popen[str]) -> None:
    """Terminate and reap a child process (and its session process group)."""
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except OSError:
            try:
                proc.terminate()
            except OSError:
                pass
        try:
            proc.wait(timeout=1.5)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                try:
                    proc.kill()
                except OSError:
                    pass
            try:
                proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                pass
    for stream in (proc.stdin, proc.stdout, proc.stderr):
        if stream is not None:
            try:
                stream.close()
            except OSError:
                pass


def _build_driver_command(
    driver_path: Path,
    variant: VariantSpec,
    series: SeriesSpec,
    *,
    rate_per_client: float,
    duration_s: float,
    seed: int,
    run_out_dir: Path,
    drain_timeout_s: float | None,
) -> list[str]:
    cmd = [
        sys.executable,
        "-B",
        str(driver_path),
        "--adapter",
        variant.provider.adapter,
        "--workload",
        series.scenario.workload,
        "--clients",
        str(series.clients),
        "--rate",
        f"{rate_per_client:.6g}",
        "--duration",
        f"{duration_s:.6g}",
        "--payload-bytes",
        str(series.payload_bytes),
        "--seed",
        str(seed),
        "--out",
        str(run_out_dir),
    ]
    if series.hot_keys is not None:
        cmd.extend(["--hot-keys", str(series.hot_keys)])
    if variant.pass_queue_ack_flag and variant.queue_ack is not None:
        cmd.extend(["--queue-ack", variant.queue_ack])
    if drain_timeout_s is not None:
        cmd.extend(["--drain-timeout", f"{drain_timeout_s:.6g}"])
    cmd.extend(variant.provider.extra_args)
    return cmd


def _evaluate_variant_rung(
    variant: VariantSpec,
    runs: Sequence[Mapping[str, Any]],
    *,
    rate_per_client: float,
    offered_steps_s: float,
    expected_repeats: int,
) -> VariantRungOutcome:
    """Judge one provider variant on one rung.

    A rung with a failed repeat is not sustained. One with fewer repeats than the sweep was
    asked for was cut short and is not judged; one with more is two sweeps' records in one file.
    """
    if len(runs) > expected_repeats:
        raise ValueError(
            f"{variant.display_name}: {len(runs)} records for one rung at {rate_per_client:g} "
            f"steps/s per client, and the sweep ran {expected_repeats} repeats"
        )
    arrival_interval_ms = 1000.0 / rate_per_client
    clean = [dict(r) for r in runs if r.get("problem") is None]
    failed = [dict(r) for r in runs if r.get("problem") is not None]
    judged = len(runs) == expected_repeats

    reasons: list[str] = []
    if not judged:
        reasons.append(f"stopped after {len(runs)} of {expected_repeats} repeats")
    if failed:
        reasons.append(f"failed repeats: {len(failed)} of {len(runs)}")

    med_achieved = min_achieved = max_achieved = med_ok = min_ok = max_ok = med_p99 = None
    if clean:
        achieved_vals = [float(r["achieved_rate"]) for r in clean]
        med_achieved = float(statistics.median(achieved_vals))
        min_achieved = min(achieved_vals)
        max_achieved = max(achieved_vals)
        # A step is achieved when it starts. What has to follow the offered rate is the steps
        # the provider did not refuse or leave unanswered.
        ok_vals = [float(r["ok_rate"]) for r in clean]
        med_ok = float(statistics.median(ok_vals))
        min_ok = min(ok_vals)
        max_ok = max(ok_vals)
        med_p99 = float(statistics.median(float(r["intended_latency_p99_ms"]) for r in clean))
        min_required = RATE_KEEPUP_THRESHOLD * offered_steps_s
        if med_ok < min_required:
            reasons.append(
                f"median ok {med_ok:.2f} < {min_required:.2f} "
                f"({RATE_KEEPUP_THRESHOLD:.0%} of {offered_steps_s:.2f})"
            )
        if med_p99 > arrival_interval_ms:
            reasons.append(f"median p99 {med_p99:.2f} ms > {arrival_interval_ms:.2f} ms interval")

    return VariantRungOutcome(
        variant=variant,
        clean_runs=clean,
        failed_runs=failed,
        offered_steps_s=offered_steps_s,
        rate_per_client=rate_per_client,
        arrival_interval_ms=arrival_interval_ms,
        med_achieved=med_achieved,
        min_achieved=min_achieved,
        max_achieved=max_achieved,
        med_ok=med_ok,
        min_ok=min_ok,
        max_ok=max_ok,
        med_p99_ms=med_p99,
        judged=judged,
        kept_up=not reasons,
        not_kept_up_reason="; ".join(reasons) if reasons else None,
    )


def _format_op_latency_cell(runs: Sequence[Mapping[str, Any]]) -> str:
    by_op: dict[str, list[Mapping[str, Any]]] = {}
    for r in runs:
        op_map = r.get("op_latency_ms")
        if not isinstance(op_map, Mapping):
            continue
        for op, stats in op_map.items():
            if isinstance(stats, Mapping):
                by_op.setdefault(str(op), []).append(stats)
    if not by_op:
        return "-"

    parts: list[str] = []
    for op in sorted(by_op):
        entries = by_op[op]
        p50s = [float(e["p50_ms"]) for e in entries if isinstance(e.get("p50_ms"), (int, float))]
        p99s = [float(e["p99_ms"]) for e in entries if isinstance(e.get("p99_ms"), (int, float))]
        maxs = [float(e["max_ms"]) for e in entries if isinstance(e.get("max_ms"), (int, float))]
        p50_str = f"{statistics.median(p50s):.2f}" if p50s else "-"
        p99_str = f"{statistics.median(p99s):.2f}" if p99s else "-"
        max_str = f"{max(maxs):.2f}" if maxs else "-"
        parts.append(f"{op}: {p50_str}/{p99_str}/{max_str}")
    return "; ".join(parts)


def _format_outcome_share(runs: Sequence[Mapping[str, Any]], outcome: str) -> str:
    """The count of one outcome over `runs`, and its share of the operations that ended."""
    count = sum(int(r[outcome]) for r in runs)
    ended = sum(int(r["ok"]) + int(r["rejected"]) + int(r["ambiguous"]) for r in runs)
    return f"{count} ({count / ended:.1%})" if ended else str(count)


def _format_checker_cell(runs: Sequence[Mapping[str, Any]]) -> str:
    with_result = [r for r in runs if isinstance(r.get("result"), Mapping) and r["result"]]
    if not with_result:
        return "n/a (no RESULT)"

    violations = sum(int(r.get("violations", 0)) for r in with_result)
    consistencies = sorted({str(r.get("consistency", "unknown")) for r in with_result})
    durabilities = sorted({str(r.get("durability", "unknown")) for r in with_result})
    cons_str = "/".join(consistencies)
    dur_str = "/".join(durabilities)

    extras = [f"consistency={cons_str}", f"durability={dur_str}"]
    excused_vals = [
        int(r["excused_missing"])
        for r in with_result
        if isinstance(r.get("excused_missing"), int)
    ]
    if excused_vals:
        extras.append(f"excused_missing={sum(excused_vals)}")
    return f"violations={violations} ({', '.join(extras)})"


def providers_from_config(config: Mapping[str, Any]) -> tuple[ProviderSpec, ProviderSpec]:
    p0, p1 = (
        ProviderSpec(name=str(p["name"]), adapter=str(p["adapter"]), extra_args=tuple(p["extra_args"]))
        for p in config["providers"]
    )
    return (p0, p1)


def build_series_outcomes(
    config: Mapping[str, Any],
    records: Sequence[Mapping[str, Any]],
) -> list[SeriesOutcome]:
    """Everything the table says about the runs, from `sweep.json` and `runs.jsonl` alone."""
    providers = providers_from_config(config)
    repeats = int(config["repeats"])
    max_rungs = int(config["max_rungs"])

    grouped: dict[tuple[Any, ...], list[Mapping[str, Any]]] = {}
    for r in records:
        key = (r["scenario"], r["clients"], r["payload_bytes"], r["hot_keys"])
        grouped.setdefault(key, []).append(r)

    outcomes: list[SeriesOutcome] = []
    for (name, clients, payload_bytes, hot_keys), recs in grouped.items():
        spec = SCENARIOS[str(name)]
        variants = [v for p in providers for v in variants_for_provider(spec, p)]
        series = SeriesSpec(
            scenario=spec,
            clients=int(clients),
            payload_bytes=int(payload_bytes),
            hot_keys=hot_keys,
            start_rate=float(recs[0]["rate_per_client"]),
            rate_source=str(recs[0].get("rate_source", "")),
        )
        rungs: list[RungOutcome] = []
        last_sustained: dict[tuple[str, str | None], RungOutcome | None] = {v.key: None for v in variants}
        first_not_sustained: dict[tuple[str, str | None], tuple[RungOutcome, str] | None] = {
            v.key: None for v in variants
        }
        for rung_num in sorted({int(r["rung"]) for r in recs}):
            rung_recs = [r for r in recs if int(r["rung"]) == rung_num]
            rate = float(rung_recs[0]["rate_per_client"])
            offered = float(series.clients) * rate
            variant_outcomes = [
                _evaluate_variant_rung(
                    v,
                    [r for r in rung_recs if (r["provider"], r["queue_ack"]) == v.key],
                    rate_per_client=rate,
                    offered_steps_s=offered,
                    expected_repeats=repeats,
                )
                for v in variants
            ]
            ro = RungOutcome(
                rung=rung_num,
                rate_per_client=rate,
                offered_steps_s=offered,
                arrival_interval_ms=1000.0 / rate,
                variants=variant_outcomes,
            )
            rungs.append(ro)
            for vo in variant_outcomes:
                if not vo.judged:
                    continue
                if vo.kept_up:
                    last_sustained[vo.variant.key] = ro
                elif first_not_sustained[vo.variant.key] is None:
                    first_not_sustained[vo.variant.key] = (ro, vo.not_kept_up_reason or "did not keep up")

        stopped_by = (
            [vo.variant.display_name for vo in rungs[-1].variants if vo.judged and not vo.kept_up]
            if spec.ladder
            else []
        )
        outcomes.append(
            SeriesOutcome(
                series=series,
                variants=variants,
                rungs=rungs,
                last_sustained=last_sustained,
                first_not_sustained=first_not_sustained,
                stopped_by=stopped_by,
                hit_rung_cap=spec.ladder and not stopped_by and len(rungs) >= max_rungs,
            )
        )
    return outcomes


def render_table_markdown(config: Mapping[str, Any], records: Sequence[Mapping[str, Any]]) -> str:
    providers = providers_from_config(config)
    repeats = int(config["repeats"])
    max_rungs = int(config["max_rungs"])
    series_outcomes = build_series_outcomes(config, records)

    lines: list[str] = []
    lines.append("# Parity Sweep Results")
    lines.append("")
    p_desc = ", ".join(
        f"`{p.name}` (adapter=`{p.adapter}`"
        + (f", args=`{' '.join(p.extra_args)}`" if p.extra_args else "")
        + ")"
        for p in providers
    )
    lines.append(f"- Providers: {p_desc}")
    lines.append(
        f"- Repeats: {repeats} (seeds `1..{repeats}`, alternating provider order per repeat)"
    )
    lines.append(
        f"- Duration per run: {_format_rate(float(config['duration_s']))} s; ladder rung cap: {max_rungs}"
    )
    lines.append(
        f"- Ladder stop rule: stop after the first rung where, for either provider, any repeat failed, "
        f"the median over repeats of ok steps/s is below {RATE_KEEPUP_THRESHOLD:.0%} of offered, "
        f"or the median over repeats of each run's scheduled-step p99 exceeds `1000 / rate_per_client` ms "
        f"(one client's arrival interval)."
    )
    lines.append(
        "- A step is *achieved* when it starts on schedule, whatever became of it, and *ok* when the "
        "provider answered it with success. A provider that refuses load keeps its achieved rate and "
        "loses its ok rate; the p99 is over ok steps only. Rejected and ambiguous are counts of "
        "operations over the clean repeats, with their share of all operations that ended."
    )
    lines.append(
        "- Latencies are per run: the driver gives each run's percentiles, not its samples, so a cell is "
        "the median over repeats of the runs' p50 or p99, and the largest of the runs' max."
    )
    left = [r for r in records if r.get("adapter") == "rvisor"]
    if left:
        objects = sum(_OBJECTS_PER_RUN.get(str(r["workload"]), 1) for r in left)
        lines.append(
            f"- Left behind: the driver deletes the hosted side's objects after each run and deletes "
            f"nothing on `rvisor`. The {len(left)} `rvisor` runs here left {objects} dicts and queues, "
            "and whatever backlog a failed queue run had, in the data service, so each `rvisor` run "
            "after the first ran on a service still holding the earlier ones' objects."
        )
    lines.append(f"- Started {config['started']}; ended {config.get('ended') or 'not recorded'}.")
    if config.get("test_driver"):
        lines.append(
            "- **Not a measurement:** the runs came from a substitute driver (`--driver`, which exists for "
            f"the sweep's tests): `{config['driver']}`."
        )
    if config.get("ended") is None:
        lines.append("- **Warning:** the sweep did not finish; this table covers the runs recorded so far.")
    elif config.get("interrupted"):
        lines.append("- **Warning:** sweep interrupted before completing all scenarios.")
    lines.append("")
    lines.append("Chosen by the sweep, not by the scenario's author (issue #1874 leaves them open):")
    lines.append("")
    lines.extend(f"- {item}" for item in CHOSEN_BY_SWEEP)
    lines.append("")

    for so in series_outcomes:
        spec = so.series.scenario
        kind_tag = "ladder" if spec.ladder else "fixed"
        lines.append(f"## {spec.name} — `{spec.workload}` ({so.series.label}; {kind_tag})")
        lines.append("")
        if so.series.rate_source:
            lines.append(f"- Rate source: {so.series.rate_source}")
        if spec.queue_ack_modes:
            mode_notes: list[str] = []
            for p in providers:
                p_modes = [v.queue_ack for v in so.variants if v.provider.name == p.name and v.queue_ack]
                mode_labels = ", ".join(
                    f"`{m}` (`{QUEUE_MODE_LABELS.get(m, m)}`)" for m in p_modes
                )
                mode_notes.append(f"`{p.name}`: {mode_labels}")
            lines.append(f"- Queue removal modes: {'; '.join(mode_notes)}")
        lines.append("")
        lines.append(
            "| Rung | Provider | Offered steps/s | Achieved steps/s (median of runs, min–max) | "
            "Ok steps/s (median of runs, min–max) | "
            "Sched p99, median of runs / interval ms | "
            "Op latency ms (median of runs' p50 / median of runs' p99 / max of runs' max) | "
            "Rejected (sum, share) | Ambiguous (sum, share) | Checker (labels) | Clean repeats | Status |"
        )
        lines.append(
            "|---|---|---:|---:|---:|---:|---|---:|---:|---|---:|---|"
        )

        for ro in so.rungs:
            offered_cell = f"{ro.offered_steps_s:.2f} ({so.series.clients}×{_format_rate(ro.rate_per_client)})"
            for vo in ro.variants:
                total_reps = len(vo.clean_runs) + len(vo.failed_runs)
                if vo.kept_up:
                    status_cell = "sustained"
                elif not vo.judged:
                    status_cell = f"not judged ({vo.not_kept_up_reason})"
                else:
                    tag = "first not sustained" if spec.ladder else "not sustained"
                    status_cell = f"{tag} ({vo.not_kept_up_reason})"
                if vo.clean_runs:
                    ach_cell = f"{vo.med_achieved:.2f} ({vo.min_achieved:.2f}–{vo.max_achieved:.2f})"
                    ok_cell = f"{vo.med_ok:.2f} ({vo.min_ok:.2f}–{vo.max_ok:.2f})"
                    p99_cell = f"{vo.med_p99_ms:.2f} / {ro.arrival_interval_ms:.2f}"
                    op_cell = _format_op_latency_cell(vo.clean_runs)
                    rej_cell = _format_outcome_share(vo.clean_runs, "rejected")
                    amb_cell = _format_outcome_share(vo.clean_runs, "ambiguous")
                    chk_cell = _format_checker_cell(vo.clean_runs)
                else:
                    ach_cell = ok_cell = p99_cell = op_cell = rej_cell = amb_cell = chk_cell = "-"
                lines.append(
                    f"| {ro.rung} | {vo.variant.display_name} | {offered_cell} | {ach_cell} | {ok_cell} | "
                    f"{p99_cell} | {op_cell} | {rej_cell} | {amb_cell} | "
                    f"{chk_cell} | {len(vo.clean_runs)}/{total_reps} | {status_cell} |"
                )

                for fr in vo.failed_runs:
                    ach_val = fr.get("achieved_rate")
                    ach_str = (
                        f"{float(ach_val):.2f} (not averaged)"
                        if isinstance(ach_val, (int, float))
                        else "-"
                    )
                    ok_val = fr.get("ok_rate")
                    ok_str = f"{float(ok_val):.2f}" if isinstance(ok_val, (int, float)) else "-"
                    p99_val = fr.get("intended_latency_p99_ms")
                    p99_str = (
                        f"{float(p99_val):.2f} / {ro.arrival_interval_ms:.2f}"
                        if isinstance(p99_val, (int, float))
                        else "-"
                    )
                    rej_str = str(fr["rejected"]) if isinstance(fr.get("rejected"), int) else "-"
                    amb_str = str(fr["ambiguous"]) if isinstance(fr.get("ambiguous"), int) else "-"
                    lines.append(
                        f"| {ro.rung} (rep {fr['repeat']}, seed {fr['seed']}) | "
                        f"{vo.variant.display_name} | {offered_cell} | {ach_str} | {ok_str} | "
                        f"{p99_str} | {_format_op_latency_cell([fr])} | {rej_str} | {amb_str} | "
                        f"{_format_checker_cell([fr])} | failed | {fr['problem']} |"
                    )

        lines.append("")
        lines.append("**Sustained summary:**")
        lines.append("")
        for v in so.variants:
            ls = so.last_sustained.get(v.key)
            fns = so.first_not_sustained.get(v.key)
            if ls is not None:
                ls_str = (
                    f"rung {ls.rung} ({so.series.clients}×{_format_rate(ls.rate_per_client)} "
                    f"= {ls.offered_steps_s:.2f} steps/s)"
                )
            else:
                ls_str = "none"

            if fns is not None:
                f_rung, f_reason = fns
                fns_str = (
                    f"rung {f_rung.rung} ({so.series.clients}×{_format_rate(f_rung.rate_per_client)} "
                    f"= {f_rung.offered_steps_s:.2f} steps/s; {f_reason})"
                )
            elif not spec.ladder:
                fns_str = "n/a (fixed load)"
            elif any(not vo.judged for vo in so.rungs[-1].variants if vo.variant.key == v.key):
                fns_str = f"not reached (rung {so.rungs[-1].rung} was cut short and is not judged)"
            elif so.hit_rung_cap:
                fns_str = f"not reached (cap {max_rungs} rungs)"
            elif so.stopped_by:
                fns_str = f"not reached (stopped by {', '.join(so.stopped_by)})"
            else:
                fns_str = "not reached"

            lines.append(
                f"- `{v.display_name}` — last sustained: {ls_str}; first not sustained: {fns_str}"
            )
        lines.append("")

    lines.append("## Not Run")
    lines.append("")
    lines.append("| Scenario | Workload | Status |")
    lines.append("|---|---|---|")
    for spec in SCENARIOS.values():
        if spec.not_run_reason is not None:
            lines.append(f"| {spec.name} | `{spec.workload}` | not run: {spec.not_run_reason} |")
    for skipped in config.get("skipped") or []:
        spec = SCENARIOS[str(skipped["scenario"])]
        lines.append(
            f"| {spec.name} ({skipped['series']}) | `{spec.workload}` | not run: {skipped['reason']} |"
        )
    lines.append("")
    lines.append("## Not Reported")
    lines.append("")
    lines.extend(f"- {item}" for item in NOT_REPORTED)
    lines.append("")

    return "\n".join(lines)


def read_records(jsonl_path: Path) -> list[dict[str, Any]]:
    with jsonl_path.open("r", encoding="utf-8") as fh:
        return [json.loads(line) for line in fh if line.strip()]


def render_dir(out_dir: Path) -> None:
    """Rewrite `table.md` from `sweep.json` and `runs.jsonl`."""
    config = json.loads((out_dir / "sweep.json").read_text(encoding="utf-8"))
    table_md = render_table_markdown(config, read_records(out_dir / "runs.jsonl"))
    (out_dir / "table.md").write_text(table_md, encoding="utf-8")


def _write_config(out_dir: Path, config: Mapping[str, Any]) -> None:
    (out_dir / "sweep.json").write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")


def _validate_out_dir(out_arg: str | None) -> Path:
    if not out_arg:
        raise ValueError("--out is required")
    out_dir = Path(out_arg)
    if out_dir.exists():
        if not out_dir.is_dir():
            raise ValueError(f"--out exists and is not a directory: {out_dir}")
        if any(out_dir.iterdir()):
            raise ValueError(f"--out directory must be empty: {out_dir}")
    return out_dir


def _run_driver(
    cmd: Sequence[str],
    *,
    env: Mapping[str, str],
    timeout_s: float,
    active_proc: list[subprocess.Popen[str] | None],
) -> tuple[int, bool, str, str]:
    """Run one driver in its own session; returns exit status, timed out, stdout, stderr."""
    timed_out = False
    stdout_text = stderr_text = ""
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=dict(env),
        start_new_session=True,
    )
    active_proc[0] = proc
    try:
        stdout_text, stderr_text = proc.communicate(timeout=timeout_s)
    except subprocess.TimeoutExpired:
        timed_out = True
    finally:
        _reap_process_group(proc)
        active_proc[0] = None
    exit_status = int(proc.returncode) if proc.returncode is not None else -signal.SIGKILL
    return exit_status, timed_out, stdout_text, stderr_text


def run_sweep(args: argparse.Namespace) -> int:
    try:
        providers = resolve_providers(args.provider or [])
        selected_scenarios = parse_scenarios(args.scenarios or ["all"])
        out_dir = _validate_out_dir(args.out)
        if args.repeats < 1:
            raise ValueError("--repeats must be >= 1")
        if not math.isfinite(args.duration) or args.duration <= 0.0:
            raise ValueError("--duration must be finite and > 0")
        if args.max_rungs < 1:
            raise ValueError("--max-rungs must be >= 1")
        if args.drain_timeout is not None and (
            not math.isfinite(args.drain_timeout) or args.drain_timeout <= 0.0
        ):
            raise ValueError("--drain-timeout must be finite and > 0")
        if args.run_timeout is not None and (
            not math.isfinite(args.run_timeout) or args.run_timeout <= 0.0
        ):
            raise ValueError("--run-timeout must be finite and > 0")
        driver_path = Path(args.driver).resolve()
        if not driver_path.is_file():
            raise ValueError(f"--driver does not exist: {driver_path}")
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return EXIT_BAD_ARGS

    out_dir.mkdir(parents=True, exist_ok=True)
    runs_root = out_dir / "runs"
    runs_root.mkdir(parents=True, exist_ok=True)
    jsonl_path = out_dir / "runs.jsonl"

    runnable_selected = [s for s in selected_scenarios if s.not_run_reason is None]
    selected_names = {s.name for s in runnable_selected}

    drain_budget = float(args.drain_timeout) if args.drain_timeout is not None else 20.0
    per_run_timeout_s = (
        float(args.run_timeout)
        if args.run_timeout is not None
        else max(60.0, float(args.duration) + drain_budget * 2.0 + 120.0)
    )

    test_driver = driver_path != _DEFAULT_DRIVER.resolve()
    config: dict[str, Any] = {
        "format": 1,
        "providers": [
            {"name": p.name, "adapter": p.adapter, "extra_args": list(p.extra_args)} for p in providers
        ],
        "scenarios": [s.name for s in runnable_selected],
        "repeats": args.repeats,
        "duration_s": float(args.duration),
        "max_rungs": args.max_rungs,
        "keepup_threshold": RATE_KEEPUP_THRESHOLD,
        "drain_timeout_s": args.drain_timeout,
        "run_timeout_s": per_run_timeout_s,
        "driver": str(driver_path) if test_driver else "driver.py",
        "test_driver": test_driver,
        "python": platform.python_version(),
        "started": _utc_now_iso(),
        "ended": None,
        "interrupted": None,
        "exit_status": None,
        "skipped": [],
    }
    _write_config(out_dir, config)

    active_proc: list[subprocess.Popen[str] | None] = [None]
    interrupted: list[int] = []

    prev_sigint = signal.getsignal(signal.SIGINT)
    prev_sigterm = signal.getsignal(signal.SIGTERM)

    def _on_signal(signum: int, _frame: Any) -> None:
        if not interrupted:
            interrupted.append(signum)
        proc = active_proc[0]
        if proc is not None and proc.poll() is None:
            try:
                os.killpg(proc.pid, signum)
            except OSError:
                try:
                    proc.send_signal(signum)
                except OSError:
                    pass

    all_clean = True
    # (scenario, clients) -> highest per-client rate every variant sustained; absent if none.
    both_sustained_rate: dict[tuple[str, int], float] = {}

    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"

    def series_list(spec: ScenarioSpec) -> list[tuple[int, int, int | None]]:
        return [
            (clients, payload_bytes, hot_keys)
            for clients in spec.client_counts
            for payload_bytes in spec.payload_bytes
            for hot_keys in spec.hot_keys
        ]

    try:
        signal.signal(signal.SIGINT, _on_signal)
        signal.signal(signal.SIGTERM, _on_signal)

        with jsonl_path.open("w", encoding="utf-8") as jsonl_fh:
            run_counter = 0
            for spec in runnable_selected:
                p0_variants = variants_for_provider(spec, providers[0])
                p1_variants = variants_for_provider(spec, providers[1])
                all_variants = [*p0_variants, *p1_variants]

                for clients, payload_bytes, hot_keys in series_list(spec):
                    if interrupted:
                        break

                    start_rate = spec.start_rate
                    rate_source = f"{_format_rate(start_rate)} steps/s per client, chosen by the sweep"
                    if spec.ladder:
                        rate_source += " for the first rung; the rate doubles per rung"
                    if spec.inherit_sustained_from is not None:
                        ref_sc, ref_c = spec.inherit_sustained_from
                        inherited = both_sustained_rate.get((ref_sc, ref_c))
                        if inherited is not None:
                            start_rate = inherited
                            rate_source = (
                                f"inherited from {ref_sc} ({ref_c} clients) "
                                f"sustained rate ({_format_rate(start_rate)} steps/s per client)"
                            )
                        elif ref_sc in selected_names:
                            config["skipped"].append(
                                {
                                    "scenario": spec.name,
                                    "series": SeriesSpec(
                                        spec, clients, payload_bytes, hot_keys, start_rate, ""
                                    ).label,
                                    "reason": (
                                        f"{ref_sc} at {ref_c} clients had no rung that every provider "
                                        "sustained, so there is no rate to run it at"
                                    ),
                                }
                            )
                            continue
                        else:
                            rate_source = (
                                f"{_format_rate(start_rate)} steps/s per client, chosen by the sweep "
                                f"({ref_sc} is not in this sweep, so there is no sustained rate to inherit)"
                            )

                    series = SeriesSpec(
                        scenario=spec,
                        clients=clients,
                        payload_bytes=payload_bytes,
                        hot_keys=hot_keys,
                        start_rate=start_rate,
                        rate_source=rate_source,
                    )

                    rate = series.start_rate
                    for rung_num in range(1, (args.max_rungs if spec.ladder else 1) + 1):
                        offered_steps_s = float(series.clients) * rate
                        runs_by_variant: dict[tuple[str, str | None], list[dict[str, Any]]] = {
                            v.key: [] for v in all_variants
                        }

                        for repeat in range(1, args.repeats + 1):
                            seed = repeat
                            groups = [("first", p0_variants), ("second", p1_variants)]
                            if repeat % 2 == 0:
                                groups = [("first", p1_variants), ("second", p0_variants)]

                            order_in_repeat = 0
                            for provider_turn, variant in (
                                (turn, v) for turn, group in groups for v in group
                            ):
                                if interrupted:
                                    break
                                order_in_repeat += 1
                                run_counter += 1
                                mode_tag = f"_{variant.queue_ack}" if variant.queue_ack is not None else ""
                                run_out_dir = runs_root / (
                                    f"{run_counter:04d}_{spec.name}_{series.series_id}"
                                    f"_r{rung_num}_rep{repeat}_{variant.provider.name}{mode_tag}"
                                )
                                cmd = _build_driver_command(
                                    driver_path,
                                    variant,
                                    series,
                                    rate_per_client=rate,
                                    duration_s=args.duration,
                                    seed=seed,
                                    run_out_dir=run_out_dir,
                                    drain_timeout_s=args.drain_timeout,
                                )

                                wall_start = _utc_now_iso()
                                t_mono = time.monotonic()
                                exit_status, timed_out, stdout_text, stderr_text = _run_driver(
                                    cmd, env=env, timeout_s=per_run_timeout_s, active_proc=active_proc
                                )
                                wall_elapsed = round(time.monotonic() - t_mono, 4)
                                wall_end = _utc_now_iso()

                                result, result_problem = parse_result_line(stdout_text)
                                problem = run_problem(
                                    exit_status, timed_out, result, result_problem, variant.queue_ack
                                )
                                if problem is not None:
                                    all_clean = False
                                op_latency, excused_missing, ambig_budget = _extract_summary_details(
                                    run_out_dir, spec.workload
                                )

                                record: dict[str, Any] = {
                                    "scenario": spec.name,
                                    "series": series.label,
                                    "workload": spec.workload,
                                    "rung": rung_num,
                                    "repeat": repeat,
                                    "seed": seed,
                                    "provider": variant.provider.name,
                                    "adapter": variant.provider.adapter,
                                    "queue_ack": variant.queue_ack,
                                    "order": order_in_repeat,
                                    "provider_turn": provider_turn,
                                    "clients": series.clients,
                                    "payload_bytes": series.payload_bytes,
                                    "hot_keys": series.hot_keys,
                                    "rate_per_client": rate,
                                    "rate_source": series.rate_source,
                                    "offered_steps_s": round(offered_steps_s, 4),
                                    "configured_duration_s": float(args.duration),
                                    "exit_status": exit_status,
                                    "timed_out": timed_out,
                                    "problem": problem,
                                    "driver_out_dir": os.path.relpath(run_out_dir, out_dir),
                                    "wall_start": wall_start,
                                    "wall_end": wall_end,
                                    "wall_elapsed_s": wall_elapsed,
                                    "result": result,
                                    "op_latency_ms": op_latency,
                                }
                                if excused_missing is not None:
                                    record["excused_missing"] = excused_missing
                                if ambig_budget is not None:
                                    record["ambig_get_unknown_budget"] = ambig_budget
                                stderr_lines = [ln for ln in stderr_text.splitlines() if ln.strip()]
                                if stderr_lines and exit_status != 0:
                                    record["stderr_tail"] = "\n".join(stderr_lines[-5:])
                                for rk, rv in result.items():
                                    if record.get(rk) is None:
                                        record[rk] = rv

                                jsonl_fh.write(json.dumps(record, separators=(",", ":")) + "\n")
                                jsonl_fh.flush()
                                runs_by_variant[variant.key].append(record)

                            if interrupted:
                                break

                        if interrupted:
                            break

                        kept_up = [
                            _evaluate_variant_rung(
                                v,
                                runs_by_variant[v.key],
                                rate_per_client=rate,
                                offered_steps_s=offered_steps_s,
                                expected_repeats=args.repeats,
                            ).kept_up
                            for v in all_variants
                        ]
                        if not all(kept_up):
                            break
                        both_sustained_rate[(spec.name, series.clients)] = rate
                        rate *= spec.rate_factor
    finally:
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)
        proc = active_proc[0]
        if proc is not None:
            _reap_process_group(proc)
            active_proc[0] = None

    exit_status = EXIT_CLEAN if all_clean and not interrupted else EXIT_FAILED
    config.update(
        ended=_utc_now_iso(),
        interrupted=bool(interrupted),
        exit_status=exit_status,
    )
    _write_config(out_dir, config)
    render_dir(out_dir)
    return exit_status


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="sweep.py",
        description=(
            "Run paired parity scenarios against two providers in one measurement window "
            "and write sweep.json, runs.jsonl and table.md."
        ),
    )
    parser.add_argument(
        "--provider",
        action="append",
        metavar="[NAME=]ADAPTER[:--FLAG[=VAL]...]",
        help=(
            "Provider spec (pass twice). Example: "
            "--provider rvisor:--urls=127.0.0.1:4001,127.0.0.1:4002 "
            "--provider modal:--modal-environment=ENVIRONMENT"
        ),
    )
    parser.add_argument(
        "--scenarios",
        action="append",
        default=[],
        help=(
            "Comma-separated or repeated scenario names "
            f"({', '.join(SCENARIOS.keys())}, or 'all'; default: all runnable). "
            "They run in that order whatever order they are named in."
        ),
    )
    parser.add_argument(
        "--repeats",
        type=int,
        default=DEFAULT_REPEATS,
        help=f"Repeats per rung using seeds 1..N (default: {DEFAULT_REPEATS}).",
    )
    parser.add_argument(
        "--duration",
        type=float,
        default=DEFAULT_DURATION_S,
        help=f"Duration per driver run in seconds (default: {DEFAULT_DURATION_S}).",
    )
    parser.add_argument(
        "--max-rungs",
        type=int,
        default=DEFAULT_MAX_RUNGS,
        help=f"Maximum rungs per ladder scenario (default: {DEFAULT_MAX_RUNGS}).",
    )
    parser.add_argument(
        "--out",
        help="Output directory for sweep.json, runs.jsonl, table.md and per-run outputs (must not exist or be empty).",
    )
    parser.add_argument(
        "--render",
        metavar="DIR",
        help="Run nothing: rewrite DIR/table.md from DIR/sweep.json and DIR/runs.jsonl.",
    )
    parser.add_argument(
        "--drain-timeout",
        type=float,
        default=None,
        help="Optional --drain-timeout forwarded to driver.py.",
    )
    parser.add_argument(
        "--run-timeout",
        type=float,
        default=None,
        help="Optional hard wall-clock timeout in seconds per driver subprocess.",
    )
    # For the sweep's own tests, which substitute a synthetic driver. A table made with it says so.
    parser.add_argument(
        "--driver",
        default=str(_DEFAULT_DRIVER),
        help=argparse.SUPPRESS,
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    sys.dont_write_bytecode = True
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        return int(exc.code) if isinstance(exc.code, int) else EXIT_BAD_ARGS
    if args.render is not None:
        if args.provider or args.out:
            print("error: --render takes no --provider or --out", file=sys.stderr)
            return EXIT_BAD_ARGS
        try:
            render_dir(Path(args.render))
        except (OSError, ValueError, KeyError) as exc:
            print(f"error: cannot render {args.render}: {exc!r}", file=sys.stderr)
            return EXIT_BAD_ARGS
        return EXIT_CLEAN
    return run_sweep(args)


if __name__ == "__main__":
    raise SystemExit(main())
