#!/usr/bin/env python3
"""Decide what a CI run has to do from the files it changes.

usage: ci-plan.py --event                  the files the GitHub event adds, as CI runs it
       ci-plan.py <base-rev> <head-rev>   the files that differ between two commits
       ci-plan.py --files <path> ...      the files named, for trying it by hand
       ci-plan.py --all                   everything

--event reads GITHUB_EVENT_NAME and GITHUB_EVENT_PATH. A pull request compares its merge commit
with the commit on the base branch it was made from (HEAD^1 HEAD). A merge queue entry compares
the current tip of its base_ref (main, fetched) with its head_sha: everything the entry would add
to main, every pull request batched in it or queued ahead of it and not yet merged, whatever the
event's base_sha means. Any other event (a push to main) runs everything.

Prints eight lines in $GITHUB_OUTPUT form:
  check        true unless the run changes only Markdown and docs/: the toolchain checks run
  tests        arguments for `cargo nextest` / `cargo test`: `--workspace` or `none`
  test_filter  `cargo nextest -E` filter expression (`package(a) | package(b) | ...`) when a
               proper subset of workspace crates is selected, or empty when all crates run or
               `tests=none`
  stack        true when the control-plane steps run (join scoreboard, Python SDK, local stack smoke)
  warden       true when the sandbox steps run (gate fixtures, Gate G1 suite, runtime scoreboard)
  gpu          true when the GPU E2E step runs (scripted driver & broker verification)
  vivid        true when the x86-64 Vivid guest fixture step and the emulated arm64 step run
  edge         true when the Linux edge network-namespace tests run

Whenever any workspace crate is selected, `tests` stays `--workspace` and `test_filter` narrows
which tests nextest executes via `-E`. Keeping `--workspace` preserves Cargo's unified workspace
feature resolution so PR and merge-queue builds always reuse `main`'s Swatinem/rust-cache artifacts
instead of triggering full rebuilds and parallel linking OOMs from `-p ...` feature-unification
mismatches (Issue #1023).

A changed crate selects itself and every workspace crate that depends on it, directly or through
others, dev- and build-dependencies included. Cargo does not know about a test that builds or
starts another crate's binary, or includes another crate's source: RUNS lists those, and a crate
there is selected when one of the crates it runs is. A step runs when a crate it builds or starts
is selected: STACK, WARDEN, GPU, VIVID, and EDGE list those.

When you add such a test, add it to RUNS. When you add a workflow step, give it an `if:` on
`stack`, `warden`, `gpu`, `vivid`, or `edge` and add the crates it builds or starts to that set. Markdown and docs/ select
nothing. A path this script does not recognise selects everything.
"""

import json
import os
import subprocess
import sys

NOTHING = ("docs/", "LICENSE", ".gitignore")
EVERYTHING = ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/", ".github/", "docker/", "fixtures/", "crates/xtask/")
GPU_E2E_FILES = ("e2e/run_gpu_e2e.py", "e2e/test_gpu_e2e.py")
GPU_E2E_PREFIXES = ("e2e/gpu/",)
PYTHON = ("python/", "e2e/")
SDK_CONFORMANCE = ("sdk/ts/", "conformance/")
DASHBOARD = ("dashboard/",)
EXAMPLES = ("examples/",)
RUNS = {
    "rvisor": {"rvisor-bench", "rvisor-infra-api", "rvisor-infra-data", "rvisor-infra-edge", "rvisor-infra-scheduler", "rvisor-warden", "rvisor-worker"},
    "rvisor-bench": {"rvisor-infra-api", "rvisor-infra-scheduler", "rvisor-warden", "rvisor-warden-gpuio"},
    "rvisor-conformance": {"rvisor-infra-api", "rvisor-infra-scheduler", "rvisor-warden", "rvisor-worker"},
    "rvisor-guest": {"rvisor-warden"},
    "rvisor-infra-api": {"rvisor-infra-data", "rvisor-infra-log", "rvisor-infra-scheduler", "rvisor-warden", "rvisor-worker"},
    "rvisor-infra-autoscaler": {"rvisor-infra-api", "rvisor-infra-log", "rvisor-infra-membership", "rvisor-infra-scheduler"},
    "rvisor-infra-data": {"rvisor-infra-log", "rvisor-infra-registry", "rvisor-worker"},
    "rvisor-infra-edge": {"rvisor-infra-api", "rvisor-infra-log", "rvisor-worker-switch"},
    "rvisor-infra-registry": {"rvisor-image", "rvisor-infra-log"},
    "rvisor-infra-scheduler": {"rvisor-infra-log", "rvisor-warden", "rvisor-worker"},
    "rvisor-infra-volume": {"rvisor-infra-log", "rvisor-worker-pager"},
    "rvisor-sdk": {"rvisor-infra-api", "rvisor-infra-registry"},
    "rvisor-vivid": {"rvisor-guest"},
    "rvisor-warden": {"rvisor-warden-gpuio", "rvisor-worker"},
    "rvisor-warden-data": {"rvisor-infra-data", "rvisor-warden"},
    "rvisor-warden-gpu": {"rvisor-warden-gpuio", "rvisor-worker"},
    "rvisor-worker": {"rvisor-infra-api", "rvisor-infra-scheduler"},
    "rvisor-worker-data": {"rvisor-warden-data"},
}
STACK = {"rvisor", "rvisor-bench", "rvisor-infra-api", "rvisor-infra-scheduler", "rvisor-infra-data"}
WARDEN = {"rvisor-warden", "rvisor-conformance", "rvisor-bench", "rvisor-worker", "rvisor-infra-api", "rvisor-infra-scheduler"}
GPU = {"rvisor-warden-gpu", "rvisor-warden-gpuio", "rvisor-warden", "rvisor-bench"}
VIVID = {"rvisor-vivid", "rvisor-guest"}
EDGE = {"rvisor-infra-edge", "rvisor-worker-switch"}
ALL = (True, "--workspace", "", True, True, True, True, True)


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
    files = [f for f in files if not (f.endswith(".md") or f.startswith(NOTHING))]
    if not files:
        return False, "none", "", False, False, False, False, False
    dirs, users = workspace()
    python, gpu_e2e, todo = False, False, []
    for f in files:
        if f in GPU_E2E_FILES or f.startswith(GPU_E2E_PREFIXES):
            gpu_e2e = True
            continue
        if f.startswith(PYTHON):
            python = True
            continue
        if f.startswith(SDK_CONFORMANCE):
            python = True
            todo.append("rvisor-rpc")
            todo.append("rvisor-sdk")
            continue
        if f.startswith(DASHBOARD) or f.startswith(EXAMPLES):
            continue
        crate = next((name for d, name in dirs.items() if f.startswith(d)), None)
        if crate is None or f.startswith(EVERYTHING):
            return ALL
        todo.append(crate)
    selected = set()
    while todo:
        crate = todo.pop()
        if crate not in selected:
            selected.add(crate)
            todo.extend(users[crate])
    cargo_selected = set(selected)
    selected |= {crate for crate, runs in RUNS.items() if runs & selected}
    # Always build with --workspace whenever any crate is selected so Cargo's
    # feature unification matches main's Swatinem/rust-cache (#1023), and use
    # nextest's -E filter expression to run only the affected crates' tests.
    if not selected:
        tests, test_filter = "none", ""
    else:
        tests = "--workspace"
        test_filter = "" if len(selected) == len(users) else " | ".join(f"package({c})" for c in sorted(selected))
    return (
        True,
        tests,
        test_filter,
        python or bool(selected & STACK),
        bool(selected & WARDEN),
        gpu_e2e or bool(cargo_selected & GPU),
        bool(cargo_selected & VIVID),
        bool(selected & EDGE),
    )


def revs(event, payload):
    if event == "pull_request":
        return "HEAD^1", "HEAD"
    if event == "merge_group":
        return payload["merge_group"]["base_ref"], payload["merge_group"]["head_sha"]
    if event == "push" and payload.get("ref", "").startswith("refs/heads/trunk-merge/"):
        return "refs/heads/main", payload["after"]
    return None


def resolve(rev):
    if not rev.startswith("refs/") and subprocess.run(["git", "cat-file", "-e", rev + "^{commit}"], stderr=subprocess.DEVNULL).returncode == 0:
        return rev
    shallow = subprocess.check_output(["git", "rev-parse", "--is-shallow-repository"], text=True).strip() == "true"
    subprocess.check_call(["git", "fetch", "--no-tags", *(["--depth=1"] if shallow else []), "origin", rev], stdout=sys.stderr)
    return subprocess.check_output(["git", "rev-parse", "FETCH_HEAD"], text=True).strip()


def changed(base, head):
    base, head = resolve(base), resolve(head)
    diff = subprocess.check_output(["git", "diff", "-z", "--name-only", "--no-renames", base, head], text=True)
    return [f for f in diff.split("\0") if f]


def main(argv):
    if argv == ["--all"]:
        result = ALL
    elif argv == ["--event"]:
        with open(os.environ["GITHUB_EVENT_PATH"]) as f:
            pair = revs(os.environ["GITHUB_EVENT_NAME"], json.load(f))
        result = plan(changed(*pair)) if pair else ALL
    elif argv[:1] == ["--files"]:
        result = plan(argv[1:])
    else:
        result = plan(changed(argv[0], argv[1]))
    check, tests, test_filter, stack, warden, gpu, vivid, edge = result
    print(
        f"check={str(check).lower()}\n"
        f"tests={tests}\n"
        f"test_filter={test_filter}\n"
        f"stack={str(stack).lower()}\n"
        f"warden={str(warden).lower()}\n"
        f"gpu={str(gpu).lower()}\n"
        f"vivid={str(vivid).lower()}\n"
        f"edge={str(edge).lower()}"
    )


if __name__ == "__main__":
    main(sys.argv[1:])
