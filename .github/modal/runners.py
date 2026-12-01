#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["modal==1.7.0"]
# ///
"""Prepare credential-free VM snapshots; provision one GitHub JIT runner per CI job."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import tomllib

import modal

HERE = Path(__file__).resolve().parent
ARCHES = {"x86_64": "amd64", "arm64": "arm64"}
RUNNER = """set -eu
IFS= read -r -t 120 jit
cd /home/runner/actions
exec sudo -Hu runner env PATH="/home/runner/.cargo/bin:$PATH" \
    bash -c 'umask 022; exec ./run.sh --jitconfig "$1"' bash "$jit"
"""


def gh(path, payload=None, method=None, *, missing_ok=False):
    command = [os.environ.get("RVISOR_GH", "gh"), "api", path]
    if method:
        command.extend(["--method", method])
    if payload is not None:
        command.extend(["--input", "-"])
    result = subprocess.run(command, input=json.dumps(payload) if payload is not None else None,
                            text=True, capture_output=True, timeout=45)
    if result.returncode:
        if missing_ok and "HTTP 404" in result.stderr:
            return None
        raise RuntimeError(f"GitHub API {path}: {result.stderr.strip()}")
    return json.loads(result.stdout) if result.stdout.strip() else None


def vm(app, arch, image, *args, **kwargs):
    return modal.Sandbox.create(
        *args, app=app, image=image, runtime="vm", cpu=(2, 12), memory=(4096, 32768),
        timeout=2700, experimental_options={"performance_sensitive": True} if arch == "x86_64" else {},
        **kwargs,
    )


def send(stdin, data):
    stdin.write(data)
    stdin.write_eof()
    stdin.drain()


def prepare(args, app):
    toolchain = tomllib.loads((HERE.parents[1] / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
    images = {}
    for arch, platform in ARCHES.items():
        base = modal.Image.from_registry("ubuntu:24.04", platform=f"linux/{platform}")
        sb = vm(app, arch, base, "sleep", "infinity")
        try:
            proc = sb.exec("bash", "-s", "--", toolchain, stderr=modal.stream_type.StreamType.STDOUT, timeout=1800)
            send(proc.stdin, (HERE / "prepare.sh").read_text())
            for chunk in proc.stdout:
                print(chunk, end="", flush=True)
            if proc.wait():
                raise RuntimeError(f"runner preparation failed for {arch}")
            images[arch] = sb.snapshot_filesystem(timeout=180, ttl=30 * 86400).object_id
        finally:
            sb.terminate()
    args.images.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile("w", dir=args.images.parent, delete=False) as out:
        json.dump(images, out)
    Path(out.name).replace(args.images)


def provision(repo, app, images, job, arch, label):
    # The single-use JIT bootstrap is the only registration material sent to the VM.
    # Neither the local GitHub token nor the Modal profile is in its environment.
    name = f"rvisor-modal-{job['id']}"
    try:
        sb = vm(app, arch, modal.Image.from_id(images[arch]), "bash", "-c", RUNNER, name=name)
    except modal.exception.AlreadyExistsError:
        # A previous supervisor may have delivered the JIT config just before restarting.
        return
    runner_id = None
    try:
        # We now own the unique VM name. Recover an offline registration left by a
        # previous supervisor that died before delivery or just after VM teardown.
        previous = gh(f"repos/{repo}/actions/runners?name={name}")["runners"]
        for runner in previous:
            if (runner["name"] == name and runner["status"] == "offline" and not runner["busy"]
                    and label in [item["name"] for item in runner["labels"]]):
                gh(f"repos/{repo}/actions/runners/{runner['id']}", method="DELETE", missing_ok=True)
        config = gh(f"repos/{repo}/actions/runners/generate-jitconfig", {
            "name": name, "runner_group_id": 1, "labels": [label], "work_folder": "_work",
        })
        runner_id = config["runner"]["id"]
        send(sb.stdin, config["encoded_jit_config"] + "\n")
        print(f"Job {job['id']}: {arch} VM {sb.object_id}, GitHub runner {runner_id}", flush=True)
        # GitHub reports the CI result separately. Bound the idle wait if a queued job is cancelled.
        start = time.monotonic()
        while sb.poll() is None:
            if time.monotonic() - start > 60:
                current = gh(f"repos/{repo}/actions/jobs/{job['id']}")
                if current["status"] == "completed":
                    break
                if current["status"] == "queued" and time.monotonic() - start > 300:
                    raise RuntimeError(f"runner did not pick up job {job['id']}")
            time.sleep(10)
        if gh(f"repos/{repo}/actions/jobs/{job['id']}")["status"] == "queued":
            raise RuntimeError(f"runner exited before accepting job {job['id']}")
    finally:
        try:
            sb.terminate()
        finally:
            if runner_id is not None:
                gh(f"repos/{repo}/actions/runners/{runner_id}", method="DELETE", missing_ok=True)


def queued(repo, run_id, workflow_id):
    if run_id:
        runs = [gh(f"repos/{repo}/actions/runs/{run_id}")]
        if runs[0]["workflow_id"] != workflow_id:
            raise ValueError(f"run {run_id} does not belong to ci.yml")
    else:
        runs = []
        for status in ("queued", "in_progress"):
            page = 1
            while True:
                batch = gh(f"repos/{repo}/actions/workflows/{workflow_id}/runs?status={status}&per_page=100&page={page}")["workflow_runs"]
                runs.extend(batch)
                if len(batch) < 100:
                    break
                page += 1
    jobs = []
    for run in runs:
        if run["status"] == "completed":
            continue
        for job in gh(f"repos/{repo}/actions/runs/{run['id']}/attempts/{run['run_attempt']}/jobs?per_page=100")["jobs"]:
            if job["status"] != "queued":
                continue
            for arch in ARCHES:
                label = f"rvisor-modal-{run['id']}-{run['run_attempt']}-{arch}"
                if job["name"] == f"Linux ({arch})" and job["labels"] == [label]:
                    jobs.append((job, arch, label))
    return jobs, runs[0]["conclusion"] if run_id and runs[0]["status"] == "completed" else None


def serve(args, app):
    images = json.loads(args.images.read_text())
    if set(images) != set(ARCHES) or not all(re.fullmatch(r"im-[A-Za-z0-9]+", v) for v in images.values()):
        raise ValueError("expected one Modal image ID per native architecture")
    workflow_id = gh(f"repos/{args.repo}/actions/workflows/ci.yml")["id"]
    with ThreadPoolExecutor(max_workers=args.max_runners) as pool:
        active = {}
        while True:
            for job_id, future in list(active.items()):
                if future.done():
                    future.result()
                    del active[job_id]
            if len(active) >= args.max_runners:
                time.sleep(10)
                continue
            jobs, conclusion = queued(args.repo, args.run, workflow_id)
            if conclusion and not active:
                if conclusion != "success":
                    raise SystemExit(f"GitHub run {args.run}: {conclusion}")
                return
            for job, arch, label in jobs:
                if job["id"] not in active and len(active) < args.max_runners:
                    active[job["id"]] = pool.submit(provision, args.repo, app, images, job, arch, label)
            time.sleep(10)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("action", choices=["prepare", "serve"])
    p.add_argument("--images", required=True, type=Path)
    p.add_argument("--app", default="rvisor-ci-runners")
    p.add_argument("--repo", default="motivic-ai/rvisor")
    p.add_argument("--run", type=int, help="serve only this CI run and exit when it finishes")
    p.add_argument("--max-runners", type=int, default=2)
    args = p.parse_args()
    if args.max_runners < 1:
        p.error("--max-runners must be positive")
    app = modal.App.lookup(args.app, create_if_missing=True)
    (prepare if args.action == "prepare" else serve)(args, app)


if __name__ == "__main__":
    main()
