"""Paired parity sweep runner for comparable data-primitive workloads.

Runs `driver.py` as a child process once per `(scenario, rung, repeat, provider)`
without importing any provider adapter code, alternates provider order across
repeats, climbs offered-load ladders until either provider fails to keep up,
and writes `runs.jsonl` and `table.md`.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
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
        "lateness_p50_ms",
        "lateness_p99_ms",
        "lateness_max_ms",
        "intended_latency_p50_ms",
        "intended_latency_p99_ms",
        "intended_latency_max_ms",
    }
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


# Single authoritative scenario table matching the data lead's table in issue #1874.
# Chosen numbers where the issue left a figure open ("light", starting ladder rate,
# standalone fallback rate for D3/Q4) are explicitly documented in README.md and reports.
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
        start_rate=5.0,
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
        start_rate=5.0,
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
        start_rate=10.0,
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
        start_rate=5.0,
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
        start_rate=5.0,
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
        start_rate=5.0,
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
        start_rate=5.0,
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
        start_rate=10.0,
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
        queue_ack_modes=("explicit",),
        ladder=False,
        start_rate=5.0,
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
    med_p99_ms: float | None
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
    stopped_ladder: bool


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

    selected: list[ScenarioSpec] = []
    seen: set[str] = set()
    for tok in tokens:
        if tok.lower() == "all":
            for name in RUNNABLE_SCENARIOS:
                if name not in seen:
                    seen.add(name)
                    selected.append(SCENARIOS[name])
            continue
        key = tok.upper()
        if key not in SCENARIOS:
            known = ", ".join(SCENARIOS.keys())
            raise ValueError(f"unknown scenario {tok!r} (known: {known}, or 'all')")
        if key not in seen:
            seen.add(key)
            selected.append(SCENARIOS[key])
    return selected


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


def parse_result_line(stdout: str) -> dict[str, Any] | None:
    """Parse the final `RESULT k=v ...` line emitted by `driver.py`."""
    lines = [ln.strip() for ln in stdout.splitlines() if ln.strip().startswith("RESULT ")]
    if not lines:
        return None
    out: dict[str, Any] = {}
    for tok in lines[-1].split()[1:]:
        if "=" not in tok:
            continue
        k, raw_v = tok.split("=", 1)
        if k in _INT_RESULT_KEYS:
            try:
                out[k] = int(raw_v)
                continue
            except ValueError:
                pass
        if k in _FLOAT_RESULT_KEYS:
            try:
                out[k] = float(raw_v)
                continue
            except ValueError:
                pass
        out[k] = raw_v
    return out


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
    runs: Sequence[dict[str, Any]],
    *,
    rate_per_client: float,
    offered_steps_s: float,
) -> VariantRungOutcome:
    arrival_interval_ms = 1000.0 / rate_per_client
    clean = [
        r
        for r in runs
        if r["exit_status"] == 0
        and isinstance(r.get("achieved_rate"), (int, float))
        and isinstance(r.get("intended_latency_p99_ms"), (int, float))
    ]
    failed = [r for r in runs if r not in clean]

    if not clean:
        statuses = sorted({int(r["exit_status"]) for r in failed})
        return VariantRungOutcome(
            variant=variant,
            clean_runs=[],
            failed_runs=failed,
            offered_steps_s=offered_steps_s,
            rate_per_client=rate_per_client,
            arrival_interval_ms=arrival_interval_ms,
            med_achieved=None,
            min_achieved=None,
            max_achieved=None,
            med_p99_ms=None,
            kept_up=False,
            not_kept_up_reason=f"no clean repeats (exit={','.join(str(s) for s in statuses)})",
        )

    achieved_vals = [float(r["achieved_rate"]) for r in clean]
    p99_vals = [float(r["intended_latency_p99_ms"]) for r in clean]
    med_achieved = float(statistics.median(achieved_vals))
    min_achieved = min(achieved_vals)
    max_achieved = max(achieved_vals)
    med_p99 = float(statistics.median(p99_vals))

    reasons: list[str] = []
    min_required = RATE_KEEPUP_THRESHOLD * offered_steps_s
    if med_achieved < min_required:
        reasons.append(f"achieved {med_achieved:.2f} < {min_required:.2f} (95% of {offered_steps_s:.2f})")
    if med_p99 > arrival_interval_ms:
        reasons.append(f"p99 {med_p99:.2f} ms > {arrival_interval_ms:.2f} ms interval")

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
        med_p99_ms=med_p99,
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


def _format_failed_status(run: Mapping[str, Any]) -> str:
    rc = int(run["exit_status"])
    if run.get("timed_out"):
        return f"exit={rc} (timeout)"
    res = run.get("result")
    if rc == 1 and isinstance(res, Mapping) and "violations" in res:
        return f"exit=1 (violations={res['violations']})"
    if rc == 0 and not res:
        return "exit=0 (missing RESULT)"
    return f"exit={rc}"


def render_table_markdown(
    *,
    providers: tuple[ProviderSpec, ProviderSpec],
    repeats: int,
    duration_s: float,
    max_rungs: int,
    series_outcomes: Sequence[SeriesOutcome],
    unimplemented_scenarios: Sequence[ScenarioSpec],
    interrupted: bool = False,
) -> str:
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
    lines.append(f"- Duration per run: {_format_rate(duration_s)} s; ladder rung cap: {max_rungs}")
    lines.append(
        f"- Ladder stop rule: stop after the first rung where either provider's median achieved "
        f"steps/s < {int(RATE_KEEPUP_THRESHOLD * 100)}% of offered or median scheduled-step p99 "
        f"> `1000 / rate_per_client` ms (one client's arrival interval)."
    )
    if interrupted:
        lines.append("- **Warning:** sweep interrupted before completing all scenarios.")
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
            "| Rung | Provider | Offered steps/s | Achieved steps/s (med, min–max) | "
            "Sched p99 / interval ms | Op latency ms (p50/p99/max) | Rejected | Ambiguous | "
            "Checker (labels) | Repeats | Status |"
        )
        lines.append(
            "|---|---|---:|---:|---:|---|---:|---:|---|---:|---|"
        )

        for ro in so.rungs:
            offered_cell = f"{ro.offered_steps_s:.2f} ({so.series.clients}×{_format_rate(ro.rate_per_client)})"
            for vo in ro.variants:
                total_reps = len(vo.clean_runs) + len(vo.failed_runs)
                if vo.clean_runs:
                    assert vo.med_achieved is not None
                    assert vo.min_achieved is not None
                    assert vo.max_achieved is not None
                    assert vo.med_p99_ms is not None
                    ach_cell = f"{vo.med_achieved:.2f} ({vo.min_achieved:.2f}–{vo.max_achieved:.2f})"
                    p99_cell = f"{vo.med_p99_ms:.2f} / {ro.arrival_interval_ms:.2f}"
                    op_cell = _format_op_latency_cell(vo.clean_runs)
                    rej_sum = sum(int(r.get("rejected", 0)) for r in vo.clean_runs)
                    amb_sum = sum(int(r.get("ambiguous", 0)) for r in vo.clean_runs)
                    chk_cell = _format_checker_cell(vo.clean_runs)
                    rep_cell = f"{len(vo.clean_runs)}/{total_reps}"
                    if vo.kept_up:
                        status_cell = "sustained"
                    else:
                        tag = "first not sustained" if spec.ladder else "not sustained"
                        status_cell = f"{tag} ({vo.not_kept_up_reason})"
                    lines.append(
                        f"| {ro.rung} | {vo.variant.display_name} | {offered_cell} | {ach_cell} | "
                        f"{p99_cell} | {op_cell} | {rej_sum} | {amb_sum} | "
                        f"{chk_cell} | {rep_cell} | {status_cell} |"
                    )

                for fr in vo.failed_runs:
                    ach_val = fr.get("achieved_rate")
                    ach_str = (
                        f"{float(ach_val):.2f} (not averaged)"
                        if isinstance(ach_val, (int, float))
                        else "-"
                    )
                    p99_val = fr.get("intended_latency_p99_ms")
                    p99_str = (
                        f"{float(p99_val):.2f} / {ro.arrival_interval_ms:.2f}"
                        if isinstance(p99_val, (int, float))
                        else "-"
                    )
                    op_str = _format_op_latency_cell([fr])
                    rej_str = (
                        str(int(fr["rejected"]))
                        if isinstance(fr.get("rejected"), (int, float))
                        else "-"
                    )
                    amb_str = (
                        str(int(fr["ambiguous"]))
                        if isinstance(fr.get("ambiguous"), (int, float))
                        else "-"
                    )
                    chk_str = _format_checker_cell([fr])
                    status_str = _format_failed_status(fr)
                    lines.append(
                        f"| {ro.rung} (rep {fr['repeat']}, seed {fr['seed']}) | "
                        f"{vo.variant.display_name} | {offered_cell} | {ach_str} | "
                        f"{p99_str} | {op_str} | {rej_str} | {amb_str} | "
                        f"{chk_str} | 0/1 (non-zero) | {status_str} |"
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

    if unimplemented_scenarios:
        lines.append("## Not Run")
        lines.append("")
        lines.append("| Scenario | Workload | Status |")
        lines.append("|---|---|---|")
        for spec in unimplemented_scenarios:
            lines.append(f"| {spec.name} | `{spec.workload}` | not run: {spec.not_run_reason} |")
        lines.append("")

    return "\n".join(lines)


def _validate_out_dir(out_arg: str) -> Path:
    out_dir = Path(out_arg)
    if out_dir.exists():
        if not out_dir.is_dir():
            raise ValueError(f"--out exists and is not a directory: {out_dir}")
        if any(out_dir.iterdir()):
            raise ValueError(f"--out directory must be empty: {out_dir}")
    return out_dir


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
    table_path = out_dir / "table.md"

    # Always list unimplemented issue #1874 scenarios (Q3, Q4) honestly in table.md.
    unimplemented = [s for s in SCENARIOS.values() if s.not_run_reason is not None]
    runnable_selected = [s for s in selected_scenarios if s.not_run_reason is None]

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
    series_outcomes: list[SeriesOutcome] = []
    # Map (scenario_name, clients) -> highest per-client rate sustained by ALL variants.
    both_sustained_rate: dict[tuple[str, int], float] = {}

    drain_budget = float(args.drain_timeout) if args.drain_timeout is not None else 20.0
    per_run_timeout_s = (
        float(args.run_timeout)
        if args.run_timeout is not None
        else max(60.0, float(args.duration) + drain_budget * 2.0 + 120.0)
    )

    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"

    try:
        signal.signal(signal.SIGINT, _on_signal)
        signal.signal(signal.SIGTERM, _on_signal)

        with jsonl_path.open("w", encoding="utf-8") as jsonl_fh:
            run_counter = 0
            for spec in runnable_selected:
                if interrupted:
                    break
                p0_variants = variants_for_provider(spec, providers[0])
                p1_variants = variants_for_provider(spec, providers[1])
                all_variants = [*p0_variants, *p1_variants]

                for clients in spec.client_counts:
                    for payload_bytes in spec.payload_bytes:
                        for hot_keys in spec.hot_keys:
                            if interrupted:
                                break

                            start_rate = spec.start_rate
                            rate_source = f"scenario table ({_format_rate(start_rate)} steps/s per client)"
                            if spec.inherit_sustained_from is not None:
                                ref_sc, ref_c = spec.inherit_sustained_from
                                inherited = both_sustained_rate.get((ref_sc, ref_c))
                                if inherited is not None:
                                    start_rate = inherited
                                    rate_source = (
                                        f"inherited from {ref_sc} ({ref_c} clients) "
                                        f"sustained rate ({_format_rate(start_rate)} steps/s per client)"
                                    )
                                else:
                                    rate_source = (
                                        f"scenario table fallback ({_format_rate(start_rate)} "
                                        f"steps/s per client; {ref_sc} {ref_c}-client sustained rate unavailable)"
                                    )

                            series = SeriesSpec(
                                scenario=spec,
                                clients=clients,
                                payload_bytes=payload_bytes,
                                hot_keys=hot_keys,
                                start_rate=start_rate,
                                rate_source=rate_source,
                            )

                            max_r = args.max_rungs if spec.ladder else 1
                            rungs_out: list[RungOutcome] = []
                            last_sustained: dict[tuple[str, str | None], RungOutcome | None] = {
                                v.key: None for v in all_variants
                            }
                            first_not_sustained: dict[
                                tuple[str, str | None], tuple[RungOutcome, str] | None
                            ] = {v.key: None for v in all_variants}
                            stopped_by: list[str] = []
                            hit_cap = False

                            rate = series.start_rate
                            for rung_num in range(1, max_r + 1):
                                if interrupted:
                                    break
                                offered_steps_s = float(series.clients) * rate
                                runs_by_variant: dict[tuple[str, str | None], list[dict[str, Any]]] = {
                                    v.key: [] for v in all_variants
                                }

                                for repeat in range(1, args.repeats + 1):
                                    if interrupted:
                                        break
                                    seed = repeat
                                    if repeat % 2 == 1:
                                        ordered_groups = [
                                            ("first", p0_variants),
                                            ("second", p1_variants),
                                        ]
                                    else:
                                        ordered_groups = [
                                            ("first", p1_variants),
                                            ("second", p0_variants),
                                        ]

                                    order_in_repeat = 0
                                    for provider_turn, group in ordered_groups:
                                        for variant in group:
                                            if interrupted:
                                                break
                                            order_in_repeat += 1
                                            run_counter += 1
                                            mode_tag = (
                                                f"_{variant.queue_ack}"
                                                if variant.queue_ack is not None
                                                else ""
                                            )
                                            run_dir_name = (
                                                f"{run_counter:04d}_{spec.name}_{series.series_id}"
                                                f"_r{rung_num}_rep{repeat}_{variant.provider.name}{mode_tag}"
                                            )
                                            run_out_dir = runs_root / run_dir_name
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
                                            timed_out = False
                                            stdout_text = ""
                                            stderr_text = ""
                                            exit_status = -1

                                            proc = subprocess.Popen(
                                                cmd,
                                                stdout=subprocess.PIPE,
                                                stderr=subprocess.PIPE,
                                                text=True,
                                                env=env,
                                                start_new_session=True,
                                            )
                                            active_proc[0] = proc
                                            try:
                                                stdout_text, stderr_text = proc.communicate(
                                                    timeout=per_run_timeout_s
                                                )
                                                exit_status = int(proc.returncode)
                                            except subprocess.TimeoutExpired:
                                                timed_out = True
                                                _reap_process_group(proc)
                                                exit_status = (
                                                    int(proc.returncode)
                                                    if proc.returncode is not None
                                                    else -signal.SIGKILL
                                                )
                                            finally:
                                                _reap_process_group(proc)
                                                active_proc[0] = None

                                            wall_elapsed = round(time.monotonic() - t_mono, 4)
                                            wall_end = _utc_now_iso()

                                            parsed_result = parse_result_line(stdout_text)
                                            op_latency, excused_missing, ambig_budget = (
                                                _extract_summary_details(
                                                    run_out_dir, spec.workload
                                                )
                                            )

                                            if (
                                                exit_status != 0
                                                or parsed_result is None
                                                or int(parsed_result.get("violations", 0)) != 0
                                                or timed_out
                                            ):
                                                all_clean = False

                                            stderr_lines = [
                                                ln for ln in stderr_text.splitlines() if ln.strip()
                                            ]
                                            stderr_tail = (
                                                "\n".join(stderr_lines[-5:]) if stderr_lines else ""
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
                                                "offered_steps_s": round(offered_steps_s, 4),
                                                "configured_duration_s": float(args.duration),
                                                "exit_status": exit_status,
                                                "timed_out": timed_out,
                                                "driver_out_dir": os.path.relpath(
                                                    run_out_dir, out_dir
                                                ),
                                                "wall_start": wall_start,
                                                "wall_end": wall_end,
                                                "wall_elapsed_s": wall_elapsed,
                                                "result": parsed_result or {},
                                                "op_latency_ms": op_latency,
                                            }
                                            if excused_missing is not None:
                                                record["excused_missing"] = excused_missing
                                            if ambig_budget is not None:
                                                record["ambig_get_unknown_budget"] = ambig_budget
                                            if stderr_tail and exit_status != 0:
                                                record["stderr_tail"] = stderr_tail

                                            if parsed_result is not None:
                                                for rk, rv in parsed_result.items():
                                                    if rk not in record or record[rk] is None:
                                                        record[rk] = rv

                                            jsonl_fh.write(
                                                json.dumps(record, separators=(",", ":")) + "\n"
                                            )
                                            jsonl_fh.flush()
                                            runs_by_variant[variant.key].append(record)

                                if interrupted:
                                    break

                                variant_outcomes = [
                                    _evaluate_variant_rung(
                                        v,
                                        runs_by_variant[v.key],
                                        rate_per_client=rate,
                                        offered_steps_s=offered_steps_s,
                                    )
                                    for v in all_variants
                                ]
                                any_failed_keepup = any(not vo.kept_up for vo in variant_outcomes)
                                ro = RungOutcome(
                                    rung=rung_num,
                                    rate_per_client=rate,
                                    offered_steps_s=offered_steps_s,
                                    arrival_interval_ms=1000.0 / rate,
                                    variants=variant_outcomes,
                                    stopped_ladder=spec.ladder and any_failed_keepup,
                                )
                                rungs_out.append(ro)

                                for vo in variant_outcomes:
                                    if vo.kept_up:
                                        last_sustained[vo.variant.key] = ro
                                    elif first_not_sustained[vo.variant.key] is None:
                                        first_not_sustained[vo.variant.key] = (
                                            ro,
                                            vo.not_kept_up_reason or "did not keep up",
                                        )

                                if not any_failed_keepup:
                                    both_sustained_rate[(spec.name, series.clients)] = rate

                                if spec.ladder and any_failed_keepup:
                                    stopped_by = [
                                        vo.variant.display_name
                                        for vo in variant_outcomes
                                        if not vo.kept_up
                                    ]
                                    break

                                if spec.ladder and rung_num == max_r:
                                    hit_cap = True
                                    break

                                rate *= spec.rate_factor

                            series_outcomes.append(
                                SeriesOutcome(
                                    series=series,
                                    variants=all_variants,
                                    rungs=rungs_out,
                                    last_sustained=last_sustained,
                                    first_not_sustained=first_not_sustained,
                                    stopped_by=stopped_by,
                                    hit_rung_cap=hit_cap,
                                )
                            )
    finally:
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)
        proc = active_proc[0]
        if proc is not None:
            _reap_process_group(proc)
            active_proc[0] = None

    table_md = render_table_markdown(
        providers=providers,
        repeats=args.repeats,
        duration_s=args.duration,
        max_rungs=args.max_rungs,
        series_outcomes=series_outcomes,
        unimplemented_scenarios=unimplemented,
        interrupted=bool(interrupted),
    )
    table_path.write_text(table_md, encoding="utf-8")

    if interrupted:
        return EXIT_FAILED
    return EXIT_CLEAN if all_clean else EXIT_FAILED


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="sweep.py",
        description=(
            "Run paired parity scenarios against two providers in one measurement window "
            "and write runs.jsonl + table.md."
        ),
    )
    parser.add_argument(
        "--provider",
        action="append",
        required=True,
        metavar="[NAME=]ADAPTER[:--FLAG[=VAL]...]",
        help=(
            "Provider spec (pass twice). Example: "
            "--provider rvisor:--urls=127.0.0.1:4001,127.0.0.1:4002 "
            "--provider modal:--modal-environment=main"
        ),
    )
    parser.add_argument(
        "--scenarios",
        action="append",
        default=[],
        help=(
            "Comma-separated or repeated scenario names "
            f"({', '.join(SCENARIOS.keys())}, or 'all'; default: all runnable)."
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
        required=True,
        help="Output directory for runs.jsonl, table.md, and per-run outputs (must not exist or be empty).",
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
    return run_sweep(args)


if __name__ == "__main__":
    raise SystemExit(main())
