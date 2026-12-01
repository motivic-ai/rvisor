"""Phase-gated Linux cgroup v2 sampler. Protocol and measurements use stdout JSONL."""
import json
import os
from pathlib import Path
import select
import sys
import time

MIB = 1024 ** 2


def emit(record):
    print(json.dumps(record), flush=True)


def scopes(config):
    paths = {name: Path(path).resolve(strict=True) for name, path in config["scopes"].items()}
    if not paths or len(set(paths.values())) != len(paths):
        raise ValueError("supply distinct, nonempty cgroup scopes")
    for name, path in paths.items():
        if any(other in path.parents for other in paths.values()):
            raise ValueError(f"cgroup scopes overlap at {name}")
        for filename in ("cpu.stat", "memory.current"):
            if not (path / filename).is_file():
                raise ValueError(f"missing {path / filename}")
    if config.get("pss") is not None and config["pss"] not in paths:
        raise ValueError("pss must name a configured scope")
    return paths


def cpu_ms(path):
    for line in (path / "cpu.stat").read_text().splitlines():
        key, value = line.split()
        if key == "usage_usec":
            return int(value) / 1000
    raise ValueError(f"missing usage_usec in {path}/cpu.stat")


def memory_mib(paths):
    return {label: int((p / "memory.current").read_text()) / MIB for label, p in paths.items()}


def runtime_pss(root):
    processes = set()
    for file in root.rglob("cgroup.procs"):
        try:
            processes.update(file.read_text().split())
        except FileNotFoundError:
            continue
    totals = {}
    denied = 0
    for pid in processes:
        path = Path("/proc") / pid
        try:
            exe = os.path.basename(os.readlink(path / "exe"))
            for line in (path / "smaps_rollup").read_text().splitlines():
                if line.startswith("Pss:"):
                    totals[exe] = totals.get(exe, 0) + int(line.split()[1]) / 1024
                    break
        except (FileNotFoundError, ProcessLookupError):
            continue
        except PermissionError:
            denied += 1
    return totals, denied


def measure(paths, runtime):
    cpu_start = {k: cpu_ms(p) for k, p in paths.items()}
    baseline = memory_mib(paths)
    peaks = baseline.copy()
    total_peak = sum(peaks.values())
    exe_peaks = {}
    samples = denied = 0
    max_gap = 0
    last = start = time.monotonic()
    next_pss = start
    emit({"ready": True})
    while True:
        now = time.monotonic()
        max_gap = max(max_gap, now - last)
        last = now
        current = memory_mib(paths)
        total_peak = max(total_peak, sum(current.values()))
        for label, used in current.items():
            peaks[label] = max(peaks[label], used)
        if runtime and now >= next_pss:
            by_exe, missed = runtime_pss(paths[runtime])
            denied += missed
            for exe, used in by_exe.items():
                exe_peaks[exe] = max(exe_peaks.get(exe, 0), used)
            next_pss = time.monotonic() + .012
        samples += 1
        if select.select([sys.stdin], [], [], .008)[0]:
            end = sys.stdin.readline().strip()
            if end != "end":
                raise RuntimeError(f"expected end, got {end!r}")
            break
    cpu = {k: cpu_ms(p) - cpu_start[k] for k, p in paths.items()}
    final = memory_mib(paths)
    total_peak = max(total_peak, sum(final.values()))
    for label, used in final.items():
        peaks[label] = max(peaks[label], used)
    elapsed = time.monotonic()
    return {"server_cpu_core_ms": cpu, "start_mib": baseline, "end_mib": final,
            "sampled_peak_mib": peaks, "sampled_total_peak_mib": total_peak,
            "sampled_total_peak_above_start_mib": total_peak - sum(baseline.values()),
            "runtime_sampled_peak_pss_mib_by_executable": exe_peaks,
            "pss_permission_denials": denied, "memory_samples": samples,
            "max_sample_gap_ms": max(max_gap, elapsed - last) * 1000,
            "observer_window_ms": (elapsed - start) * 1000}


def main():
    config = json.loads(sys.argv[1])
    paths = scopes(config)
    emit({"ready": True})
    for line in sys.stdin:
        if line.strip() != "begin":
            raise ValueError("expected begin")
        emit(measure(paths, config.get("pss")))


if __name__ == "__main__":
    main()
