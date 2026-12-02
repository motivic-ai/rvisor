"""Sample a Linux cgroup v2 parent and proportional memory of descendant processes."""

import json
import os
import sys
import time
from collections import defaultdict
from pathlib import Path

root = Path(sys.argv[1])


def snap():
    stat = {
        k: int(v) / 2**20
        for k, v in (l.split() for l in (root / "memory.stat").read_text().splitlines())
        if k in ("anon", "file", "kernel", "shmem", "slab", "pagetables")
    }
    stat["current"] = int((root / "memory.current").read_text()) / 2**20
    pids = set()
    for procs in root.rglob("cgroup.procs"):
        try:
            pids.update(procs.read_text().split())
        except FileNotFoundError:
            pass
    pss = defaultdict(float)
    counts = defaultdict(int)
    for pid in pids:
        try:
            path = Path("/proc") / pid
            exe = os.path.basename(os.readlink(path / "exe"))
            for line in (path / "smaps_rollup").read_text().splitlines():
                if line.startswith("Pss:"):
                    pss[exe] += int(line.split()[1]) / 1024
                    counts[exe] += 1
                    break
        except (FileNotFoundError, ProcessLookupError):
            pass
    return {"mib": stat, "pss_mib": dict(pss), "processes": dict(counts)}


rows = []
for i in range(3):
    if i:
        time.sleep(0.1)
    rows.append(snap())
print(json.dumps({"samples": rows}))
