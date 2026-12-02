#!/usr/bin/env python3
"""Run the data workloads from one host against a Raft group on others, killing the leader once.

    python3 crates/rvisor-infra-data/workloads/cross_host_run.py \\
        --node user@n1=10.0.0.1 --node user@n2=10.0.0.2 --node user@n3=10.0.0.3 \\
        --client user@c1 --node-bin /path/to/rvisor-infra-data --src /path/to/checkout

Each `--node` is `SSH_DEST=ADDRESS`: where to ssh, and the IPv4 address the other hosts reach that
node at. `--node-bin` is the service binary on every node host; `--src` is a checkout of this
repository on the client host. Every host is Linux with `python3`, reached by non-interactive ssh.

Every remote process is started in its own directory below a fresh run directory under
`--work-dir`, with its pid and start time recorded there, and is stopped through that record,
also when the run fails or this script is interrupted or sent SIGTERM. Afterwards each node's
directory keeps `pid`, `stdout.log`, `stderr.log` and, unless it was killed, `exit` (its `state`
is removed), and the client's keeps those, `mark`, the histories and `summary.json`.

Exit status: that of `data_workloads run` (0 clean, 1 violation, 3 incomplete) when the run
happened as described: every node up, the leader killed, every workload with acknowledged
operations before the kill and, in a clean run, after it. Otherwise 2.
"""

from __future__ import annotations

import argparse
import json
import math
import secrets
import shlex
import signal
import subprocess
import sys
import time

# Runs on a remote host as `python3 - REQUEST`. A process is named by the directory it was started
# in, and is signalled only while /proc shows the start time recorded with its pid.
_REMOTE = r"""
import json, os, shutil, signal, socket, subprocess, sys, time

req = json.loads(sys.argv[1])
op, d = req["op"], req.get("dir", "")

# Outlives SIGTERM until its child has exited, so that "not running" covers both.
WRAP = '''
import signal, subprocess, sys
signal.signal(signal.SIGTERM, lambda *_: None)
rc = subprocess.call(sys.argv[1:])
with open("exit", "w") as f:
    f.write(str(rc))
'''

def start_time(pid):
    try:
        with open(f"/proc/{pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
    except OSError:
        return None
    return None if fields[0] == "Z" else fields[19]

def running():
    try:
        with open(os.path.join(d, "pid")) as f:
            pid, started = f.read().split()
        pid = int(pid)
    except (OSError, ValueError):
        return None
    return pid if pid > 1 and start_time(pid) == started else None

def tail(name):
    try:
        with open(os.path.join(d, name), errors="replace") as f:
            return f.read()[-2000:]
    except OSError:
        return ""

if op == "init":
    socks = [socket.socket() for _ in range(2 if "addr" in req else 0)]
    for s in socks:
        s.bind((req["addr"], 0))
    paths = [os.path.abspath(os.path.expanduser(p)) for p in req["paths"]]
    print(json.dumps({"paths": paths, "ports": [s.getsockname()[1] for s in socks]}))
elif op == "start":
    os.makedirs(d)
    with open(os.path.join(d, "stdout.log"), "wb") as out, open(os.path.join(d, "stderr.log"), "wb") as err:
        p = subprocess.Popen(
            [sys.executable, "-c", WRAP, *req["argv"]], cwd=d, env={**os.environ, **req.get("env", {})},
            stdin=subprocess.DEVNULL, stdout=out, stderr=err, start_new_session=True,
        )
    with open(os.path.join(d, "pid"), "w") as f:
        f.write(f"{p.pid} {start_time(p.pid)}")
elif op == "state":
    # The wrapper writes `exit` before it ends, so look at the process first.
    alive = running() is not None
    status = tail("exit")
    print(json.dumps({"alive": alive, "exit": int(status) if status else None, "stderr": tail("stderr.log")}))
elif op == "stop":
    if req.get("must_run") and running() is None:
        sys.exit(f"{d}: not running")
    for sig in req["signals"]:
        pid = running()
        if pid is None:
            break
        try:
            os.killpg(pid, getattr(signal, sig))
        except ProcessLookupError:
            break
        for _ in range(30):
            if running() is None:
                break
            time.sleep(0.1)
    if running() is not None:
        sys.exit(f"{d}: still running")
    if req.get("rm_state"):
        shutil.rmtree(os.path.join(d, "state"), ignore_errors=True)
elif op == "touch":
    open(req["path"], "w").close()
elif op == "read":
    with open(req["path"], errors="replace") as f:
        sys.stdout.write(f.read())
else:
    sys.dont_write_bytecode = True
    sys.path[:0] = req["pythonpath"]
    if op == "workloads":
        from data_workloads import ALL_WORKLOADS, COMPARABLE_WORKLOADS
        print(json.dumps({"all": list(ALL_WORKLOADS), "comparable": list(COMPARABLE_WORKLOADS)}))
    elif op == "leaders":
        from data_workloads.rvisor_adapter import RvisorAdapter
        deadline = time.monotonic() + req["wait_s"]
        while True:
            up = []
            for i, addr in enumerate(req["addrs"]):
                try:
                    a = RvisorAdapter([addr], namespace="cross-host-probe", open_timeout=0.0, timeout=3.0)
                except Exception:
                    continue
                try:
                    a.open_counter("leader-probe").get()
                    up.append(i)
                except Exception:
                    pass
                finally:
                    a.close()
            if len(up) == 1 or time.monotonic() > deadline:
                break
            time.sleep(0.2)
        print(json.dumps(up))
    else:
        sys.exit(f"unknown op {op}")
"""

_DURATION_SLACK_S = 300.0


class Failed(Exception):
    """The run could not be carried out as described."""


def remote(dest: str, *, timeout: float = 120.0, **req: object) -> str:
    proc = subprocess.run(
        ["ssh", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=30", "--", dest,
         "python3 - " + shlex.quote(json.dumps(req))],
        input=_REMOTE, capture_output=True, text=True, timeout=timeout, start_new_session=True,
    )
    if proc.returncode != 0:
        raise Failed(f"{req['op']} on {dest}: exit {proc.returncode}\n{proc.stdout}{proc.stderr}")
    return proc.stdout.strip()


def log(*parts: object) -> None:
    print(time.strftime("%H:%M:%S"), *parts, flush=True)


def run(args: argparse.Namespace, nodes: list[tuple[str, str]], started: list[tuple[str, str]]) -> int:
    run_name = f"data-workloads-run-{secrets.token_hex(4)}"
    dirs, bins, client_addrs, raft_addrs = [], [], [], []
    for i, (dest, addr) in enumerate(nodes):
        info = json.loads(remote(dest, op="init", addr=addr, paths=[args.work_dir, args.node_bin]))
        dirs.append(f"{info['paths'][0]}/{run_name}/node-{i + 1}")
        bins.append(info["paths"][1])
        client_addrs.append(f"{addr}:{info['ports'][0]}")
        raft_addrs.append(f"{addr}:{info['ports'][1]}")
    work_dir, src = json.loads(remote(args.client, op="init", paths=[args.work_dir, args.src]))["paths"]
    client_dir = f"{work_dir}/{run_name}/client"
    pythonpath = [f"{src}/crates/rvisor-infra-data/workloads", f"{src}/python/src"]
    known = json.loads(remote(args.client, op="workloads", pythonpath=pythonpath))
    workloads = known.get(args.workloads) or args.workloads.split(",")
    unknown = sorted(set(workloads) - set(known["all"]))
    if unknown:
        raise Failed(f"unknown workloads: {', '.join(unknown)}")

    def state(dest: str, d: str, what: str, *, must_run: bool) -> dict:
        s = json.loads(remote(dest, op="state", dir=d))
        if must_run and not s["alive"]:
            raise Failed(f"{what} is not running (exit status {s['exit']}):\n{s['stderr']}")
        return s

    def nodes_running(indices: list[int]) -> None:
        for i in indices:
            state(nodes[i][0], dirs[i], f"node {i + 1}", must_run=True)

    def leader() -> int:
        up = json.loads(remote(
            args.client, timeout=180.0, op="leaders", pythonpath=pythonpath, addrs=client_addrs, wait_s=60.0,
        ))
        if len(up) != 1:
            raise Failed(f"{len(up)} nodes answered as leader")
        return up[0]

    everyone = list(range(len(nodes)))
    for i in everyone:
        peers = [
            arg for j in everyone if j != i for arg in ("--raft-peer", f"{j + 1}={raft_addrs[j]},{client_addrs[j]}")
        ]
        started.append((nodes[i][0], dirs[i]))
        remote(nodes[i][0], op="start", dir=dirs[i], argv=[
            bins[i], "--node-id", str(i + 1), "--state-dir", "state", "--durability", args.durability,
            "--listen", client_addrs[i], "--raft-listen", raft_addrs[i], *peers,
        ])
    time.sleep(1.0)
    nodes_running(everyone)
    log(f"{len(nodes)} nodes started; leader is node {leader() + 1}")

    started.append((args.client, client_dir))
    remote(
        args.client, op="start", dir=client_dir,
        env={"PYTHONPATH": ":".join(pythonpath), "PYTHONDONTWRITEBYTECODE": "1"},
        argv=[
            "python3", "-m", "data_workloads", "run", "--adapter", "rvisor", "--urls", ",".join(client_addrs),
            "--workloads", ",".join(workloads), "--parallel-workloads", "--clients", str(args.clients),
            # The mark ends the run; the duration only bounds a run whose mark never comes.
            "--duration", str(args.kill_after + args.after_kill + _DURATION_SLACK_S),
            "--post-mark-duration", str(args.after_kill),
            "--queue-visibility-timeout", "2", "--queue-ack", args.queue_ack, "--ring-cursor-mode", "both",
            "--drain-timeout", str(args.drain_timeout), "--mark-file", "mark", "--out-dir", "hist",
        ],
    )
    log(f"workloads started on the client host; {args.kill_after:g}s until the leader is killed")
    time.sleep(args.kill_after)

    state(args.client, client_dir, "the workload run", must_run=True)
    nodes_running(everyone)
    victim = leader()
    remote(nodes[victim][0], op="stop", dir=dirs[victim], signals=["SIGKILL"], must_run=True)
    remote(args.client, op="touch", path=f"{client_dir}/mark")
    log(f"killed the leader, node {victim + 1}, and wrote the mark")

    deadline = time.monotonic() + args.after_kill + 1800.0 + 300.0
    while (client := state(args.client, client_dir, "", must_run=False))["alive"]:
        if time.monotonic() > deadline:
            raise Failed("the workload run did not finish")
        time.sleep(2.0)
    status = client["exit"]
    stdout = remote(args.client, op="read", path=f"{client_dir}/stdout.log")
    stderr = remote(args.client, op="read", path=f"{client_dir}/stderr.log")
    print("\n".join(
        [line for line in stdout.splitlines() if line.startswith("RESULT")]
        + [line for line in stderr.splitlines() if line.startswith("incomplete")]
    ))
    print(f"histories and summary.json: {client_dir}/hist on the client host")
    if status not in (0, 1, 3):
        raise Failed(f"the workload run ended with exit status {status}:\n{stderr[-2000:]}")
    try:
        rows = json.loads(remote(args.client, op="read", path=f"{client_dir}/hist/summary.json"))["workloads"]
    except (Failed, ValueError, KeyError) as exc:
        raise Failed(f"exit status {status} without a summary: {exc}\n{stderr[-2000:]}") from exc
    # A run with a violation or an incomplete workload may have nothing acknowledged after the kill.
    for name in workloads:
        row = rows.get(name, {})
        if not (row.get("ok_before_mark", 0) > 0 and (status != 0 or row.get("ok_after_mark", 0) > 0)):
            raise Failed(f"{name} has no acknowledged operation on both sides of the leader kill")
    try:
        after = f"leader is now node {leader() + 1}"
    except Failed as exc:
        after = f"no single leader afterwards ({exc})"
    log(f"workloads finished with exit status {status}; {after}")
    return status


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--node", action="append", required=True, metavar="SSH_DEST=ADDRESS")
    ap.add_argument("--client", required=True, metavar="SSH_DEST")
    ap.add_argument("--node-bin", required=True)
    ap.add_argument("--src", required=True)
    ap.add_argument("--work-dir", default=".", help="on every host; a relative path starts at the login directory")
    ap.add_argument("--workloads", default="all")
    ap.add_argument("--queue-ack", choices=("explicit", "auto"), default="explicit",
                    help="claim then acknowledge, or remove in one call")
    ap.add_argument("--clients", type=int, default=4)
    ap.add_argument("--kill-after", type=float, default=120.0, help="seconds of load before the leader is killed")
    ap.add_argument("--after-kill", type=float, default=180.0, help="seconds of load after it")
    ap.add_argument("--drain-timeout", type=float, default=60.0)
    ap.add_argument("--durability", default="fdatasync")
    args = ap.parse_args()

    nodes = [tuple(spec.partition("=")[::2]) for spec in args.node]
    if len(nodes) < 3:
        ap.error("give at least three --node SSH_DEST=ADDRESS")
    for dest, addr in nodes:
        if not dest or not addr or ":" in addr:
            ap.error("--node is SSH_DEST=ADDRESS with an IPv4 address")
    if any(d.startswith("-") for d in [args.client, *(dest for dest, _ in nodes)]):
        ap.error("an ssh destination cannot start with '-'")
    if not (args.client and args.work_dir and args.src and args.node_bin and args.workloads and args.durability):
        ap.error("--client, --work-dir, --src, --node-bin, --workloads and --durability cannot be empty")
    for flag in ("kill_after", "after_kill", "drain_timeout"):
        if not (math.isfinite(getattr(args, flag)) and getattr(args, flag) > 0.0):
            ap.error(f"--{flag.replace('_', '-')} must be > 0")
    if args.clients < 1:
        ap.error("--clients must be >= 1")

    def on_sigterm(*_: object) -> None:
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, on_sigterm)
    started: list[tuple[str, str]] = []
    try:
        return run(args, nodes, started)
    except KeyboardInterrupt:
        print("error: interrupted", file=sys.stderr)
        return 2
    except Exception as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    finally:
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        for dest, d in reversed(started):
            try:
                remote(dest, op="stop", dir=d, signals=["SIGTERM", "SIGKILL"], rm_state=True)
            except Exception as exc:
                print(f"error: cleanup of {d} on {dest}: {exc}", file=sys.stderr)


if __name__ == "__main__":
    raise SystemExit(main())
