"""Summarize serial create calls, guest proofs and retained idle memory by client."""

import argparse
import json
from collections import defaultdict
from pathlib import Path
from statistics import linear_regression, median


def summaries(paths):
    grouped = defaultdict(list)
    for path in paths:
        rows = [json.loads(l) for l in path.read_text().splitlines()]
        if (
            not rows
            or rows[0].get("kind") != "metadata"
            or rows[-1].get("kind") != "complete"
        ):
            raise ValueError(f"incomplete capture: {path}")
        m = rows[0]
        chunks = [r for r in rows if r["kind"] == "chunk"]
        n = sum(r["count"] for r in chunks)
        if (
            n != m["sizes"][-1]
            or n != rows[-1]["count"]
            or not all(r["count"] == r["proof_count"] for r in chunks)
        ):
            raise ValueError(f"incomplete guest proofs: {path}")
        cleanup = next(r for r in rows if r["kind"] == "cleanup")
        if cleanup["errors"] or cleanup["created"] != n:
            raise ValueError(f"incomplete cleanup: {path}")
        x = {
            "n": n,
            "ops_per_sec": 1000 * n / sum(r["loop_ms"] for r in chunks),
            "create_ms": median(v for r in chunks for v in r["create_ms"]),
            "proof_ms": median(v for r in chunks for v in r["proof_ms"]),
        }
        if m.get("probe_last_first"):
            (batch,) = chunks
            durations = batch["create_ms"]
            quarter = len(durations) // 4
            x["burst"] = {
                "returns_ms": batch["loop_ms"],
                "last_created_verified_ms": batch["last_created_verified_ms"],
                "all_verified_ms": batch["all_verified_ms"],
                "tail_ms": batch["last_created_verified_ms"] - batch["loop_ms"],
            }
            if quarter:
                x["burst"]["first_quarter_ops_s"] = (
                    1000 * quarter / sum(durations[:quarter])
                )
                x["burst"]["last_quarter_ops_s"] = (
                    1000 * quarter / sum(durations[-quarter:])
                )
        stages = [r for r in rows if r["kind"] == "memory"]
        if stages:
            occupied = [r for r in stages if r["phase"] != "after"]
            sizes = [r["n"] for r in occupied]
            if sizes != [0, *m["sizes"]]:
                raise ValueError(f"missing idle observations: {path}")

            def metric(stage, key):
                return median(
                    sum(p["pss_mib"].values()) if key == "pss" else p["mib"][key]
                    for p in stage["samples"]
                )

            metrics = {}
            for key in ("current", "anon", "file", "kernel", "pss"):
                levels = [metric(s, key) for s in occupied]
                metrics[key] = {
                    "baseline_mib": levels[0],
                    "levels_mib": levels,
                    "slope_mib": linear_regression(sizes, levels).slope,
                    "end_delta_mib": levels[-1] - levels[0],
                    "after_minus_before_mib": metric(stages[-1], key) - levels[0],
                }
            x["retention"] = metrics
        grouped[
            (
                m["client"],
                m["loop"],
                m["platform"],
                tuple(m["sizes"]),
                m["cpu"],
                m["memory_mib"],
                m.get("probe_last_first", False),
                m.get("image"),
            )
        ].append(x)
    return grouped


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", type=Path, nargs="+")
    args = parser.parse_args()
    print(
        "client  loop        endpoint        runs  ops/s p50 [min..max]  create p50 ms  proof p50 ms  cgroup slope MiB/job  PSS slope MiB/job"
    )
    grouped = summaries(args.files)
    for key, records in sorted(grouped.items()):
        client, loop, platform, *_ = key
        rate = [r["ops_per_sec"] for r in records]
        cg = [
            r["retention"]["current"]["slope_mib"] for r in records if "retention" in r
        ]
        pss = [r["retention"]["pss"]["slope_mib"] for r in records if "retention" in r]
        print(
            f"{client:7} {loop:11} {platform:14} {len(records):3d}  {median(rate):6.2f} [{min(rate):.2f}..{max(rate):.2f}]  "
            f"{median(r['create_ms'] for r in records):12.2f}  {median(r['proof_ms'] for r in records):12.2f}  "
            + (f"{median(cg):19.2f}  {median(pss):17.2f}" if cg else "")
        )
    for key, records in sorted(grouped.items()):
        if "burst" not in records[0]:
            continue
        client, _, platform, sizes, *_ = key
        print(
            f"{client} {platform} uninterrupted serial creates, N={sizes[0]}, median [min..max]"
        )
        for metric in records[0]["burst"]:
            values = [r["burst"][metric] for r in records]
            print(
                f"  {metric}: {median(values):.2f} [{min(values):.2f}..{max(values):.2f}]"
            )


if __name__ == "__main__":
    main()
