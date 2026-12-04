#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["modal==1.7.0", "PyYAML==6.0.3"]
# ///
"""Prepare credential-free VM snapshots; provision one GitHub JIT runner per CI job."""

import argparse
import calendar
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
from pathlib import Path
import re
import subprocess
import tempfile
import threading
import time
import tomllib
from urllib.parse import urlencode

import modal

HERE = Path(__file__).resolve().parent
ARCHES = {"x86_64": "amd64", "arm64": "arm64"}
# An ordinary job that has waited this long is ordered with the merge queue entries.
ORDINARY_WAIT_LIMIT = 30 * 60
ACTIVE = ("pending", "queued", "in_progress")
# Reads of assigned jobs share this many GitHub calls an hour, however many jobs run at once:
# every 20 seconds for up to eight jobs, less often for each beyond that.
ASSIGNED_READS_PER_HOUR = 1440
serving = 0  # the jobs serve() holds a runner for


def assigned_read_interval():
    return max(20, 3600 * serving / ASSIGNED_READS_PER_HOUR)


class GitHubUnavailable(RuntimeError):
    """A transport, rate-limit or server failure that can be retried."""


pause = threading.Lock()
resume_at = 0.0


def quota_wait():
    # A refused call is free but must not be repeated until the window reopens.
    wait = 60.0
    try:
        result = subprocess.run([os.environ.get("RVISOR_GH", "gh"), "api", "rate_limit"],
                                text=True, capture_output=True, timeout=30)
        core = json.loads(result.stdout)["resources"]["core"]
        if core["remaining"] == 0:
            wait = float(core["reset"]) - time.time()
    except (OSError, subprocess.TimeoutExpired, ArithmeticError, ValueError, KeyError, TypeError):
        pass
    return min(max(wait, 5.0), 3700.0) if math.isfinite(wait) else 60.0


def gh(path, payload=None, method=None, *, missing_ok=False):
    global resume_at
    left = resume_at - time.monotonic()
    if left > 0:
        raise GitHubUnavailable(f"GitHub API {path}: rate limited for another {left:.0f} s")
    command = [os.environ.get("RVISOR_GH", "gh"), "api", path]
    if method:
        command.extend(["--method", method])
    if payload is not None:
        command.extend(["--input", "-"])
    try:
        result = subprocess.run(command, input=json.dumps(payload) if payload is not None else None,
                                text=True, capture_output=True, timeout=30)
    except subprocess.TimeoutExpired as exc:
        raise GitHubUnavailable(f"GitHub timed out on {path}") from exc
    if result.returncode:
        if missing_ok and "HTTP 404" in result.stderr:
            return None
        error = result.stderr.strip()
        status = re.search(r"HTTP (\d{3})", error)
        if "rate limit" in error.lower() or (status and int(status[1]) == 429):
            with pause:
                if time.monotonic() >= resume_at:
                    wait = quota_wait()
                    resume_at = time.monotonic() + wait
            raise GitHubUnavailable(f"GitHub API {path}: {error}")
        if not status or int(status[1]) == 408 or int(status[1]) >= 500:
            raise GitHubUnavailable(f"GitHub API {path}: {error}")
        raise RuntimeError(f"GitHub API {path}: {error}")
    return json.loads(result.stdout) if result.stdout.strip() else None


def vm(app, arch, image, *args, **kwargs):
    return modal.Sandbox.create(
        *args, app=app, image=image, runtime="vm", cpu=(2, 12), memory=(16384, 32768),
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
    write_manifest(args.images, images)


def write_manifest(path, images):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False) as out:
        json.dump(images, out)
    Path(out.name).replace(path)


def register(repo, name, label):
    # We now own the unique VM name. Recover an offline registration left by a
    # previous supervisor that died before delivery or just after VM teardown.
    previous = gh(f"repos/{repo}/actions/runners?name={name}")["runners"]
    for runner in previous:
        if (runner["name"] == name and runner["status"] == "offline" and not runner["busy"]
                and label in [item["name"] for item in runner["labels"]]):
            gh(f"repos/{repo}/actions/runners/{runner['id']}", method="DELETE", missing_ok=True)
    return gh(f"repos/{repo}/actions/runners/generate-jitconfig", {
        "name": name, "runner_group_id": 1, "labels": [label], "work_folder": "_work",
    })


LAST_WORDS = """uptime
grep -E '^(MemTotal|MemAvailable|SwapTotal|SwapFree):' /proc/meminfo
head -n 1 /proc/pressure/memory /proc/pressure/io 2>/dev/null
pgrep -l 'Runner\\.(Listener|Worker)' || echo 'no runner process'
dmesg 2>/dev/null | grep -iE 'out of memory|oom-kill|killed process' | tail -n 5
ps -eo rss=,etimes=,comm= --sort=-rss | head -n 8
"""


LAST_WORDS_LIMIT = 25
# The gate in the VM holds the worker for 120 s. A shard decision not made this long after the
# assignment is given up, and the release that follows gets the second limit, so both fit.
RELEASE_LIMIT = 60
RELEASE_ANSWER_LIMIT = 30


class NoAnswer(RuntimeError):
    """A call did not come back within the time it was given."""


def within(limit, call):
    # Neither `gh` nor the Modal client bounds a call from start to finish; a thread does.
    done = []

    def run():
        try:
            done.append((call(), None))
        except Exception as error:
            done.append((None, error))

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    thread.join(limit)
    if not done:
        raise NoAnswer(f"no answer in {limit:.0f} s")
    if done[0][1] is not None:
        raise done[0][1]
    return done[0][0]


def last_words(sb):
    # GitHub keeps no log of a job whose runner it lost, so ask the machine before it is terminated.
    # The client's timeout starts only once the command has; the thread bounds the whole exchange.
    said = []

    def ask():
        try:
            asked = sb.exec("sh", "-c", LAST_WORDS, timeout=20)
            code = asked.wait()
            said.append(asked.stdout.read()[-2000:] or f"nothing (exit status {code})")
        except Exception as error:
            said.append(f"no answer from the VM: {error}")

    thread = threading.Thread(target=ask, daemon=True)
    thread.start()
    thread.join(LAST_WORDS_LIMIT)
    return said[0] if said else f"no answer from the VM in {LAST_WORDS_LIMIT} s"


def provision(repo, app, images, job, arch, label, use_memory=False, shards=False):
    # Only the single-use registration is sent to the guest.
    name = f"rvisor-modal-{job['id']}"
    runner_id = None
    restored_memory = False
    if job["status"] == "in_progress":
        # Recover if the supervisor disconnected between registration and worker release.
        sb = modal.Sandbox.from_name(app.name, name)
        runner_id = job["runner_id"]
    else:
        try:
            template = images[arch]
            if use_memory and isinstance(template, dict):
                try:
                    snapshot = modal.SandboxSnapshot.from_id(template["memory"])
                    sb = modal.Sandbox._experimental_from_snapshot(snapshot, name=name)
                    restored_memory = True
                except modal.exception.NotFoundError:
                    print(f"Memory snapshot for {arch} expired, using its filesystem snapshot", flush=True)
            if not restored_memory:
                image = template["filesystem"] if isinstance(template, dict) else template
                sb = vm(app, arch, modal.Image.from_id(image), "bash", "-c", (HERE / "start.sh").read_text(), name=name)
        except modal.exception.AlreadyExistsError:
            return  # Once assigned, the next poll can reattach to the existing VM.
    vm_exited = False
    transient = (GitHubUnavailable, modal.exception.ConnectionError, modal.exception.TimeoutError,
                 modal.exception.ServiceError, modal.exception.InternalError)
    candidate = workflow = worker = future = owned = response = None
    try:
        if runner_id is None:
            config = register(repo, name, label)
            runner_id = config["runner"]["id"]
            if restored_memory:
                # Publish the one-use configuration atomically in this fork.
                handoff = sb.exec("sh", "-ec", 'umask 077; printf "%s" "$1" > /run/rvisor-ci-boot/start; '
                                  'cat > /run/rvisor-ci-boot/pending; mv /run/rvisor-ci-boot/pending /run/rvisor-ci-boot/ready',
                                  "sh", (HERE / "start.sh").read_text(), timeout=30)
                send(handoff.stdin, config["encoded_jit_config"] + "\n")
                if handoff.wait():
                    raise RuntimeError(f"could not deliver the JIT registration to job {job['id']}")
            else:
                send(sb.stdin, config["encoded_jit_config"] + "\n")
        print(f"Job {job['id']}: {arch} VM {sb.object_id}, GitHub runner {runner_id}", flush=True)
        started = time.monotonic()
        assigned = False
        recheck = 0
        while True:
            try:
                exit_code = sb.poll()
                vm_exited = exit_code is not None
                # The shard handoff below needs a short loop; GitHub's view of an assigned job does not.
                if not assigned or vm_exited or time.monotonic() >= recheck:
                    current = gh(f"repos/{repo}/actions/jobs/{job['id']}")
                    recheck = time.monotonic() + assigned_read_interval()
            except transient as error:
                print(f"Observing job {job['id']}: {error}", flush=True)
                time.sleep(10)
                continue
            if current["status"] == "completed":
                # A step left without a conclusion means the runner stopped answering, not that a step failed.
                if (not vm_exited and current.get("conclusion") == "failure"
                        and any(isinstance(step, dict) and step.get("conclusion") is None
                                for step in current.get("steps") or [])):
                    print(f"Job {job['id']}: GitHub lost the runner; the VM says:\n{last_words(sb)}", flush=True)
                break
            if vm_exited:
                raise RuntimeError(f"VM {sb.object_id} exited with status {exit_code} "
                                   f"while GitHub job {job['id']} was {current['status']}")
            if not assigned:
                if current["runner_id"] == runner_id and current["status"] == "in_progress":
                    release = ("touch", "/run/rvisor-ci/assigned")
                    if shards and isinstance(images.get(arch), dict):
                        import live_shards
                        from shard_bench import OwnedGuests
                        fresh = job["status"] != "in_progress"
                        held = waited(current, time.time(), "started_at")
                        left = RELEASE_LIMIT - (0.0 if held == math.inf else max(0.0, held))
                        gave_up = threading.Event()

                        def decide():
                            # None for the native path, or an offer the VM now holds.
                            proposal = live_shards.offer(repo, job, gh)
                            if proposal and not gave_up.is_set() and live_shards.publish_offer(sb, proposal[0], fresh):
                                return proposal

                        def patiently():
                            while True:
                                try:
                                    return decide()
                                except transient as error:
                                    if gave_up.is_set():
                                        raise
                                    print(f"Job {job['id']}: retrying shard preflight: {error}", flush=True)
                                    if gave_up.wait(2):
                                        raise

                        try:
                            if not fresh:
                                # Reattached after a restart: the worker may already run, so nothing is given up.
                                interrupted = sb.exec(
                                    "sh", "-c", 'test "$(readlink "$1/gate/owner")" = restored && ! test -f "$1/result"',
                                    "sh", live_shards.STATE).wait() == 0
                                if interrupted:
                                    response = ("native", "Shard supervisor restarted during this job")
                                else:
                                    candidate, workflow = decide() or (None, None)
                            elif left > 0:
                                candidate, workflow = within(left, patiently) or (None, None)
                            else:
                                print(f"Job {job['id']}: native workflow, first seen over {RELEASE_LIMIT} s after assignment", flush=True)
                        except transient as error:
                            print(f"Job {job['id']}: retrying shard preflight: {error}", flush=True)
                            time.sleep(2)
                            continue
                        except NoAnswer:
                            print(f"Job {job['id']}: native workflow, no shard decision in time", flush=True)
                        except Exception as error:
                            print(f"Job {job['id']}: native workflow after shard preflight: {error}", flush=True)
                        finally:
                            gave_up.set()
                        if candidate:
                            owned = OwnedGuests()
                            worker = ThreadPoolExecutor(max_workers=1)
                        elif fresh:
                            # An offer that reached the VM unacknowledged would cost the job 90 s of waiting for a claim.
                            release = ("sh", "-c", 'rm -f "$1/offer"; touch /run/rvisor-ci/assigned', "sh", live_shards.STATE)
                    if within(RELEASE_ANSWER_LIMIT, lambda: sb.exec(*release, timeout=RELEASE_ANSWER_LIMIT).wait()):
                        raise RuntimeError(f"could not release job {job['id']}")
                    assigned = True
                    held = waited(current, time.time(), "started_at")
                    print(f"Job {job['id']}: released " + (f"{max(0.0, held):.0f} s after assignment" if held < math.inf
                                                           else "after an assignment of unknown time"), flush=True)
                elif time.monotonic() - started > 150:
                    raise RuntimeError(f"runner did not receive job {job['id']}")
            try:
                if candidate and future is None and live_shards.claim(sb):
                    print(f"Job {job['id']}: sharding public {candidate} on {arch}", flush=True)
                    future = worker.submit(live_shards.execute, repo, app, images, arch, candidate, workflow, owned)
                if response is None and future is not None and future.done():
                    try:
                        status, message = "passed", future.result()
                    except modal.exception.NotFoundError as error:
                        status, message = "native", f"Snapshot unavailable: {error}"
                    except Exception as error:
                        status, message = "failed", str(error)
                    response = status, message
                if response is not None:
                    status, message = response
                    live_shards.deliver(sb, status, message, send)
                    print(f"Job {job['id']}: shards {status}: {message[-3000:]}", flush=True)
                    candidate = future = response = None
            except transient as error:
                # Both the claim and result write are idempotent when a remote
                # command completed but the reply was lost. Keep the JIT VM alive.
                print(f"Job {job['id']}: retrying shard handoff: {error}", flush=True)
            time.sleep(3 if candidate or response else 20 if assigned else 2)
    finally:
        if worker is not None:
            owned.cancel()
            worker.shutdown(wait=True, cancel_futures=True)
        # An observation or cleanup failure must retain its original diagnostic.
        # A busy JIT registration disappears once GitHub closes the assignment.
        if not vm_exited:
            try:
                sb.terminate()
            except Exception as error:
                print(f"VM cleanup for {name}: {error}", flush=True)
        if runner_id is not None:
            path = f"repos/{repo}/actions/runners/{runner_id}"
            try:
                runner = gh(path, missing_ok=True)
                if runner and not runner["busy"]:
                    gh(path, method="DELETE", missing_ok=True)
            except RuntimeError as error:
                print(f"Registration cleanup for {name}: {error}", flush=True)


def authorized(repo, run, default_modal):
    # Workflow content and jobs are supplied by the PR author. Read the opt-in
    # from GitHub's repository/PR records independently before allocating a VM.
    event = run["event"]
    if event == "workflow_dispatch":
        return True  # GitHub requires repository write access to dispatch a workflow.
    if event == "push":
        return default_modal and run["head_branch"] == "main"
    if event == "merge_group":
        return default_modal
    if event != "pull_request":
        return False
    if default_modal:
        return True
    prs = run["pull_requests"]
    if not prs and run.get("head_repository"):
        head = run["head_repository"]["owner"]["login"] + ":" + run["head_branch"]
        prs = gh(f"repos/{repo}/pulls?" + urlencode({"state": "open", "head": head}))
    for item in prs:
        pr = gh(f"repos/{repo}/pulls/{item['number']}")
        if (pr["state"] == "open" and pr["head"]["sha"] == run["head_sha"]
                and pr["base"]["repo"]["full_name"] == repo
                and any(v["name"] == "ci:modal" for v in pr["labels"])):
            return True
    return False


def settled(result):
    # Once both Linux jobs have left the gate, one queued for this coordinator stays queued
    # until a runner from here takes it or the run ends. A running job names its runner.
    return (result["total_count"] == len(result["jobs"])
            and all(j["status"] != "in_progress" or j.get("runner_name") for j in result["jobs"])
            and all(sum(j["name"] == f"Linux ({arch})" and j["status"] in ("queued", "in_progress", "completed")
                        for j in result["jobs"]) == 1 for arch in ARCHES))


def queued(repo, run_id, workflow_id, seen=None):
    seen = {} if seen is None else seen
    if run_id:
        runs = [gh(f"repos/{repo}/actions/runs/{run_id}")]
        if runs[0]["workflow_id"] != workflow_id:
            raise ValueError(f"run {run_id} does not belong to ci.yml")
    else:
        # A concurrency-pending workflow may already have real queued jobs.
        # During pagination or a transition the same run can appear more than once.
        by_id = {}
        listing = f"repos/{repo}/actions/workflows/{workflow_id}/runs?"
        # The listings by status have left out runs whose jobs were waiting, while the plain
        # listing held them: its first page is read as well, for runs in the same three states.
        for status in (*ACTIVE, None):
            page = 1
            while True:
                batch = gh(f"{listing}{f'status={status}&' if status else ''}per_page=100&page={page}")["workflow_runs"]
                for run in batch:
                    previous = by_id.get(run["id"])
                    if (status or run["status"] in ACTIVE) and (previous is None or run["run_attempt"] >= previous["run_attempt"]):
                        by_id[run["id"]] = run
                if len(batch) < 100 or not status:
                    break
                page += 1
        runs = list(by_id.values())
    jobs = []
    if runs and any(run["status"] != "completed" for run in runs):
        setting = gh(f"repos/{repo}/actions/variables/RVISOR_CI_PROVIDER", missing_ok=True)
        default_modal = bool(setting and setting["value"] == "modal")
    for stem in seen.keys() - {f"rvisor-modal-{run['id']}-{run['run_attempt']}" for run in runs}:
        del seen[stem]
    for run in runs:
        if run["status"] == "completed":
            continue
        stem = f"rvisor-modal-{run['id']}-{run['run_attempt']}"
        result = seen.get(stem)
        if result is None:
            result = gh(f"repos/{repo}/actions/runs/{run['id']}/attempts/{run['run_attempt']}/jobs?per_page=100")
            if settled(result):
                seen[stem] = result
        if result["total_count"] > len(result["jobs"]):
            continue  # The known CI matrix fits on one page; never authorize an ambiguous selector.
        for arch in ARCHES:
            label = f"{stem}-{arch}"
            matches = [j for j in result["jobs"] if label in j["labels"]]
            if len(matches) != 1:
                continue
            job = matches[0]
            ours = job["status"] == "in_progress" and job.get("runner_name") == f"rvisor-modal-{job['id']}"
            if ((job["status"] == "queued" or ours) and job["name"] == f"Linux ({arch})"
                    and job["labels"] == [label] and authorized(repo, run, default_modal)):
                # The branch name counts only in this repository: a fork can name a branch anything.
                merge_queue = run["event"] == "merge_group" or (
                    (run.get("head_branch") or "").startswith("trunk-merge/")
                    and (run.get("head_repository") or {}).get("full_name") == repo)
                jobs.append(({**job, "merge_queue": merge_queue}, arch, label))
    return jobs, runs[0]["conclusion"] if run_id and runs[0]["status"] == "completed" else None


def waited(job, now, since="created_at"):
    # Seconds since GitHub created the job, or gave it to its runner. A job without the time has waited longest.
    try:
        return now - calendar.timegm(time.strptime(job[since], "%Y-%m-%dT%H:%M:%SZ"))
    except (KeyError, TypeError, ValueError):
        return math.inf


def load_images(path):
    with path.open() as manifest:
        images = json.load(manifest)
        version = os.fstat(manifest.fileno()).st_mtime_ns
    if not isinstance(images, dict) or set(images) != set(ARCHES):
        raise ValueError("expected one runner template per native architecture")
    for template in images.values():
        if isinstance(template, str) and re.fullmatch(r"im-[A-Za-z0-9]+", template):
            continue
        if not (isinstance(template, dict) and re.fullmatch(r"im-[A-Za-z0-9]+", template.get("filesystem", ""))
                and re.fullmatch(r"sn-[A-Za-z0-9]+", template.get("memory", ""))
                and re.fullmatch("[0-9a-f]{40}", template.get("base", ""))):
            raise ValueError("invalid runner snapshot manifest")
    return version, images


def refresh_images(path, version, images):
    try:
        if path.stat().st_mtime_ns != version:
            return load_images(path)
    except (OSError, TypeError, ValueError) as error:
        print(f"Keeping the last valid runner manifest: {error}", flush=True)
    return version, images


def serve(args, app):
    global serving
    version, images = load_images(args.images)
    heartbeat = None
    if args.heartbeat:
        from heartbeat import CoordinatorHeartbeat
        heartbeat = CoordinatorHeartbeat(args.repo)
    workflow_id = None
    memory_arches = {"auto": {"x86_64"}, "memory": set(ARCHES), "filesystem": set()}[args.restore]
    with ThreadPoolExecutor(max_workers=args.max_runners) as pool:
        active = {}
        failures = {}
        seen = {}
        while True:
            for job_id, future in list(active.items()):
                if future.done():
                    try:
                        future.result()
                    except Exception as error:
                        count = failures.get(job_id, (0, 0))[0] + 1
                        failures[job_id] = count, time.monotonic() + 15 * count
                        print(f"Job {job_id}, provisioning attempt {count}: {error}", flush=True)
                        if args.run and count >= 3:
                            raise
                    del active[job_id]
                    for stem, result in list(seen.items()):
                        if any(j["id"] == job_id for j in result["jobs"]):
                            del seen[stem]
            serving = len(active)
            if len(active) >= args.max_runners and not heartbeat:
                time.sleep(10)
                continue
            try:
                # Asked here so a coordinator started while GitHub refuses calls waits like any other scan.
                workflow_id = workflow_id or gh(f"repos/{args.repo}/actions/workflows/ci.yml")["id"]
                jobs, conclusion = queued(args.repo, args.run, workflow_id, seen)
            except GitHubUnavailable as error:
                print(error, flush=True)
                time.sleep(15)
                continue
            if conclusion and not active:
                if conclusion != "success":
                    raise SystemExit(f"GitHub run {args.run}: {conclusion}")
                return
            pending = {j["id"] for j, _, _ in jobs} | active.keys()
            failures = {key: value for key, value in failures.items() if key in pending}
            if jobs or heartbeat:
                version, images = refresh_images(args.images, version, images)
            if heartbeat:
                try:
                    if args.images.stat().st_mtime_ns == version:
                        heartbeat.poll_succeeded(args.images)
                except OSError as error:
                    print(f"Waiting for the runner manifest to publish a heartbeat: {error}", flush=True)
            now = time.time()

            # A job already on a runner from here is reattached before queued work takes the slots.
            # Then merge queue entries, then the rest, oldest first in each; GitHub lists the newest run first.
            def order(offer):
                job, wait = offer[0], waited(offer[0], now)
                return job["status"] != "in_progress", not (job.get("merge_queue") or wait >= ORDINARY_WAIT_LIMIT), -wait

            for job, arch, label in sorted(jobs, key=order):
                count, next_attempt = failures.get(job["id"], (0, 0))
                if count >= 3 or time.monotonic() < next_attempt:
                    continue
                if job["id"] not in active and len(active) < args.max_runners:
                    if job["status"] == "queued":
                        kind = "merge queue" if job.get("merge_queue") else "ordinary"
                        # This clock may be behind GitHub's by a little.
                        print(f"Job {job['id']}: {kind} job waited {max(0.0, waited(job, now)):.0f} s for a slot", flush=True)
                    active[job["id"]] = pool.submit(provision, args.repo, app, images, job, arch, label, arch in memory_arches, args.shards)
            time.sleep(10)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("action", choices=["prepare", "serve"])
    p.add_argument("--images", required=True, type=Path)
    restore = p.add_mutually_exclusive_group()
    restore.add_argument("--restore", choices=("auto", "memory", "filesystem"), default="auto",
                         help="auto uses memory for warm x86 and filesystem for Arm")
    restore.add_argument("--memory", dest="restore", action="store_const", const="memory",
                         help="use memory on both architectures (alias for --restore memory)")
    p.add_argument("--app", default="rvisor-ci-runners")
    p.add_argument("--repo", default="motivic-ai/rvisor")
    p.add_argument("--run", type=int, help="serve only this CI run and exit when it finishes")
    p.add_argument("--heartbeat", action="store_true",
                   help="publish availability for default routing after successful global queue scans")
    p.add_argument("--shards", action="store_true",
                   help="offer eight restored workspace partitions and six gate VMs per eligible architecture")
    p.add_argument("--max-runners", type=int, default=2)
    args = p.parse_args()
    if args.heartbeat and (args.action != "serve" or args.run is not None):
        p.error("--heartbeat requires a repository-wide serve")
    if args.max_runners < 1:
        p.error("--max-runners must be positive")
    app = modal.App.lookup(args.app, create_if_missing=True)
    (prepare if args.action == "prepare" else serve)(args, app)


if __name__ == "__main__":
    main()
