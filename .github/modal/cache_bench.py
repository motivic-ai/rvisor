#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["modal==1.7.0"]
# ///
"""Compare fresh runners with compiled main artifacts restored from disk or VM memory."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import re
import time

import modal

from runners import ARCHES, HERE, vm

PROJECT = "/home/runner/actions/_work/rvisor/rvisor"
REPO = "https://github.com/motivic-ai/rvisor.git"
GUEST = r"""
import json, os, pathlib, subprocess, sys, tempfile, time

repo, revision, project, linker, checks = sys.argv[1:]
path = pathlib.Path(project)
path.mkdir(parents=True, exist_ok=True)
os.chdir(path)
def run(*cmd, env=None):
    subprocess.run(cmd, check=True, env=env, stdout=subprocess.DEVNULL)
def checkout(sha):
    run("git", "fetch", "-q", "--depth=1", "origin", sha)
    run("git", "checkout", "-q", "--detach", "FETCH_HEAD")

t = time.monotonic()
if not (path / ".git").exists():
    run("git", "init", "-q")
    run("git", "remote", "add", "origin", repo)
checkout(revision)
assert subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip() == revision
with tempfile.NamedTemporaryFile() as settings:
    subprocess.run(["bash", "-ec", linker + "\nconfigure_ci_linker"], check=True,
                   stdout=subprocess.DEVNULL, env={**os.environ, "GITHUB_ENV": settings.name})
    for line in settings.read().decode().splitlines():
        name, value = line.split("=", 1)
        os.environ[name] = value
checked_out = time.monotonic()
check_env = dict(os.environ)
if checks == "separate":
    check_env["CARGO_TARGET_DIR"] = str(pathlib.Path.home() / "rvisor-ci-checks")
run("cargo", "xtask", "check", env=check_env)
checked = time.monotonic()
run("cargo", "nextest", "run", "--workspace", "--no-run")
built = time.monotonic()
print(json.dumps(dict(checkout_s=checked_out-t, check_s=checked-checked_out, compile_tests_s=built-checked)))
"""


def build(sandbox, revision, checks):
    proc = sandbox.exec("sudo", "-Hu", "runner", "env",
                        "PATH=/home/runner/.cargo/bin:/usr/local/bin:/usr/bin:/bin",
                        "CARGO_TARGET_DIR=" + PROJECT + "/target", "CARGO_BUILD_JOBS=8",
                        "CARGO_INCREMENTAL=0", "CARGO_PROFILE_DEV_DEBUG=0", "CARGO_PROFILE_TEST_DEBUG=0",
                        "python3", "-c", GUEST, REPO, revision, PROJECT, (HERE.parent / "scripts/ci-linker.sh").read_text(), checks, timeout=1200)
    stdout = proc.stdout.read()
    if proc.wait():
        raise RuntimeError(proc.stderr.read()[-2500:])
    return json.loads(stdout)


def experiment(args, app, arch, image):
    def create(image, memory=False):
        return vm(app, arch, image, "sleep", "infinity", _experimental_enable_snapshot=memory)

    def row(**data):
        print(json.dumps(dict(arch=arch, checks=args.checks, **data)), flush=True)

    seed = create(image, memory=True)
    try:
        row(mode="seed", **build(seed, args.base, args.checks))
        start = time.monotonic()
        disk = seed.snapshot_filesystem(timeout=300, ttl=86400)
        row(mode="save-filesystem", seconds=time.monotonic()-start)
        start = time.monotonic()
        memory = seed._experimental_snapshot()
        row(mode="save-memory", seconds=time.monotonic()-start)
    finally:
        seed.terminate()

    modes = ["toolchain", "build-filesystem", "build-memory"]
    for iteration in range(args.repeats):
        for mode in modes[iteration % 3:] + modes[:iteration % 3]:
            start = time.monotonic()
            if mode == "build-memory":
                sandbox = modal.Sandbox._experimental_from_snapshot(memory, name=None)
            else:
                sandbox = create(image if mode == "toolchain" else disk)
            try:
                hello = sandbox.exec("sh", "-c", "uname -m; lscpu | sed -n 's/^Model name:[[:space:]]*//p'")
                hardware = hello.stdout.read().splitlines()
                if hello.wait():
                    raise RuntimeError("VM readiness probe failed")
                ready = time.monotonic()
                timings = build(sandbox, args.revision, args.checks)
                row(mode=mode, iteration=iteration+1, hardware=hardware, ready_s=ready-start,
                    total_s=time.monotonic()-start, **timings)
            finally:
                sandbox.terminate()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", default="rvisor-ci-runners")
    parser.add_argument("--images", type=Path, required=True)
    parser.add_argument("--base", required=True, help="reviewed main commit to seed")
    parser.add_argument("--revision", required=True, help="public commit to test after restoring")
    parser.add_argument("--checks", choices=["shared", "separate"], default="separate")
    parser.add_argument("--repeats", type=int, default=3)
    args = parser.parse_args()
    if args.repeats < 1 or not all(re.fullmatch("[0-9a-f]{40}", v) for v in (args.base, args.revision)):
        parser.error("use full commit IDs and at least one repeat")
    app = modal.App.lookup(args.app)
    images = json.loads(args.images.read_text())
    with ThreadPoolExecutor(max_workers=len(ARCHES)) as pool:
        results = [pool.submit(experiment, args, app, arch, modal.Image.from_id(images[arch])) for arch in ARCHES]
        for result in results:
            result.result()
