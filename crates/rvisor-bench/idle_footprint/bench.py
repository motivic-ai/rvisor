"""Measure cgroup charges and process PSS with identical Linux guest code."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import select
import subprocess
import tempfile
import time

READY = b"idle-probe-ready"
MIB = 1024 * 1024


def prepare(root):
    fs = root / "rootfs"
    (fs / "dev").mkdir(parents=True)
    os.mknod(fs / "dev/console", 0o20600, os.makedev(5, 1))
    subprocess.run(["cc", "-O2", "-static", "-s", Path(__file__).with_name("idle.c"),
                    "-o", fs / "init"], check=True)
    disk = root / "disk.ext4"
    with disk.open("wb") as f:
        f.truncate(16 * MIB)
    subprocess.run(["mke2fs", "-q", "-t", "ext4", "-d", fs, "-F", disk], check=True)
    spec = {"ociVersion": "1.0.2", "root": {"path": "rootfs", "readonly": True},
            "process": {"terminal": False, "user": {"uid": 0, "gid": 0}, "args": ["/init"],
                        "cwd": "/", "env": [], "noNewPrivileges": True},
            "mounts": [], "linux": {"namespaces": [{"type": kind} for kind in
                                                    ["pid", "mount", "ipc", "uts", "network"]]}}
    (root / "config.json").write_text(json.dumps(spec))


def command(kind, number, root, state, args):
    app = root / "rootfs/init"
    if kind == "native":
        return [app]
    if kind == "rvisor":
        return [args.warden, "--platform=systrap", "--run", app]
    if kind == "runsc":
        return ["unshare", "--mount", "--propagation", "private", args.runsc, f"--root={state / str(number)}", "--ignore-cgroups", "--network=none",
                "--platform=systrap", "run", "--bundle", root, f"idle-{number}"]
    memory = int(kind.split("-")[-1])
    config = state / "firecracker.json"
    config.write_text(json.dumps({
        "boot-source": {"kernel_image_path": str(args.kernel),
                        "boot_args": "console=ttyS0 quiet reboot=k panic=1 pci=off root=/dev/vda ro init=/init"},
        "drives": [{"drive_id": "rootfs", "path_on_host": str(root / "disk.ext4"),
                    "is_root_device": True, "is_read_only": True}],
        "machine-config": {"vcpu_count": 1, "mem_size_mib": memory, "smt": False},
    }))
    return [args.firecracker, "--no-api", "--config-file", config]


def memory_mapping(pid, memory):
    """Collect PSS of the guest RAM VMA when its exact configured size is unique."""
    with Path(f"/proc/{pid}/smaps").open() as f:
        text = f.read()
    maps = re.split(r"(?m)(?=^[0-9a-f]+-[0-9a-f]+ )", text)
    sizes = [part for part in maps if re.search(rf"(?m)^Size:\s+{memory * 1024} kB$", part)]
    if len(sizes) != 1:
        return None
    return int(re.search(r"(?m)^Pss:\s+(\d+) kB$", sizes[0])[1]) / 1024


def measure(group, kind):
    pids = (group / "cgroup.procs").read_text().split()
    pss_kib = sum(int(re.search(r"(?m)^Pss:\s+(\d+) kB$",
                                Path(f"/proc/{pid}/smaps_rollup").read_text())[1]) for pid in pids)
    stats = dict(line.split() for line in (group / "memory.stat").read_text().splitlines())
    row = {"processes": len(pids), "pss_mib": pss_kib / 1024,
           "charged_mib": int((group / "memory.current").read_text()) / MIB,
           **{f"{key}_mib": int(stats[key]) / MIB for key in ["anon", "file", "kernel"]}}
    if kind.startswith("firecracker"):
        maps = [memory_mapping(pid, int(kind.split("-")[-1])) for pid in pids]
        row["guest_ram_pss_mib"] = sum(maps) if all(x is not None for x in maps) else None
    return row


@contextmanager
def owned_group(parent):
    group = Path(tempfile.mkdtemp(dir=parent, prefix="idle-probe-"))
    children = []
    try:
        yield group, children
    finally:
        try:
            (group / "cgroup.kill").write_text("1")
        finally:
            for child in children:
                child.wait(timeout=15)
                if child.stdout is not None:
                    child.stdout.close()
            deadline = time.monotonic() + 10
            while (group / "cgroup.procs").read_text().strip() and time.monotonic() < deadline:
                time.sleep(.02)
            group.rmdir()


def cohort(root, kind, args, levels):
    with tempfile.TemporaryDirectory(dir=root) as tmp, owned_group(args.cgroup_parent) as (group, children):
        state = Path(tmp)
        for count in range(1, max(levels) + 1):
            cmd = command(kind, count, root, state, args)
            start = time.monotonic_ns()
            if count == 1:
                cohort_start = start
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                    stdin=subprocess.DEVNULL,
                                    preexec_fn=lambda: (group / "cgroup.procs").write_text("0"))
            children.append(proc)
            deadline = time.monotonic() + 15
            tail = b""
            while READY not in tail:
                if not select.select([proc.stdout], [], [], max(0, deadline - time.monotonic()))[0]:
                    raise TimeoutError(f"{kind} failed to become ready: {tail!r}")
                data = os.read(proc.stdout.fileno(), 8192)
                if not data:
                    raise RuntimeError(f"{kind} exited before readiness: {tail!r}")
                tail = tail[-3000:] + data
            if args.serial_ready:
                ready = time.monotonic_ns()
                if count == max(levels) and any(p.poll() is not None for p in children):
                    raise RuntimeError(f"{kind} exited before the cohort was full")
                yield {"count": count, "exec_to_marker_ms": (ready - start) / 1e6,
                       "cohort_elapsed_ms": (ready - cohort_start) / 1e6}
            elif count in levels:
                # Let the launcher finish and the live processes settle.
                time.sleep(.5)
                if any(p.poll() is not None for p in children):
                    raise RuntimeError(f"guest in {kind} exited after reporting ready")
                yield {"count": count, **measure(group, kind)}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    for name in ["warden", "runsc", "firecracker", "kernel"]:
        ap.add_argument("--" + name, type=lambda value: Path(value).resolve(strict=True), required=True)
    ap.add_argument("--counts", type=int, nargs="+", default=[1, 4, 8])
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--serial-ready", action="store_true",
                    help="time each launch to the guest marker while retaining guests; skip memory samples")
    ap.add_argument("--cgroup-parent", type=Path, default=Path("/sys/fs/cgroup"))
    args = ap.parse_args()
    if not (1 <= min(args.counts) <= max(args.counts) <= 32 and args.runs > 0):
        ap.error("use cohort sizes 1–32 and a positive number of repeats")
    kinds = ["native", "runsc", "rvisor", "firecracker-128", "firecracker-512"]
    with tempfile.TemporaryDirectory(prefix="idle_footprint-") as tmp:
        root = Path(tmp)
        prepare(root)
        for trial in range(args.runs + 1):
            # One unrecorded cycle faults in common tools and the guest kernel/image.
            order = kinds[trial % len(kinds):] + kinds[:trial % len(kinds)]
            for kind in order:
                for row in cohort(root, kind, args, args.counts if trial else [1]):
                    if trial:
                        print(json.dumps({"trial": trial, "runtime": kind, **row}), flush=True)


if __name__ == "__main__":
    main()
