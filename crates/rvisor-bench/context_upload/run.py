#!/usr/bin/env python3
"""Single-command benchmark harness comparing tar vs per-file digest context uploads."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import ipaddress
import json
import math
import os
from pathlib import Path
import platform
import select
import shlex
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
    generate_tree,
    manifest_fingerprint,
    mutate_all_mtimes,
    mutate_large_front_grow,
    mutate_large_middle,
    mutate_small_file,
    restore_tree_to_base,
    TreeManifest,
    wait_out_the_second,
    warm_tree_pages,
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
    return f"{ms:.1f}" if ms >= 10.0 else f"{ms:.2f}"


def _format_stat(stats: Mapping[str, float], fmt: Any, show_range: bool) -> str:
    med = fmt(stats["median"])
    return f"{med} ({fmt(stats['min'])}..{fmt(stats['max'])})" if show_range else med


def _aggregate_numbers(values: list[float]) -> dict[str, float]:
    return {
        "median": float(statistics.median(values)),
        "min": float(min(values)),
        "max": float(max(values)),
    }


def rotate_cell_order(
    pairs: list[tuple[str, str]], repeat: int, repeats: int
) -> list[tuple[str, str]]:
    """Start each repeat further along; with fewer repeats than cells the starts are spread out."""
    if not pairs:
        return []
    stride = max(1, len(pairs) // max(1, repeats))
    shift = (repeat * stride) % len(pairs)
    return pairs[shift:] + pairs[:shift]


def _parse_remote_listen(raw: str) -> tuple[str, str]:
    s = raw.strip()
    if not s:
        raise ValueError("--remote-listen must not be empty")
    if s.startswith("["):
        if s.endswith("]:0"):
            host = s[1:-3]
        elif s.endswith("]"):
            host = s[1:-1]
        else:
            raise ValueError(f"invalid --remote-listen {raw!r} (port must be omitted or 0)")
    elif s.count(":") == 1:
        host, port = s.split(":", 1)
        if port != "0":
            raise ValueError(f"invalid --remote-listen {raw!r} (port must be omitted or 0)")
    else:
        host = s
    if not host:
        raise ValueError(f"invalid --remote-listen {raw!r}")
    try:
        is_loop = ipaddress.ip_address(host).is_loopback
    except ValueError:
        is_loop = host.lower() == "localhost"
    bind = f"[{host}]:0" if ":" in host else f"{host}:0"
    return bind, ("loopback" if is_loop else "non-loopback")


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


def _stop_process(
    proc: subprocess.Popen[Any],
    *,
    close_stdin: bool = False,
    graceful_timeout: float = 0.0,
) -> None:
    if close_stdin and proc.stdin is not None:
        try:
            proc.stdin.close()
        except OSError:
            pass
    if proc.poll() is None and graceful_timeout > 0:
        try:
            proc.wait(timeout=graceful_timeout)
            return
        except subprocess.TimeoutExpired:
            pass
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


RECEIVER_START_TIMEOUT_S = 60.0


def _listen_url(value: str) -> str | None:
    """The URL for `ip:port` as the receiver prints it (IPv4, or IPv6 in brackets), else None."""
    host, sep, port = value.rpartition(":")
    if not sep or not (port.isascii() and port.isdigit() and len(port) <= 5):
        return None
    if not 1 <= int(port) <= 65535 or "%" in host:
        return None
    try:
        if host.startswith("[") and host.endswith("]"):
            ipaddress.IPv6Address(host[1:-1])
        else:
            ipaddress.IPv4Address(host)
    except ValueError:
        return None
    return f"http://{value}"


class ServerProcess:
    """Tracked local or remote-shell receiver subprocess with fresh store and guaranteed cleanup."""

    def __init__(
        self,
        server_bin: str | Path,
        store_dir: Path | None,
        log_path: Path,
        *,
        remote_shell: list[str] | None = None,
        remote_listen: str | None = None,
        remote_dir: str | None = None,
        start_timeout: float = RECEIVER_START_TIMEOUT_S,
    ) -> None:
        self._start_timeout = start_timeout
        self._started = False
        self._server_bin = str(server_bin)
        self._store_dir = store_dir
        self._log_path = log_path
        self._remote_shell = list(remote_shell) if remote_shell is not None else None
        self._remote_listen = remote_listen
        self._remote_dir = remote_dir
        self._proc: subprocess.Popen[bytes] | None = None
        self._log_fh: Any = None
        self._drain_thread: threading.Thread | None = None
        self.url: str = ""
        self.pid: int | None = None

    def __enter__(self) -> ServerProcess:
        self._log_path.parent.mkdir(parents=True, exist_ok=True)
        remote = self._remote_shell is not None
        self._started, self.url, self.pid = False, "", None
        try:
            if self._remote_shell is not None:
                assert self._remote_dir is not None and self._remote_listen is not None
                base_dir = self._remote_dir.rstrip("/") or "/"
                template = f"{base_dir.rstrip('/')}/rvisor-ctx-store.XXXXXX"
                # The wrapper makes the store and removes it, with the receiver, when its input
                # ends: both go when this process or the connection does, however that happens.
                wrapper = (
                    "set -u\n"
                    "pid= store=\n"
                    "cleanup() {\n"
                    "  trap '' INT TERM HUP\n"
                    '  if [ -n "$pid" ]; then kill -TERM "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; fi\n'
                    '  if [ -n "$store" ]; then rm -rf -- "$store"; fi\n'
                    "}\n"
                    "trap 'cleanup; exit 0' INT TERM HUP\n"
                    f"mkdir -p -- {shlex.quote(base_dir)} || exit 3\n"
                    f"store=$(mktemp -d {shlex.quote(template)}) || exit 3\n"
                    f'{shlex.quote(self._server_bin)} --store "$store" '
                    f"--listen {shlex.quote(self._remote_listen)} </dev/null &\n"
                    "pid=$!\n"
                    "printf 'pid=%s\\n' \"$pid\"\n"
                    "exec >/dev/null\n"
                    "while IFS= read -r _line; do :; done\n"
                    "cleanup\n"
                )
                cmd = [*self._remote_shell, wrapper]
                stdin_opt: Any = subprocess.PIPE
            else:
                assert self._store_dir is not None
                self._store_dir.mkdir(parents=True, exist_ok=True)
                cmd = [
                    self._server_bin,
                    "--store",
                    str(self._store_dir),
                    "--listen",
                    "127.0.0.1:0",
                ]
                stdin_opt = subprocess.DEVNULL

            self._log_fh = open(self._log_path, "wb")
            self._proc = subprocess.Popen(
                cmd,
                stdout=subprocess.PIPE,
                stderr=self._log_fh,
                stdin=stdin_opt,
            )
            if not remote:
                self.pid = self._proc.pid

            # What the other side prints goes to the log, never into an error message.
            failed = RuntimeError(
                f"receiver did not report a usable address within {self._start_timeout:g} s "
                f"(it may have exited or printed something else); its output is in "
                f"{self._log_path.name} in the run directory (pass --run-dir to keep it)"
            )
            assert self._proc.stdout is not None
            fd = self._proc.stdout.fileno()
            deadline = time.monotonic() + self._start_timeout
            pending = b""
            while not self.url or (remote and self.pid is None):
                while b"\n" not in pending:
                    left = deadline - time.monotonic()
                    if left <= 0 or len(pending) >= 4096 or not select.select([fd], [], [], left)[0]:
                        raise failed
                    chunk = os.read(fd, 4096)
                    if not chunk:
                        raise failed
                    self._log_fh.write(chunk)
                    self._log_fh.flush()
                    pending += chunk
                line, _, pending = pending.partition(b"\n")
                key, _, value = line.decode("utf-8", errors="replace").strip().partition("=")
                if key == "listening" and _listen_url(value):
                    self.url = _listen_url(value) or ""
                elif remote and key == "pid" and value.isascii() and value.isdigit():
                    self.pid = int(value)
                else:
                    raise failed
            self._started = True

            self._drain_thread = threading.Thread(
                target=_drain_stream, args=(self._proc.stdout, self._log_fh), daemon=True
            )
            self._drain_thread.start()
        except BaseException:
            self.__exit__(*sys.exc_info())
            raise
        return self

    def __exit__(self, *exc: object) -> None:
        proc = self._proc
        self._proc = None
        if proc is not None:
            remote = self._remote_shell is not None
            # A remote wrapper that served uploads is given time to remove a store of some
            # gigabytes; one that never started has an empty store.
            grace = (120.0 if self._started else 5.0) if remote else 0.0
            _stop_process(proc, close_stdin=remote, graceful_timeout=grace)
        if self._drain_thread is not None:
            self._drain_thread.join(timeout=2.0)
            self._drain_thread = None
        elif proc is not None and proc.stdout is not None:
            try:
                proc.stdout.close()
            except OSError:
                pass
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
    url = args.server_url
    tree_dir = Path(args.tree_dir)
    variant = args.variant
    conn_mode = args.conn_mode
    stat_cache = Path(args.stat_cache) if args.stat_cache else None
    rate_limit_mbps = args.rate_limit_mbps

    with WireClient(url, timeout=600.0, rate_limit_mbps=rate_limit_mbps) as client:
        cpu_before = (
            client.warm_connection()
            if conn_mode == "warm"
            else probe_server_cpu_us(url, timeout=60.0)
        )
        if variant.startswith("tar/"):
            res = upload_tar(
                client, tree_dir, codec=variant.split("/", 1)[1], cpu_us_before=cpu_before
            )
        elif variant == "digests/nocache":
            res = upload_digests(client, tree_dir, stat_cache_path=None, cpu_us_before=cpu_before)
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
    rate_limit_mbps: float | None = None,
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
    if rate_limit_mbps is not None:
        cmd.extend(["--rate-limit-mbps", repr(rate_limit_mbps)])

    proc = subprocess.Popen(
        cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL
    )
    try:
        stdout_b, stderr_b = proc.communicate()
    except BaseException:
        _stop_process(proc)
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


def _resolve_scenarios(tree: str, requested: list[str] | None) -> tuple[str, ...]:
    canonical = SMALL_SCENARIOS if tree == "small" else MIXED_SCENARIOS
    if requested is None:
        return canonical
    if not requested:
        raise ValueError("--scenarios must name at least one scenario")
    seen: set[str] = set()
    for name in requested:
        if name not in canonical:
            raise ValueError(
                f"unknown scenario {name!r} for tree={tree}; expected one of {', '.join(canonical)}"
            )
        if name in seen:
            raise ValueError(f"duplicate scenario {name!r}")
        seen.add(name)
    ordered = tuple(s for s in canonical if s in seen)
    if any(s != "cold" for s in ordered) and "cold" not in seen:
        raise ValueError("repeat scenarios require 'cold' to populate the store first")
    return ordered


def _resolve_variants(requested: list[str] | None) -> tuple[list[str], dict[str, str]]:
    wanted = list(ALL_VARIANTS) if not requested else requested
    available: list[str] = []
    unavailable: dict[str, str] = {}
    for v in wanted:
        if v not in ALL_VARIANTS:
            raise ValueError(f"unknown variant {v!r}; expected one of {', '.join(ALL_VARIANTS)}")
        if v.startswith("tar/"):
            ok, reason = codec_available(v.split("/", 1)[1])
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
        grouped.setdefault((rec["scenario"], rec["variant"], rec["conn_mode"]), []).append(rec)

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
                metrics = {
                    field: _aggregate_numbers(vals)
                    for field in scalar_fields
                    if (vals := [float(r[field]) for r in recs if r.get(field) is not None])
                }
                phase_metrics = {
                    phase: {
                        "wall_s": _aggregate_numbers(
                            [float(r["phases"][phase]["wall_s"]) for r in recs]
                        ),
                        "cpu_s": _aggregate_numbers(
                            [float(r["phases"][phase]["cpu_s"]) for r in recs]
                        ),
                    }
                    for phase in PHASES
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
        m, p = cell["metrics"], cell["phases"]
        phase_str = "/".join(_format_ms(p[name]["wall_s"]["median"]) for name in PHASES)
        rss_str = (
            f"{m['peak_rss_bytes']['median'] / (1024 * 1024):.1f}"
            if "peak_rss_bytes" in m
            else "-"
        )
        sent_skip = (
            f"{int(round(m['files_sent']['median']))}/{int(round(m['files_skipped']['median']))}"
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
        return "  ".join(
            col.ljust(widths[i]) if i < 3 else col.rjust(widths[i]) for i, col in enumerate(cols)
        )

    receiver = doc.get("receiver")
    if receiver == "remote":
        recv_label = f"remote({doc.get('receiver_listen_kind') or 'unknown'})"
    elif receiver == "local":
        recv_label = doc.get("receiver_basename") or "local"
    else:
        recv_label = "external"
        if doc.get("store_is_fresh_acknowledged"):
            recv_label += "(one store for every cell, declared fresh)"

    header_line = (
        f"tree={doc['tree']} scale={doc['scale']} seed={doc['seed']} repeats={repeats} "
        f"python={doc['python_version']} receiver={recv_label}"
    )
    rate_limit = doc.get("rate_limit_mbps")
    if rate_limit is not None:
        header_line += f" rate_limit={float(rate_limit):g}Mbps"
    lines = [header_line]
    for name, reason in (doc.get("unavailable_variants") or {}).items():
        lines.append(f"unavailable: {name} ({reason})")
    lines.append(_fmt_row(headers))
    lines.append("  ".join("-" * w for w in widths))
    lines.extend(_fmt_row(row) for row in rows)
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
    if args.scale <= 0 or not math.isfinite(args.scale):
        print("run.py: --scale must be finite and > 0", file=sys.stderr)
        return 2
    if args.rate_limit_mbps is not None and (
        not math.isfinite(args.rate_limit_mbps) or args.rate_limit_mbps <= 0.0
    ):
        print("run.py: --rate-limit-mbps must be finite and > 0", file=sys.stderr)
        return 2

    explicit_modes = sum(bool(x) for x in (args.server, args.server_bin, args.remote_shell))
    if explicit_modes > 1:
        print("run.py: pass only one of --server, --server-bin, or --remote-shell", file=sys.stderr)
        return 2
    if not args.remote_shell and any((args.remote_bin, args.remote_listen, args.remote_dir)):
        print(
            "run.py: --remote-bin, --remote-listen, and --remote-dir require --remote-shell",
            file=sys.stderr,
        )
        return 2

    requested_variants = (
        [v.strip() for v in args.variants.split(",") if v.strip()] if args.variants else None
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
        [c.strip() for c in args.conn.split(",") if c.strip()] if args.conn else list(ALL_CONN_MODES)
    )
    for c in conn_modes:
        if c not in ALL_CONN_MODES:
            print(f"run.py: unknown connection mode {c!r} (expected fresh or warm)", file=sys.stderr)
            return 2

    requested_scenarios = (
        [s.strip() for s in args.scenarios.split(",") if s.strip()]
        if args.scenarios is not None
        else None
    )
    try:
        scenarios = _resolve_scenarios(args.tree, requested_scenarios)
    except ValueError as exc:
        print(f"run.py: {exc}", file=sys.stderr)
        return 2

    server_url: str | None = None
    server_bin: str | None = None
    remote_shell_argv: list[str] | None = None
    remote_bin: str | None = None
    remote_listen_bind: str | None = None
    listen_kind: str | None = None
    receiver_basename: str | None = None

    if args.remote_shell:
        try:
            remote_shell_argv = shlex.split(args.remote_shell)
        except ValueError as exc:
            print(f"run.py: invalid --remote-shell: {exc}", file=sys.stderr)
            return 2
        if not remote_shell_argv:
            print("run.py: --remote-shell must not be empty", file=sys.stderr)
            return 2
        remote_bin = args.remote_bin or os.environ.get("RVISOR_CONTEXT_SERVER_BIN")
        if not remote_bin:
            print(
                "run.py: --remote-shell requires --remote-bin or RVISOR_CONTEXT_SERVER_BIN",
                file=sys.stderr,
            )
            return 2
        if not args.remote_listen:
            print("run.py: --remote-shell requires --remote-listen", file=sys.stderr)
            return 2
        try:
            remote_listen_bind, listen_kind = _parse_remote_listen(args.remote_listen)
        except ValueError as exc:
            print(f"run.py: {exc}", file=sys.stderr)
            return 2
        if not args.remote_dir or not args.remote_dir.startswith("/"):
            print(
                "run.py: --remote-shell requires --remote-dir, an absolute path on the remote host",
                file=sys.stderr,
            )
            return 2
        receiver_mode = "remote"
    elif args.server:
        server_url = args.server
        receiver_mode = "external"
        total_cells = args.repeats * len(variants) * len(conn_modes)
        if total_cells > 1 and not args.store_is_fresh:
            print(
                "run.py: --server shares one store across cells "
                f"(repeats*variants*conn={total_cells} > 1); "
                "use a single cell, --remote-shell, or pass --store-is-fresh",
                file=sys.stderr,
            )
            return 2
    else:
        server_bin = args.server_bin or os.environ.get("RVISOR_CONTEXT_SERVER_BIN")
        if not server_bin:
            print(
                "run.py: set --server-bin / RVISOR_CONTEXT_SERVER_BIN, --remote-shell, or --server URL",
                file=sys.stderr,
            )
            return 2
        receiver_mode = "local"
        receiver_basename = os.path.basename(server_bin)
        listen_kind = "loopback"

    python_version = platform.python_version()

    owns_run_dir = args.run_dir is None
    if args.run_dir:
        run_dir = Path(args.run_dir)
        run_dir.mkdir(parents=True, exist_ok=True)
    else:
        run_dir = Path(tempfile.mkdtemp(prefix=f"rvisor-ctx-run-{os.getpid()}-"))

    out_path = Path(args.out) if args.out else (run_dir / "results.json")
    scratch_dir = Path(tempfile.mkdtemp(prefix=f"rvisor-ctx-scratch-{os.getpid()}-"))

    all_runs: list[dict[str, Any]] = []
    expected_context_ids: dict[tuple[str, str], str] = {}
    base_pairs = [(v, c) for v in variants for c in conn_modes]
    repeat_orders: list[list[list[str]]] = []
    t_start = time.perf_counter()
    succeeded = False

    try:
        tree_dir = scratch_dir / "tree"
        base_manifest = generate_tree(args.tree, tree_dir, seed=args.seed, scale=args.scale)
        warm_tree_pages(tree_dir)

        for repeat in range(args.repeats):
            order = rotate_cell_order(base_pairs, repeat, args.repeats)
            repeat_orders.append([[v, c] for v, c in order])
            for variant, conn_mode in order:
                transport = variant.split("/", 1)[0]
                tag = f"r{repeat}-{variant.replace('/', '_')}-{conn_mode}"
                store_dir = scratch_dir / f"store-{tag}"
                cache_path = (
                    scratch_dir / f"statcache-{tag}.json" if variant == "digests/cache" else None
                )
                log_path = run_dir / f"server-{tag}.log"

                if server_url is not None:
                    server_ctx: Any = _external_server(server_url)
                elif remote_shell_argv is not None:
                    server_ctx = ServerProcess(
                        remote_bin,  # type: ignore[arg-type]
                        None,
                        log_path,
                        remote_shell=remote_shell_argv,
                        remote_listen=remote_listen_bind,
                        remote_dir=args.remote_dir,
                    )
                else:
                    server_ctx = ServerProcess(server_bin, store_dir, log_path)  # type: ignore[arg-type]

                mutated_paths: set[str] = set()
                mtimes_shifted = False
                current_manifest = base_manifest
                cell_ok = False

                try:
                    with server_ctx as srv:
                        active_url = srv if isinstance(srv, str) else srv.url
                        with WireClient(active_url, timeout=120.0) as verifier:
                            for scenario in scenarios:
                                current_manifest, shifted = _apply_scenario(
                                    scenario, tree_dir, current_manifest, args.seed, mutated_paths
                                )
                                mtimes_shifted = mtimes_shifted or shifted
                                if scenario not in ("cold", "unchanged"):
                                    warm_tree_pages(tree_dir)
                                t_wait = time.perf_counter()
                                wait_out_the_second()
                                unmeasured_wait_s = time.perf_counter() - t_wait

                                result = _invoke_worker(
                                    server_url=active_url,
                                    tree_dir=tree_dir,
                                    variant=variant,
                                    conn_mode=conn_mode,
                                    stat_cache=cache_path,
                                    rate_limit_mbps=args.rate_limit_mbps,
                                )

                                listing = verifier.get_listing(result.context_id)
                                m_tree, l_tree, m_files, l_files = _verify_listing(
                                    listing,
                                    current_manifest,
                                    context_id=result.context_id,
                                    label=f"{tag}/{scenario}",
                                )

                                prev_ctx = expected_context_ids.setdefault(
                                    (scenario, transport), result.context_id
                                )
                                if prev_ctx != result.context_id:
                                    raise RuntimeError(
                                        f"context id mismatch for scenario={scenario} transport={transport}: "
                                        f"{tag} produced {result.context_id}, expected {prev_ctx}"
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
                                        "unmeasured_wait_s": unmeasured_wait_s,
                                        "python_version": python_version,
                                        "receiver": receiver_mode,
                                        "receiver_listen_kind": listen_kind,
                                        "receiver_basename": receiver_basename,
                                        "rate_limit_mbps": args.rate_limit_mbps,
                                    }
                                )
                                all_runs.append(rec)
                    cell_ok = True
                finally:
                    if store_dir.exists():
                        shutil.rmtree(store_dir, ignore_errors=True)
                    if cache_path is not None and cache_path.exists():
                        cache_path.unlink(missing_ok=True)
                    if cell_ok and (mutated_paths or mtimes_shifted):
                        restore_tree_to_base(tree_dir, base_manifest, mutated_paths, mtimes_shifted)
                        warm_tree_pages(tree_dir)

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
            "receiver": receiver_mode,
            "receiver_listen_kind": listen_kind,
            "receiver_basename": receiver_basename,
            "rate_limit_mbps": args.rate_limit_mbps,
            "external_server": server_url is not None,
            "store_is_fresh_acknowledged": bool(args.store_is_fresh),
            "scenarios": list(scenarios),
            "variants": variants,
            "unavailable_variants": unavailable,
            "conn_modes": conn_modes,
            "repeat_orders": repeat_orders,
            "benchmark_wall_s": wall_total_s,
            "max_client_peak_rss_bytes": max_client_rss,
            "cells": cells,
            "runs": all_runs,
        }

        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(doc, indent=2), encoding="utf-8")
        print(format_table(doc))
        rss_mib = f"{max_client_rss / (1024 * 1024):.1f} MiB" if max_client_rss is not None else "n/a"
        print(
            f"total_wall={wall_total_s:.2f}s  max_client_peak_rss={rss_mib}  json={out_path.name}"
        )
        succeeded = True
        return 0
    except KeyboardInterrupt as exc:
        print(f"run.py: interrupted ({exc})", file=sys.stderr)
        return 130
    except Exception as exc:
        print(f"run.py: error: {exc}", file=sys.stderr)
        return 1
    finally:
        shutil.rmtree(scratch_dir, ignore_errors=True)
        if owns_run_dir and (args.out is not None or not succeeded):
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
    ap.add_argument("--server-bin", help="Path to local serve-contexts receiver binary")
    ap.add_argument("--server", help="Base URL of an already-running receiver")
    ap.add_argument("--remote-shell", help="Remote shell command prefix (split with shlex)")
    ap.add_argument(
        "--remote-bin",
        help="Path to serve-contexts on the remote host (defaults to RVISOR_CONTEXT_SERVER_BIN)",
    )
    ap.add_argument("--remote-listen", help="Listen address on the remote host (bound on port 0)")
    ap.add_argument("--remote-dir", help="Scratch directory on the remote host for per-cell stores")
    ap.add_argument(
        "--store-is-fresh",
        action="store_true",
        help="Acknowledge that --server shares one store across cells",
    )
    ap.add_argument(
        "--variants",
        help="Comma-separated transport variants. Context IDs are compared within each transport.",
    )
    ap.add_argument("--conn", help="Comma-separated subset of connection modes (fresh,warm)")
    ap.add_argument(
        "--scenarios",
        help="Comma-separated subset of scenarios for the tree (canonical cumulative order; repeat scenarios require cold)",
    )
    ap.add_argument(
        "--rate-limit-mbps",
        type=float,
        default=None,
        help="Optional client outbound upload rate limit in decimal Mbit/s (applied after warmup)",
    )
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
