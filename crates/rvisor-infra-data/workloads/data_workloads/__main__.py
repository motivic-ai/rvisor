"""CLI entry point: `python3 -m data_workloads run ...` and `check ...`."""

from __future__ import annotations

import argparse
import json
import multiprocessing
import os
from pathlib import Path
import secrets
import sys
import tempfile
import threading
from typing import Any, Sequence

from .checker import check_history_files
from .history import BadHistoryError, HistoryRecorder
from .memory import MemoryAdapter
from .ports import Adapter
from .rvisor_adapter import RvisorAdapter
from .workloads import (
    ALL_WORKLOADS,
    COMPARABLE_WORKLOADS,
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_DICT_RW,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_RING_FANOUT,
    WorkloadConfig,
    run_counter_client,
    run_dict_rw_client,
    run_lock_fencing_client,
    run_queue_consumer_client,
    run_queue_producer_client,
    run_ring_appender_client,
    run_ring_reader_client,
    run_workload_threaded,
    validate_capabilities,
)


def _parse_workloads(raw: str) -> list[str]:
    norm = raw.strip().lower()
    if norm == "all":
        return list(ALL_WORKLOADS)
    if norm == "comparable":
        return list(COMPARABLE_WORKLOADS)
    out: list[str] = []
    for part in raw.split(","):
        name = part.strip()
        if not name:
            continue
        if name not in ALL_WORKLOADS:
            raise ValueError(
                f"unknown workload {name!r} (expected one of {ALL_WORKLOADS}, 'all', or 'comparable')"
            )
        if name not in out:
            out.append(name)
    if not out:
        raise ValueError("at least one workload must be selected")
    return out


def _make_rvisor_adapter(kwargs: dict[str, Any]) -> RvisorAdapter:
    return RvisorAdapter(
        kwargs["urls"],
        namespace=kwargs["namespace"],
        consistency=kwargs["consistency"],
        durable=kwargs["durable"],
        durability_label=kwargs["durability_label"],
        stale_ok=kwargs["stale_ok"],
        timeout=kwargs["timeout"],
        open_timeout=kwargs["open_timeout"],
        ring_capacity=kwargs["ring_capacity"],
    )


def _proc_worker(
    workload: str,
    role: str,
    client_id: str,
    client_index: int,
    config: WorkloadConfig,
    rvisor_kwargs: dict[str, Any],
    history_path: str,
    phase_done: Any,
    writers_done_barrier: Any,
) -> None:
    """Top-level worker entry point for `--mode processes` (picklable under `spawn`)."""
    adapter = _make_rvisor_adapter(rvisor_kwargs)
    try:
        with HistoryRecorder(
            history_path,
            workload=workload,
            adapter=adapter.name,
            labels=adapter.labels(),
        ) as recorder:
            if workload == WORKLOAD_DICT_RW:
                client = run_dict_rw_client(
                    adapter,
                    config,
                    client_id,
                    client_index,
                    recorder,
                    run_final_read=False,
                )
                writers_done_barrier.wait()
                client.final_read(recorder)
            elif workload == WORKLOAD_QUEUE_MPMC:
                if role == "producer":
                    run_queue_producer_client(
                        adapter, config, client_id, client_index, recorder
                    )
                else:
                    run_queue_consumer_client(
                        adapter,
                        config,
                        client_id,
                        client_index,
                        recorder,
                        producers_done=phase_done,
                    )
            elif workload == WORKLOAD_COUNTER_CONTEND:
                client = run_counter_client(
                    adapter,
                    config,
                    client_id,
                    client_index,
                    recorder,
                    run_final_read=False,
                )
                writers_done_barrier.wait()
                if client_index == 0:
                    client.final_read(recorder)
            elif workload == WORKLOAD_LOCK_FENCING:
                run_lock_fencing_client(
                    adapter, config, client_id, client_index, recorder
                )
            elif workload == WORKLOAD_RING_FANOUT:
                if role == "appender":
                    run_ring_appender_client(
                        adapter, config, client_id, client_index, recorder
                    )
                else:
                    run_ring_reader_client(
                        adapter,
                        config,
                        client_id,
                        client_index,
                        recorder,
                        appenders_done=phase_done,
                    )
            else:
                raise ValueError(f"unsupported workload {workload!r}")
    finally:
        adapter.close()


def _run_workload_processes(
    workload: str,
    config: WorkloadConfig,
    rvisor_kwargs: dict[str, Any],
    out_dir: Path,
) -> list[Path]:
    """Run all clients of `workload` as separate local OS processes."""
    ctx = multiprocessing.get_context("spawn")
    n = max(1, int(config.num_clients))
    history_paths: list[Path] = []

    if workload == WORKLOAD_DICT_RW:
        barrier = ctx.Barrier(n)
        procs = []
        for i in range(n):
            cid = f"dict-c{i}"
            hpath = out_dir / f"{workload}_{cid}.jsonl"
            history_paths.append(hpath)
            p = ctx.Process(
                target=_proc_worker,
                args=(workload, "client", cid, i, config, rvisor_kwargs, str(hpath), None, barrier),
            )
            procs.append(p)
        for p in procs:
            p.start()
        for p in procs:
            p.join()
        _check_proc_exits(workload, procs)
        return history_paths

    if workload == WORKLOAD_COUNTER_CONTEND:
        barrier = ctx.Barrier(n)
        procs = []
        for i in range(n):
            cid = f"ctr-c{i}"
            hpath = out_dir / f"{workload}_{cid}.jsonl"
            history_paths.append(hpath)
            p = ctx.Process(
                target=_proc_worker,
                args=(workload, "client", cid, i, config, rvisor_kwargs, str(hpath), None, barrier),
            )
            procs.append(p)
        for p in procs:
            p.start()
        for p in procs:
            p.join()
        _check_proc_exits(workload, procs)
        return history_paths

    if workload == WORKLOAD_LOCK_FENCING:
        eff_n = max(2, n)
        procs = []
        for i in range(eff_n):
            cid = f"lock-c{i}"
            hpath = out_dir / f"{workload}_{cid}.jsonl"
            history_paths.append(hpath)
            p = ctx.Process(
                target=_proc_worker,
                args=(workload, "client", cid, i, config, rvisor_kwargs, str(hpath), None, None),
            )
            procs.append(p)
        for p in procs:
            p.start()
        for p in procs:
            p.join()
        _check_proc_exits(workload, procs)
        return history_paths

    if workload == WORKLOAD_QUEUE_MPMC:
        n_prod = max(1, n // 2)
        n_cons = max(1, n - n_prod)
        done_ev = ctx.Event()
        prod_procs = []
        cons_procs = []
        for i in range(n_cons):
            cid = f"q-c{i}"
            hpath = out_dir / f"{workload}_{cid}.jsonl"
            history_paths.append(hpath)
            cons_procs.append(
                ctx.Process(
                    target=_proc_worker,
                    args=(workload, "consumer", cid, i, config, rvisor_kwargs, str(hpath), done_ev, None),
                )
            )
        for i in range(n_prod):
            cid = f"q-p{i}"
            hpath = out_dir / f"{workload}_{cid}.jsonl"
            history_paths.append(hpath)
            prod_procs.append(
                ctx.Process(
                    target=_proc_worker,
                    args=(workload, "producer", cid, i, config, rvisor_kwargs, str(hpath), None, None),
                )
            )
        for p in cons_procs:
            p.start()
        for p in prod_procs:
            p.start()
        for p in prod_procs:
            p.join()
        done_ev.set()
        for p in cons_procs:
            p.join()
        _check_proc_exits(workload, prod_procs + cons_procs)
        return history_paths

    if workload == WORKLOAD_RING_FANOUT:
        n_app = max(1, n // 2)
        n_read = max(1, n - n_app)
        done_ev = ctx.Event()
        app_procs = []
        read_procs = []
        for i in range(n_read):
            cid = f"ring-r{i}"
            hpath = out_dir / f"{workload}_{cid}.jsonl"
            history_paths.append(hpath)
            read_procs.append(
                ctx.Process(
                    target=_proc_worker,
                    args=(workload, "reader", cid, i, config, rvisor_kwargs, str(hpath), done_ev, None),
                )
            )
        for i in range(n_app):
            cid = f"ring-a{i}"
            hpath = out_dir / f"{workload}_{cid}.jsonl"
            history_paths.append(hpath)
            app_procs.append(
                ctx.Process(
                    target=_proc_worker,
                    args=(workload, "appender", cid, i, config, rvisor_kwargs, str(hpath), None, None),
                )
            )
        for p in read_procs:
            p.start()
        for p in app_procs:
            p.start()
        for p in app_procs:
            p.join()
        done_ev.set()
        for p in read_procs:
            p.join()
        _check_proc_exits(workload, app_procs + read_procs)
        return history_paths

    raise ValueError(f"unsupported workload {workload!r}")


def _check_proc_exits(workload: str, procs: Sequence[Any]) -> None:
    bad = [(p.name, p.exitcode) for p in procs if p.exitcode != 0]
    if bad:
        raise RuntimeError(f"workload {workload!r} worker processes failed: {bad}")


def _format_result_row(wl: str, info: dict[str, Any]) -> str:
    labels = info.get("labels") or {}
    label_str = " ".join(f"{k}={v}" for k, v in sorted(labels.items()))
    outcomes = info.get("outcomes") or {}
    lat = info.get("latency_ms") or {}
    lat_parts = [
        f"{op}:p50={vals['p50_ms']}ms/p95={vals['p95_ms']}ms/p99={vals['p99_ms']}ms"
        for op, vals in sorted(lat.items())
    ]
    return (
        f"workload={wl} {label_str} "
        f"ok={outcomes.get('ok', 0)} rejected={outcomes.get('rejected', 0)} "
        f"ambiguous={outcomes.get('ambiguous', 0)} "
        f"violations={info.get('violation_count', 0)} "
        f"throughput={info.get('throughput_ops_s', 0.0)}ops/s "
        f"duration={info.get('duration_s', 0.0)}s "
        + (" ".join(lat_parts) if lat_parts else "")
    ).strip()


def _cmd_check(args: argparse.Namespace) -> int:
    paths: list[Path] = []
    for raw in args.files:
        p = Path(raw)
        if p.is_dir():
            found = sorted(p.glob("*.jsonl"))
            if not found:
                print(f"error: no .jsonl files in directory {p}", file=sys.stderr)
                return 2
            paths.extend(found)
        else:
            paths.append(p)
    try:
        summary = check_history_files(paths)
    except BadHistoryError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    text = json.dumps(summary, indent=2, sort_keys=True)
    print(text)
    if args.json_out:
        out_p = Path(args.json_out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(text + "\n", encoding="utf-8")
    return 0 if summary["ok"] else 1


def _cmd_run(args: argparse.Namespace) -> int:
    try:
        workloads = _parse_workloads(args.workloads)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    if args.clients < 1:
        print("error: --clients must be >= 1", file=sys.stderr)
        return 2
    if args.payload_bytes < 8:
        print("error: --payload-bytes must be >= 8", file=sys.stderr)
        return 2

    ops_per_client = args.ops
    duration_s = args.duration
    if ops_per_client is None and duration_s is None:
        ops_per_client = 50
    if ops_per_client is not None and ops_per_client < 1:
        print("error: --ops must be >= 1", file=sys.stderr)
        return 2
    if duration_s is not None and duration_s <= 0.0:
        print("error: --duration must be > 0", file=sys.stderr)
        return 2

    if args.adapter == "memory" and args.mode == "processes":
        print(
            "error: --mode processes requires a networked adapter (not 'memory')",
            file=sys.stderr,
        )
        return 2

    temp_dir: tempfile.TemporaryDirectory[str] | None = None
    if args.out_dir:
        out_dir = Path(args.out_dir)
        out_dir.mkdir(parents=True, exist_ok=True)
    else:
        temp_dir = tempfile.TemporaryDirectory(prefix="data-workloads-")
        out_dir = Path(temp_dir.name)

    name_prefix = args.name_prefix or f"wl-{secrets.token_hex(4)}"
    config = WorkloadConfig(
        name_prefix=name_prefix,
        num_clients=args.clients,
        ops_per_client=ops_per_client,
        duration_s=duration_s,
        payload_bytes=args.payload_bytes,
        seed=args.seed,
        keys_per_client=args.keys_per_client,
        lock_ttl_s=args.lock_ttl,
        lock_acquire_timeout_s=args.lock_acquire_timeout,
        stall_prob=args.stall_prob,
    )

    adapter: Adapter | None = None
    rvisor_kwargs: dict[str, Any] | None = None
    try:
        if args.adapter == "memory":
            adapter = MemoryAdapter(ring_capacity=args.ring_capacity)
        elif args.adapter == "rvisor":
            urls: list[str] = []
            for raw_u in args.urls or []:
                for part in raw_u.split(","):
                    if part.strip():
                        urls.append(part.strip())
            if not urls:
                env_url = os.environ.get("RVISOR_DATA_URL", "").strip()
                if env_url:
                    urls = [env_url]
            if not urls:
                print(
                    "error: --adapter rvisor requires --urls or RVISOR_DATA_URL",
                    file=sys.stderr,
                )
                return 2
            rvisor_kwargs = {
                "urls": urls,
                "namespace": args.namespace,
                "consistency": args.consistency,
                "durable": args.durable,
                "durability_label": args.durability_label,
                "stale_ok": args.stale_ok,
                "timeout": args.timeout,
                "open_timeout": args.open_timeout,
                "ring_capacity": args.ring_capacity,
            }
            adapter = _make_rvisor_adapter(rvisor_kwargs)
        else:
            print(f"error: unknown adapter {args.adapter!r}", file=sys.stderr)
            return 2

        for wl in workloads:
            validate_capabilities(adapter, wl)

        history_files: list[Path] = []
        if args.mode == "processes":
            assert rvisor_kwargs is not None
            # Close parent adapter before spawning worker processes.
            adapter.close()
            adapter = None
            if args.parallel_workloads and len(workloads) > 1:
                results: dict[str, list[Path]] = {}
                errs: list[BaseException] = []
                lock = threading.Lock()

                def _run_proc_wl(w: str) -> None:
                    try:
                        files = _run_workload_processes(w, config, rvisor_kwargs, out_dir)
                        with lock:
                            results[w] = files
                    except BaseException as exc:
                        with lock:
                            errs.append(exc)

                threads = [
                    threading.Thread(target=_run_proc_wl, args=(wl,), name=f"proc-{wl}")
                    for wl in workloads
                ]
                for t in threads:
                    t.start()
                for t in threads:
                    t.join()
                if errs:
                    raise errs[0]
                for wl in workloads:
                    history_files.extend(results[wl])
            else:
                for wl in workloads:
                    history_files.extend(
                        _run_workload_processes(wl, config, rvisor_kwargs, out_dir)
                    )
        else:
            assert adapter is not None
            if args.parallel_workloads and len(workloads) > 1:
                errs = []
                lock = threading.Lock()
                paths_by_wl: dict[str, Path] = {}

                def _run_thread_wl(w: str) -> None:
                    hpath = out_dir / f"{w}.jsonl"
                    with lock:
                        paths_by_wl[w] = hpath
                    try:
                        assert adapter is not None
                        with HistoryRecorder(
                            hpath,
                            workload=w,
                            adapter=adapter.name,
                            labels=adapter.labels(),
                        ) as rec:
                            run_workload_threaded(w, adapter, config, rec)
                    except BaseException as exc:
                        with lock:
                            errs.append(exc)

                threads = [
                    threading.Thread(target=_run_thread_wl, args=(wl,), name=f"wl-{wl}")
                    for wl in workloads
                ]
                for t in threads:
                    t.start()
                for t in threads:
                    t.join()
                if errs:
                    raise errs[0]
                history_files = [paths_by_wl[wl] for wl in workloads]
            else:
                for wl in workloads:
                    hpath = out_dir / f"{wl}.jsonl"
                    with HistoryRecorder(
                        hpath,
                        workload=wl,
                        adapter=adapter.name,
                        labels=adapter.labels(),
                    ) as rec:
                        run_workload_threaded(wl, adapter, config, rec)
                    history_files.append(hpath)

        summary = check_history_files(history_files)
        summary_text = json.dumps(summary, indent=2, sort_keys=True)
        (out_dir / "summary.json").write_text(summary_text + "\n", encoding="utf-8")
        if args.summary_json:
            sp = Path(args.summary_json)
            sp.parent.mkdir(parents=True, exist_ok=True)
            sp.write_text(summary_text + "\n", encoding="utf-8")

        if args.json:
            print(summary_text)
        else:
            for wl in workloads:
                info = summary["workloads"].get(wl)
                if info is not None:
                    print(_format_result_row(wl, info))
            if not summary["ok"]:
                print(summary_text, file=sys.stderr)

        return 0 if summary["ok"] else 1
    except BadHistoryError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    finally:
        if adapter is not None:
            adapter.close()
        if temp_dir is not None:
            temp_dir.cleanup()


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="python3 -m data_workloads",
        description="Run and check data-primitive workloads.",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_run = sub.add_parser("run", help="Run workloads and check recorded histories.")
    p_run.add_argument(
        "--adapter",
        choices=("memory", "rvisor"),
        default="memory",
        help="Adapter backend to run against (default: memory).",
    )
    p_run.add_argument(
        "--urls",
        action="append",
        default=[],
        help="Data endpoint URL(s) for rvisor (comma-separated or repeatable).",
    )
    p_run.add_argument(
        "--workloads",
        default="all",
        help="Comma-separated workloads, 'all', or 'comparable' (default: all).",
    )
    p_run.add_argument(
        "--clients",
        type=int,
        default=2,
        help="Number of concurrent clients per workload (default: 2).",
    )
    p_run.add_argument(
        "--ops",
        type=int,
        default=None,
        help="Non-rejected operations per client (default: 50 when --duration is omitted).",
    )
    p_run.add_argument(
        "--duration",
        type=float,
        default=None,
        help="Run duration in seconds per workload (optional).",
    )
    p_run.add_argument(
        "--payload-bytes",
        type=int,
        default=64,
        help="Payload size in bytes for values/items (default: 64).",
    )
    p_run.add_argument(
        "--out-dir",
        default=None,
        help="Output directory for JSONL histories and summary.json.",
    )
    p_run.add_argument(
        "--mode",
        choices=("threads", "processes"),
        default="threads",
        help="Run clients as local threads or local processes (default: threads).",
    )
    p_run.add_argument(
        "--parallel-workloads",
        action="store_true",
        help="Run all selected workloads concurrently instead of sequentially.",
    )
    p_run.add_argument(
        "--consistency",
        choices=("regional", "global"),
        default="regional",
        help="rvisor object consistency (default: regional).",
    )
    p_run.add_argument(
        "--durable",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Request durable writes on rvisor (default: true).",
    )
    p_run.add_argument(
        "--stale-ok",
        action="store_true",
        help="Allow stale reads on rvisor (sets consistency label to stale_ok).",
    )
    p_run.add_argument(
        "--durability-label",
        default=None,
        help="Override adapter durability label.",
    )
    p_run.add_argument(
        "--namespace",
        default="workloads",
        help="rvisor object namespace (default: workloads).",
    )
    p_run.add_argument(
        "--name-prefix",
        default=None,
        help="Object name prefix (default: unique per run).",
    )
    p_run.add_argument(
        "--timeout",
        type=float,
        default=10.0,
        help="rvisor client I/O timeout in seconds (default: 10.0).",
    )
    p_run.add_argument(
        "--open-timeout",
        type=float,
        default=30.0,
        help="rvisor open retry deadline in seconds (default: 30.0).",
    )
    p_run.add_argument(
        "--keys-per-client",
        type=int,
        default=4,
        help="Number of owned keys per client in dict_rw (default: 4).",
    )
    p_run.add_argument(
        "--lock-ttl",
        type=float,
        default=0.2,
        help="Lock TTL in seconds for lock_fencing (default: 0.2).",
    )
    p_run.add_argument(
        "--lock-acquire-timeout",
        type=float,
        default=1.5,
        help="Lock acquire wait timeout in seconds for lock_fencing (default: 1.5).",
    )
    p_run.add_argument(
        "--stall-prob",
        type=float,
        default=0.35,
        help="Probability a lock holder stalls past TTL in lock_fencing (default: 0.35).",
    )
    p_run.add_argument(
        "--ring-capacity",
        type=int,
        default=65536,
        help="Ring capacity in entries (default: 65536).",
    )
    p_run.add_argument(
        "--seed",
        type=int,
        default=1,
        help="PRNG seed for workload clients (default: 1).",
    )
    p_run.add_argument(
        "--summary-json",
        default=None,
        help="Optional extra path to write the checker JSON summary.",
    )
    p_run.add_argument(
        "--json",
        action="store_true",
        help="Print the full checker JSON summary to stdout instead of result rows.",
    )
    p_run.set_defaults(func=_cmd_run)

    p_check = sub.add_parser("check", help="Check one or more recorded JSONL history files.")
    p_check.add_argument(
        "files",
        nargs="+",
        help="JSONL history files (or directories containing *.jsonl).",
    )
    p_check.add_argument(
        "--json-out",
        default=None,
        help="Optional path to also write the JSON summary.",
    )
    p_check.set_defaults(func=_cmd_check)

    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        return int(exc.code) if isinstance(exc.code, int) else 2
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
