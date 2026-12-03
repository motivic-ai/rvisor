#!/usr/bin/env bash
# One rvisor-worker with a GPU scrub command on a host with one NVIDIA card (issue 2306), in one
# of three cases, with what the worker did checked:
#
#   crates/rvisor-warden-gpu/tools/native_gpu_scrub_worker.sh clean|held|timeout NEW_DIRECTORY
#
#   clean    the card is idle. The worker scrubs it once at start; a job is admitted and exits 0;
#            the worker scrubs again; only then a second job is admitted, and exits 0.
#   held     another process holds the card (native_gpu_probe/holder.c, 256 MiB). The start scrub
#            exits 1 with a dirty verdict that names that process; two jobs are refused with
#            NoCapacity; no clean mark is written and no second scrub runs through the worker's
#            shutdown.
#   timeout  the scrub is cut by --gpu-scrub-timeout-ms (SCRUB_TIMEOUT_MS, default 3000): the
#            worker reports the command killed, the command's group leader is gone and only the
#            worker is left in its cgroup, a job is refused with NoCapacity, and no compute
#            process is on the card before or after the worker's shutdown.
#
# It starts rvisor-infra-scheduler, rvisor-infra-api and one rvisor-worker (--gpu-every-job,
# --gpu-scrub-command, the broker as the calling user) from BIN_DIR, or from target/release or
# target/debug of this checkout, whichever first holds the six executables it needs. They are
# not built here: cargo build -p rvisor -p rvisor-image -p rvisor-warden -p rvisor-worker
# -p rvisor-infra-scheduler -p rvisor-infra-api. The job is a 129-byte static program that
# exits 0. Admission is read from the worker's own frames to the scheduler, through a loopback
# relay, since no log prints a refusal.
#
# Prints one line per expected observation, "ok: ..." or "MISSING: ...", with the card's UUID
# written as <UUID>, and exits 0 only when every one is ok and nothing failed on the way,
# teardown included. NEW_DIRECTORY must not exist; it receives every command's argv, exit status
# and output (with the UUID as the tools print it), and summary.txt with the printed lines.
#
# Run as a user other than root who can `sudo -n`. Root is used for: a cgroup made for the run
# under /sys/fs/cgroup, the worker (its device cgroup program needs it), a SIGTERM to that
# worker by pidfd, cgroup.kill and rmdir of that cgroup, and removing the run's directory under
# /tmp, which the worker writes as root. That directory is /tmp/rvgs.XXXXXXXX whatever TMPDIR
# says: it holds the brokers' sockets, whose paths must stay short. Nothing is killed by name.
#
# Environment: SCRUB_CMD (default: native_gpu_scrub.sh next to this script), BIN_DIR,
# SCRUB_TIMEOUT_MS, CUDA_HOME (default /usr/local/cuda), HOLD_CMD (a command to hold the card in
# place of the compiled holder; it prints a line starting with HOLDING once it holds).
# Needs x86_64 Linux with cgroup v2, python3 3.9 or later, one NVIDIA card with nvidia-smi, what
# native_gpu_scrub.sh needs, and for the held case cc and the CUDA toolkit.
set -u
umask 077
dir=${BASH_SOURCE[0]%/*}
[ "$dir" != "${BASH_SOURCE[0]}" ] || dir=.
HERE=$(cd -- "$dir" && pwd) || exit 2
SCRUB_CMD=${SCRUB_CMD:-$HERE/native_gpu_scrub.sh}
if (( $# != 2 )) || [[ ! $1 =~ ^(clean|held|timeout)$ || -z $2 ]]; then
    echo 'usage: native_gpu_scrub_worker.sh clean|held|timeout NEW_DIRECTORY' >&2
    exit 2
fi
if [[ $SCRUB_CMD != /* || ! -f $SCRUB_CMD || ! -x $SCRUB_CMD ]]; then
    echo 'SCRUB_CMD must be the absolute path of an executable file' >&2
    exit 2
fi
if (( EUID == 0 )); then echo 'run as the user the broker is to run as, not root' >&2; exit 2; fi
# mkdir is the exclusive claim: an earlier run's directory is never reused.
mkdir -m 700 -- "$2" || exit 1
controller=
interrupted=0
finish() {
    local status=$?
    trap - EXIT
    trap '' HUP INT TERM
    if [[ -n $controller ]]; then
        kill -TERM "$controller" 2>/dev/null || :
        wait "$controller"; status=$?
    fi
    (( interrupted )) && status=1
    exit "$status"
}
trap finish EXIT
trap 'interrupted=1; if [[ -n $controller ]]; then exit 1; fi' HUP INT TERM
python3 -Iu - "$1" "$SCRUB_CMD" "$2" "$HERE" <<'PY' &
import base64
import json
import os
from pathlib import Path
import platform
import re
import secrets
import select
import shlex
import signal
import socket
import struct
import subprocess as sp
import sys
import threading
import time
import traceback

case, scrub, dest, here = sys.argv[1:]
out = Path(dest).resolve()
tools = Path(here)
root = tools.parents[2]
status = (out / "commands.jsonl").open("x", buffering=1)
events = (out / "observations.log").open("x", buffering=1)
wire = (out / "admission.log").open("x", buffering=1)
kids = {}
answers = {}
errors = []
scratch = cg = worker_pid = listener = None
relay_stop = threading.Event()
stopping = False
interrupted = None
uuid = ""
env = {k: v for k, v in os.environ.items() if not k.startswith("RVISOR_")}
env["LC_ALL"] = "C"
expected = {
    "clean": ["one startup scrub", "first admission", "first guest exited zero",
              "release scrub", "second admission after release scrub", "second guest exited zero"],
    "held": ["holder ready and on card", "exit 1 with dirty verdict", "first NoCapacity",
             "second NoCapacity", "dirty without a retry through worker shutdown"],
    "timeout": ["command group killed and direct child reaped", "dirty slot refuses job",
                "no scrub process on card before teardown", "no scrub process on card after teardown"]
}[case]

def received(sig, frame):
    global interrupted
    interrupted = sig

for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    signal.signal(sig, received)

def public(text):
    return text.replace(uuid, "<UUID>") if uuid else text

def record(**fields):
    print(json.dumps(dict(time=time.time(), **fields)), file=status)

def observed(label, evidence):
    answers[label] = evidence
    print(f"{time.time():.6f} {label}: {evidence}", file=events)

def check():
    if interrupted and not stopping:
        raise RuntimeError(f"interrupted by signal {interrupted}")
    for name, p in kids.items():
        if not stopping and p.poll() is not None:
            raise RuntimeError(f"{name} exited early (status {p.returncode})")
    if errors and not stopping:
        raise RuntimeError(errors[-1])

def until(label, fn, seconds=80):
    deadline = time.monotonic() + seconds
    while True:
        check()
        value = fn()
        if value:
            return value
        if time.monotonic() >= deadline:
            raise RuntimeError(f"deadline waiting for {label}")
        time.sleep(.05)

def command(name, argv, *, service=False, checked=True, timeout=60, extra=None):
    args = list(map(str, argv))
    kw = dict(stdin=sp.DEVNULL, start_new_session=True, cwd=out,
              env={**env, **(extra or {})})
    with (out / (name + ".stdout")).open("ab") as stdout, (out / (name + ".stderr")).open("ab") as stderr:
        try:
            p = sp.Popen(args, stdout=stdout, stderr=stderr, **kw)
        except OSError as e:
            record(name=name, argv=args, spawn_error=str(e))
            raise
    record(name=name, pid=p.pid, argv=args)
    if service:
        kids[name] = p
        return p
    try:
        rc = p.wait(timeout)
    except sp.TimeoutExpired:
        os.killpg(p.pid, signal.SIGKILL)
        rc = p.wait(5)
        record(name=name, pid=p.pid, status=rc, timeout=True)
        raise
    record(name=name, pid=p.pid, status=rc)
    if rc and checked:
        raise RuntimeError(f"{name} exited {rc} (see {name}.stderr)")
    return rc

def contents(name):
    path = out / name
    return path.read_text(errors="replace") if path.exists() else ""

def query(stage):
    failed = []
    for label, fields in (("apps", "--query-compute-apps=pid,used_memory"),
                          ("gpu", "--query-gpu=uuid,memory.used")):
        if command(f"{stage}-{label}", ["nvidia-smi", fields, "--format=csv,noheader"], checked=False):
            failed.append(label)
    if failed:
        raise RuntimeError(f"{stage} nvidia-smi failed for {failed}")
    return True

def card_clear(stage):
    # No baseline is subtracted and no reported PID is touched: only an empty list counts.
    rows = contents(stage + "-apps.stdout").strip()
    if rows:
        raise RuntimeError(f"{stage} compute list is nonempty or ambiguous: {rows!r}")
    return f"{stage}-apps.stdout: 0 rows, nvidia-smi exit 0"

def start_observer(scheduler):
    global listener
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    addr = "127.0.0.1:" + str(listener.getsockname()[1])
    def relay():
        try:
            listener.settimeout(.2)
            while not relay_stop.is_set():
                try:
                    client, _ = listener.accept()
                    break
                except socket.timeout:
                    pass
            else:
                return
            host, port = scheduler.split(":")
            with client, socket.create_connection((host, int(port)), 5) as upstream:
                upstream.settimeout(None)
                buf = bytearray()
                while not relay_stop.is_set():
                    readable, _, _ = select.select([client, upstream], [], [], .1)
                    for s in readable:
                        data = s.recv(65536)
                        if not data:
                            return
                        if s is upstream:
                            client.sendall(data)
                            continue
                        buf.extend(data)
                        while len(buf) >= 20:
                            magic, version, kind, size, corr = struct.unpack_from("<4sHHIQ", buf)
                            if magic != b"RVSP" or size > 16 * 1024 * 1024:
                                raise ValueError("invalid worker frame")
                            if len(buf) < 20 + size:
                                break
                            body = buf[20:20+size]
                            del buf[:20+size]
                            if kind == 4 and size == 32:
                                req = body[:16].hex()
                                shard, seq, attempt, tag, reason = struct.unpack_from("<HQIBB", body, 16)
                                decision = {(0,0): "Admitted", (1,5): "Refused(NoCapacity)"}.get(
                                    (tag,reason), f"decision({tag},{reason})")
                                print(f"request={req} shard={shard} sequence={seq} attempt={attempt} "
                                      f"{decision} payload={body.hex()}", file=wire)
                            if kind == 5 and body[38:39] == b"\x01":
                                print(f"SpawnReadyEvent Failed payload={body.hex()} {bytes(body[43:])!r}", file=wire)
                        upstream.sendall(data)
        except Exception as e:
            if not relay_stop.is_set():
                errors.append(f"admission observer: {e}")
    t = threading.Thread(target=relay, daemon=True)
    t.start()
    return addr, t

def scrub_lines():
    return [s for s in contents("worker.stderr").splitlines()
            if s.startswith("rvisor-worker: GPU scrub GpuSlotKey {")]

def verdict(index, pattern):
    def read():
        lines = scrub_lines()
        if len(lines) < index:
            return None
        line = lines[index-1]
        key = rf"GpuSlotKey \{{ host_minor: \d+, uuid: GpuUuid\({re.escape(uuid)}\), mig_gi_id: None, mig_ci_id: None \}}"
        if not re.fullmatch("rvisor-worker: GPU scrub " + key + ": " + pattern, line):
            raise RuntimeError(f"unexpected scrub #{index}: {line}")
        return line
    return until(f"scrub #{index}", read)

def marks():
    return list((scratch / "j/gpu-clean-marks").glob("*.clean"))

def clean_scrub(index):
    line = verdict(index, rf"success; exit status: 0; scrub: clean card={re.escape(uuid)}(?: .*)?")
    until("atomically published clean mark", lambda: len(marks()) == 1)
    if len(scrub_lines()) != index:
        raise RuntimeError("extra scrub before submission")
    return line

def submit(n, decision):
    req = secrets.token_hex(16)
    name = f"create-{n}"
    command(name, [cli, "--url", api_url, "create", "--request-id", req, "--no-wait",
                   "--spec-digest", spec, "--cpu-millis", "250", "--memory-mib", "256"])
    job = re.search(r"^job_id: (job-[a-zA-Z0-9]+)$", contents(name+".stdout"), re.M)
    if not job:
        raise RuntimeError("create returned no job_id")
    def reply():
        for line in contents("admission.log").splitlines():
            if line.startswith("request="+req+" ") and (" "+decision+" payload=") in line:
                return line
    return job[1], until(f"{name} {decision}", reply, 45)

def wait_exit(n, job):
    name = f"wait-{n}"
    command(name, [cli, "--url", api_url, "wait", job, "--timeout", "60"], timeout=70)
    line = re.search(r"^exit: reason=exited exit_code=0 .*", contents(name+".stdout"), re.M)
    if not line:
        raise RuntimeError(f"{job} lacks a normal zero exit")
    return f"{job} {line[0]}"

def stop_service(name):
    p = kids.get(name)
    if not p:
        return
    # Each service leads the session it was started in; the signal goes to that group.
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(p.pid, sig)
        except ProcessLookupError:
            break
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            p.poll()
            try:
                os.killpg(p.pid, 0)
            except ProcessLookupError:
                break
            time.sleep(.05)
        else:
            continue
        break
    rc = p.wait(3)
    record(name=name, pid=p.pid, status=rc)
    try:
        os.killpg(p.pid, 0)
    except ProcessLookupError:
        return
    raise RuntimeError(f"{name} group {p.pid} still exists")

def guarded(fn, *args):
    try:
        return fn(*args)
    except Exception as e:
        errors.append(str(e))

def base_snapshot():
    query("before")
    rows = contents("before-gpu.stdout").splitlines()
    if len(rows) != 1 or not re.fullmatch(r"GPU-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}, .+", rows[0]):
        raise RuntimeError("expected exactly one GPU UUID")
    return rows[0].split(",")[0]

# The worker and all its children, detached scrub groups included, start inside this run's
# cgroup, and --cgroup-root and --gpu-broker-cgroup-parent keep what it moves inside that tree.
launcher = r'''
set -eu
cg=$1; work=$2; export CUDA_HOME=$3; shift 3
echo $$ > "$cg/service/cgroup.procs"
printf 'worker_pid=%s\n' "$$"
export TMPDIR="$work" CUDA_CACHE_PATH="$work/cuda-cache" RVISOR_PLATFORM=systrap
exec "$@"
'''
teardown = r'''
import os, pathlib, sys, time
c = pathlib.Path(sys.argv[1])
if "populated 1" in (c/"cgroup.events").read_text():
    print("residual private cgroup processes; using cgroup.kill", flush=True)
    (c/"cgroup.kill").write_text("1")
deadline = time.monotonic()+5
while "populated 1" in (c/"cgroup.events").read_text():
    if time.monotonic() >= deadline: raise RuntimeError("private cgroup still populated")
    time.sleep(.05)
for directory, _, _ in os.walk(c, topdown=False):
    os.rmdir(directory)
'''
# The pidfd keeps the signal from a process that took the PID after the check.
term_worker = r'''
import os, pathlib, signal, sys
pid = int(sys.argv[1])
try: fd = os.pidfd_open(pid)
except ProcessLookupError: sys.exit(0)
if str(pid) in pathlib.Path(sys.argv[2]).read_text().split():
    try: signal.pidfd_send_signal(fd, signal.SIGTERM)
    except ProcessLookupError: pass
'''
observer = None
completed_probes = False
try:
    if platform.system() != "Linux" or platform.machine() != "x86_64" or os.getgid() == 0:
        raise RuntimeError("requires non-root uid/gid on Linux x86_64")
    record(os=platform.system(), kernel=platform.release(), arch=platform.machine())
    command("hardware", ["nvidia-smi", "--query-gpu=name,uuid,driver_version", "--format=csv,noheader"])
    command("revision", ["git", "-C", root, "rev-parse", "HEAD"], checked=False)
    command("revision-changes", ["git", "-C", root, "status", "--porcelain"], checked=False)
    names = ["rvisor", "rvisor-image", "rvisor-warden", "rvisor-worker",
             "rvisor-infra-scheduler", "rvisor-infra-api"]
    candidates = [Path(os.environ["BIN_DIR"]).resolve()] if "BIN_DIR" in os.environ else [
        root / "target/release", root / "target/debug"]
    binaries = next((d for d in candidates if all(os.access(d/n, os.X_OK) for n in names)), None)
    if binaries is None:
        raise RuntimeError("no directory holds the six executables: " + " ".join(names))
    cli = binaries / "rvisor"
    command("scratch", ["mktemp", "-d", "/tmp/rvgs.XXXXXXXX"])
    scratch = Path(contents("scratch.stdout").strip())
    if not re.fullmatch(r"/tmp/rvgs\.[A-Za-z0-9]{8}", str(scratch)):
        scratch = None
        raise RuntimeError("mktemp did not return a private scratch path")
    for d in ("j/gpu-brokers", "j/gpu-clean-marks", "tmp"):
        (scratch/d).mkdir(parents=True)
    env["TMPDIR"] = str(scratch/"tmp")
    (out/"rootfs").mkdir()
    guest = out/"rootfs/true"
    # A 129-byte ELF64 executable, one PT_LOAD, entry 0x400078: xor edi,edi; mov eax,60; syscall.
    guest.write_bytes(base64.b64decode("f0VMRgIBAQAAAAAAAAAAAAIAPgABAAAAeABAAAAAAABAAAAAAAAAAAAAAAAAAAAAAAAAAEAAOAABAAAAAAAAAAEAAAAFAAAAAAAAAAAAAAAAAEAAAAAAAAAAQAAAAAAAgQAAAAAAAACBAAAAAAAAAAAQAAAAAAAAMf+4PAAAAA8F"))
    guest.chmod(0o755)
    command("import", [binaries/"rvisor-image", "import", out/"rootfs", "--format", "dir",
                       "--blob-dir", out/"blobs", "--", "/true"])
    spec = re.search(r"^spec_digest=([0-9a-f]{64})$", contents("import.stdout"), re.M)[1]
    command("cgroup", ["sudo", "-n", "mktemp", "-d", "/sys/fs/cgroup/rvgs.XXXXXXXX"])
    cg = Path(contents("cgroup.stdout").strip())
    if not re.fullmatch(r"/sys/fs/cgroup/rvgs\.[A-Za-z0-9]{8}", str(cg)):
        cg = None
        raise RuntimeError("mktemp did not return a private cgroup path")
    # mktemp's directory is root's alone; this run only reads its membership files.
    command("cgroup-search", ["sudo", "-n", "chmod", "755", cg])
    if not (cg/"cgroup.kill").exists():
        raise RuntimeError("the private cgroup has no cgroup.kill")
    command("worker-leaf", ["sudo", "-n", "mkdir", "-m", "755", cg/"service"])
    (out/"sched-state").mkdir()
    command("scheduler", [binaries/"rvisor-infra-scheduler", "--listen", "127.0.0.1:0",
            "--state-dir", out/"sched-state", "--addr-file", out/"sched.addr"], service=True)
    sched = until("scheduler address", lambda: contents("sched.addr").strip())
    peer, observer = start_observer(sched)
    key = scratch/"api.key"
    key.write_text(secrets.token_hex(32))
    peer_key = scratch/"peer.key"
    peer_key.write_text(secrets.token_hex(32))
    env["RVISOR_API_KEY_FILE"] = str(key)
    command("api", [binaries/"rvisor-infra-api", "--listen", "127.0.0.1:0",
            "--log", sched, "--api-key-file", key, "--peer-key-file", peer_key,
            "--addr-file", out/"api.addr"], service=True)
    api_url = "http://"+until("API address", lambda: contents("api.addr").strip())
    if case == "held":
        cuda = os.environ.get("CUDA_HOME", "/usr/local/cuda")
        if "HOLD_CMD" in os.environ:
            hold = shlex.split(os.environ["HOLD_CMD"])
        else:
            hold = [out/"holder"]
            command("holder-build", ["cc", "-O2", "-I"+cuda+"/include", tools/"native_gpu_probe/holder.c",
                                     "-o", hold[0], "-L"+cuda+"/lib64/stubs", "-lcuda"])
        holder = command("holder", hold, service=True)
        def holding_line():
            for stream in ("holder.stdout", "holder.stderr"):
                match = re.search(r"^HOLDING[^\n]*\n", contents(stream), re.M)
                if match:
                    return match
        holding = until("holder's complete readiness line", holding_line)
    uuid = base_snapshot()
    if case == "held":
        row = re.search(rf"^{holder.pid}, .+", contents("before-apps.stdout"), re.M)
        if not row:
            raise RuntimeError("holder PID missing from pre-worker compute list")
        observed("holder ready and on card", holding[0].strip()+" | "+row[0])
    else:
        card_clear("before")
    timeout = os.environ.get("SCRUB_TIMEOUT_MS", "3000") if case == "timeout" else "60000"
    if not re.fullmatch(r"[1-9][0-9]{3,4}", timeout):
        raise RuntimeError("SCRUB_TIMEOUT_MS must be 1000 to 99999")
    worker = command("worker", ["sudo", "-n", "bash", "-c", launcher, "launch", cg,
                     scratch/"tmp", os.environ.get("CUDA_HOME", "/usr/local/cuda"),
                     binaries/"rvisor-worker", "--control-plane", peer, "--listen", "127.0.0.1:0",
                     "--addr-file", scratch/"worker.addr", "--blob-dir", out/"blobs", "--journal-dir", scratch/"j",
                     "--warden-bin", binaries/"rvisor-warden", "--peer-key-file", peer_key, "--cgroup-root", cg,
                     "--gpu-broker-cgroup-parent", cg, "--gpu-broker-uid", os.getuid(),
                     "--gpu-broker-gid", os.getgid(), "--gpu-scrub-command", scrub,
                     "--gpu-scrub-timeout-ms", timeout, "--gpu-every-job"], service=True)
    worker_pid = int(until("actual worker PID", lambda: re.search(r"^worker_pid=(\d+)\n",
                           contents("worker.stdout"), re.M))[1])
    record(name="worker-exec", pid=worker_pid, sudo_pid=worker.pid)
    if case == "clean":
        observed("one startup scrub", clean_scrub(1))
        first, line = submit(1, "Admitted")
        observed("first admission", line)
        observed("first guest exited zero", wait_exit(1, first))
        observed("release scrub", clean_scrub(2))
        second, line = submit(2, "Admitted")
        if second == first:
            raise RuntimeError("reused job ID")
        observed("second admission after release scrub", line)
        observed("second guest exited zero", wait_exit(2, second))
        clean_scrub(3)  # Let the second job's release finish before shutdown.
    else:
        if case == "held":
            line = verdict(1, r"scrub command failed; exit status: 1; scrub: dirty: .*")
            if not re.search(rf"before: compute processes on the card: .*\b{holder.pid}\b", line):
                raise RuntimeError("dirty reason does not identify this holder")
            observed("exit 1 with dirty verdict", line)
        else:
            # The scrub's group leader is found in this run's cgroup as a child of the worker.
            def scrub_group():
                for item in (cg/"service/cgroup.procs").read_text().split():
                    p = int(item)
                    if p != worker_pid:
                        try:
                            fields = Path(f"/proc/{p}/stat").read_bytes().rsplit(b")",1)[1].split()
                        except FileNotFoundError:
                            continue
                        if int(fields[1]) == worker_pid and int(fields[2]) == p:
                            return p
            pg = until("live scrub group", scrub_group, 8)
            record(name="observed-scrub-group", pid=pg, pgid=pg)
            line = verdict(1, r"scrub command timed out; signal: 9(?: \(SIGKILL\))?; .*")
            members = (cg/"service/cgroup.procs").read_text().split()
            if members != [str(worker_pid)] or Path(f"/proc/{pg}").exists():
                raise RuntimeError(f"scrub PID still present or unexpected service members {members}")
            observed("command group killed and direct child reaped", f"{line} | pgid={pg} remaining={worker_pid}")
            query("post-timeout")
            observed("no scrub process on card before teardown", card_clear("post-timeout"))
        number = 2 if case == "held" else 1
        for n in range(1, number+1):
            job, line = submit(n, "Refused(NoCapacity)")
            if marks():
                raise RuntimeError("unexpected persistent clean mark")
            label = ("first NoCapacity", "second NoCapacity")[n-1] if case == "held" else "dirty slot refuses job"
            observed(label, line)
            command(f"get-{n}", [cli, "--url", api_url, "get", job])
        completed_probes = True
    check()
except (Exception, KeyboardInterrupt) as e:
    errors.append(str(e))
    sys.stderr.write(public(traceback.format_exc()))
finally:
    stopping = True
    # The worker goes first, before the holder lets go of the card: closing its scheduler
    # connection is its ordinary shutdown, which joins the scrub thread. SIGTERM is the fallback.
    relay_stop.set()
    if observer:
        observer.join(2)
    if listener:
        listener.close()
    p = kids.get("worker")
    if p:
        try:
            rc = p.wait(5)
        except sp.TimeoutExpired:
            if worker_pid:
                guarded(command, "worker-term", ["sudo", "-n", "python3", "-I", "-c",
                        term_worker, worker_pid, cg/"service/cgroup.procs"])
            rc = None
        if rc is not None:
            record(name="worker", pid=p.pid, status=rc)
            if rc:
                errors.append(f"worker exited {rc}")
    if cg:
        guarded(command, "cgroup-cleanup", ["sudo", "-n", "python3", "-I", "-c", teardown, cg])
        if cg.exists():
            errors.append(f"private cgroup remains at {cg}")
    if p and p.returncode is None:
        rc = guarded(p.wait, 5)
        if rc is None and p.poll() is None:
            # Still our unreaped child, so the PID is the launcher's.
            guarded(command, "stop-launcher", ["sudo", "-n", "kill", "-KILL", "--", p.pid])
            rc = guarded(p.wait, 5)
        record(name="worker", pid=p.pid, status=rc)
        if rc != 0:
            errors.append(f"worker did not shut down cleanly (status {rc})")
    if case == "held" and completed_probes:
        lines = scrub_lines()
        if (len(lines) == 1 and not marks() and kids["holder"].poll() is None
                and p.returncode == 0 and " Admitted payload=" not in contents("admission.log")):
            observed("dirty without a retry through worker shutdown", "scrubs=1 clean_marks=0 | "+lines[0])
    for name in ("holder", "api", "scheduler"):
        guarded(stop_service, name)
    if observer and observer.is_alive():
        errors.append("observer still running")
    after_sample = guarded(query, "after")
    if case == "timeout" and after_sample and p and p.returncode is not None and cg and not cg.exists():
        evidence = guarded(card_clear, "after")
        if evidence:
            observed("no scrub process on card after teardown", evidence)
    if scratch:
        guarded(command, "scratch-cleanup", ["sudo", "-n", "rm", "-rf", "--one-file-system", "--", scratch])
    for name, proc in kids.items():
        if proc.poll() is None:
            errors.append(f"{name} pid {proc.pid} still alive")
    if interrupted:
        errors.append(f"interrupted by {interrupted}")
    for err in errors:
        print("error:", public(err), file=sys.stderr)
    with (out/"summary.txt").open("x") as summary:
        for label in expected:
            line = public(("ok: " if label in answers else "MISSING: ")+label+" | "+
                          answers.get(label, errors[0] if errors else "no matching evidence"))
            print(line)
            print(line, file=summary)
    sys.exit(int(bool(errors) or any(k not in answers for k in expected)))
PY
controller=$!
(( interrupted )) && exit 1
wait "$controller"; rc=$?
controller=
exit "$rc"
