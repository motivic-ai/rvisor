#!/usr/bin/env python3
"""Decide what a CI run has to do from the files it changes.

usage: ci-plan.py <base-rev> <head-rev>   the files that differ between two commits
       ci-plan.py --files <path> ...      the files named, for trying it by hand
       ci-plan.py --all                   everything, as a push to main runs

Prints three lines in $GITHUB_OUTPUT form:
  tests   arguments for `cargo test`: `--workspace`, `-p <crate> ...`, or `none`
  stack   true when the control-plane steps run (join scoreboard, Python SDK, local stack smoke)
  warden  true when the sandbox steps run (gate fixtures, Gate G1 suite, runtime scoreboard)

A changed crate selects itself and every workspace crate that depends on it, directly or through
others, dev- and build-dependencies included. Cargo does not know about a test that builds or
starts another crate's binary, or includes another crate's source: RUNS lists those, and a crate
there is selected when one of the crates it runs is. A step runs when a crate it builds or starts
is selected: STACK and WARDEN list those.

When you add such a test, add it to RUNS. When you add a workflow step, give it an `if:` on
`stack` or `warden` and add the crates it builds or starts to that set. Markdown and docs/ select
nothing. A path this script does not recognise selects everything.
"""

import json
import os
import subprocess
import sys

NOTHING = ("docs/", "LICENSE", ".gitignore")
EVERYTHING = ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/", ".github/", "docker/", "fixtures/", "crates/xtask/")
PYTHON = ("python/", "e2e/")
RUNS = {
    "rvisor": {"rvisor-bench", "rvisor-infra-api", "rvisor-infra-data", "rvisor-infra-scheduler", "rvisor-warden", "rvisor-worker"},
    "rvisor-conformance": {"rvisor-infra-api", "rvisor-infra-scheduler", "rvisor-warden", "rvisor-worker"},
    "rvisor-infra-api": {"rvisor-infra-scheduler", "rvisor-warden", "rvisor-worker"},
    "rvisor-infra-autoscaler": {"rvisor-infra-api"},
    "rvisor-infra-edge": {"rvisor-infra-api"},
    "rvisor-sdk": {"rvisor-infra-api"},
    "rvisor-worker-data": {"rvisor-warden-data"},
}
STACK = {"rvisor", "rvisor-bench", "rvisor-infra-api", "rvisor-infra-scheduler", "rvisor-infra-data"}
WARDEN = {"rvisor-warden", "rvisor-conformance", "rvisor-bench", "rvisor-worker", "rvisor-infra-api", "rvisor-infra-scheduler"}


def workspace():
    meta = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version", "1"]))
    root = meta["workspace_root"]
    dirs = {os.path.relpath(os.path.dirname(p["manifest_path"]), root) + "/": p["name"] for p in meta["packages"]}
    users = {name: set() for name in dirs.values()}
    for p in meta["packages"]:
        for dep in p["dependencies"]:
            if dep["name"] in users:
                users[dep["name"]].add(p["name"])
    return dirs, users


def plan(files):
    dirs, users = workspace()
    python, todo = False, []
    for f in files:
        if f.endswith(".md") or f.startswith(NOTHING):
            continue
        if f.startswith(PYTHON):
            python = True
            continue
        crate = next((name for d, name in dirs.items() if f.startswith(d)), None)
        if crate is None or f.startswith(EVERYTHING):
            return "--workspace", True, True
        todo.append(crate)
    selected = set()
    while todo:
        crate = todo.pop()
        if crate not in selected:
            selected.add(crate)
            todo.extend(users[crate])
    selected |= {crate for crate, runs in RUNS.items() if runs & selected}
    tests = "--workspace" if len(selected) == len(users) else " ".join(f"-p {c}" for c in sorted(selected))
    return tests or "none", python or bool(selected & STACK), bool(selected & WARDEN)


def main(argv):
    if argv == ["--all"]:
        tests, stack, warden = "--workspace", True, True
    elif argv[:1] == ["--files"]:
        tests, stack, warden = plan(argv[1:])
    else:
        diff = subprocess.check_output(["git", "diff", "--name-only", "--no-renames", argv[0], argv[1]], text=True)
        tests, stack, warden = plan(diff.splitlines())
    print(f"tests={tests}\nstack={str(stack).lower()}\nwarden={str(warden).lower()}")


if __name__ == "__main__":
    main(sys.argv[1:])
