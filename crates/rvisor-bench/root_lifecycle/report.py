"""Print one table from the JSONL the root-disk lifecycle workload wrote."""

from __future__ import annotations

import json
import statistics
import sys


def summarize(rows: list[dict]) -> str:
    env = next(r for r in rows if r["kind"] == "env")
    repeats = sorted({r["repeat"] for r in rows if "repeat" in r})
    complete = [r for r in rows if r["kind"] == "complete"]
    lines = [
        f"corpus {env['corpus']} ({env['manifest']['regular_files']} files, {env['manifest']['total_file_bytes']} bytes), "
        f"runtime {env['runtime']}, layout {env['layout']}",
        f"repeats: {len(complete)} complete of {env['repeats']} asked, {sum(1 for r in complete if r['ok'])} with every check passing",
        "",
        f"{'phase':<34} {'n':>2} {'median ms':>11} {'min':>10} {'max':>10}",
    ]
    phases: dict[str, list[float]] = {}
    for r in rows:
        if r["kind"] == "phase":
            phases.setdefault(r["phase"] + (f" ({r['who']})" if r.get("who") else ""), []).append(r["wall_ms"])
    for name, values in phases.items():
        lines.append(f"{name:<34} {len(values):>2} {statistics.median(values):>11.1f} {min(values):>10.1f} {max(values):>10.1f}")
    lines += ["", f"{'check':<44} {'passed':>8}"]
    checks: dict[str, list[bool]] = {}
    for r in rows:
        if r["kind"] == "check":
            checks.setdefault(r["check"] + (f" ({r['who']})" if r.get("who") else ""), []).append(r["ok"])
    for name, values in checks.items():
        lines.append(f"{name:<44} {sum(values):>4} of {len(values)}")
    for r in rows:
        if r.get("ok") is False and r["kind"] in ("check", "error", "cleanup"):
            detail = r.get("first") or r.get("answer") or r.get("error") or r.get("errors")
            lines.append(f"  FAILED repeat {r['repeat']} {r.get('check', r['kind'])} {r.get('who', '')}: {str(detail)[:400]}")
    unavailable = {r["what"]: r["reason"] for r in rows if r["kind"] == "unavailable"}
    lines += [""] + [f"unavailable: {what}: {why}" for what, why in unavailable.items()]
    writable = next((r for r in rows if r.get("check") == "root_is_writable"), None)
    if writable:
        lines += ["", f"root mount ({writable['who']}, repeat {writable['repeat']}): {writable['root_mount']}"]
    if not repeats:
        lines.append("no repeat ran")
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    with open(sys.argv[1], encoding="utf-8") as fh:
        sys.stdout.write(summarize([json.loads(line) for line in fh if line.strip()]))
