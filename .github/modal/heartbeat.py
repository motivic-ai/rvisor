"""Bound repository-wide Modal routing to a recent successful global queue scan."""

import os
from pathlib import Path
import subprocess
import time


class CoordinatorHeartbeat:
    def __init__(self, repo):
        self.repo = repo
        self.next_attempt = 0.0

    def poll_succeeded(self, manifest: Path):
        tick = time.monotonic()
        if tick < self.next_attempt:
            return
        self.next_attempt = tick + 60
        now = int(time.time())
        try:
            # A locally generated warm manifest's filesystem snapshots expire at 30 days.
            # Leave an operator recovery window if the scheduled refresh stopped running.
            if not 0 <= now - int(manifest.stat().st_mtime) < 25 * 86400:
                print("CI heartbeat paused: refresh the runner snapshot manifest.", flush=True)
                return
            result = subprocess.run(
                [os.environ.get("RVISOR_GH", "gh"), "variable", "set", "RVISOR_CI_HEARTBEAT",
                 "--repo", self.repo, "--body", str(now)],
                timeout=15, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            if result.returncode == 0:
                return
        except (OSError, subprocess.TimeoutExpired):
            pass
        print("Could not publish the CI coordinator heartbeat.", flush=True)
