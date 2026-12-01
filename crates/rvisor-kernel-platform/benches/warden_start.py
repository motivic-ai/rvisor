"""Compare two release wardens running the same static BusyBox true applet on Linux."""
import argparse
import json
import subprocess
import time
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("baseline", "candidate", "busybox"):
        parser.add_argument("--" + name, type=lambda p: Path(p).resolve(strict=True), required=True)
    parser.add_argument("--pairs", type=int, default=41)
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error("--pairs must be positive")
    binaries = [("baseline", args.baseline), ("candidate", args.candidate)]
    for pair in range(args.pairs + 1):
        for variant, binary in (reversed(binaries) if pair % 2 else binaries):
            started = time.perf_counter_ns()
            subprocess.run([binary, "--platform=systrap", "--run", args.busybox, "--", "true"],
                           stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, check=True, timeout=15)
            elapsed_ms = (time.perf_counter_ns() - started) / 1e6
            if pair:
                print(json.dumps({"pair": pair, "warden": variant, "wall_ms": elapsed_ms}), flush=True)


if __name__ == "__main__":
    main()
