"""Measure a live Python sandbox's own Linux cgroup during a durable fork checkpoint.

Run on the worker with its client environment loaded and PYTHONPATH=python/src.
Pass --cgroup-root matching the worker and --image naming a Python 3 image.
Each JSON line is one checkpoint; --samples also saves the timestamped observations.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import threading
import time

from rvisor import Client, Sandbox


GUEST = """
import hashlib, os, sys
payload = os.urandom(int(sys.argv[1]) * 1024 * 1024)
secret = os.urandom(32)
for line in sys.stdin.buffer:
    nonce = line.strip()
    print(nonce.decode(), hashlib.sha256(secret).hexdigest(), hashlib.sha256(payload).hexdigest(), flush=True)
"""


def proof(sandbox, nonce):
    with sandbox.attach() as console:
        console.send_stdin(nonce + b"\n")
        data = b""
        while not any(line.startswith(nonce + b" ") for line in data.splitlines(keepends=True) if line.endswith(b"\n")):
            chunk = console.recv()
            if isinstance(chunk, bytes):
                data += chunk
            elif type(chunk).__name__ == "ConsoleExit":
                raise RuntimeError(f"guest exited before proof: {chunk!r}")
        token, secret, payload = next(line.split() for line in data.splitlines() if line.startswith(nonce + b" "))
        assert token == nonce and len(secret) == len(payload) == 64
        return secret, payload


def stop(sandbox):
    sandbox.terminate(grace_ms=0)
    sandbox.wait(timeout=10, poll_interval=.02)


def measure(client, args, mib, rep):
    sandbox = Sandbox.create(client=client, image=args.image, argv=[
        args.python, "-u", "-c", GUEST, str(mib)], tty=False, cpu_millis=1000,
        memory_mib=args.memory_mib, wait_ready=True)
    clone = snapshot = None
    try:
        nonce = secrets.token_hex(12).encode()
        expected = proof(sandbox, nonce)
        if mib == 0:
            assert expected[1] == hashlib.sha256(b"").hexdigest().encode()
        shard, seq = sandbox.id.split(":")
        group, = args.cgroup_root.glob(f"job-{shard}-{seq}-*-*")
        pids = {pid for procs in group.rglob("cgroup.procs") for pid in procs.read_text().split()}
        processes = [Path("/proc") / pid for pid in pids]
        def is_warden(proc):
            status = (proc/"status").read_text().splitlines()
            parent = next(line.split()[1] for line in status if line.startswith("PPid:"))
            return parent not in pids and (proc/"comm").read_text().strip() == "rvisor-warden"
        warden, = [proc for proc in processes if is_warden(proc)]
        status_keys = {"VmRSS:", "VmHWM:", "RssAnon:", "RssShmem:", "RssFile:"}
        stat_keys = {"anon", "file", "shmem", "kernel"}
        start_ns = time.monotonic_ns()

        def sample():
            status = {parts[0][:-1]: int(parts[1])*1024 for parts in
                      (line.split() for line in (warden/"status").read_text().splitlines())
                      if parts and parts[0] in status_keys}
            stat = {k: int(v) for k, v in (line.split() for line in
                    (group/"memory.stat").read_text().splitlines()) if k in stat_keys}
            return dict(us=(time.monotonic_ns()-start_ns)//1000, **status, **stat,
                        current=int((group/"memory.current").read_text()),
                        peak=int((group/"memory.peak").read_text()),
                        cpu_us=int((group/"cpu.stat").read_text().split("usage_usec ")[1].split()[0]))

        samples = []
        done = threading.Event()

        def observe():
            while not done.is_set():
                samples.append(sample())
                done.wait(.002)

        observer = threading.Thread(target=observe)
        time.sleep(.12)
        before = sample()
        observer.start()
        try:
            snapshot = sandbox.snapshot(mode="fork")
            end = sample()
        finally:
            done.set()
            observer.join()
        time.sleep(.25)
        after = sample()
        stop(sandbox)
        sandbox = None
        clone = Sandbox.clone(snapshot, client=client, wait_ready=True)
        assert proof(clone, secrets.token_hex(12).encode()) == expected
        row = dict(payload_mib=mib, repeat=rep, label=args.label, verified=True,
                   before=before, end=end, after=after,
                   sample_peak=max([before, end, *samples], key=lambda x: x["current"]),
                   samples=len(samples))
        if args.samples:
            with args.samples.open("a") as out:
                print(json.dumps(dict(payload_mib=mib, repeat=rep, label=args.label,
                                      observations=samples)), file=out)
        print(json.dumps(row), flush=True)
    finally:
        for item in (clone, sandbox):
            if item:
                stop(item)
        if snapshot:
            client.delete_snapshot(snapshot.snapshot_id)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cgroup-root", type=Path, required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--python", default="/usr/local/bin/python3")
    parser.add_argument("--payload-mib", nargs="+", type=int, default=[0, 32, 96])
    parser.add_argument("--memory-mib", type=int, default=768)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--label", default="warden")
    parser.add_argument("--samples", type=Path)
    args = parser.parse_args()
    client = Client(os.environ["RVISOR_API_URL"])
    for rep in range(args.repeat):
        for mib in args.payload_mib:
            measure(client, args, mib, rep)


if __name__ == "__main__":
    main()
