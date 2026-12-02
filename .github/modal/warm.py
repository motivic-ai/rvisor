#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["modal==1.7.0"]
# ///
"""Build and checkpoint clean runner VMs from the repository's public main branch."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import re
import subprocess

import modal

from runners import ARCHES, HERE, send, vm, write_manifest


def seed(app, repo, base, arch, image):
    # The restored entrypoint reads its script and one-use registration only after forking.
    boot = (HERE / "await-registration.sh").read_text()
    sandbox = vm(app, arch, modal.Image.from_id(image), "sh", "-c", boot, _experimental_enable_snapshot=True)
    try:
        setup = sandbox.exec("sudo", "-Hu", "runner", "env", "PATH=/home/runner/.cargo/bin:/usr/local/bin:/usr/bin:/bin",
                             "bash", "-s", "--", repo, base, timeout=1500, stderr=modal.stream_type.StreamType.STDOUT)
        send(setup.stdin, (HERE.parent / "scripts/ci-linker.sh").read_text() + (HERE / "warm.sh").read_text())
        for chunk in setup.stdout:
            print(chunk, end="", flush=True)
        if setup.wait():
            raise RuntimeError(f"could not prepare the {arch} build cache")
        get_base = sandbox.exec("cat", "/home/runner/rvisor-ci-base")
        checked_out = get_base.stdout.read().strip()
        if get_base.wait() or checked_out != base:
            raise RuntimeError("missing seed commit")
        disk = sandbox.snapshot_filesystem(timeout=300, ttl=30 * 86400)
        if sandbox.exec("touch", "/run/rvisor-ci-boot/armed").wait():
            raise RuntimeError("could not arm the registration timeout")
        ram = sandbox._experimental_snapshot()
        return dict(filesystem=disk.object_id, memory=ram.object_id, base=base)
    finally:
        sandbox.terminate()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--images", type=Path, required=True, help="plain toolchain snapshots from prepare")
    parser.add_argument("--out", type=Path, required=True, help="destination for the warm snapshot manifest")
    parser.add_argument("--repo", default="motivic-ai/rvisor")
    parser.add_argument("--app", default="rvisor-ci-runners")
    args = parser.parse_args()
    if not re.fullmatch(r"[\w.-]+/[\w.-]+", args.repo) or args.images.resolve() == args.out.resolve():
        parser.error("supply a GitHub owner/repo and separate input and output files")
    images = json.loads(args.images.read_text())
    app = modal.App.lookup(args.app)
    ref = subprocess.check_output(["git", "ls-remote", "--refs", "https://github.com/" + args.repo,
                                   "refs/heads/main"], text=True).split()
    if len(ref) != 2 or not re.fullmatch("[a-f0-9]{40}", ref[0]):
        raise ValueError("could not resolve the seed repository's main commit")
    with ThreadPoolExecutor(max_workers=len(ARCHES)) as pool:
        builds = {arch: pool.submit(seed, app, args.repo, ref[0], arch, images[arch]) for arch in ARCHES}
        manifest = {arch: build.result() for arch, build in builds.items()}
    write_manifest(args.out, manifest)
