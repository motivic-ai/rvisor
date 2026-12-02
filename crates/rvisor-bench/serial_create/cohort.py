"""Measure a single serial SDK client retaining progressively larger idle sandbox cohorts."""

import argparse
import json
import os
import shlex
import signal
import subprocess
import sys
import time
import uuid
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent
DEFAULT_IMAGE = "python:3.12-slim@sha256:aa943ce411423c7582288f18707ff66eddcbaeb510502d747a72aeb34f30d159"


def args():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--platform",
        choices=("rvisor-ready", "rvisor-handle", "modal-handle"),
        required=True,
    )
    p.add_argument("--loop", choices=("create", "responsive"), default="create")
    p.add_argument(
        "--probe-last-first",
        action="store_true",
        help="after a single uninterrupted create batch, verify its last sandbox first",
    )
    p.add_argument(
        "--sizes", default="1,2,4,8", help="strictly increasing retained cohort sizes"
    )
    p.add_argument("--rvisor-image", help="seeded image alias matching --modal-image")
    p.add_argument("--modal-app", help="existing app on the local Modal stack")
    p.add_argument("--modal-image", default=DEFAULT_IMAGE)
    p.add_argument("--cpu", type=float, default=1)
    p.add_argument("--memory-mib", type=int, default=512)
    p.add_argument(
        "--settle",
        type=float,
        default=0.5,
        help="seconds before sampling an idle cohort",
    )
    p.add_argument(
        "--runtime-cgroup",
        help="Linux cgroup v2 parent containing all sandbox children",
    )
    p.add_argument("--ssh", help="SSH target for cgroup observations")
    p.add_argument("--ssh-option", action="append", default=[])
    p.add_argument("--sudo-observer", action="store_true")
    p.add_argument("--out", type=Path, required=True, help="new JSONL file")
    a = p.parse_args()
    try:
        a.sizes = [int(x) for x in a.sizes.split(",")]
    except ValueError:
        p.error("sizes must contain integers")
    if a.sizes != sorted(set(a.sizes)) or not a.sizes or a.sizes[0] < 1:
        p.error("sizes must contain unique increasing positive integers")
    if a.probe_last_first and (a.loop != "create" or len(a.sizes) != 1):
        p.error("--probe-last-first needs --loop create and one retained cohort size")
    if not (0 < a.cpu and a.memory_mib > 0 and a.settle >= 0):
        p.error("invalid resources or settle interval")
    if a.platform.startswith("rvisor"):
        if not a.rvisor_image:
            p.error("provide a seeded --rvisor-image")
        env = "RVISOR_API_URL"
    else:
        if not a.modal_app:
            p.error("provide an existing --modal-app")
        env = "MODAL_SERVER_URL"
    url = urlsplit(os.environ.get(env, ""))
    if (
        url.scheme not in ("http", "https")
        or not url.hostname
        or url.hostname.endswith(".modal.com")
    ):
        p.error(f"set an explicit local-stack {env}")
    return a


@contextmanager
def bounded(seconds):
    signal.alarm(seconds)
    try:
        yield
    finally:
        signal.alarm(0)


def timeout(*_):
    raise TimeoutError("sandbox operation exceeded its deadline")


def interrupt(*_):
    raise KeyboardInterrupt


def observer(a):
    if not a.runtime_cgroup:
        return None
    src = (HERE / "memory.py").read_text()
    cmd = ["python3", "-c", src, a.runtime_cgroup]
    if a.sudo_observer:
        cmd = ["sudo", "-n", *cmd]
    if a.ssh:
        options = [v for x in a.ssh_option for v in ("-o", x)]
        cmd = [
            "ssh",
            "-T",
            "-o",
            "BatchMode=yes",
            *options,
            "--",
            a.ssh,
            shlex.join(cmd),
        ]
    return cmd


def run(a, emit):
    rv = a.platform.startswith("rvisor")
    if rv:
        from rvisor import Client, Sandbox

        os.environ.pop("RVISOR_RPC_URL", None)
        client = Client(os.environ["RVISOR_API_URL"])
    else:
        import modal

        app = modal.App.lookup(a.modal_app)
        image = modal.Image.from_registry(a.modal_image)
    cmd = observer(a)

    def mem(n, phase):
        if cmd:
            time.sleep(a.settle)
            result = json.loads(subprocess.check_output(cmd, text=True, timeout=15))
            emit(kind="memory", n=n, phase=phase, **result)

    def create(marker):
        # PID 1 publishes an instance-specific file, then idles in sleep.
        argv = [
            "/bin/sh",
            "-c",
            'printf "%s" "$1" > /tmp/sdk-ready && exec /bin/sleep 600',
            "sh",
            marker,
        ]
        if rv:
            return Sandbox.create(
                client=client,
                image=a.rvisor_image,
                argv=argv,
                tty=False,
                cpu_millis=round(a.cpu * 1000),
                memory_mib=a.memory_mib,
                wait_ready=a.platform == "rvisor-ready",
            )
        return modal.Sandbox.create(
            *argv, app=app, image=image, cpu=a.cpu, memory=a.memory_mib, timeout=600
        )

    def prove(sb, marker):
        # Handle-only creates may be waiting for placement. Wait for Running before dispatch.
        if rv and a.platform == "rvisor-handle":
            while True:
                status = sb.status()
                if status.state == "running":
                    break
                if status.state in ("exited", "failed"):
                    raise RuntimeError(f"sandbox ended before proof: {status.state}")
                time.sleep(0.01)
        # Even a ready warden can receive exec before PID 1 writes its marker.
        script = 'while [ ! -s /tmp/sdk-ready ]; do /bin/sleep 0.01; done; IFS= read -r x < /tmp/sdk-ready; printf "%s" "$x"; exit 7'
        res = sb.exec("/bin/sh", "-c", script, timeout=15)
        if rv:
            out, err, code = res.stdout, res.stderr, res.exit_code
        else:
            out, err, code = res.stdout.read(), res.stderr.read(), res.wait()
        if (out, err, code) != (marker, "", 7):
            raise RuntimeError(f"guest proof failed: {out!r}, {err!r}, {code}")

    held = []
    cleanup_errors = []
    try:
        mem(0, "before")
        for n in a.sizes:
            offset = len(held)
            prepared = [uuid.uuid4().hex for _ in range(n - offset)]
            times = []
            proofs = []
            started = time.perf_counter_ns()
            for marker in prepared:
                pre = time.perf_counter_ns()
                with bounded(45):
                    sb = create(marker)
                end = time.perf_counter_ns()
                held.append((sb, marker))
                times.append((end - pre) / 1e6)
                if a.loop == "responsive":
                    with bounded(45):
                        prove(sb, marker)
                    proofs.append((time.perf_counter_ns() - end) / 1e6)
            elapsed = (time.perf_counter_ns() - started) / 1e6
            drain = {}
            if a.loop == "create":
                batch = held[offset:]
                if a.probe_last_first:
                    batch = [batch[-1], *batch[:-1]]
                for sb, marker in batch:
                    pre = time.perf_counter_ns()
                    with bounded(45):
                        prove(sb, marker)
                    finished = time.perf_counter_ns()
                    proofs.append((finished - pre) / 1e6)
                    if a.probe_last_first and len(proofs) == 1:
                        drain["last_created_verified_ms"] = (finished - started) / 1e6
                if a.probe_last_first:
                    drain["all_verified_ms"] = (finished - started) / 1e6
            emit(
                kind="chunk",
                start_n=offset,
                end_n=n,
                count=n - offset,
                loop_ms=elapsed,
                create_ms=times,
                proof_ms=proofs,
                proof_count=len(proofs),
                **drain,
            )
            mem(n, "retained")
    finally:
        for sb, _ in reversed(held):
            try:
                with bounded(25):
                    if rv:
                        sb.terminate(grace_ms=0)
                        sb.wait(timeout=15, poll_interval=0.02)
                    else:
                        sb.terminate(wait=True)
            except Exception as exc:  # noqa: BLE001 -- attempt cleanup for every acquired handle
                cleanup_errors.append((sb.id if rv else sb.object_id, str(exc)))
        if rv:
            client.close()
        emit(kind="cleanup", created=len(held), errors=cleanup_errors)
        if cleanup_errors:
            raise RuntimeError(
                f"failed to terminate {len(cleanup_errors)} own sandboxes"
            )
    mem(0, "after")
    emit(kind="complete", count=len(held))


def main():
    a = args()
    signal.signal(signal.SIGALRM, timeout)
    signal.signal(signal.SIGTERM, interrupt)
    a.out.parent.mkdir(parents=True, exist_ok=True)
    with a.out.open("x") as f:

        def emit(**row):
            print(json.dumps(row), file=f, flush=True)

        emit(
            kind="metadata",
            platform=a.platform,
            loop=a.loop,
            probe_last_first=a.probe_last_first,
            sizes=a.sizes,
            cpu=a.cpu,
            memory_mib=a.memory_mib,
            settle_s=a.settle,
            client=sys.platform,
            image=a.rvisor_image if a.platform.startswith("rvisor") else a.modal_image,
        )
        run(a, emit)
    rows = [json.loads(l) for l in a.out.read_text().splitlines()]
    chunks = [r for r in rows if r["kind"] == "chunk"]
    ops = sum(r["count"] for r in chunks) * 1000 / sum(r["loop_ms"] for r in chunks)
    print(
        f"{a.platform} {a.loop}: {ops:.2f} ops/s, {sum(r['proof_count'] for r in chunks)} guest proofs"
    )


if __name__ == "__main__":
    main()
