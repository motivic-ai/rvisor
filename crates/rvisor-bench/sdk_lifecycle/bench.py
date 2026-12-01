"""Benchmark complete Python SDK sandbox lifecycles on explicit, preconfigured endpoints."""
import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import platform
import re
from statistics import median
import subprocess
import sys
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
PHASES = ("create", "ready_proof", "exec", "snapshot", "terminate_source", "restore",
          "restored_proof", "restored_exec", "terminate_restored")
DEFAULT_IMAGE = "python:3.12-slim@sha256:aa943ce411423c7582288f18707ff66eddcbaeb510502d747a72aeb34f30d159"


CREATE_EXEC_PHASES = ("create_exec", "terminate")


def report(path):
    rows = [json.loads(line) for line in path.read_text().splitlines()]
    scenario = next((r.get("scenario", "lifecycle") for r in rows if r["kind"] == "metadata"), "lifecycle")
    phases = CREATE_EXEC_PHASES if scenario == "create-exec" else PHASES
    completed = {(r["platform"], r["measurement"], r["run"]) for r in rows if r["kind"] == "complete"}
    for provider, mode in sorted({(key[0], key[1]) for key in completed}):
        records = [r for r in rows if r["kind"] == "phase" and r["platform"] == provider
                   and r["measurement"] == mode and (provider, mode, r["run"]) in completed]
        print(f"\n{provider}  {mode}  (medians of complete runs)")
        header = "phase              n     wall ms        wall range ms    client core-ms    client peak RSS MiB"
        if mode == "resources":
            header += "   server core-ms   cgroup peak MiB   peak above start MiB"
        print(header)
        for phase in phases:
            phase_rows = [r for r in records if r["phase"] == phase]
            if not phase_rows:
                raise ValueError(f"missing {provider} {mode} {phase}")
            def mid(key):
                return median(r[key] for r in phase_rows)
            walls = [r["wall_ms"] for r in phase_rows]
            spread = f"{min(walls):.2f}..{max(walls):.2f}"
            line = (f"{phase:17} {len(phase_rows):2d} {mid('wall_ms'):11.3f} {spread:20} "
                    f"{mid('client_cpu_core_ms'):17.3f} {mid('client_process_peak_rss_mib'):22.2f}")
            if mode == "resources":
                samples = [r["resources"] for r in phase_rows]
                cpu = median(sum(s["server_cpu_core_ms"].values()) for s in samples)
                peak = median(s["sampled_total_peak_mib"] for s in samples)
                growth = median(s["sampled_total_peak_above_start_mib"] for s in samples)
                line += f" {cpu:16.3f} {peak:17.2f} {growth:22.2f}"
            print(line)
    if not completed:
        raise ValueError("no complete lifecycle in capture")


def parse_args():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--scenario", choices=["lifecycle", "create-exec"], default="lifecycle")
    p.add_argument("--platform", choices=["both", "rvisor", "modal"], default="both")
    p.add_argument("--measurement", choices=["both", "timing", "resources"], default="timing")
    p.add_argument("--runs", type=int, default=5)
    p.add_argument("--timeout", type=int, default=120, help="maximum seconds for one phase")
    p.add_argument("--rvisor-image", help="seeded rvisor image alias for the pinned rootfs")
    p.add_argument("--modal-image", default=DEFAULT_IMAGE, help="pinned registry reference including @sha256 digest")
    p.add_argument("--modal-app", help="existing local-stack Modal app name")
    p.add_argument("--cgroups", type=Path, help="JSON scopes file for optional server measurements")
    p.add_argument("--ssh", help="observer SSH target; API endpoints must already be reachable")
    p.add_argument("--ssh-option", action="append", default=[], help="repeatable OpenSSH -o option")
    p.add_argument("--observer-sudo", action="store_true", help="run the observer with sudo -n")
    p.add_argument("--out", type=Path, default=ROOT / "target/sdk-lifecycle.jsonl")
    p.add_argument("--report", type=Path, help="summarize an existing capture and exit")
    args = p.parse_args()
    if args.report:
        return args, [], [], {}
    if args.runs < 1 or args.timeout < 1:
        p.error("--runs and --timeout must be positive")
    providers = ["rvisor", "modal"] if args.platform == "both" else [args.platform]
    modes = ["timing", "resources"] if args.measurement == "both" else [args.measurement]
    for provider in providers:
        var = "RVISOR_API_URL" if provider == "rvisor" else "MODAL_SERVER_URL"
        endpoint = urlsplit(os.environ.get(var, ""))
        if endpoint.scheme not in ("http", "https") or not endpoint.hostname:
            p.error(f"set an explicit {var} HTTP(S) endpoint for the local stack")
        if provider == "rvisor" and not args.rvisor_image:
            p.error("--rvisor-image must be the alias seeded from the same rootfs")
        if provider == "modal":
            if not args.modal_app:
                p.error("--modal-app must name an existing app")
            if not re.fullmatch(r".+@sha256:[0-9a-fA-F]{64}", args.modal_image):
                p.error("--modal-image requires a sha256-pinned registry reference")
            if endpoint.hostname == "modal.com" or endpoint.hostname.endswith(".modal.com"):
                p.error("use the local-stack Modal server")
    config = {}
    if "resources" in modes:
        if not args.cgroups:
            p.error("resources require --cgroups with non-overlapping Linux cgroup v2 paths")
        config = json.loads(args.cgroups.read_text())
        for provider in providers:
            group = config.get(provider, {})
            paths = group.get("scopes", {})
            if not paths or not all(isinstance(v, str) and Path(v).is_absolute() for v in paths.values()):
                p.error(f"configure {provider} with named, absolute cgroup paths")
            if group.get("pss") is not None and group["pss"] not in paths:
                p.error(f"{provider} pss must name a configured scope")
    return args, providers, modes, config


def run_sample(options, output):
    # Each sample starts an independent client process. SDK setup is outside phase timers.
    env = os.environ.copy()
    if options["platform"] == "rvisor":
        env.pop("RVISOR_RPC_URL", None)
    proc = subprocess.Popen([sys.executable, "-u", str(HERE / "workload.py"), json.dumps(options)],
                            stdout=output, env=env)
    try:
        status = proc.wait()
    except BaseException:
        proc.terminate()
        try:
            proc.wait(timeout=50)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        raise
    if status:
        raise RuntimeError(f"{options['platform']} {options['measurement']} run {options['run']} exited {status}")


def main():
    args, providers, modes, groups = parse_args()
    if args.report:
        report(args.report)
        return
    args.out.parent.mkdir(parents=True, exist_ok=True)
    revision = subprocess.run(["git", "-C", str(ROOT), "rev-parse", "HEAD"],
                              capture_output=True, text=True).stdout.strip() or None
    with args.out.open("x") as output:
        metadata = dict(kind="metadata", timestamp=datetime.now(timezone.utc).isoformat(), git=revision,
                        client_os=platform.system(), client_machine=platform.machine(),
                        python=platform.python_version(), rvisor_image=args.rvisor_image,
                        modal_image=args.modal_image, cgroups=groups, runs=args.runs, scenario=args.scenario)
        print(json.dumps(metadata), file=output, flush=True)
        for i in range(args.runs):
            for mode in modes:
                for provider in (providers if i % 2 == 0 else reversed(providers)):
                    options = dict(scenario=args.scenario, platform=provider, measurement=mode, run=i+1, timeout=args.timeout,
                                   rvisor_image=args.rvisor_image, modal_image=args.modal_image,
                                   modal_app=args.modal_app, cgroups=groups.get(provider), ssh=args.ssh,
                                   ssh_options=args.ssh_option, observer_sudo=args.observer_sudo)
                    print(f"{provider} {mode} {i+1}/{args.runs}", file=sys.stderr, flush=True)
                    run_sample(options, output)
    report(args.out)


if __name__ == "__main__":
    main()
