"""Run one fresh SDK client process; invoked by bench.py."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import resource
import shlex
import signal
import subprocess
import sys
import time
import uuid

HERE = Path(__file__).resolve().parent
GUEST_PYTHON = "/usr/local/bin/python3"
EXEC_SCRIPT = """import pathlib, sys
path = pathlib.Path('/root/sdk-lifecycle.marker')
mode, marker = sys.argv[1:]
if mode == 'write':
    path.write_text(marker)
elif path.read_text() != marker:
    raise ValueError('restored file contents differ')
print(marker)
print('stderr-ok', file=sys.stderr)
sys.exit(7)
"""


def emit(**values):
    print(json.dumps(values), flush=True)


def clock():
    return time.monotonic_ns(), time.process_time_ns()


def timeout_handler(*_):
    raise TimeoutError("benchmark operation timed out")


@contextmanager
def deadline(seconds):
    signal.setitimer(signal.ITIMER_REAL, seconds)
    try:
        yield
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)


@contextmanager
def monitor(options):
    if options["measurement"] == "timing":
        yield None
        return
    config = json.dumps(options["cgroups"])
    command = ["python3", "-u"]
    if options["observer_sudo"]:
        command = ["sudo", "-n", *command]
    if options["ssh"]:
        command += ["-c", (HERE / "observer.py").read_text(), config]
        ssh_options = [s for entry in options["ssh_options"] for s in ("-o", entry)]
        command = ["ssh", "-T", "-o", "BatchMode=yes", *ssh_options, "--", options["ssh"], shlex.join(command)]
    else:
        command += [str(HERE / "observer.py"), config]
    proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    try:
        with deadline(options["timeout"]):
            if json.loads(proc.stdout.readline()) != {"ready": True}:
                raise RuntimeError("observer initialization failed")
        yield proc
    finally:
        proc.stdin.close()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        finally:
            proc.stdout.close()
        if proc.returncode and sys.exc_info()[0] is None:
            raise RuntimeError(f"observer exited with status {proc.returncode}")


def observe(proc, command):
    proc.stdin.write(command + "\n")
    proc.stdin.flush()
    line = proc.stdout.readline()
    if not line:
        raise RuntimeError("resource observer disconnected")
    return json.loads(line)


@contextmanager
def phase(name, opts, observer):
    with deadline(opts["timeout"]):
        if observer and observe(observer, "begin") != {"ready": True}:
            raise RuntimeError("resource observer failed to arm")
        wall, cpu = clock()
        try:
            yield
        except BaseException:
            if observer:
                with deadline(5):
                    observe(observer, "end")
            raise
        end, end_cpu = clock()
        rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
        row = dict(kind="phase", scenario=opts.get("scenario", "lifecycle"), platform=opts["platform"], run=opts["run"],
                   measurement=opts["measurement"], phase=name,
                   wall_ms=(end-wall)/1e6, client_cpu_core_ms=(end_cpu-cpu)/1e6,
                   client_process_peak_rss_mib=rss / (1024**2 if sys.platform == "darwin" else 1024))
        if observer:
            row["resources"] = observe(observer, "end")
        emit(**row)


def challenge(sandbox, rvisor):
    nonce = uuid.uuid4().hex
    pattern = re.compile(r"^([a-f0-9]{64}) ([a-f0-9]{64}) " + nonce + "$")
    if rvisor:
        from rvisor.console import ConsoleExit
        with sandbox.attach() as console:
            console.send_stdin((nonce + "\n").encode())
            pending = bytearray()
            while True:
                frame = console.recv()
                if isinstance(frame, ConsoleExit):
                    raise RuntimeError(f"guest exited before responding: {frame}")
                if isinstance(frame, bytes):
                    pending.extend(frame)
                    while b"\n" in pending:
                        line, _, pending = pending.partition(b"\n")
                        match = pattern.fullmatch(line.decode(errors="replace").strip())
                        if match:
                            return match.groups()
                    if len(pending) > 65536:
                        raise RuntimeError("unterminated guest response")
    else:
        sandbox.stdin.write((nonce + "\n").encode())
        sandbox.stdin.drain()
        for line in sandbox.stdout:
            match = pattern.fullmatch(line.strip())
            if match:
                return match.groups()
        raise RuntimeError("guest output closed before responding")


def execute(sandbox, rvisor, command, marker):
    result = sandbox.exec(*command, timeout=8)
    if rvisor:
        output = result.stdout, result.stderr, result.exit_code
    else:
        output = result.stdout.read(), result.stderr.read(), result.wait()
    if output != (marker + "\n", "stderr-ok\n", 7):
        raise RuntimeError(f"unexpected guest exec output: {output!r}")


def terminate(sandbox, rvisor):
    if rvisor:
        sandbox.terminate(grace_ms=0)
        sandbox.wait(timeout=10, poll_interval=.01)
    else:
        sandbox.terminate(wait=True)


def lifecycle(opts, observer):
    is_rvisor = opts["platform"] == "rvisor"
    combined = opts.get("scenario", "lifecycle") == "create-exec"
    argv = ["/bin/sleep", "180"] if combined else [GUEST_PYTHON, "-u", "-c", (HERE / "guest.py").read_text()]
    with deadline(opts["timeout"]):
        if is_rvisor:
            from rvisor import Client, Sandbox
            client = Client(os.environ["RVISOR_API_URL"])
        else:
            import modal
            app = modal.App.lookup(opts["modal_app"])
            image = modal.Image.from_registry(opts["modal_image"])
    marker = uuid.uuid4().hex
    source = restored = snapshot = None
    try:
        with phase("create_exec" if combined else "create", opts, observer):
            if is_rvisor:
                source = Sandbox.create(client=client, image=opts["rvisor_image"], argv=argv,
                                        tty=False, cpu_millis=1000, memory_mib=512, wait_ready=True)
            else:
                source = modal.Sandbox.create(*argv, app=app, image=image, cpu=1, memory=512,
                                              timeout=180, _experimental_enable_snapshot=not combined)
            if combined:
                script = """printf '%s\\n' "$1"; printf '%s\\n' stderr-ok >&2; exit 7"""
                execute(source, is_rvisor, ["/bin/sh", "-c", script, "sh", marker], marker)
        emit(kind="object", platform=opts["platform"], run=opts["run"], measurement=opts["measurement"],
             role="source", id=source.id if is_rvisor else source.object_id)
        if combined:
            with phase("terminate", opts, observer):
                terminate(source, is_rvisor)
            source = None
        else:
            with phase("ready_proof", opts, observer):
                before = challenge(source, is_rvisor)
            with phase("exec", opts, observer):
                execute(source, is_rvisor, [GUEST_PYTHON, "-c", EXEC_SCRIPT, "write", marker], marker)
            with phase("snapshot", opts, observer):
                snapshot = source.snapshot(mode="fork") if is_rvisor else source._experimental_snapshot()
            emit(kind="object", platform=opts["platform"], run=opts["run"], measurement=opts["measurement"],
                 role="snapshot", id=snapshot.manifest_digest if is_rvisor else snapshot.object_id)
            with phase("terminate_source", opts, observer):
                terminate(source, is_rvisor)
            source = None
            with phase("restore", opts, observer):
                if is_rvisor:
                    restored = Sandbox.clone(snapshot, client=client, wait_ready=True)
                else:
                    restored = modal.Sandbox._experimental_from_snapshot(snapshot)
            emit(kind="object", platform=opts["platform"], run=opts["run"], measurement=opts["measurement"],
                 role="restored", id=restored.id if is_rvisor else restored.object_id)
            with phase("restored_proof", opts, observer):
                if challenge(restored, is_rvisor) != before:
                    raise RuntimeError("restored guest secret or 32 MiB checksum changed")
            with phase("restored_exec", opts, observer):
                execute(restored, is_rvisor, [GUEST_PYTHON, "-c", EXEC_SCRIPT, "read", marker], marker)
            with phase("terminate_restored", opts, observer):
                terminate(restored, is_rvisor)
            restored = None
    finally:
        errors = []
        for sandbox in (restored, source):
            if sandbox is not None:
                try:
                    with deadline(15):
                        terminate(sandbox, is_rvisor)
                except Exception as exc:
                    errors.append(f"terminate {sandbox.id if is_rvisor else sandbox.object_id}: {exc}")
        if is_rvisor:
            try:
                if snapshot is not None:
                    with deadline(15):
                        client.delete_snapshot(snapshot.manifest_digest)
            except Exception as exc:
                errors.append(f"delete snapshot {snapshot.manifest_digest}: {exc}")
            finally:
                client.close()
        if errors:
            raise RuntimeError("; ".join(errors))
    emit(kind="complete", platform=opts["platform"], measurement=opts["measurement"], run=opts["run"])


def interrupted(*_):
    raise KeyboardInterrupt


if __name__ == "__main__":
    config = json.loads(sys.argv[1])
    signal.signal(signal.SIGALRM, timeout_handler)
    signal.signal(signal.SIGTERM, interrupted)
    with monitor(config) as sampler:
        lifecycle(config, sampler)
