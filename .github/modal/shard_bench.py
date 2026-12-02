#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["modal==1.7.0", "PyYAML==6.0.3"]
# ///
"""Replay the ordinary CI workload from a credential-free, exact-revision VM snapshot."""
import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import hashlib
import json
from pathlib import Path
from threading import Lock
import re
import subprocess
import time

import modal
import yaml

from runners import ARCHES, HERE, send, vm, write_manifest

WORK = "/home/runner/actions/_work/rvisor/rvisor"
SHELL = f'cd {WORK}\numask 022\nulimit -Sn "$(ulimit -Hn)"\n'
FILTER = "not binary(real_worker_lease)"
GROUPS = {
    "control": ["Verify local stack smoke"],
    "worker": ["Real-worker local stack"],
    "other": ["Run GPU E2E", "Run Python SDK unit", "Run Gate G1", "Verify ARCH gate fixture"],
}
ENV = ["CI=true", "PATH=/home/runner/.cargo/bin:/usr/local/bin:/usr/bin:/bin", "CARGO_BUILD_JOBS=8", "RVISOR_TEST_THREADS=4",
       "CARGO_INCREMENTAL=0", "CARGO_PROFILE_DEV_DEBUG=0", "CARGO_PROFILE_TEST_DEBUG=0", "CARGO_TERM_COLOR=never"]


class OwnedGuests:
    """Terminate just this job's build and restored VMs when GitHub cancels it."""
    def __init__(self):
        self.lock = Lock()
        self.guests = set()
        self.closed = False

    def add(self, sb):
        with self.lock:
            if self.closed:
                raise RuntimeError("GitHub job ended")
            self.guests.add(sb)

    def remove(self, sb):
        with self.lock:
            self.guests.discard(sb)

    def cancel(self):
        with self.lock:
            self.closed = True
            guests = list(self.guests)
        for sb in guests:
            try:
                sb.terminate()
            except Exception as error:
                print(f"Cleaning up shard VM: {error}", flush=True)


def run_guest(sb, script, *, login=True):
    user = ["tini", "-s", "--", "sudo", "-Hu", "runner", "env", *ENV] if login else []
    proc = sb.exec(*user, "bash", "-seuo", "pipefail", timeout=1200, stderr=modal.stream_type.StreamType.STDOUT)
    send(proc.stdin, "exec 2>&1\n" + script)
    chunks = []
    size = 0
    for chunk in proc.stdout:
        size += len(chunk)
        if size > 16 * 1024 * 1024:
            raise RuntimeError("VM command output exceeded 16 MiB")
        chunks.append(chunk)
    output = "".join(chunks)
    if code := proc.wait():
        details = [line for line in output.splitlines() if any(word in line for word in ("FAIL", "panicked", "Error:", "error:"))]
        raise RuntimeError(f"VM command exited {code}\n" + "\n".join(details[-12:]) + "\n" + output[-2400:])
    return output


def commands(revision, arch, *, source=None):
    if source is None:
        source = subprocess.check_output(["git", "show", revision + ":.github/workflows/ci.yml"], cwd=HERE)
    steps = yaml.safe_load(source)["jobs"]["linux"]["steps"]
    def step(prefix):
        matches = [s["run"] for s in steps if s.get("name", "").startswith(prefix.replace("ARCH", arch))]
        if len(matches) != 1:
            raise ValueError(f"expected one ci.yml step for {prefix}")
        command = matches[0].replace("${{ matrix.arch }}", arch).replace("${{ steps.plan.outputs.tests }}", "--workspace")
        if "${{" in command:
            raise ValueError(f"unsupported GitHub expression in {prefix}")
        return "(\n" + command + "\n)\n"
    return step


def devices(sb):
    # The same machine settings start.sh gives the job's own VM.
    run_guest(sb, "chgrp runner /dev/net/tun\nchmod g+rw /dev/net/tun\n"
                  "sysctl -q -w net.ipv4.tcp_mem='92568 123424 185136'\n", login=False)


def digest(names):
    return hashlib.sha256("\n".join(sorted(names)).encode()).hexdigest()


def reference(sb):
    data = run_guest(sb, SHELL + "source .github/scripts/ci-linker.sh\nconfigure_ci_linker >/dev/null\n" +
                     f'cargo nextest list --workspace -E "{FILTER}" --message-format json 2>/tmp/nextest-list.stderr\n')
    suites = json.loads(data)["rust-suites"]
    identities = {suite["binary-id"] + " " + name for suite in suites.values()
                  for name, test in suite["testcases"].items()
                  if not test["ignored"] and test["filter-match"]["status"] == "matches"}
    if not identities:
        raise ValueError("empty unpartitioned workspace inventory")
    return {"tests": len(identities), "test_ids_sha256": digest(identities)}


def prepare(app, templates, revision, arch, *, workflow=None, repo=None, owned=None):
    get = commands(revision, arch, source=workflow)
    remote = f"https://github.com/{repo}.git" if repo else "origin"
    started = time.monotonic()
    sb = vm(app, arch, modal.Image.from_id(templates[arch]["filesystem"]), "sleep", "infinity",
            _experimental_enable_snapshot=(arch == "x86_64"))
    try:
        if owned:
            owned.add(sb)
        devices(sb)
        head = run_guest(sb, SHELL + f"""
git -c core.fsmonitor=false -c core.hooksPath=/dev/null update-index -q --really-refresh
git -c credential.helper= fetch -q --depth 1 --no-tags {remote} {revision}
git checkout -q --detach FETCH_HEAD
test "$(git rev-parse HEAD)" = {revision}
mv "$HOME/rvisor-ci-target" target
source .github/scripts/ci-linker.sh
configure_ci_linker
export WARM_BUILD_CACHE=true
""" + get("Run repository checks") + get("Build musl-static") + get("Verify static busybox") +
                         get("Unpack the pinned Ubuntu") + "cargo nextest run --workspace --no-run\n" +
                         get("Build local stack binaries") + "git rev-parse HEAD\n")
        if head.strip().splitlines()[-1] != revision:
            raise RuntimeError("unexpected build revision")
        inventory = reference(sb)
        build_done = time.monotonic()
        snap = (sb._experimental_snapshot() if arch == "x86_64" else sb.snapshot_filesystem(timeout=300, ttl=4*3600))
        return dict(snapshot=snap.object_id, revision=revision, inventory=inventory, prepare_s=time.monotonic()-started,
                    build_s=build_done-started, snapshot_s=time.monotonic()-build_done)
    finally:
        if owned:
            owned.remove(sb)
        sb.terminate()


def workspace(sb, part, width):
    partition = f" --partition hash:{part}/{width}" if width > 1 else ""
    cmd = (SHELL + "source .github/scripts/ci-linker.sh\nconfigure_ci_linker\n" +
           f'cargo nextest run --workspace --no-tests=fail --test-threads 4 -E "{FILTER}"'
           f' --status-level pass --final-status-level none{partition}\n')
    output = run_guest(sb, cmd)
    # A retry contributes one final passing identity. The suite's own count guards the parser.
    tests = re.findall(r"^\s*(?:TRY \d+ )?(?:PASS|LEAK|FLAKY)\s+\[[^\]]*\]\s+\(\s*\d+/\s*\d+\)\s+(.+?)\s*$", output, re.M)
    summary = re.search(r"Summary\s+\[[^\]]*\]\s+(\d+) tests run:\s+(\d+) passed", output)
    if not summary or int(summary[1]) != int(summary[2]) or len(tests) != len(set(tests)) or len(tests) != int(summary[1]):
        raise RuntimeError(f"cannot reconcile nextest identities ({len(tests)}) with {summary} " + output[-1000:])
    return set(tests)


def worker_groups(get):
    # All shards inherit the fixture build. The smoke lane repeats the fixture
    # command exactly as ci.yml does. Reject workflow edits we cannot partition.
    segments = {
        "worker-smoke": ("cargo xtask fixtures", "target/debug/rvisor local smoke"),
        "worker-sandbox": ("binary(local_real_worker)",),
        "worker-lease": ("binary(real_worker_lease)",),
        "worker-api-raft-python": ("binary(create_inline_spec_real_worker)", "binary(bare_supervised_raft)", "python3 e2e/run_e2e.py"),
    }
    gate = get("Real-worker local stack")
    structural = {"(", ")", "set -euo pipefail", 'if [ "--workspace" = "--workspace" ]; then', "fi"}
    lines = [l.strip() for l in gate.splitlines() if l.strip() and not l.strip().startswith("#") and l.strip() not in structural]
    groups = {}
    for name, patterns in segments.items():
        parts = []
        for pattern in patterns:
            hits = [line for line in lines if pattern in line]
            if len(hits) != 1:
                raise ValueError(f"expected exactly one real-worker command for {pattern}")
            parts.append(hits[0])
        groups[name] = parts
    if [line for parts in groups.values() for line in parts] != lines:
        raise ValueError("real-worker split must account for every original command in order")
    return groups


def lane(app, arch, template, name, width, split_commands, get, owned=None):
    start = time.monotonic()
    snapshot = template["snapshot"]
    if snapshot.startswith("sn-"):
        sb = modal.Sandbox._experimental_from_snapshot(modal.SandboxSnapshot.from_id(snapshot), name=None)
    else:
        sb = vm(app, arch, modal.Image.from_id(snapshot), "sleep", "infinity")
    tests, gates = set(), {}
    try:
        if owned:
            owned.add(sb)
        devices(sb)
        if name == "serial" or name.startswith("workspace-"):
            tests = workspace(sb, 1 if name == "serial" else int(name.split("-")[1]), width)
        # Keep the serial control in ci.yml order. The parallel lanes run the same gates.
        if name in split_commands:
            then = time.monotonic()
            run_guest(sb, SHELL + "source .github/scripts/ci-linker.sh\nconfigure_ci_linker\n" + "\n".join(split_commands[name]) + "\n")
            gates[name] = time.monotonic()-then
        groups = ([GROUPS["other"][:2], GROUPS["control"], GROUPS["worker"], GROUPS["other"][2:]]
                  if name == "serial" else [GROUPS[name]] if name in GROUPS else [])
        for group in groups:
            for gate in group:
                then = time.monotonic()
                run_guest(sb, SHELL + "source .github/scripts/ci-linker.sh\nconfigure_ci_linker\n" + get(gate))
                gates[gate] = time.monotonic()-then
    finally:
        if owned:
            owned.remove(sb)
        sb.terminate()
    return name, tests, gates, time.monotonic()-start


def trial(app, arch, template, width, split_worker=False, *, workflow=None, owned=None):
    get = commands(template["revision"], arch, source=workflow)
    split_commands = worker_groups(get) if split_worker and width > 1 else {}
    gate_lanes = ["control", *split_commands, "other"] if split_commands else list(GROUPS)
    names = ["serial"] if width == 1 else [f"workspace-{i+1}" for i in range(width)] + gate_lanes
    start = time.monotonic()
    covered, gates, times = set(), {}, {}
    with ThreadPoolExecutor(max_workers=len(names)) as pool:
        jobs = [pool.submit(lane, app, arch, template, name, width, split_commands, get, owned) for name in names]
        for future in as_completed(jobs):
            name, tests, gate_times, elapsed = future.result()
            if covered & tests or gates.keys() & gate_times.keys():
                raise RuntimeError("two lanes executed the same workspace test or end-to-end gate")
            covered.update(tests)
            gates.update(gate_times)
            times[name] = elapsed
    expected_gates = {g for group in GROUPS.values() for g in group}
    if split_commands:
        expected_gates.remove("Real-worker local stack")
        expected_gates.update(split_commands)
    if set(gates) != expected_gates:
        raise RuntimeError("missing CI gate")
    if template["inventory"] != {"tests": len(covered), "test_ids_sha256": digest(covered)}:
        raise RuntimeError(f"{arch}: coverage differs from the unpartitioned nextest inventory")
    return dict(arch=arch, width=width, split_worker=bool(split_commands), vms=len(names), wall_s=time.monotonic()-start, runner_s=sum(times.values()),
                prepare_s=template["prepare_s"], tests=len(covered),
                test_ids_sha256=digest(covered),
                gates_s=gates, lanes_s=times)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("action", choices=["prepare", "run"])
    p.add_argument("--app", default="rvisor-ci-runners")
    p.add_argument("--warm", type=Path, help="credential-free warm.json from warm.py")
    p.add_argument("--templates", type=Path, required=True, help="short-lived experiment manifest")
    p.add_argument("--revision", help="reviewed public rvisor commit for this experiment")
    p.add_argument("--split-worker", action="store_true", help="run independent real-worker tests in four VMs")
    p.add_argument("--widths", nargs="+", type=int, default=[1, 4, 8])
    p.add_argument("--repeats", type=int, default=1)
    args = p.parse_args()
    app = modal.App.lookup(args.app)
    if args.action == "prepare":
        if not args.warm or not re.fullmatch("[a-f0-9]{40}", args.revision or ""):
            p.error("prepare needs a warm manifest and a full reviewed commit SHA")
        if args.warm.resolve() == args.templates.resolve():
            p.error("use a separate file for the candidate templates")
        warm = json.loads(args.warm.read_text())
        with ThreadPoolExecutor(max_workers=2) as pool:
            tasks = {arch: pool.submit(prepare, app, warm, args.revision, arch) for arch in ARCHES}
            prepared = {arch: task.result() for arch, task in tasks.items()}
        write_manifest(args.templates, prepared)
        print(json.dumps({a:{k:v for k,v in t.items() if k!='snapshot'} for a,t in prepared.items()}), flush=True)
    else:
        if args.repeats < 1 or not args.widths or min(args.widths) < 1:
            p.error("widths and repeats must be positive")
        prepared = json.loads(args.templates.read_text())
        for repeat in range(args.repeats):
            order = args.widths if repeat % 2 == 0 else list(reversed(args.widths))
            for width in order:
                with ThreadPoolExecutor(max_workers=2) as pool:
                    tasks = [pool.submit(trial, app, arch, prepared[arch], width, args.split_worker) for arch in ARCHES]
                    for future in as_completed(tasks):
                        result = future.result()
                        print(json.dumps(dict(repeat=repeat+1, **result)), flush=True)
