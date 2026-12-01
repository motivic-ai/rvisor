#!/usr/bin/env python3
"""Summarise, from a coordinator log on stdin, how long jobs waited for a slot, by class."""

import math
import re
import statistics
import sys


def summarise(lines):
    first = {}
    for line in lines:
        # A supervisor may put a timestamp in front of the line.
        found = re.search(r"(?:^|\s)Job (\d+): (merge queue|ordinary) job waited (\d+) s for a slot$", line.strip())
        if found:  # a job whose runner failed is offered again; its first slot is the wait
            first.setdefault(found[1], (found[2], int(found[3])))
    rows = []
    for kind in ("merge queue", "ordinary"):
        waits = sorted(wait for k, wait in first.values() if k == kind)
        if waits:
            p90 = waits[math.ceil(len(waits) * 0.9) - 1]
            rows.append(f"{kind}: {len(waits)} jobs, median {statistics.median(waits):.0f} s, p90 {p90} s, max {waits[-1]} s")
    return rows


if __name__ == "__main__":
    print("\n".join(summarise(sys.stdin)) or "no job has been given a slot in this log")
