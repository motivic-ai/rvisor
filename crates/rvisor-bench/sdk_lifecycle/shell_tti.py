"""Compare two release rvisor shell binaries on a real POSIX pseudoterminal."""
import argparse
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pty
import select
import signal
from statistics import median
import struct
import sys
import termios
import time


def read_until(fd, deadline, prompt=None):
    tail = bytearray()
    while True:
        left = deadline - time.monotonic()
        if left <= 0 or not select.select([fd], [], [], left)[0]:
            raise TimeoutError(f"PTY timed out; last output: {bytes(tail[-180:])!r}")
        try:
            chunk = os.read(fd, 65536)
        except OSError as exc:
            if exc.errno != errno.EIO:
                raise
            chunk = b""
        if not chunk:
            if prompt is None:
                return time.monotonic_ns()
            raise RuntimeError(f"shell exited before its prompt; last output: {bytes(tail[-180:])!r}")
        tail.extend(chunk)
        if prompt is not None and prompt in tail:
            return time.monotonic_ns()
        keep = max(len(prompt or b""), 180)
        del tail[:-keep]


def reap(pid, timeout):
    deadline = time.monotonic() + timeout
    while True:
        done, status = os.waitpid(pid, os.WNOHANG)
        if done:
            return os.waitstatus_to_exitcode(status)
        if time.monotonic() >= deadline:
            raise TimeoutError("shell kept running after PTY hangup")
        time.sleep(.001)


def sample(command, prompt, timeout):
    master, slave = pty.openpty()
    notify, stamp = os.pipe()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    pid = os.fork()
    if pid == 0:
        try:
            os.close(master)
            os.close(notify)
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
            for fd in (0, 1, 2):
                os.dup2(slave, fd)
            os.close(slave)
            # The timestamp crosses the pipe immediately before exec. PTY setup and the
            # harness interpreter's fork are outside the interval.
            os.write(stamp, struct.pack("=Q", time.monotonic_ns()))
            os.execv(command[0], command)
        except BaseException as exc:
            os.write(2, f"could not exec shell: {exc}\n".encode())
        finally:
            os._exit(127)
    os.close(slave)
    os.close(stamp)
    reaped = False
    try:
        if not select.select([notify], [], [], timeout)[0]:
            raise TimeoutError("child failed to exec")
        raw = os.read(notify, 8)
        if len(raw) != 8:
            raise RuntimeError("child did not supply an exec timestamp")
        started, = struct.unpack("=Q", raw)
        ready = read_until(master, time.monotonic() + timeout, prompt)
        sent = time.monotonic_ns()
        os.write(master, b"exit 7\r")
        read_until(master, time.monotonic() + timeout)
        status = reap(pid, timeout)
        ended = time.monotonic_ns()
        reaped = True
        if status != 7:
            raise RuntimeError(f"guest exit 7 produced CLI status {status}")
        return {"tti_ms": (ready-started)/1e6, "exit_ms": (ended-sent)/1e6,
                "total_ms": (ended-started)/1e6, "exit_code": status}
    finally:
        os.close(master)
        os.close(notify)
        if not reaped:
            try:
                os.kill(pid, signal.SIGTERM)
                reap(pid, 3)
            except TimeoutError:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--prompt", default="# ", help="literal guest prompt marker")
    parser.add_argument("--set-ps1", action="store_true", help="pass the marker as guest PS1")
    parser.add_argument("--runs", type=int, default=10, help="samples per binary")
    parser.add_argument("--timeout", type=float, default=15, help="seconds allowed per wait")
    parser.add_argument("--out", type=Path, required=True, help="new JSONL output")
    parser.add_argument("--shell-arg", action="append", default=[], help="repeatable additional rvisor shell argument")
    parser.add_argument("--guest", nargs=argparse.REMAINDER, help="optional guest command and arguments")
    args = parser.parse_args()
    if args.runs < 1 or args.timeout <= 0 or not args.prompt:
        parser.error("supply positive runs and timeout and a nonempty prompt")
    if not os.environ.get("RVISOR_API_URL"):
        parser.error("set RVISOR_API_URL to the local stack's HTTP endpoint")
    bins = {"candidate": args.candidate.resolve(), "baseline": args.baseline.resolve()}
    for path in bins.values():
        if not path.is_file() or not os.access(path, os.X_OK):
            parser.error(f"cannot execute {path}")
    cmd = ["shell", "--image", args.image, *args.shell_arg]
    if args.set_ps1:
        cmd += ["--env", "PS1=" + args.prompt]
    if args.guest:
        cmd += ["--", *args.guest]
    args.out.parent.mkdir(parents=True, exist_ok=True)
    rows = []
    with args.out.open("x") as out:
        print(json.dumps({"kind":"metadata", "command":cmd, "prompt":args.prompt,
                          "binary_sha256":{k:hashlib.sha256(v.read_bytes()).hexdigest() for k,v in bins.items()}}),
              file=out, flush=True)
        for i in range(args.runs):
            for label in (bins if i % 2 == 0 else reversed(bins)):
                values = sample([str(bins[label]), *cmd], args.prompt.encode(), args.timeout)
                row = dict(kind="sample", binary=label, run=i+1, **values)
                rows.append(row)
                print(json.dumps(row), file=out, flush=True)
    print("binary       n     TTI p50 ms [min..max]     exit p50 ms [min..max]")
    for label in bins:
        cells = []
        for name in ("tti_ms", "exit_ms"):
            vals = [r[name] for r in rows if r["binary"] == label]
            cells.append(f"{median(vals):8.2f} [{min(vals):.2f}..{max(vals):.2f}]")
        print(f"{label:10} {args.runs:3}   {cells[0]}   {cells[1]}")


if __name__ == "__main__":
    main()
