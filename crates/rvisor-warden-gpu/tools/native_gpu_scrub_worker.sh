#!/usr/bin/env bash
# One rvisor-worker with a GPU scrub command on a host with one NVIDIA card (issue 2306), in one
# of four cases, with what the worker did checked:
#
#   crates/rvisor-warden-gpu/tools/native_gpu_scrub_worker.sh clean|held|timeout|resume NEW_DIRECTORY
#   crates/rvisor-warden-gpu/tools/native_gpu_scrub_worker.sh --self-test
#
#   clean    the card is idle. The worker's first scrub line says clean and one clean mark is
#            there; a CPU job created without --gpu is admitted, confirms /dev has no nvidia*
#            nodes and cuInit fails, exits 0, and triggers no card scrub; GPU job 1 created
#            with --gpu <kind> is admitted, confirms cuDeviceGetCount=1 with the card's exact
#            UUID and model, and exits 0; a second scrub line says clean; GPU job 2, submitted
#            with --gpu <kind> only after that line, is admitted, confirms the card's UUID and
#            model, and exits 0.
#   held     another process holds the card (native_gpu_probe/holder.c, 256 MiB). The first scrub
#            line says exit status 1 with a dirty verdict that names that process; two GPU jobs
#            created with --gpu <kind> are refused with NoCapacity; there is no clean mark at
#            any check and one scrub line in all when the worker has exited, the holder still
#            alive.
#   timeout  the scrub is cut by --gpu-scrub-timeout-ms (SCRUB_TIMEOUT_MS, default 3000): the
#            worker's line says the command timed out and was killed; at one reading the
#            command's group leader is gone and the worker is alone in the leaf cgroup it was
#            started in; a GPU job submitted with --gpu <kind> after that line is refused with
#            NoCapacity; the card lists no compute process at a reading before the script stops
#            the worker and at one after the worker's exit and the removal of the run's cgroup.
#   resume   the card is idle and the job is a CUDA program created with --gpu <kind>
#            (issue 1457): native_gpu_probe/ckpt.c fills 64 MiB of device memory, launches a
#            kernel over it, prints READY and waits for a line of input. The script stops the
#            job with `rvisor snapshot --mode stop`, whose answer names a manifest and captured
#            parts 7 (filesystem, memory, GPU); the job's record then says stopped with that
#            manifest. After it has read the scrub line that follows, the script resumes the
#            same job with `rvisor resume` (inheriting its GPU request): the job is admitted
#            and runs under another epoch, the warden prints its line for the GPU checkpoint
#            resume, and `ckpt state`, run in the guest with `rvisor exec`, prints the driver's
#            checkpoint state of the process as running. Given one line of input, the guest
#            launches its kernel once more, compares all of its device memory with what that
#            many launches give, prints VERIFY ok and exits 0. It has printed no second READY,
#            which a restart of the program would.
#   --self-test  runs offline checks (no root, no NVIDIA card) on GPU kind derivation/matching,
#            hardware line parsing, protocol v7 frame decoding, and compiling card_check.c.
#
# These are readings and an order of events, not causes. A mark that came and went between two
# checks, a scrub that wrote no line, when a line was written, and what the worker would have
# answered to a job sent at another moment are not seen. A clean mark is counted by its name,
# an entry ending in .clean in the worker's mark directory; what it holds is not read.
# NoCapacity is the worker's answer, not its reason. In the resume case the comparison of the
# device memory is the guest's own: the script reads the guest's lines, not the card. One
# worker and one card: where a resumed job would be placed among several is not asked.
#
# It starts rvisor-infra-scheduler, rvisor-infra-api and one rvisor-worker (--gpu-scrub-command,
# the broker configured to run as the calling user) from BIN_DIR when that is set, otherwise from
# target/release or target/debug of this checkout, whichever first holds the executables it needs.
# They are not built here: cargo build -p rvisor -p rvisor-image -p rvisor-warden -p rvisor-worker
# -p rvisor-infra-scheduler -p rvisor-infra-api, and for the resume case -p rvisor-warden-gpuio,
# whose rvisor-gpu-checkpoint goes into the guest. For held and timeout, the job is a 129-byte
# static program that exits 0 (refused before start). For clean, the script compiles
# native_gpu_probe/card_check.c with cc and puts it in a root directory with libcuda.so.1 and
# the shared libraries the host's loader resolves for them. For resume, the script compiles ckpt.c
# and its kernel with cc and nvcc and puts them in a root directory with the shared libraries the
# host's loader resolves for them, the driver's libcuda.so.1 among them, and the driver's
# libnvidia-ptxjitcompiler.so.1 as ldconfig lists it.
#
# Admission is read from the frames the worker sends to the scheduler, through a loopback relay
# that takes the first connection made to it, since the worker prints nothing for a NoCapacity.
# The first admission reply decoded for each create must name the job that create returned,
# attempt 1 and the expected decision. The run also fails on a decoded reply with another
# decision or another job for its request, on a failed start, on a worker frame that is not
# version 7 or an admission reply that is not 32 bytes, on a socket error in the relay, when
# the relay reads the end of either side's connection, and when part of a worker frame is all
# it holds once both sides are quiet at its stop. The relay tries to pass on each chunk it
# reads; when its send of a worker's chunk has returned or raised, it decodes the complete
# frames it holds. A relay that has not stopped 2 s after it was told to fails the run, and
# what it held undecoded or had not read may then not be seen. Bytes that had not reached it
# at its stop are not seen. The scheduler's frames are not decoded, and what the scheduler does with a
# reply is not seen.
#
# Prints one line per expected observation, "ok: ..." or "MISSING: ...". When it reaches that
# summary it exits 0 only if every line is ok, no error was recorded, and no signal had been
# handled by then (with the relay stopped, later ones stay pending). Errors are recorded in
# teardown too, for what the script detects there: a process in the run's cgroup when the
# worker has stopped, a service found exited before it was stopped, a look at a service's
# process group that could not be read, a compute process on the card after the worker's exit,
# a file of evidence that could not be written. NEW_DIRECTORY must not exist. The controller
# tries to record there, for each command it starts, its argv, its output and its exit status,
# marked when a SIGKILL was sent at its deadline first, and summary.txt with the printed lines;
# a record it finds it cannot write fails the run, and teardown still tries its remaining
# steps. The controller writes any text shaped like a card's UUID as <UUID> in that summary and
# in the errors and tracebacks it prints; the files in NEW_DIRECTORY keep it, and what bash or
# the interpreter print by themselves is not filtered.
#
# Run as a user other than root, with a group other than root's, who can `sudo -n`. Root runs:
# mkdir of a cgroup for the run under /sys/fs/cgroup and of a leaf in it; the worker, in that
# leaf (its device cgroup program needs root), and with it the scrub command and what that
# starts; a SIGTERM to that worker by pidfd when it does not stop by itself; cgroup.kill and
# rmdir of that cgroup; a SIGKILL to the worker's launcher when it is still this script's
# unreaped child after that; rm -rf of the run's directory under /tmp, which the worker writes
# as root. That directory is /tmp/rvgs.XXXXXXXX whatever TMPDIR says: it holds the brokers'
# sockets, whose paths must stay short. Nothing is killed by name; a group is signalled only
# while its leader is this script's unreaped child; cgroup.kill is written only to a cgroup
# whose mkdir reported success to this run. After a mkdir cut at its deadline, teardown tries
# one rmdir of that name, which removes an empty cgroup and nothing else.
#
# What is not contained: the scheduler, the API and the holder run outside that cgroup, each in
# a process group of its own, and the script reads /proc once per look for other members of the
# group; a descendant that forks during that look or leaves the group is not seen. A signal to
# the script is acted on between its steps, not during a command it waits for. A SIGKILL of the
# script ends its cleanup: what it had started may remain, though the holder dies with it. The
# executables, the scrub command and the tools on PATH are trusted.
#
# Environment: SCRUB_CMD (default: native_gpu_scrub.sh next to this script), BIN_DIR,
# GPU_KIND (optional override for the --gpu <kind> selector, 1..=16 ASCII graphic bytes matching
# the host card's model; derived from nvidia-smi's model name when unset),
# SCRUB_TIMEOUT_MS (the timeout case only, 1000 to 99999),
# RESUME_MIB (the resume case only, 1 to 16384 MiB of device memory, default 64),
# CUDA_HOME (default /usr/local/cuda).
# Needs x86_64 Linux with cgroup v2, python3 3.9 or later, one NVIDIA card with nvidia-smi, what
# native_gpu_scrub.sh needs, for the clean case cc, ldd and ldconfig, for the held case cc and
# the CUDA toolkit, and for the resume case those, nvcc, ldd and ldconfig.
set -u
umask 077
dir=${BASH_SOURCE[0]%/*}
[ "$dir" != "${BASH_SOURCE[0]}" ] || dir=.
HERE=$(cd -- "$dir" && pwd) || exit 2
SCRUB_CMD=${SCRUB_CMD:-$HERE/native_gpu_scrub.sh}
if (( $# == 1 )) && [[ $1 == --self-test ]]; then
    MODE=--self-test
    DEST=''
else
    if (( $# != 2 )) || [[ ! $1 =~ ^(clean|held|timeout|resume)$ || -z $2 ]]; then
        echo 'usage: native_gpu_scrub_worker.sh clean|held|timeout|resume NEW_DIRECTORY' >&2
        echo '       native_gpu_scrub_worker.sh --self-test' >&2
        exit 2
    fi
    if [[ $SCRUB_CMD != /* || ! -f $SCRUB_CMD || ! -x $SCRUB_CMD ]]; then
        echo 'SCRUB_CMD must be the absolute path of an executable file' >&2
        exit 2
    fi
    if (( EUID == 0 )); then echo 'run as the user the broker is to run as, not root' >&2; exit 2; fi
    # mkdir is the exclusive claim: an earlier run's directory is never reused.
    mkdir -m 700 -- "$2" || exit 1
    MODE=$1
    DEST=$2
fi
exec python3 -Iu - "$MODE" "$SCRUB_CMD" "$DEST" "$HERE" <<'PY'
import base64
import json
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import select
import signal
import socket
import struct
import subprocess as sp
import sys
import tempfile
import threading
import time
import traceback

WORKER_PROTOCOL_VERSION = 7
UUID = re.compile(r"GPU-[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}")
HARDWARE_ROW = re.compile(
    r"(.+),\s*(GPU-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}),\s*(\S+)"
)
BRAND_TOKENS = {"nvidia", "geforce", "tesla", "quadro"}

def public(text):
    return UUID.sub("<UUID>", text)

def gpu_model_tokens(text):
    return [tok.lower() for tok in re.split(r"[^A-Za-z0-9]+", text) if tok]

def gpu_model_matches(advertised_model, requested_kind):
    req_tokens = gpu_model_tokens(requested_kind)
    adv_tokens = gpu_model_tokens(advertised_model)
    if not req_tokens or not adv_tokens:
        return False
    return all(rt in adv_tokens for rt in req_tokens)

def validate_gpu_kind(kind, card_model):
    if not (1 <= len(kind) <= 16) or ":" in kind or not all(0x21 <= ord(c) <= 0x7E for c in kind):
        raise ValueError(f"GPU_KIND must be 1 to 16 ASCII graphic bytes without ':', got {kind!r}")
    lowered = kind.lower()
    if not gpu_model_matches(card_model, lowered):
        raise ValueError(f"GPU_KIND {lowered!r} does not match card model {card_model!r}")
    return lowered

def derive_gpu_kind(card_model, override=None):
    if override is not None and override != "":
        return validate_gpu_kind(override, card_model)
    tokens = gpu_model_tokens(card_model)
    if not tokens:
        raise ValueError(f"cannot derive GPU_KIND from empty card model {card_model!r}")
    trimmed = [tok for tok in tokens if tok not in BRAND_TOKENS] or tokens
    chosen = ""
    for tok in trimmed:
        cand = tok if not chosen else f"{chosen}-{tok}"
        if len(cand) <= 16:
            chosen = cand
        elif not chosen:
            continue
        else:
            break
    if not chosen:
        chosen = next((tok for tok in tokens if len(tok) <= 16), "")
    if not chosen:
        raise ValueError(f"no token <= 16 bytes in card model {card_model!r}; set GPU_KIND")
    return validate_gpu_kind(chosen, card_model)

def parse_resume_mib(raw):
    text = "64" if raw is None or raw == "" else raw
    if not re.fullmatch(r"[1-9][0-9]{0,4}", text):
        raise ValueError(f"RESUME_MIB must be an integer from 1 to 16384, got {raw!r}")
    mib = int(text)
    if not (1 <= mib <= 16384):
        raise ValueError(f"RESUME_MIB must be an integer from 1 to 16384, got {raw!r}")
    return mib

def resume_guest_memory_mib(resume_mib):
    # Size guest RAM for cuda-checkpoint's host-RAM copy of device memory plus CUDA runtime overhead.
    return max(2048, resume_mib * 2 + 1024)

def parse_hardware_output(text):
    rows = [line.strip() for line in text.splitlines() if line.strip()]
    if len(rows) != 1:
        raise RuntimeError(f"expected exactly one GPU row from nvidia-smi, got {len(rows)}")
    match = HARDWARE_ROW.fullmatch(rows[0])
    if not match:
        raise RuntimeError(f"unexpected nvidia-smi hardware row: {rows[0]!r}")
    model = match[1].strip()
    if not model:
        raise RuntimeError(f"empty GPU model in nvidia-smi row: {rows[0]!r}")
    return model, match[2], match[3]

def job_text(shard, sequence):
    bits = (shard << 64) | sequence
    return "job-" + "".join("0123456789abcdefghjkmnpqrstvwxyz"[(bits >> (75 - 5 * i)) & 31] for i in range(16))

def decode_worker_frames(buf, seen_out, failed_out, on_note=None):
    while len(buf) >= 20:
        magic, version, kind, size, _ = struct.unpack_from("<4sHHIQ", buf)
        if magic != b"RVSP" or version != WORKER_PROTOCOL_VERSION or size > 16 * 1024 * 1024:
            raise ValueError(f"a worker frame with magic {bytes(magic)!r}, version {version}, {size} bytes")
        if len(buf) < 20 + size:
            return
        body = bytes(buf[20:20 + size])
        del buf[:20 + size]
        if kind == 4:
            if size != 32:
                raise ValueError(f"an admission reply of {size} bytes")
            shard, sequence, attempt, tag, reason = struct.unpack_from("<HQIBB", body, 16)
            decision = {(0, 0): "Admitted", (1, 5): "Refused(NoCapacity)"}.get(
                (tag, reason), f"decision({tag},{reason})")
            line = (f"request={body[:16].hex()} job={job_text(shard, sequence)} attempt={attempt} "
                    f"{decision} payload={body.hex()}")
            seen_out.append((line, (body[:16].hex(), job_text(shard, sequence), str(attempt), decision)))
            if on_note:
                on_note(line)
        if kind == 5 and body[38:39] == b"\x01":
            failed_out.append(body.hex())
            if on_note:
                on_note(f"SpawnReadyEvent Failed payload={body.hex()}")

def run_self_test(tools_dir):
    # 1. GPU model matching and kind derivation (mirrors crates/rvisor-protocol/src/gpu.rs).
    assert gpu_model_matches("NVIDIA H100 80GB HBM3", "H100")
    assert gpu_model_matches("NVIDIA H100 80GB HBM3", "h100-80gb")
    assert gpu_model_matches("NVIDIA GeForce RTX 5090", "rtx-5090")
    assert not gpu_model_matches("NVIDIA GeForce RTX 5090", "rtx-4090")
    assert not gpu_model_matches("NVIDIA L40S", "L4")
    assert not gpu_model_matches("NVIDIA A100-SXM4-80GB", "A10")
    assert derive_gpu_kind("NVIDIA L40S") == "l40s"
    assert derive_gpu_kind("NVIDIA GeForce RTX 5090") == "rtx-5090"
    assert derive_gpu_kind("NVIDIA H100 80GB HBM3") == "h100-80gb-hbm3"
    assert derive_gpu_kind("NVIDIA A100-SXM4-80GB") == "a100-sxm4-80gb"
    assert derive_gpu_kind("NVIDIA L4") == "l4"
    assert derive_gpu_kind("Tesla T4") == "t4"
    assert derive_gpu_kind("NVIDIA GeForce RTX 5090", "RTX-5090") == "rtx-5090"
    for bad in ("", "12345678901234567", "rtx 5090", "rtx-5090:1", "l40s"):
        try:
            validate_gpu_kind(bad, "NVIDIA GeForce RTX 5090")
            raise AssertionError(f"expected validate_gpu_kind to reject {bad!r}")
        except ValueError:
            pass

    # 2. RESUME_MIB validation and guest RAM sizing.
    assert parse_resume_mib(None) == 64
    assert parse_resume_mib("") == 64
    assert parse_resume_mib("64") == 64
    assert parse_resume_mib("4096") == 4096
    assert parse_resume_mib("16384") == 16384
    assert resume_guest_memory_mib(64) == 2048
    assert resume_guest_memory_mib(1024) == 3072
    assert resume_guest_memory_mib(4096) == 9216
    for bad_mib in ("0", "-1", "16385", "64m", "064"):
        try:
            parse_resume_mib(bad_mib)
            raise AssertionError(f"expected parse_resume_mib to reject {bad_mib!r}")
        except ValueError:
            pass

    # 3. Hardware output parsing.
    sample_uuid = "GPU-11111111-2222-3333-4444-555555555555"
    assert parse_hardware_output(f"NVIDIA GeForce RTX 5090, {sample_uuid}, 580.178.04\n") == (
        "NVIDIA GeForce RTX 5090", sample_uuid, "580.178.04"
    )
    assert parse_hardware_output(f"NVIDIA L40S, {sample_uuid}, 615.71.09\n") == (
        "NVIDIA L40S", sample_uuid, "615.71.09"
    )
    for bad_hw in ("", f"A, {sample_uuid}, 580\nB, {sample_uuid}, 580\n", "malformed"):
        try:
            parse_hardware_output(bad_hw)
            raise AssertionError(f"expected parse_hardware_output to reject {bad_hw!r}")
        except RuntimeError:
            pass

    # 3. Protocol v7 frame decoding (Admitted, Refused(NoCapacity), SpawnReadyEvent Failed,
    #    chunked delivery, and rejection of v6 / bad length).
    req_id = bytes(range(16))
    admit_body = req_id + struct.pack("<HQIBB", 0, 1, 1, 0, 0)
    refuse_body = req_id + struct.pack("<HQIBB", 0, 2, 1, 1, 5)
    ready_fail_body = req_id + struct.pack("<HQIQ", 0, 3, 1, 1) + b"\x01" + struct.pack("<iH", -14, 0)
    assert len(admit_body) == 32
    assert ready_fail_body[38:39] == b"\x01"
    wire_bytes = (
        struct.pack("<4sHHIQ", b"RVSP", 7, 4, len(admit_body), 1) + admit_body +
        struct.pack("<4sHHIQ", b"RVSP", 7, 4, len(refuse_body), 2) + refuse_body +
        struct.pack("<4sHHIQ", b"RVSP", 7, 5, len(ready_fail_body), 3) + ready_fail_body
    )
    buf, seen_out, failed_out = bytearray(), [], []
    for i in range(0, len(wire_bytes), 7):
        buf.extend(wire_bytes[i:i + 7])
        decode_worker_frames(buf, seen_out, failed_out)
    assert not buf
    assert len(seen_out) == 2
    assert seen_out[0][1][2:] == ("1", "Admitted")
    assert seen_out[1][1][2:] == ("1", "Refused(NoCapacity)")
    assert len(failed_out) == 1

    v6_frame = bytearray(struct.pack("<4sHHIQ", b"RVSP", 6, 4, len(admit_body), 1) + admit_body)
    try:
        decode_worker_frames(v6_frame, [], [])
        raise AssertionError("expected protocol v6 frame to be rejected")
    except ValueError as e:
        assert "version 6" in str(e)

    bad_len = bytearray(struct.pack("<4sHHIQ", b"RVSP", 7, 4, 31, 1) + admit_body[:31])
    try:
        decode_worker_frames(bad_len, [], [])
        raise AssertionError("expected 31-byte admission reply to be rejected")
    except ValueError as e:
        assert "31 bytes" in str(e)

    # 4. Compile card_check.c with strict warnings and verify usage exit code.
    src = tools_dir / "native_gpu_probe" / "card_check.c"
    assert src.is_file(), f"missing {src}"
    with tempfile.TemporaryDirectory(prefix="rvgs-selftest.") as tmp:
        bin_path = Path(tmp) / "card_check"
        res = sp.run(
            ["cc", "-O2", "-Wall", "-Wextra", "-Werror", str(src), "-o", str(bin_path), "-ldl"],
            capture_output=True, text=True, check=False,
        )
        assert res.returncode == 0, f"card_check.c compile failed: {res.stderr}"
        usage = sp.run([str(bin_path)], capture_output=True, text=True, check=False)
        assert usage.returncode == 2, f"expected exit 2 on missing arg, got {usage.returncode}"
        bad_arg = sp.run([str(bin_path), "bogus"], capture_output=True, text=True, check=False)
        assert bad_arg.returncode == 2, f"expected exit 2 on bogus arg, got {bad_arg.returncode}"

    print("native_gpu_scrub_worker.sh --self-test: PASS")
    return 0

case, scrub, dest, here = sys.argv[1:]
if case == "--self-test":
    sys.exit(run_self_test(Path(here)))

sys.excepthook = lambda kind, value, trace: sys.stderr.write(
    public("".join(traceback.format_exception(kind, value, trace))))
threading.excepthook = lambda args: errors.append(
    "a thread failed: " + "".join(traceback.format_exception(args.exc_type, args.exc_value, args.exc_traceback)))
# Children stay waitable, which exited() relies on.
signal.signal(signal.SIGCHLD, signal.SIG_DFL)

out = Path(dest).resolve()
tools = Path(here)
root = tools.parents[2]
status = (out / "commands.jsonl").open("x", buffering=1)
events = (out / "observations.log").open("x", buffering=1)
wire = (out / "admission.log").open("x", buffering=1)
kids = {}
jobs = {}
answers = {}
errors = []
seen = []
failed_starts = []
scratch = cg = unsure = worker_pid = listener = None
relay_stop = threading.Event()
stopping = False
interrupted = None
uuid = ""
env = {k: v for k, v in os.environ.items() if not k.startswith("RVISOR_")}
env["LC_ALL"] = "C"
resume_mib = parse_resume_mib(os.environ.get("RESUME_MIB")) if case == "resume" else 64
expected = {
    "clean": ["first scrub line clean, one mark",
              "CPU job without --gpu admitted",
              "CPU guest saw no GPU, exited zero, and left the card unscrubbed",
              "first GPU job admitted",
              "first GPU guest saw card UUID and model and exited zero",
              "second scrub line clean, one mark",
              "second GPU job, submitted after that line, admitted",
              "second GPU guest saw card UUID and model and exited zero"],
    "held": ["holder ready and on card", "scrub line with exit 1 and a dirty verdict naming the holder",
             "first job refused", "second job refused",
             "one scrub line and no mark after worker exit, holder alive"],
    "timeout": ["timeout line, group leader gone, worker alone in its leaf",
                "job submitted after the timeout line refused",
                "no compute process on card before the script stops the worker",
                "no compute process on card after worker exit and cgroup removal"],
    "resume": ["first scrub line clean, one mark", "CUDA job admitted",
               f"guest ready with {resume_mib} MiB of device memory",
               "stop snapshot answered with the GPU part",
               "job stopped with that snapshot",
               "second scrub line clean, one mark",
               "resume of the same job, submitted after that line, admitted",
               "job running under another epoch, one GPU resume line from the warden",
               "ckpt state in the guest reports the restored process running",
               "restored guest verified its device memory after one more launch, no second READY",
               "restored guest exited zero"]
}[case]

def received(sig, frame):
    global interrupted
    interrupted = sig

for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    signal.signal(sig, received)

def note(line, file):
    # A failed write of evidence fails the run; teardown does not depend on it.
    try:
        print(line, file=file)
    except OSError as e:
        errors.append(f"evidence not written: {e}")

def record(**fields):
    note(json.dumps(dict(time=time.time(), **fields)), status)

def observed(label, evidence):
    answers[label] = evidence
    note(f"{time.time():.6f} {label}: {evidence}", events)

def exited(p):
    # WNOWAIT leaves the child unreaped, so its PID, and the id of the group it leads, stay its
    # own until this script has finished signalling.
    return p.returncode is not None or os.waitid(
        os.P_PID, p.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None

def check():
    if stopping:
        return
    if interrupted:
        raise RuntimeError(f"interrupted by signal {interrupted}")
    for name, p in kids.items():
        if exited(p):
            raise RuntimeError(f"{name} exited early")
    if errors:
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

def command(name, argv, *, service=False, checked=True, timeout=60, feed=None):
    check()
    args = list(map(str, argv))
    streams = []
    try:
        for suffix in (".stdout", ".stderr"):
            try:
                streams.append((out / (name + suffix)).open("ab"))
            except OSError as e:
                errors.append(f"evidence not written: {e}")
                streams.append(sp.DEVNULL)
        try:
            p = sp.Popen(args, stdin=sp.DEVNULL if feed is None else sp.PIPE, stdout=streams[0], stderr=streams[1],
                         start_new_session=True, cwd=out if out.is_dir() else "/", env=env)
        except OSError as e:
            record(name=name, argv=args, spawn_error=str(e))
            raise
    finally:
        for stream in streams:
            if stream is not sp.DEVNULL:
                stream.close()
    if service:
        kids[name] = p
        record(name=name, pid=p.pid, argv=args)
        return p
    record(name=name, pid=p.pid, argv=args)
    try:
        if feed is not None:
            p.stdin.write(feed)
            p.stdin.close()
        rc = p.wait(timeout)
    except BaseException:
        # Unreaped, so the group is still this command's. A command under sudo may refuse the signal.
        try:
            os.killpg(p.pid, signal.SIGKILL)
            record(name=name, pid=p.pid, sigkill_sent=True, status=p.wait(5))
        except (OSError, sp.TimeoutExpired) as e:
            errors.append(f"{name} (pid {p.pid}): SIGKILL at its deadline or the wait after it failed: {e}")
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

def card_clear(stage):
    # No baseline is subtracted and no reported PID is touched: only an empty list counts.
    rows = (out / (stage + "-apps.stdout")).read_text().strip()
    if rows:
        raise RuntimeError(f"{stage} compute list is nonempty or ambiguous: {rows!r}")
    return f"{stage}-apps.stdout: 0 rows, nvidia-smi exit 0"

def frames(buf):
    decode_worker_frames(buf, seen, failed_starts, lambda line: note(line, wire))

def start_observer(scheduler):
    global listener
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    addr = "127.0.0.1:" + str(listener.getsockname()[1])
    def relay():
        buf = bytearray()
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
                def pump(wait):
                    readable, _, _ = select.select([client, upstream], [], [], wait)
                    for s in readable:
                        data = s.recv(65536)
                        if not data:
                            who = "the scheduler" if s is upstream else "the worker"
                            raise ValueError(f"{who} closed its connection before the relay stopped")
                        if s is upstream:
                            client.sendall(data)
                            continue
                        # Decoded once the send has returned or raised.
                        buf.extend(data)
                        try:
                            upstream.sendall(data)
                        finally:
                            frames(buf)
                    return bool(readable)
                while not relay_stop.is_set():
                    pump(.1)
                # What is readable is drained until the first quiet poll, each chunk with an
                # attempt to pass it on; the worker's is decoded.
                while pump(0):
                    pass
                if buf:
                    raise ValueError(f"{len(buf)} bytes of an unfinished worker frame at the relay's stop")
        except (ValueError, OSError) as e:
            errors.append(f"admission observer: {e}")
    t = threading.Thread(target=relay, daemon=True)
    t.start()
    return addr, t

def replies(request=None):
    return [row for row in list(seen) if request in (None, row[1][0])]

def worker_lines(prefix):
    # The warden's standard error is the worker's.
    path = out / "worker.stderr"
    data = path.read_bytes() if path.exists() else b""
    return [s for s in data[:data.rfind(b"\n") + 1].decode(errors="replace").split("\n")
            if s.startswith(prefix)]

def scrub_lines():
    return worker_lines("rvisor-worker: GPU scrub GpuSlotKey {")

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
    return until(f"scrub #{index}", read, int(timeout) / 1000 + 30)

def marks():
    return [name for name in os.listdir(scratch / "j/gpu-clean-marks") if name.endswith(".clean")]

def clean_scrub(index):
    line = verdict(index, rf"success; exit status: 0; scrub: clean card={re.escape(uuid)}(?: .*)?")
    until("one clean mark", lambda: len(marks()) == 1)
    if len(scrub_lines()) != index:
        raise RuntimeError("more scrub lines than expected before the next submission")
    return line

def submit(n, decision, cpu=250, memory=256, *, gpu_kind=None, spec_digest=None):
    request = secrets.token_hex(16)
    name = f"create-{n}"
    argv = [cli, "--url", api_url, "create", "--request-id", request, "--no-wait",
            "--spec-digest", spec_digest or spec]
    if gpu_kind is not None:
        # --gpu populates JobSchedulingConstraints, which cannot be combined with legacy
        # --cpu-millis/--memory-mib; pass --vcpus/--ram-mib so constraints carry the limits.
        argv.extend(["--vcpus", f"{cpu / 1000:g}", "--ram-mib", memory, "--gpu", gpu_kind])
    else:
        argv.extend(["--cpu-millis", cpu, "--memory-mib", memory])
    command(name, argv)
    job = re.search(r"^job_id: (job-[0-9a-z]{16})$", contents(name+".stdout"), re.M)
    if not job:
        raise RuntimeError("create returned no job_id")
    if job[1] in jobs.values():
        raise RuntimeError(f"{name} returned the job of an earlier request")
    jobs[request] = job[1]
    def reply():
        rows = replies(request)
        if rows and rows[0][1][1:] != (job[1], "1", decision):
            raise RuntimeError(f"{name}: wanted {job[1]} attempt 1 {decision}, the worker sent {rows[0][0]}")
        return rows and rows[0][0]
    return job[1], until(f"{name} {decision}", reply, 45)

def wait_exit(n, job):
    name = f"wait-{n}"
    command(name, [cli, "--url", api_url, "wait", job, "--timeout", "60"], timeout=70)
    line = re.search(r"^exit: reason=exited exit_code=0 .*", contents(name+".stdout"), re.M)
    if not line:
        raise RuntimeError(f"{job} lacks a normal zero exit")
    return f"{job} {line[0]}"

def ask(name, argv, pattern, seconds, feed=None):
    # One pair of files per name: each try replaces the last, and the last is what is read.
    def once():
        for suffix in (".stdout", ".stderr"):
            (out / (name + suffix)).unlink(missing_ok=True)
        rc = command(name, [cli, "--url", api_url, "--request-timeout-ms", "60000", *argv],
                     checked=False, timeout=70, feed=feed)
        found = rc == 0 and re.search(pattern, contents(name + ".stdout"), re.M)
        if not found:
            time.sleep(.5)
        return found
    return until(name, once, seconds)

def resume(job, manifest):
    request = secrets.token_hex(16)
    command("resume", [cli, "--url", api_url, "resume", job, "--manifest-digest", manifest,
                       "--request-id", request, "--no-wait"])
    jobs[request] = job
    def reply():
        rows = replies(request)
        if rows and (rows[0][1][1], rows[0][1][3]) != (job, "Admitted"):
            raise RuntimeError(f"resume: wanted {job} Admitted, the worker sent {rows[0][0]}")
        return rows and rows[0][0]
    return until("resume Admitted", reply, 45)

def closure(paths):
    # What ldd resolves for each path: the name asked for and the file found. The loader is
    # the entry without a name.
    libs, loader = {}, None
    for i, path in enumerate(paths):
        name = f"ldd-{i}"
        command(name, ["ldd", path])
        for line in contents(name + ".stdout").splitlines():
            m = re.fullmatch(r"\s*(\S+) => (/\S+) \(0x[0-9a-f]+\)", line)
            if m:
                libs[m[1]] = Path(m[2])
                continue
            m = re.fullmatch(r"\s*(/\S+) \(0x[0-9a-f]+\)", line)
            if m:
                loader = Path(m[1])
            elif "=>" in line and "not found" in line:
                raise RuntimeError(f"ldd {path}: {line.strip()}")
    return libs, loader

def stage_card_check_guests():
    # /bench/card_check with libcuda.so.1 and its loader closure, imported twice: once for the
    # GPU job (`gpu`) and once for the CPU job (`no-gpu`).
    src = tools / "native_gpu_probe" / "card_check.c"
    command("card-check-build", ["cc", "-O2", "-Wall", "-Wextra", "-Werror", src,
                                 "-o", out / "card_check", "-ldl"])
    command("ldconfig", ["ldconfig", "-p"])
    libcuda = re.search(r"^\s*libcuda\.so\.1 \(libc6,x86-64\) => (/\S+)$",
                        contents("ldconfig.stdout"), re.M)
    if not libcuda:
        raise RuntimeError("ldconfig lists no libcuda.so.1")
    libs, loader = closure([out / "card_check", libcuda[1]])
    libs["libcuda.so.1"] = Path(libcuda[1])
    if loader is None or "libc.so.6" not in libs or "libcuda.so.1" not in libs:
        raise RuntimeError(f"ldd gave no loader, libc or libcuda: {sorted(libs)}")
    rootfs = out / "rootfs"
    libdir_rel = libs["libc.so.6"].parent.relative_to("/")
    libdir = rootfs / libdir_rel
    for d in (rootfs / "bench", libdir, rootfs / loader.parent.relative_to("/"),
              *(rootfs / d for d in ("tmp", "proc", "dev", "sys", "etc"))):
        d.mkdir(parents=True, exist_ok=True)
    for source, dest_path, mode in ((out / "card_check", rootfs / "bench/card_check", 0o755),
                                    (loader, rootfs / loader.relative_to("/"), 0o755),
                                    *((found, libdir / name, 0o755) for name, found in libs.items())):
        shutil.copyfile(source, dest_path)
        dest_path.chmod(mode)
    record(name="guest-card-check", loader=str(loader), libdir=str(libdir_rel),
           libs={name: str(found) for name, found in sorted(libs.items())})
    ld_env = f"LD_LIBRARY_PATH=/{libdir_rel}"
    command("import-gpu", [binaries / "rvisor-image", "import", rootfs, "--format", "dir",
                           "--blob-dir", out / "blobs", "--env", ld_env, "--",
                           "/bench/card_check", "gpu"], timeout=180)
    gpu_spec = re.search(r"^spec_digest=([0-9a-f]{64})$", contents("import-gpu.stdout"), re.M)[1]
    command("import-cpu", [binaries / "rvisor-image", "import", rootfs, "--format", "dir",
                           "--blob-dir", out / "blobs", "--env", ld_env, "--",
                           "/bench/card_check", "no-gpu"], timeout=180)
    cpu_spec = re.search(r"^spec_digest=([0-9a-f]{64})$", contents("import-cpu.stdout"), re.M)[1]
    return gpu_spec, cpu_spec

def stage_cuda_guest():
    # /bench/ckpt, its PTX kernel and the checkpoint helper, with the shared libraries the
    # host's loader resolves for them (the driver's libcuda among them) and the driver's PTX
    # compiler, all in the directory of the host's libc; the loader at its own path.
    src = tools / "native_gpu_probe"
    command("ckpt-build", ["cc", "-O2", "-DNO_CUSTOM_STORAGE", "-I" + cuda + "/include", src / "ckpt.c",
                           "-o", out / "ckpt", "-L" + cuda + "/lib64/stubs", "-lcuda", "-ldl", "-lpthread"])
    command("ptx-build", [cuda + "/bin/nvcc", "-ptx", src / "ckpt_kernel.cu", "-o", out / "ckpt_kernel.ptx"],
            timeout=180)
    command("ldconfig", ["ldconfig", "-p"])
    jit = re.search(r"^\s*libnvidia-ptxjitcompiler\.so\.1 \(libc6,x86-64\) => (/\S+)$",
                    contents("ldconfig.stdout"), re.M)
    if not jit:
        raise RuntimeError("ldconfig lists no libnvidia-ptxjitcompiler.so.1")
    helper = binaries / "rvisor-gpu-checkpoint"
    libs, loader = closure([out / "ckpt", helper, jit[1]])
    libs["libnvidia-ptxjitcompiler.so.1"] = Path(jit[1])
    if loader is None or "libc.so.6" not in libs or "libcuda.so.1" not in libs:
        raise RuntimeError(f"ldd gave no loader, libc or libcuda: {sorted(libs)}")
    rootfs = out / "rootfs"
    libdir = rootfs / libs["libc.so.6"].parent.relative_to("/")
    for d in (rootfs / "bench", libdir, rootfs / loader.parent.relative_to("/"),
              *(rootfs / d for d in ("tmp", "proc", "dev", "sys", "etc"))):
        d.mkdir(parents=True, exist_ok=True)
    for source, dest, mode in ((out / "ckpt", rootfs / "bench/ckpt", 0o755),
                               (helper, rootfs / "bench/rvisor-gpu-checkpoint", 0o755),
                               (out / "ckpt_kernel.ptx", rootfs / "bench/ckpt_kernel.ptx", 0o644),
                               (loader, rootfs / loader.relative_to("/"), 0o755),
                               *((found, libdir / name, 0o755) for name, found in libs.items())):
        shutil.copyfile(source, dest)
        dest.chmod(mode)
    record(name="guest", loader=str(loader), libdir=str(libdir.relative_to(rootfs)),
           libs={name: str(found) for name, found in sorted(libs.items())})
    command("import", [binaries / "rvisor-image", "import", rootfs, "--format", "dir",
                       "--blob-dir", out / "blobs", "--env", "PATH=/bench:/usr/local/bin:/usr/bin:/bin",
                       "--env", "CKPT_PTX=/bench/ckpt_kernel.ptx", "--", "/bench/ckpt", "hold",
                       str(resume_mib)],
            timeout=180)

def group_members(pgid):
    found = []
    for entry in os.listdir("/proc"):
        if entry.isdigit() and int(entry) != pgid:
            try:
                fields = Path(f"/proc/{entry}/stat").read_bytes().rsplit(b")", 1)[1].split()
            except (FileNotFoundError, ProcessLookupError):
                continue
            if int(fields[2]) == pgid:
                found.append(int(entry))
    return found

def stop_service(name):
    p = kids.get(name)
    if not p or p.returncode is not None:
        return
    early = exited(p)
    problem = None
    # The leader is reaped last, so the group id cannot have passed to another group.
    for sig in (signal.SIGTERM, signal.SIGKILL):
        os.killpg(p.pid, sig)
        deadline = time.monotonic() + 3
        while True:
            try:
                empty = exited(p) and not group_members(p.pid)
            except OSError as e:
                # Not known to be empty at this look: the escalation goes on, the leader is still
                # reaped, and the first such error fails the run whatever a later look finds.
                problem = problem or f"the members of {name}'s group {p.pid} could not be read: {e}"
                empty = False
            if empty or time.monotonic() >= deadline:
                break
            time.sleep(.05)
        if empty:
            break
    if exited(p):
        record(name=name, pid=p.pid, status=p.wait())
    if problem or not empty:
        raise RuntimeError(problem or f"{name}'s group {p.pid} still had members after SIGKILL")
    if early:
        raise RuntimeError(f"{name} had exited before it was stopped")

def guarded(fn, *args, **kwargs):
    try:
        return fn(*args, **kwargs)
    except Exception as e:
        errors.append(str(e))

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
# Exit 3: processes were still in the cgroup and went with it.
teardown = r'''
import os, pathlib, sys, time
c = pathlib.Path(sys.argv[1])
left = "populated 1" in (c/"cgroup.events").read_text()
if left:
    (c/"cgroup.kill").write_text("1")
deadline = time.monotonic()+5
while "populated 1" in (c/"cgroup.events").read_text():
    if time.monotonic() >= deadline: raise RuntimeError("private cgroup still populated")
    time.sleep(.05)
for directory, _, _ in os.walk(c, topdown=False):
    os.rmdir(directory)
sys.exit(3 if left else 0)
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

def stop_relay():
    worker = kids.get("worker")
    if worker and exited(worker):
        errors.append("the worker's launcher had exited before the relay was stopped")
    relay_stop.set()
    if observer:
        observer.join(2)
        if observer.is_alive():
            raise RuntimeError("observer still running")
    if listener:
        listener.close()

def stop_worker():
    # Closing the worker's scheduler connection is its ordinary shutdown, which joins the scrub
    # thread. SIGTERM is the fallback.
    p = kids.get("worker")
    if not p:
        return
    try:
        rc = p.wait(5)
    except sp.TimeoutExpired:
        if worker_pid:
            command("worker-term", ["sudo", "-n", "python3", "-I", "-c",
                                    term_worker, worker_pid, cg/"service/cgroup.procs"])
        raise RuntimeError("the worker did not stop when its connection closed")
    record(name="worker", pid=p.pid, status=rc)
    if rc:
        raise RuntimeError(f"worker exited {rc}")

def remove_cgroup():
    if not cg:
        return
    rc = command("cgroup-cleanup", ["sudo", "-n", "python3", "-I", "-c", teardown, cg], checked=False)
    if rc == 3:
        raise RuntimeError("processes were left in the run's cgroup and were killed with it")
    if rc or cg.exists():
        raise RuntimeError(f"the run's cgroup {cg} was not removed (status {rc})")

def undo_mkdir():
    # Whether that mkdir made the name is not known, so nothing in it is killed.
    if not unsure:
        return
    undo = ["sudo", "-n", "rmdir", unsure]
    try:
        rc = command("cgroup-undo", undo, checked=False)
    except Exception as e:
        raise RuntimeError(f"mkdir of {unsure} was cut at its deadline; `{' '.join(map(str, undo))}` "
                           f"raised before returning a status: {e}")
    raise RuntimeError(f"mkdir of {unsure} was cut at its deadline; `{' '.join(map(str, undo))}` "
                       f"returned status {rc}")

def reap_launcher():
    p = kids.get("worker")
    if not p or p.returncode is not None:
        return
    try:
        rc = p.wait(5)
    except sp.TimeoutExpired:
        # Still this script's unreaped child, so the PID is the launcher's.
        command("stop-launcher", ["sudo", "-n", "kill", "-KILL", "--", p.pid], checked=False)
        rc = p.wait(5)
    record(name="worker", pid=p.pid, status=rc)
    raise RuntimeError(f"the worker's launcher ended with status {rc} after the cgroup was removed")

def check_replies():
    want = "Admitted" if case in ("clean", "resume") else "Refused(NoCapacity)"
    wrong = [line for line, (request, job, _, decision) in replies()
             if decision != want or jobs.get(request) != job]
    if wrong or failed_starts:
        raise RuntimeError(f"the worker sent what the {case} case does not allow: {wrong or 'a failed start'}")

def held_through_shutdown():
    if case != "held" or not completed_probes:
        return
    lines = scrub_lines()
    if len(lines) == 1 and not marks() and not exited(kids["holder"]) and kids["worker"].returncode == 0:
        observed("one scrub line and no mark after worker exit, holder alive",
                 "scrubs=1 clean_marks=0 | "+lines[0])

def final_card():
    query("after")
    evidence = card_clear("after")
    worker = kids.get("worker")
    # The timeout line is what shows a worker ran; the launcher's status alone does not.
    if (case == "timeout" and expected[0] in answers and worker and worker.returncode is not None
            and cg and not cg.exists()):
        observed("no compute process on card after worker exit and cgroup removal", evidence)

def remove_scratch():
    if not scratch:
        return
    command("scratch-cleanup", ["sudo", "-n", "rm", "-rf", "--one-file-system", "--", scratch])
    if scratch.exists():
        raise RuntimeError(f"{scratch} was not removed")

def unreaped():
    alive = [f"{name} pid {p.pid}" for name, p in kids.items() if p.returncode is None]
    if alive:
        raise RuntimeError(f"not reaped: {alive}")

def summarize():
    reason = (errors[0].splitlines() or ["an error with no text"])[0] if errors else "no matching evidence"
    lines = [public(("ok: " if label in answers else "MISSING: ") + label + " | " +
                    answers.get(label, reason).replace("\n", " "))
             for label in expected]
    print("\n".join(lines))
    (out/"summary.txt").write_text("\n".join(lines) + "\n")

observer = None
completed_probes = False
try:
    if platform.system() != "Linux" or platform.machine() != "x86_64" or os.getgid() == 0:
        raise RuntimeError("requires non-root uid/gid on Linux x86_64")
    timeout = os.environ.get("SCRUB_TIMEOUT_MS", "3000") if case == "timeout" else "60000"
    if not re.fullmatch(r"[1-9][0-9]{3,4}", timeout):
        raise RuntimeError("SCRUB_TIMEOUT_MS must be 1000 to 99999")
    record(os=platform.system(), kernel=platform.release(), arch=platform.machine())
    command("hardware", ["nvidia-smi", "--query-gpu=name,uuid,driver_version", "--format=csv,noheader"])
    card_model, hw_uuid, driver_version = parse_hardware_output(contents("hardware.stdout"))
    gpu_kind = derive_gpu_kind(card_model, os.environ.get("GPU_KIND"))
    record(name="gpu-target", card_model=card_model, driver_version=driver_version, gpu_kind=gpu_kind)
    command("revision", ["git", "-C", root, "rev-parse", "HEAD"], checked=False)
    command("revision-changes", ["git", "-C", root, "status", "--porcelain"], checked=False)
    names = ["rvisor", "rvisor-image", "rvisor-warden", "rvisor-worker",
             "rvisor-infra-scheduler", "rvisor-infra-api"] + ["rvisor-gpu-checkpoint"] * (case == "resume")
    candidates = [Path(os.environ["BIN_DIR"]).resolve()] if "BIN_DIR" in os.environ else [
        root / "target/release", root / "target/debug"]
    binaries = next((d for d in candidates if all(os.access(d/n, os.X_OK) for n in names)), None)
    if binaries is None:
        raise RuntimeError("no directory holds the executables: " + " ".join(names))
    cli = binaries / "rvisor"
    scratch = Path(tempfile.mkdtemp(prefix="rvgs.", dir="/tmp"))
    record(name="scratch", path=str(scratch))
    for d in ("j/gpu-brokers", "j/gpu-clean-marks", "tmp"):
        (scratch/d).mkdir(parents=True)
    env["TMPDIR"] = str(scratch/"tmp")
    cuda = os.environ.get("CUDA_HOME", "/usr/local/cuda")
    (out/"rootfs").mkdir()
    cpu_spec = None
    if case == "clean":
        spec, cpu_spec = stage_card_check_guests()
    elif case == "resume":
        stage_cuda_guest()
        spec = re.search(r"^spec_digest=([0-9a-f]{64})$", contents("import.stdout"), re.M)[1]
    else:
        guest = out/"rootfs/true"
        # A 129-byte ELF64 executable, one PT_LOAD, entry 0x400078: xor edi,edi; mov eax,60; syscall.
        guest.write_bytes(base64.b64decode("f0VMRgIBAQAAAAAAAAAAAAIAPgABAAAAeABAAAAAAABAAAAAAAAAAAAAAAAAAAAAAAAAAEAAOAABAAAAAAAAAAEAAAAFAAAAAAAAAAAAAAAAAEAAAAAAAAAAQAAAAAAAgQAAAAAAAACBAAAAAAAAAAAQAAAAAAAAMf+4PAAAAA8F"))
        guest.chmod(0o755)
        command("import", [binaries/"rvisor-image", "import", out/"rootfs", "--format", "dir",
                           "--blob-dir", out/"blobs", "--", "/true"])
        spec = re.search(r"^spec_digest=([0-9a-f]{64})$", contents("import.stdout"), re.M)[1]
    # mkdir fails on a name that exists, so only a mkdir that reported success makes the name
    # this run's. One cut at its deadline does not: teardown tries an rmdir of it.
    made = Path("/sys/fs/cgroup/rvgs." + secrets.token_hex(4))
    try:
        command("cgroup", ["sudo", "-n", "mkdir", "-m", "755", made])
    except sp.TimeoutExpired:
        unsure = made
        raise
    cg = made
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
        command("holder-build", ["cc", "-O2", "-I"+cuda+"/include", tools/"native_gpu_probe/holder.c",
                                 "-o", out/"holder", "-L"+cuda+"/lib64/stubs", "-lcuda"])
        holder = command("holder", [out/"holder", os.getpid()], service=True)
        holding = until("holder's complete readiness line",
                        lambda: re.search(r"^HOLDING[^\n]*\n", contents("holder.stdout"), re.M))
    query("before")
    rows = contents("before-gpu.stdout").splitlines()
    if len(rows) != 1 or not re.fullmatch(r"GPU-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}, .+", rows[0]):
        raise RuntimeError("expected exactly one GPU UUID")
    uuid = rows[0].split(",")[0]
    if uuid != hw_uuid:
        raise RuntimeError(f"card UUID changed between hardware ({hw_uuid}) and before ({uuid}) queries")
    if case == "held":
        row = re.search(rf"^{holder.pid}, .+", contents("before-apps.stdout"), re.M)
        if not row:
            raise RuntimeError("holder PID missing from pre-worker compute list")
        observed("holder ready and on card", holding[0].strip()+" | "+row[0])
    else:
        card_clear("before")
    worker = command("worker", ["sudo", "-n", "bash", "-c", launcher, "launch", cg,
                     scratch/"tmp", cuda,
                     binaries/"rvisor-worker", "--control-plane", peer, "--listen", "127.0.0.1:0",
                     "--addr-file", scratch/"worker.addr", "--blob-dir", out/"blobs", "--journal-dir", scratch/"j",
                     "--warden-bin", binaries/"rvisor-warden", "--peer-key-file", peer_key, "--cgroup-root", cg,
                     "--gpu-broker-cgroup-parent", cg, "--gpu-broker-uid", os.getuid(),
                     "--gpu-broker-gid", os.getgid(), "--gpu-scrub-command", scrub,
                     "--gpu-scrub-timeout-ms", timeout], service=True)
    worker_pid = int(until("actual worker PID", lambda: re.search(r"^worker_pid=(\d+)\n",
                           contents("worker.stdout"), re.M))[1])
    record(name="worker-exec", pid=worker_pid, sudo_pid=worker.pid)
    if case == "clean":
        observed("first scrub line clean, one mark", clean_scrub(1))
        cpu_job, line = submit("cpu", "Admitted", 500, 1024, gpu_kind=None, spec_digest=cpu_spec)
        observed("CPU job without --gpu admitted", line)
        cpu_exit = wait_exit("cpu", cpu_job)
        no_gpu = ask("output-cpu", ["output", cpu_job],
                     r"^NO_GPU ok dev_nvidia=0 cuInit=(-?\d+)\r?$", 30)
        if int(no_gpu[1]) == 0:
            raise RuntimeError(f"CPU job unexpectedly succeeded cuInit: {no_gpu[0].strip()}")
        if len(scrub_lines()) != 1 or len(marks()) != 1:
            raise RuntimeError(f"CPU job changed scrub state: scrubs={len(scrub_lines())} marks={len(marks())}")
        observed("CPU guest saw no GPU, exited zero, and left the card unscrubbed",
                 f"{no_gpu[0].strip()} | {cpu_exit}")
        id_pat = rf"^GPU count=1 uuid={re.escape(uuid)} model={re.escape(card_model)}\r?$"
        first, line = submit(1, "Admitted", 500, 1024, gpu_kind=gpu_kind, spec_digest=spec)
        observed("first GPU job admitted", f"gpu={gpu_kind} | {line}")
        first_exit = wait_exit(1, first)
        first_id = ask("output-1", ["output", first], id_pat, 30)
        observed("first GPU guest saw card UUID and model and exited zero",
                 f"{first_id[0].strip()} | {first_exit}")
        observed("second scrub line clean, one mark", clean_scrub(2))
        second, line = submit(2, "Admitted", 500, 1024, gpu_kind=gpu_kind, spec_digest=spec)
        observed("second GPU job, submitted after that line, admitted", f"gpu={gpu_kind} | {line}")
        second_exit = wait_exit(2, second)
        second_id = ask("output-2", ["output", second], id_pat, 30)
        observed("second GPU guest saw card UUID and model and exited zero",
                 f"{second_id[0].strip()} | {second_exit}")
        clean_scrub(3)  # Let the second GPU job's release finish before shutdown.
    elif case == "resume":
        observed("first scrub line clean, one mark", clean_scrub(1))
        guest_mem = resume_guest_memory_mib(resume_mib)
        job, line = submit(1, "Admitted", 1000, guest_mem, gpu_kind=gpu_kind)
        observed("CUDA job admitted", f"gpu={gpu_kind} mib={resume_mib} ram_mib={guest_mem} | {line}")
        ready = ask("output-ready", ["output", job], rf"^READY pid=(\d+) mib={resume_mib}\r?$", 180)
        first = ask("get-first", ["get", job], r"^epoch: (\d+)$", 30)
        observed(f"guest ready with {resume_mib} MiB of device memory",
                 f"{job} epoch={first[1]} {ready[0].strip()}")
        began = time.monotonic()
        command("snapshot", [cli, "--url", api_url, "--request-timeout-ms", "60000", "snapshot", job,
                             "--mode", "stop"], timeout=70)
        took = time.monotonic() - began
        text = contents("snapshot.stdout")
        manifest = re.search(r"^manifest_digest: ([0-9a-f]{64})$", text, re.M)
        if not manifest or not re.search(r"^captured_parts: 7$", text, re.M) or not (out/"blobs/i"/manifest[1]).exists():
            raise RuntimeError(f"snapshot answer or manifest blob not as expected: {text!r}")
        observed("stop snapshot answered with the GPU part",
                 f"{job} manifest={manifest[1]} captured_parts=7 answered_in_ms={took * 1000:.0f}")
        ask("get-stopped", ["get", job], r"^state: stopped$", 30)
        text = contents("get-stopped.stdout")
        # After a committed Stop snapshot, finish_stop() sends grace-0 terminate (-9) if the
        # warden has not yet closed its control socket while tearing down large guest memory.
        gone = re.search(r"^exit: reason=moved exit_code=(?:0|-9) .*", text, re.M)
        if not gone or not re.search(rf"^last_snapshot: {manifest[1]}$", text, re.M):
            raise RuntimeError(f"stopped job's record not as expected: {text!r}")
        observed("job stopped with that snapshot", f"{job} state: stopped | {gone[0]}")
        observed("second scrub line clean, one mark", clean_scrub(2))
        took = "rvisor-warden: GPU checkpoint resume took "
        if worker_lines(took):
            raise RuntimeError("a GPU resume line before the resume was asked for")
        resume_began = time.monotonic()
        observed("resume of the same job, submitted after that line, admitted", resume(job, manifest[1]))
        ask("get-running", ["get", job], r"^state: running$", 300)
        resume_wall_ms = (time.monotonic() - resume_began) * 1000
        again = re.search(r"^epoch: (\d+)$", contents("get-running.stdout"), re.M)
        lines = worker_lines(took)
        if not again or again[1] == first[1] or len(lines) != 1 or not re.fullmatch(took + r"\d+ ms", lines[0]):
            raise RuntimeError(f"resumed job's epoch or the warden's resume lines not as expected: {lines}")
        observed("job running under another epoch, one GPU resume line from the warden",
                 f"{job} epoch={again[1]} wall_to_running_ms={resume_wall_ms:.0f} | {lines[0]}")
        state = ask("exec-state", ["exec", job, "--timeout-ms", "10000", "--", "/bench/ckpt", "state", ready[1]],
                    r"^state=running \(\d+\)\r?$", 30)
        observed("ckpt state in the guest reports the restored process running", f"pid={ready[1]} {state[0].strip()}")
        command("attach", [cli, "--url", api_url, "attach", job, "--no-tty"], checked=False, timeout=70,
                feed=b"verify\n")
        verified = ask("output-verify", ["output", job], r"^VERIFY ok mismatches=0\r?$", 120)
        if "READY" in contents("output-verify.stdout") or len(worker_lines(took)) != 1:
            raise RuntimeError("the resumed job printed READY again, or the warden resumed twice")
        observed("restored guest verified its device memory after one more launch, no second READY",
                 verified[0].strip())
        observed("restored guest exited zero", wait_exit(3, job))
        clean_scrub(3)  # Let the job's release finish before shutdown.
    else:
        if case == "held":
            line = verdict(1, r"scrub command failed; exit status: 1; scrub: dirty: .*")
            if not re.search(rf"before: compute processes on the card: .*\b{holder.pid}\b", line):
                raise RuntimeError("dirty reason does not identify this holder")
            observed("scrub line with exit 1 and a dirty verdict naming the holder", line)
        else:
            # The scrub's group leader is found in this run's cgroup as a child of the worker.
            def scrub_group():
                for item in (cg/"service/cgroup.procs").read_text().split():
                    p = int(item)
                    if p != worker_pid:
                        try:
                            fields = Path(f"/proc/{p}/stat").read_bytes().rsplit(b")",1)[1].split()
                        except (FileNotFoundError, ProcessLookupError):
                            continue
                        if int(fields[1]) == worker_pid and int(fields[2]) == p:
                            return p
            pg = until("live scrub group", scrub_group, 8)
            record(name="observed-scrub-group", pid=pg, pgid=pg)
            line = verdict(1, r"scrub command timed out; signal: 9(?: \(SIGKILL\))?; .*")
            members = (cg/"service/cgroup.procs").read_text().split()
            if members != [str(worker_pid)] or Path(f"/proc/{pg}").exists():
                raise RuntimeError(f"scrub PID still present or unexpected service members {members}")
            observed("timeout line, group leader gone, worker alone in its leaf",
                     f"{line} | pgid={pg} remaining={worker_pid}")
            query("post-timeout")
            observed("no compute process on card before the script stops the worker", card_clear("post-timeout"))
        number = 2 if case == "held" else 1
        for n in range(1, number+1):
            job, line = submit(n, "Refused(NoCapacity)", gpu_kind=gpu_kind)
            if marks():
                raise RuntimeError("unexpected persistent clean mark")
            label = (("first job refused", "second job refused")[n-1] if case == "held"
                     else "job submitted after the timeout line refused")
            observed(label, line)
            command(f"get-{n}", [cli, "--url", api_url, "get", job])
        completed_probes = True
    check()
except (Exception, KeyboardInterrupt) as e:
    errors.append(str(e))
    sys.stderr.write(public(traceback.format_exc()))
finally:
    stopping = True
    # The worker goes first, before the holder lets go of the card.
    for step in (stop_relay, stop_worker, remove_cgroup, undo_mkdir, reap_launcher, check_replies,
                 held_through_shutdown):
        guarded(step)
    for name in ("holder", "api", "scheduler"):
        guarded(stop_service, name)
    for step in (final_card, remove_scratch, unreaped):
        guarded(step)
    # From here a signal stays pending, so the flag read below is the last word on signals.
    signal.pthread_sigmask(signal.SIG_BLOCK, (signal.SIGTERM, signal.SIGINT, signal.SIGHUP))
    if interrupted:
        errors.append(f"interrupted by signal {interrupted}")
    for err in errors:
        print("error:", public(err), file=sys.stderr)
    guarded(summarize)
    sys.exit(int(bool(errors) or any(k not in answers for k in expected)))
PY
