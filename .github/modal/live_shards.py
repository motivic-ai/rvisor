"""Rendezvous between one authorized GitHub job and its credential-free Modal guests."""
import hashlib
import json
from pathlib import Path
import re
from urllib.parse import urlencode
from urllib.request import urlopen

STATE = "/run/rvisor-ci/shards"
SHA = re.compile("[0-9a-f]{40}")
# The replay implements the ordinary full-workspace gates in this exact workflow.
# Review the gate mapping before accepting any workflow edits.
WORKFLOW_SHA256 = "cf9e3539100e9d5ef4ddef2ad281cf528a61aff285ac7f57a821f3a03a72a06b"


def revision(repo, run, api):
    if not re.fullmatch(r"[A-Za-z0-9_-][A-Za-z0-9_.-]*/[A-Za-z0-9_-][A-Za-z0-9_.-]*", repo):
        return None
    head = run["head_sha"]
    if not SHA.fullmatch(head):
        return None
    if run["event"] in ("workflow_dispatch", "merge_group") and run["head_branch"] != "main":
        return head
    if run["event"] != "pull_request":
        return None
    pulls = run["pull_requests"]
    if not pulls and run.get("head_repository"):
        branch = run["head_repository"]["owner"]["login"] + ":" + run["head_branch"]
        pulls = api(f"repos/{repo}/pulls?" + urlencode({"state": "open", "head": branch}))
    if len(pulls) != 1 or type(pulls[0]["number"]) is not int:
        return None
    number = pulls[0]["number"]
    pr = api(f"repos/{repo}/pulls/{number}")
    if pr["state"] != "open" or pr["head"]["sha"] != head or pr["base"]["repo"]["full_name"] != repo:
        return None
    ref = api(f"repos/{repo}/git/ref/pull/{number}/merge", missing_ok=True)
    if (ref and ref["ref"] == f"refs/pull/{number}/merge" and ref["object"]["type"] == "commit"
            and SHA.fullmatch(ref["object"]["sha"]) and ref["object"]["sha"] == pr["merge_commit_sha"]):
        return ref["object"]["sha"]
    return None


def _workflow_path():
    workflows = Path(__file__).parents[1] / "workflows"
    active = workflows / "ci.yml"
    return active if active.exists() else workflows / "ci.yml.old"


def offer(repo, job, api):
    candidate = revision(repo, api(f"repos/{repo}/actions/runs/{int(job['run_id'])}"), api)
    if candidate is None:
        return None
    local = _workflow_path().read_bytes()
    if hashlib.sha256(local).hexdigest() != WORKFLOW_SHA256:
        return None
    # Use the public immutable object without a token, checkout, git hooks or PR code on the controller.
    with urlopen(f"https://raw.githubusercontent.com/{repo}/{candidate}/.github/workflows/ci.yml", timeout=10) as response:
        if response.read(len(local)+1) != local:
            return None
    return candidate, local


def publish_offer(sb, candidate, held=False):
    # `held`: the worker still waits at the gate, and an offer that arrives after its release is dropped.
    return sb.exec("sh", "-ec", ('test ! -e /run/rvisor-ci/assigned; ' if held else '')
                   + 'mkdir -p "$1"; install -d -m 1777 "$1/gate"; '
                   'printf "%s\\n" "$2" > "$1/offer"', "sh", STATE, candidate, timeout=30).wait() == 0


def claim(sb):
    # Either side publishes its choice with an atomic symlink. A lost reply can
    # repeat the operation and observe the same decision without launching twice.
    return sb.exec("sh", "-c", 'test ! -f "$1/result" && test -f /tmp/rvisor-ci-request-shards || exit 1; '
                   'ln -s restored "$1/gate/owner" 2>/dev/null || :; '
                   'test "$(readlink "$1/gate/owner")" = restored', "sh", STATE).wait() == 0


def execute(repo, app, images, arch, candidate, workflow, owned):
    from shard_bench import prepare, trial
    # The coordinator receives a JIT registration, the seed and its forks never do.
    template = prepare(app, images, candidate, arch, workflow=workflow, repo=repo, owned=owned)
    result = trial(app, arch, template, 8, split_worker=True, workflow=workflow, owned=owned)
    return json.dumps(dict(revision=candidate, **result), sort_keys=True)


def deliver(sb, status, message, send):
    # Only return text through stdin. Test diagnostics may contain arbitrary shell syntax.
    p = sb.exec("sh", "-ec", 'cat > "$1/pending"; mv "$1/pending" "$1/result"', "sh", STATE)
    send(p.stdin, status + "\n" + message[-12000:] + "\n")
    if p.wait():
        raise RuntimeError("could not deliver the shard result to the GitHub runner")
