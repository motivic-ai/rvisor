#!/usr/bin/env python3
"""Single-command benchmark harness comparing tar vs per-file digest context uploads."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import platform
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Iterator, Mapping

_HERE = Path(__file__).resolve().parent
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

from digest_client import upload_digests
from tar_client import codec_available, upload_tar
from trees import (
    ManifestEntry,
    TreeManifest,
    generate_tree,
    manifest_fingerprint,
    mutate_all_mtimes,
    mutate_large_front_grow,
    mutate_large_middle,
    mutate_small_file,
    restore_tree_to_base,
)
from wire import (
    PHASES,
    UploadResult,
    WireClient,
    current_peak_rss_bytes,
    probe_server_cpu_us,
)

ALL_VARIANTS: tuple[str, ...] = (
    "tar/none",
    "tar/zstd-1",
    "tar/zstd-3",
    "digests/nocache",
    "digests/cache",
)
ALL_CONN_MODES: tuple[str, ...] = ("fresh", "warm")
SMALL_SCENARIOS: tuple[str, ...] = ("cold", "unchanged", "small_edit", "mtimes")
MIXED_SCENARIOS: tuple[str, ...] = (
    "cold",
    "unchanged",
    "small_edit",
    "mtimes",
    "middle_edit",
    "front_grow",
)


def _format_bytes(n: float) -> str:
    val = float(n)
    if val < 1024:
        return f"{int(round(val))}B"
    for unit in ("KiB", "MiB", "GiB"):
        val /= 1024.0
        if val < 1024.0 or unit == "GiB":
            return f"{val:.1f}{unit}"
    return f"{val:.1f}GiB"


def _format_ms(seconds: float) -> str:
    ms = seconds * 1000.0
    if ms >= 1000.0:
        return f"{ms:.0f}"
    if ms >= 10.0:
        return f"{ms:.1f}"
    return f"{ms:.2f}"


def _format_stat(stats: Mapping[str, float], fmt: Any, show_range: bool) -> str:
    med = fmt(stats["median"])
    if not show_range:
        return med
    return f"{med} ({fmt(stats['min'])}..{fmt(stats['max'])})"


def _aggregate_numbers(values: list[float]) -> dict[str, float]:
    return {
        "median": float(statistics.median(values)),
        "min": float(min(values)),
        "max": float(max(values)),
    }


def _drain_stream(stream: Any, log_fh: Any) -> None:
    try:
        for chunk in iter(lambda: stream.read(4096), b""):
            log_fh.write(chunk)
            log_fh.flush()
    except Exception:
        pass
    finally:
        try:
            stream.close()
        except Exception:
            pass


class ServerProcess:
    """Tracked receiver subprocess with fresh store dir and guaranteed cleanup."""

    def __init__(self, server_bin: str | Path, store_dir: Path, log_path: Path) -> None:
        self._server_bin = str(server_bin)
        self._store_dir = store_dir
        self._log_path = log_path
        self._proc: subprocess.Popen[bytes] | None = None
        self._log_fh: Any = None
        self._drain_thread: threading.Thread | None = None
        self.url: str = ""

    def __enter__(self) -> ServerProcess:
        self._store_dir.mkdir(parents=True, exist_ok=True)
        self._log_path.parent.mkdir(parents=True, exist_ok=True)
        self._log_fh = open(self._log_path, "wb")
        self._proc = subprocess.Popen(
            [
                self._server_bin,
                "--store",
                str(self._store_dir),
                "--listen",
                "127.0.0.1:0",
            ],
            stdout=subprocess.PIPE,
            stderr=self._log_fh,
            stdin=subprocess.DEVNULL,
        )
        try:
            assert self._proc.stdout is not None
            first_line = self._proc.stdout.readline()
            if not first_line:
                rc = self._proc.wait(timeout=5)
                raise RuntimeError(
                    f"receiver exited before printing listening= (exit {rc}); "
                    f"see {self._log_path.name}"
                )
            self._log_fh.write(first_line)
            self._log_fh.flush()
            text = first_line.decode("utf-8", errors="replace").strip()
            if not text.startswith("listening="):
                raise RuntimeError(f"unexpected first stdout line from receiver: {text!r}")
            addr = text.split("=", 1)[1].strip()
            self.url = f"http://{addr}"
            self._drain_thread = threading.Thread(
                target=_drain_stream,
                args=(self._proc.stdout, self._log_fh),
                daemon=True,
            )
            self._drain_thread.start()
        except Exception:
            self.__exit__(None, None, None)
            raise
        return self

    def __exit__(self, *_exc: object) -> None:
        proc = self._proc
        self._proc = None
        if proc is not None:
            if proc.poll() is None:
                try:
                    proc.terminate()
                except OSError:
                    pass
                try:
                    proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    try:
                        proc.kill()
                    except OSError:
                        pass
                    proc.wait()
            else:
                proc.wait()
        if self._drain_thread is not None:
            self._drain_thread.join(timeout=2.0)
            self._drain_thread = None
        if self._log_fh is not None:
            try:
                self._log_fh.close()
            except Exception:
                pass
            self._log_fh = None


@contextmanager
def _external_server(url: str) -> Iterator[str]:
    yield url.rstrip("/")


def _verify_listing(
    listing_entries: list[dict[str, Any]],
    manifest: TreeManifest,
    *,
    context_id: str,
    label: str,
) -> tuple[str, str, str, str]:
    """Compare server listing against manifest; fail loudly on any mismatch."""
    expected = [e.to_dict() for e in manifest.entries]
    if len(listing_entries) != len(expected):
        raise RuntimeError(
            f"{label}: listing entry count mismatch for {context_id}: "
            f"expected {len(expected)}, got {len(listing_entries)}"
        )
    for idx, (exp, got) in enumerate(zip(expected, listing_entries)):
        if exp != got:
            raise RuntimeError(
                f"{label}: listing mismatch at index {idx} for {context_id}: "
                f"expected {exp!r}, got {got!r}"
            )
    m_tree, m_files = manifest_fingerprint(manifest.entries)
    l_tree, l_files = manifest_fingerprint(listing_entries)
    if m_tree != l_tree or m_files != l_files:
        raise RuntimeError(f"{label}: digest fingerprint mismatch after entry equality check")
    return m_tree, l_tree, m_files, l_files


def _run_upload_worker(args: argparse.Namespace) -> int:
    """Child-process entry point executing a single upload with clean interpreter state."""
    url = args.server_url
    tree_dir = Path(args.tree_dir)
    variant = args.variant
    conn_mode = args.conn_mode
    stat_cache = Path(args.stat_cache) if args.stat_cache else None

    with WireClient(url, timeout=600.0) as client:
        if conn_mode == "warm":
            cpu_before = client.warm_connection()
        else:
            cpu_before = probe_server_cpu_us(url, timeout=60.0)

        if variant == "tar/none":
            res = upload_tar(client, tree_dir, codec="none", cpu_us_before=cpu_before)
        elif variant == "tar/zstd-1":
            res = upload_tar(client, tree_dir, codec="zstd-1", cpu_us_before=cpu_before)
        elif variant == "tar/zstd-3":
            res = upload_tar(client, tree_dir, codec="zstd-3", cpu_us_before=cpu_before)
        elif variant == "digests/nocache":
            res = upload_digests(
                client, tree_dir, stat_cache_path=None, cpu_us_before=cpu_before
            )
        elif variant == "digests/cache":
            if stat_cache is None:
                raise RuntimeError("digests/cache requires --stat-cache")
            res = upload_digests(
                client, tree_dir, stat_cache_path=stat_cache, cpu_us_before=cpu_before
            )
        else:
            raise ValueError(f"unknown variant: {variant!r}")

    payload = res.to_dict()
    payload["peak_rss_bytes"] = current_peak_rss_bytes()
    sys.stdout.write(json.dumps(payload, separators=(",", ":")))
    sys.stdout.flush()
    return 0


def _invoke_worker(
    *,
    server_url: str,
    tree_dir: Path,
    variant: str,
    conn_mode: str,
    stat_cache: Path | None,
) -> UploadResult:
    cmd = [
        sys.executable,
        str(Path(__file__).resolve()),
        "--worker",
        "--server-url",
        server_url,
        "--tree-dir",
        str(tree_dir),
        "--variant",
        variant,
        "--conn-mode",
        conn_mode,
    ]
    if stat_cache is not None:
        cmd.extend(["--stat-cache", str(stat_cache)])

    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        stdin=subprocess.DEVNULL,
    )
    try:
        stdout_b, stderr_b = proc.communicate()
    except BaseException:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        raise

    if proc.returncode != 0:
        err_text = stderr_b.decode("utf-8", errors="replace").strip()
        raise RuntimeError(
            f"upload worker failed for {variant} ({conn_mode}) with exit {proc.returncode}: {err_text}"
        )
    try:
        data = json.loads(stdout_b.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise RuntimeError(
            f"invalid JSON from upload worker for {variant} ({conn_mode}): {exc}"
        ) from exc
    return UploadResult.from_dict(data)


def _apply_scenario(
    scenario: str,
    tree_dir: Path,
    manifest: TreeManifest,
    seed: int,
    mutated_paths: set[str],
) -> tuple[TreeManifest, bool]:
    if scenario in ("cold", "unchanged"):
        return manifest, False
    if scenario == "small_edit":
        new_manifest, info = mutate_small_file(tree_dir, manifest, seed)
        mutated_paths.add(info["path"])
        return new_manifest, False
    if scenario == "mtimes":
        new_manifest, _ = mutate_all_mtimes(tree_dir, manifest, seed)
        return new_manifest, True
    if scenario == "middle_edit":
        new_manifest, info = mutate_large_middle(tree_dir, manifest, seed)
        mutated_paths.add(info["path"])
        return new_manifest, False
    if scenario == "front_grow":
        new_manifest, info = mutate_large_front_grow(tree_dir, manifest, seed)
        mutated_paths.add(info["path"])
        return new_manifest, False
    raise ValueError(f"unknown scenario: {scenario!r}")


def _resolve_variants(requested: list[str] | None) -> tuple[list[str], dict[str, str]]:
    wanted = list(ALL_VARIANTS) if not requested else requested
    available: list[str] = []
    unavailable: dict[str, str] = {}
    for v in wanted:
        if v not in ALL_VARIANTS:
            raise ValueError(f"unknown variant {v!r}; expected one of {', '.join(ALL_VARIANTS)}")
        if v.startswith("tar/"):
            codec = v.split("/", 1)[1]
            ok, reason = codec_available(codec)
            if not ok:
                unavailable[v] = reason or "unavailable"
                continue
        available.append(v)
    return available, unavailable


def _build_cells(
    runs: list[dict[str, Any]],
    scenarios: tuple[str, ...],
    variants: list[str],
    conn_modes: list[str],
) -> list[dict[str, Any]]:
    grouped: dict[tuple[str, str, str], list[dict[str, Any]]] = {}
    for rec in runs:
        key = (rec["scenario"], rec["variant"], rec["conn_mode"])
        grouped.setdefault(key, []).append(rec)

    scalar_fields = (
        "total_wall_s",
        "total_cpu_s",
        "server_cpu_us",
        "wire_bytes_sent",
        "wire_bytes_received",
        "store_put_bytes",
        "requests",
        "reconnects",
        "files_sent",
        "file_bytes_sent",
        "files_skipped",
        "file_bytes_skipped",
        "files_hashed",
        "peak_rss_bytes",
    )

    cells: list[dict[str, Any]] = []
    for scenario in scenarios:
        for variant in variants:
            for conn_mode in conn_modes:
                recs = grouped.get((scenario, variant, conn_mode))
                if not recs:
                    continue
                metrics: dict[str, dict[str, float]] = {}
                for field in scalar_fields:
                    vals = [float(r[field]) for r in recs if r.get(field) is not None]
                    if vals:
                        metrics[field] = _aggregate_numbers(vals)
                phase_metrics: dict[str, dict[str, dict[str, float]]] = {}
                for phase in PHASES:
                    phase_metrics[phase] = {
                        "wall_s": _aggregate_numbers(
                            [float(r["phases"][phase]["wall_s"]) for r in recs]
                        ),
                        "cpu_s": _aggregate_numbers(
                            [float(r["phases"][phase]["cpu_s"]) for r in recs]
                        ),
                    }
                cells.append(
                    {
                        "scenario": scenario,
                        "variant": variant,
                        "conn_mode": conn_mode,
                        "repeats": len(recs),
                        "context_id": recs[0]["context_id"],
                        "metrics": metrics,
                        "phases": phase_metrics,
                    }
                )
    return cells


def format_table(doc: Mapping[str, Any]) -> str:
    """Format aggregated cells into a single fixed-width summary table."""
    repeats = int(doc["repeats"])
    show_range = repeats > 1
    headers = [
        "scenario",
        "variant",
        "conn",
        "wall(ms)",
        "cli_cpu(ms)",
        "srv_cpu(ms)",
        "wire_tx",
        "store_put",
        "req",
        "sent/skip",
        "rss(MiB)",
        "walk/read/hash/cmp/send/wait(ms)",
    ]
    rows: list[list[str]] = []
    for cell in doc["cells"]:
        m = cell["metrics"]
        p = cell["phases"]
        phase_str = "/".join(
            _format_ms(p[name]["wall_s"]["median"]) for name in PHASES
        )
        rss_str = (
            f"{m['peak_rss_bytes']['median'] / (1024 * 1024):.1f}"
            if "peak_rss_bytes" in m
            else "-"
        )
        sent_skip = (
            f"{int(round(m['files_sent']['median']))}/"
            f"{int(round(m['files_skipped']['median']))}"
        )
        rows.append(
            [
                cell["scenario"],
                cell["variant"],
                cell["conn_mode"],
                _format_stat(m["total_wall_s"], _format_ms, show_range),
                _format_stat(m["total_cpu_s"], _format_ms, show_range),
                _format_stat(
                    {k: v / 1000.0 for k, v in m["server_cpu_us"].items()},
                    lambda ms: f"{ms:.1f}",
                    show_range,
                ),
                _format_stat(m["wire_bytes_sent"], _format_bytes, show_range),
                _format_stat(m["store_put_bytes"], _format_bytes, show_range),
                str(int(round(m["requests"]["median"]))),
                sent_skip,
                rss_str,
                phase_str,
            ]
        )

    widths = [len(h) for h in headers]
    for row in rows:
        for i, col in enumerate(row):
            widths[i] = max(widths[i], len(col))

    def _fmt_row(cols: list[str]) -> str:
        parts = []
        for i, col in enumerate(cols):
            if i < 3:
                parts.append(col.ljust(widths[i]))
            else:
                parts.append(col.rjust(widths[i]))
        return "  ".join(parts)

    lines: list[str] = [
        f"tree={doc['tree']} scale={doc['scale']} seed={doc['seed']} repeats={repeats} "
        f"python={doc['python_version']} receiver={doc['receiver_basename'] or 'external'}",
    ]
    unavail = doc.get("unavailable_variants") or {}
    if unavail:
        for name, reason in unavail.items():
            lines.append(f"unavailable: {name} ({reason})")
    lines.append(_fmt_row(headers))
    lines.append("  ".join("-" * w for w in widths))
    for row in rows:
        lines.append(_fmt_row(row))
    return "\n".join(lines)


def _install_signal_handlers() -> None:
    def _handle(signum: int, _frame: Any) -> None:
        raise KeyboardInterrupt(f"received signal {signum}")

    signal.signal(signal.SIGTERM, _handle)


def run_benchmark(args: argparse.Namespace) -> int:
    _install_signal_handlers()

    if args.repeats < 1:
        print("run.py: --repeats must be >= 1", file=sys.stderr)
        return 2
    if args.scale <= 0:
        print("run.py: --scale must be > 0", file=sys.stderr)
        return 2

    if args.server and args.server_bin:
        print("run.py: pass either --server or --server-bin, not both", file=sys.stderr)
        return 2

    server_url: str | None = args.server
    server_bin: str | None = args.server_bin or (
        None if server_url else os.environ.get("RVISOR_CONTEXT_SERVER_BIN")
    )
    if not server_url and not server_bin:
        print(
            "run.py: set --server-bin / RVISOR_CONTEXT_SERVER_BIN or pass --server URL",
            file=sys.stderr,
        )
        return 2

    requested_variants = (
        [v.strip() for v in args.variants.split(",") if v.strip()]
        if args.variants
        else None
    )
    try:
        variants, unavailable = _resolve_variants(requested_variants)
    except ValueError as exc:
        print(f"run.py: {exc}", file=sys.stderr)
        return 2
    if not variants:
        print("run.py: no available transport variants to run", file=sys.stderr)
        return 2

    conn_modes = (
        [c.strip() for c in args.conn.split(",") if c.strip()]
        if args.conn
        else list(ALL_CONN_MODES)
    )
    for c in conn_modes:
        if c not in ALL_CONN_MODES:
            print(f"run.py: unknown connection mode {c!r} (expected fresh or warm)", file=sys.stderr)
            return 2

    if server_url:
        if args.repeats > 1 and not args.store_is_fresh:
            print(
                "run.py: --server cannot empty the remote store between repeats; "
                "use --repeats 1 or pass --store-is-fresh to acknowledge",
                file=sys.stderr,
            )
            return 2
        if len(variants) * len(conn_modes) > 1:
            print(
                "run.py: note: external --server store is shared across variants/connection modes",
                file=sys.stderr,
            )

    scenarios = SMALL_SCENARIOS if args.tree == "small" else MIXED_SCENARIOS
    receiver_basename = os.path.basename(server_bin) if server_bin else None
    python_version = platform.python_version()

    owns_run_dir = args.run_dir is None
    if args.run_dir:
        run_dir = Path(args.run_dir)
        run_dir.mkdir(parents=True, exist_ok=True)
    else:
        run_dir = Path(tempfile.mkdtemp(prefix=f"rvisor-ctx-run-{os.getpid()}-"))

    out_path = Path(args.out) if args.out else (run_dir / "results.json")
    scratch_dir = Path(tempfile.mkdtemp(prefix=f"rvisor-ctx-scratch-{os.getpid()}-"))
    cleanup_run_dir = owns_run_dir and args.out is not None

    all_runs: list[dict[str, Any]] = []
    expected_context_ids: dict[tuple[int, str], str] = {}
    t_start = time.perf_counter()

    try:
        tree_dir = scratch_dir / "tree"
        base_manifest = generate_tree(
            args.tree, tree_dir, seed=args.seed, scale=args.scale
        )

        for repeat in range(args.repeats):
            for variant in variants:
                for conn_mode in conn_modes:
                    tag = f"r{repeat}-{variant.replace('/', '_')}-{conn_mode}"
                    store_dir = scratch_dir / f"store-{tag}"
                    cache_path = (
                        scratch_dir / f"statcache-{tag}.json"
                        if variant == "digests/cache"
                        else None
                    )
                    log_path = run_dir / f"server-{tag}.log"

                    server_ctx: Any = (
                        _external_server(server_url)
                        if server_url is not None
                        else ServerProcess(server_bin, store_dir, log_path)  # type: ignore[arg-type]
                    )

                    mutated_paths: set[str] = set()
                    mtimes_shifted = False
                    current_manifest = base_manifest

                    try:
                        with server_ctx as srv:
                            active_url = srv if isinstance(srv, str) else srv.url
                            with WireClient(active_url, timeout=120.0) as verifier:
                                for scenario in scenarios:
                                    current_manifest, shifted = _apply_scenario(
                                        scenario,
                                        tree_dir,
                                        current_manifest,
                                        args.seed,
                                        mutated_paths,
                                    )
                                    mtimes_shifted = mtimes_shifted or shifted

                                    result = _invoke_worker(
                                        server_url=active_url,
                                        tree_dir=tree_dir,
                                        variant=variant,
                                        conn_mode=conn_mode,
                                        stat_cache=cache_path,
                                    )

                                    listing = verifier.get_listing(result.context_id)
                                    m_tree, l_tree, m_files, l_files = _verify_listing(
                                        listing,
                                        current_manifest,
                                        context_id=result.context_id,
                                        label=f"{tag}/{scenario}",
                                    )

                                    ctx_key = (repeat, scenario)
                                    prev_ctx = expected_context_ids.get(ctx_key)
                                    if prev_ctx is None:
                                        expected_context_ids[ctx_key] = result.context_id
                                    elif prev_ctx != result.context_id:
                                        raise RuntimeError(
                                            f"context id mismatch for repeat={repeat} scenario={scenario}: "
                                            f"{variant} ({conn_mode}) produced {result.context_id}, "
                                            f"expected {prev_ctx}"
                                        )

                                    rec = result.to_dict()
                                    rec.update(
                                        {
                                            "repeat": repeat,
                                            "scenario": scenario,
                                            "variant": variant,
                                            "conn_mode": conn_mode,
                                            "manifest_tree_digest": m_tree,
                                            "listing_tree_digest": l_tree,
                                            "manifest_file_digests_sha256": m_files,
                                            "listing_file_digests_sha256": l_files,
                                            "python_version": python_version,
                                            "receiver_basename": receiver_basename,
                                        }
                                    )
                                    all_runs.append(rec)
                    finally:
                        if store_dir.exists():
                            shutil.rmtree(store_dir, ignore_errors=True)
                        if cache_path is not None and cache_path.exists():
                            cache_path.unlink(missing_ok=True)
                        if mutated_paths or mtimes_shifted:
                            restore_tree_to_base(
                                tree_dir, base_manifest, mutated_paths, mtimes_shifted
                            )

        wall_total_s = time.perf_counter() - t_start
        cells = _build_cells(all_runs, scenarios, variants, conn_modes)
        max_client_rss = max(
            (r["peak_rss_bytes"] for r in all_runs if r.get("peak_rss_bytes") is not None),
            default=None,
        )
        doc = {
            "tree": args.tree,
            "scale": args.scale,
            "seed": args.seed,
            "repeats": args.repeats,
            "python_version": python_version,
            "receiver_basename": receiver_basename,
            "external_server": server_url is not None,
            "store_is_fresh_acknowledged": bool(args.store_is_fresh),
            "scenarios": list(scenarios),
            "variants": variants,
            "unavailable_variants": unavailable,
            "conn_modes": conn_modes,
            "benchmark_wall_s": wall_total_s,
            "max_client_peak_rss_bytes": max_client_rss,
            "cells": cells,
            "runs": all_runs,
        }

        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(doc, indent=2), encoding="utf-8")
        print(format_table(doc))
        rss_mib = (
            f"{max_client_rss / (1024 * 1024):.1f} MiB"
            if max_client_rss is not None
            else "n/a"
        )
        print(
            f"total_wall={wall_total_s:.2f}s  max_client_peak_rss={rss_mib}  "
            f"json={out_path.name}"
        )
        return 0
    except KeyboardInterrupt as exc:
        print(f"run.py: interrupted ({exc})", file=sys.stderr)
        return 130
    except Exception as exc:
        print(f"run.py: error: {exc}", file=sys.stderr)
        return 1
    finally:
        shutil.rmtree(scratch_dir, ignore_errors=True)
        if cleanup_run_dir:
            shutil.rmtree(run_dir, ignore_errors=True)


def _build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="Benchmark tar vs per-file digest build-context upload transports."
    )
    ap.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    ap.add_argument("--server-url", help=argparse.SUPPRESS)
    ap.add_argument("--tree-dir", help=argparse.SUPPRESS)
    ap.add_argument("--variant", help=argparse.SUPPRESS)
    ap.add_argument("--conn-mode", help=argparse.SUPPRESS)
    ap.add_argument("--stat-cache", help=argparse.SUPPRESS)

    ap.add_argument("--tree", choices=("small", "mixed"))
    ap.add_argument("--scale", type=float, default=1.0)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--repeats", type=int, default=1)
    ap.add_argument("--server-bin", help="Path to serve-contexts receiver binary")
    ap.add_argument("--server", help="Base URL of an already-running receiver")
    ap.add_argument(
        "--store-is-fresh",
        action="store_true",
        help="Acknowledge that --server cannot be emptied between repeats",
    )
    ap.add_argument("--variants", help="Comma-separated subset of transport variants")
    ap.add_argument("--conn", help="Comma-separated subset of connection modes (fresh,warm)")
    ap.add_argument("--run-dir", help="Directory to keep receiver logs and JSON output")
    ap.add_argument("--out", help="Path to write JSON results document")
    return ap


def main(argv: list[str] | None = None) -> int:
    ap = _build_parser()
    args = ap.parse_args(argv)
    if args.worker:
        try:
            return _run_upload_worker(args)
        except Exception as exc:
            print(f"worker error: {exc}", file=sys.stderr)
            return 1
    if not args.tree:
        ap.error("--tree is required")
    return run_benchmark(args)


if __name__ == "__main__":
    raise SystemExit(main())
