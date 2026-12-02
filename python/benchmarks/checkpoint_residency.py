"""Measure a live Python sandbox's own Linux cgroup during a durable fork checkpoint.

Run on the worker with its client environment loaded and PYTHONPATH=python/src.
Pass --cgroup-root matching the worker and --image naming a Python 3 image.
Each JSON line is one checkpoint; --samples also saves the timestamped observations.
--summarize FILE... prints saved JSON lines as a table instead of measuring.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import statistics
import threading
import time

from rvisor import Client, Sandbox
from rvisor.ids import parse_job_id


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
        shard, seq = parse_job_id(sandbox.id)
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


COLUMNS = (
    ("ready_MiB", lambda r: r["before"]["current"] / 2**20),
    ("peak_before_MiB", lambda r: r["before"]["peak"] / 2**20),
    ("peak_MiB", lambda r: r["end"]["peak"] / 2**20),
    ("after_MiB", lambda r: r["after"]["current"] / 2**20),
    ("after_anon_MiB", lambda r: r["after"]["anon"] / 2**20),
    ("after_shmem_MiB", lambda r: r["after"]["shmem"] / 2**20),
    ("after_file_MiB", lambda r: r["after"]["file"] / 2**20),
    ("warden_HWM_MiB", lambda r: r["end"]["VmHWM"] / 2**20),
    ("wall_ms", lambda r: (r["end"]["us"] - r["before"]["us"]) / 1000),
    ("cpu_ms", lambda r: (r["end"]["cpu_us"] - r["before"]["cpu_us"]) / 1000),
)


def summarize(paths):
    rows = [json.loads(line) for path in paths for line in path.read_text().splitlines()]
    print("label guest_MiB verified", *(name for name, _ in COLUMNS))
    for r in rows:
        print(r["label"], r["payload_mib"], r["verified"], *(f"{get(r):.1f}" for _, get in COLUMNS))
    print()
    print("group guest_MiB runs", *(f"{name}:median[min..max]" for name, _ in COLUMNS))
    groups = {}
    for r in rows:
        groups.setdefault((r["label"].rsplit("-r", 1)[0], r["payload_mib"]), []).append(r)
    for (group, mib), members in sorted(groups.items(), key=lambda item: (item[0][1], item[0][0])):
        cells = []
        for _, get in COLUMNS:
            values = [get(r) for r in members]
            cells.append(f"{statistics.median(values):.1f}[{min(values):.1f}..{max(values):.1f}]")
        print(group, mib, len(members), *cells)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--summarize", nargs="+", type=Path, metavar="FILE")
    parser.add_argument("--cgroup-root", type=Path)
    parser.add_argument("--image")
    parser.add_argument("--python", default="/usr/local/bin/python3")
    parser.add_argument("--payload-mib", nargs="+", type=int, default=[0, 32, 96])
    parser.add_argument("--memory-mib", type=int, default=768)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--label", default="warden")
    parser.add_argument("--samples", type=Path)
    args = parser.parse_args()
    if args.summarize:
        return summarize(args.summarize)
    if not args.cgroup_root or not args.image:
        parser.error("--cgroup-root and --image are required to measure")
    client = Client(os.environ["RVISOR_API_URL"])
    for rep in range(args.repeat):
        for mib in args.payload_mib:
            measure(client, args, mib, rep)


if __name__ == "__main__":
    main()
