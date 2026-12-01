#!/usr/bin/env python3
"""Run the data workloads from one host against a Raft group on others, killing the leader once.

    python3 crates/rvisor-infra-data/workloads/cross_host_run.py \\
        --node user@n1=10.0.0.1 --node user@n2=10.0.0.2 --node user@n3=10.0.0.3 \\
        --client user@c1 --node-bin /path/to/rvisor-infra-data --src /path/to/checkout

Each `--node` is `SSH_DEST=ADDRESS`: where to ssh, and the address the other hosts reach that
node at. `--node-bin` is the service binary on every node host; `--src` is a checkout of this
repository on the client host. Needs non-interactive ssh to every host and `python3` there.

Every remote process runs under a fresh directory below `--work-dir`, with its pid recorded, and
is stopped by that pid, also when the run fails or is interrupted. Node state directories are removed at the end; the client's directory,
with the histories, is kept and printed. Exit status: that of `data_workloads run` (0 clean,
1 violation, 3 incomplete), or 2 when the run itself could not be carried out.
"""

from __future__ import annotations

import argparse
import secrets
import subprocess
import sys
import time

_PROBE = """
import sys
from data_workloads.rvisor_adapter import RvisorAdapter
for i, addr in enumerate(sys.argv[1:]):
    try:
        a = RvisorAdapter([addr], namespace="cross-host-probe", open_timeout=3.0, timeout=3.0)
    except Exception:
        continue
    try:
        a.open_counter("leader-probe").get()
        print(i)
        break
    except Exception:
        pass
    finally:
        a.close()
"""

_FREE_PORTS = """
import socket, sys
socks = [socket.socket() for _ in range(2)]
for s in socks:
    s.bind((sys.argv[1], 0))
print(*(s.getsockname()[1] for s in socks))
"""


def ssh(dest: str, command: str, *, stdin: str | None = None, timeout: float = 120.0, check: bool = True) -> str:
    proc = subprocess.run(
        ["ssh", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=30", dest, command],
        capture_output=True, text=True, timeout=timeout, input=stdin,
    )
    if check and proc.returncode != 0:
        raise RuntimeError(f"{dest}: exit {proc.returncode}: {command[:100]}\n{proc.stdout}{proc.stderr}")
    return proc.stdout.strip()


def log(*parts: object) -> None:
    print(time.strftime("%H:%M:%S"), *parts, flush=True)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--node", action="append", required=True, metavar="SSH_DEST=ADDRESS")
    ap.add_argument("--client", required=True, metavar="SSH_DEST")
    ap.add_argument("--node-bin", required=True)
    ap.add_argument("--src", required=True)
    ap.add_argument("--work-dir", default=".", help="on every host, relative to the login directory")
    ap.add_argument("--workloads", default="all")
    ap.add_argument("--clients", type=int, default=4)
    ap.add_argument("--kill-after", type=float, default=120.0, help="seconds of load before the leader is killed")
    ap.add_argument("--after-kill", type=float, default=180.0, help="seconds of load after it")
    ap.add_argument("--drain-timeout", type=float, default=60.0)
    ap.add_argument("--durability", default="fdatasync")
    args = ap.parse_args()

    nodes = [tuple(spec.split("=", 1)) for spec in args.node]
    if len(nodes) < 3 or any(len(n) != 2 for n in nodes):
        ap.error("give at least three --node SSH_DEST=ADDRESS")
    run_dir = f"{args.work_dir}/data-workloads-run-{secrets.token_hex(4)}"
    env = (
        f"cd {args.src} && PYTHONDONTWRITEBYTECODE=1 "
        "PYTHONPATH=crates/rvisor-infra-data/workloads:python/src"
    )

    ports = [[int(p) for p in ssh(dest, "python3 - " + addr, stdin=_FREE_PORTS).split()] for dest, addr in nodes]
    client_addrs = [f"{addr}:{ports[i][0]}" for i, (_, addr) in enumerate(nodes)]
    raft_addrs = [f"{addr}:{ports[i][1]}" for i, (_, addr) in enumerate(nodes)]

    def leader() -> int:
        out = ssh(args.client, f"{env} python3 - {' '.join(client_addrs)}", stdin=_PROBE, timeout=180.0)
        if not out:
            raise RuntimeError("no node answered as leader")
        return int(out)

    pids: dict[int, int] = {}
    client_pid = None
    try:
        for i, (dest, _) in enumerate(nodes):
            peers = " ".join(
                f"--raft-peer {j + 1}={raft_addrs[j]},{client_addrs[j]}" for j in range(len(nodes)) if j != i
            )
            pids[i] = int(ssh(dest, (
                f"mkdir -p {run_dir}/node-{i + 1} && cd {run_dir}/node-{i + 1} && "
                f"(setsid nohup {args.node_bin} --node-id {i + 1} --state-dir state "
                f"--durability {args.durability} --listen {client_addrs[i]} --raft-listen {raft_addrs[i]} "
                f"{peers} > stdout.log 2> stderr.log < /dev/null & echo $! > pid) && sleep 0.5 && cat pid"
            )))
        log(f"{len(nodes)} nodes started; leader is node {leader() + 1}")

        out = ssh(args.client, f"mkdir -p {run_dir}/client && cd {run_dir}/client && pwd")
        duration = args.kill_after + args.after_kill
        # setsid makes the shell a group leader, so the group can be stopped by this one pid.
        client_pid = int(ssh(args.client, (
            f"setsid nohup sh -c '{env} python3 -m data_workloads run --adapter rvisor "
            f"--urls {','.join(client_addrs)} --workloads {args.workloads} --parallel-workloads "
            f"--clients {args.clients} --duration {duration} --post-mark-duration {args.after_kill} "
            f"--queue-visibility-timeout 2 --ring-cursor-mode both --drain-timeout {args.drain_timeout} "
            f"--mark-file {out}/mark --out-dir {out}/hist > {out}/run.stdout 2> {out}/run.stderr; "
            f"echo $? > {out}/run.exit' > /dev/null 2>&1 < /dev/null & echo $!"
        )))
        log(f"workloads started on the client host; {args.kill_after:g}s until the leader is killed")
        time.sleep(args.kill_after)

        victim = leader()
        ssh(nodes[victim][0], f"kill -9 {pids.pop(victim)}")
        ssh(args.client, f"touch {out}/mark")
        log(f"killed the leader, node {victim + 1}, and wrote the mark")

        deadline = time.monotonic() + args.after_kill + 1800.0 + 300.0
        while ssh(args.client, f"kill -0 {client_pid} 2>/dev/null && echo run || echo done") == "run":
            if time.monotonic() > deadline:
                raise RuntimeError("the workload run did not finish")
            time.sleep(5.0)
        client_pid = None
        status = int(ssh(args.client, f"cat {out}/run.exit"))
        log(f"workloads finished with exit status {status}; leader is now node {leader() + 1}")
        print(ssh(args.client, f"grep -h '^RESULT' {out}/run.stdout; grep -h '^incomplete' {out}/run.stderr; true"))
        print(f"histories and summary.json: {out}/hist on the client host")
        return status
    except (RuntimeError, subprocess.TimeoutExpired, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    finally:
        cleanup = [(nodes[i][0], f"kill {pid} 2>/dev/null; sleep 1; kill -0 {pid} 2>/dev/null && kill -9 {pid}") for i, pid in pids.items()]
        if client_pid is not None:
            cleanup.append((args.client, f"kill -- -{client_pid}"))
        cleanup += [(dest, f"rm -rf {run_dir}/node-{i + 1}/state") for i, (dest, _) in enumerate(nodes)]
        for dest, command in cleanup:
            try:
                ssh(dest, command, check=False)
            except subprocess.TimeoutExpired:
                print(f"error: cleanup timed out on {dest}: {command}", file=sys.stderr)


if __name__ == "__main__":
    raise SystemExit(main())
