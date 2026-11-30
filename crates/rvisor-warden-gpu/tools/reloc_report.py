#!/usr/bin/env python3
"""Load-time relocations a binary pays for the gpu crates.

Builds `rvisor-warden` in release mode in each checkout given (default: this one) with a
linker map, then prints its section sizes, its `R_*_RELATIVE` relocations (which `ld.so`
applies at every exec, writing the pages they land in) and which crates and input sections
own them. Linux, `readelf` and an lld- or GNU-ld-style map; see `ABI_BENCHMARKS.md`.

  python3 crates/rvisor-warden-gpu/tools/reloc_report.py [--bin rvisor-warden] [<checkout>...]
"""

from __future__ import annotations

import argparse
import bisect
import collections
import json
import os
import re
import subprocess
from pathlib import Path

WANT = ("rvisor_warden_gpu", "rvisor_warden_gpuio")
SECTIONS = (".text", ".rodata", ".data.rel.ro", ".rela.dyn", ".got")
MAP_LINE = re.compile(r"^\s*([0-9a-f]+)\s+[0-9a-f]+\s+([0-9a-f]+)\s+\d+\s+(\S.*)$")
RLIB = re.compile(r"lib([A-Za-z0-9_]+)-[0-9a-f]+\.rlib\(")
OBJ = re.compile(r"/([A-Za-z0-9_]+)\.[A-Za-z0-9_]+\.[0-9a-f]+-cgu")


def build(checkout: Path, package: str, binary: str) -> tuple[Path, Path]:
    # A target directory shared by two checkouts can hand one of them the other's rlibs.
    env = {k: v for k, v in os.environ.items() if k != "CARGO_TARGET_DIR"}
    meta = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=checkout, env=env, check=True, capture_output=True, text=True,
    )
    target = Path(json.loads(meta.stdout)["target_directory"])
    mapfile = target / "release" / f"{binary}.map"
    done = subprocess.run(
        ["cargo", "rustc", "--release", "-q", "-p", package, "--bin", binary, "--",
         "-C", f"link-arg=-Wl,-Map={mapfile}"],
        cwd=checkout, env=env, capture_output=True, text=True,
    )
    if done.returncode != 0:
        raise SystemExit(f"cargo rustc failed in {checkout}:\n{done.stderr}")
    return target / "release" / binary, mapfile


def input_sections(mapfile: Path) -> list[tuple[int, int, str, str]]:
    out = []
    for line in mapfile.open():
        m = MAP_LINE.match(line)
        if not m or ":(" not in m.group(3):
            continue
        name = m.group(3).strip()
        crate = RLIB.search(name) or OBJ.search(name)
        size = int(m.group(2), 16)
        if size:
            out.append((int(m.group(1), 16), size, crate.group(1) if crate else name.split(":(")[0],
                        name[name.rindex(":(") + 2 : -1]))
    return sorted(out)


def report(binary: Path, mapfile: Path) -> None:
    sections = {}
    for line in subprocess.run(["readelf", "-SW", binary], check=True, capture_output=True,
                               text=True).stdout.splitlines():
        f = re.sub(r"^\s*\[\s*\d+\]", "", line).split()
        if len(f) > 5 and f[0] in SECTIONS:
            sections[f[0]] = int(f[4], 16)
    relocs = [int(f[0], 16) for f in (
        line.split() for line in subprocess.run(["readelf", "-rW", binary], check=True,
                                                capture_output=True, text=True).stdout.splitlines())
        if len(f) > 2 and f[2].endswith("_RELATIVE")]

    secs = input_sections(mapfile)
    starts = [s[0] for s in secs]
    by_crate: dict[str, list[int]] = collections.defaultdict(list)
    by_sec: collections.Counter = collections.Counter()
    for r in relocs:
        i = bisect.bisect_right(starts, r) - 1
        sec = secs[i] if i >= 0 and r < secs[i][0] + secs[i][1] else None
        crate = sec[2] if sec else "?"
        by_crate[crate].append(r)
        if sec and crate in WANT:
            by_sec[sec] += 1
    rel_ro: collections.Counter = collections.Counter()
    for _, size, crate, name in secs:
        if crate in WANT and name.startswith(".data.rel.ro"):
            rel_ro[crate] += size

    print(f"== {binary.name} ({binary.stat().st_size} bytes)")
    print("sections: " + ", ".join(f"{k}={v}" for k, v in sections.items()))
    print(f"R_*_RELATIVE: {len(relocs)}, distinct 4 KiB pages written: {len({r >> 12 for r in relocs})}")
    for crate in WANT:
        rs = by_crate.get(crate, [])
        print(f"{crate}: relocations={len(rs)}, pages={len({r >> 12 for r in rs})}, "
              f".data.rel.ro bytes={rel_ro[crate]}")
    print("largest relocated input sections of those crates (relocations, bytes, crate, section):")
    for (_, size, crate, name), n in by_sec.most_common(12):
        print(f"  {n:5} {size:7} {crate} {name}")


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--package", default="rvisor-warden")
    p.add_argument("--bin", default="rvisor-warden")
    p.add_argument("checkouts", nargs="*", type=Path, default=[Path(__file__).resolve().parents[3]])
    args = p.parse_args()
    for checkout in args.checkouts:
        print("# checkout at " + subprocess.run(
            ["git", "log", "-1", "--format=%h %s"], cwd=checkout, capture_output=True, text=True
        ).stdout.strip())
        report(*build(checkout, args.package, args.bin))


if __name__ == "__main__":
    main()
