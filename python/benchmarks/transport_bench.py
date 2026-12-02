#!/usr/bin/env python3
"""Benchmark Python stdlib HTTP transport options for the rvisor Python SDK.

Compares:
1. Cold import latency (`urllib.request` vs `http.client` with eager/lazy `ssl`).
2. Loopback POST JSON throughput (req/s) and p50/p95/p99 latency for:
   - `urllib.request.urlopen` (new connection per request)
   - Fresh `http.client.HTTPConnection` (new TCP connection per request)
   - Persistent `http.client.HTTPConnection` pool (keep-alive, default TCP opts)
   - Persistent `http.client.HTTPConnection` pool (`TCP_NODELAY` + stale-socket check)
3. Multi-threaded (8 threads) loopback throughput and p99 latency comparing:
   - Fresh `http.client.HTTPConnection`
   - Pooled `http.client.HTTPConnection` (`queue.LifoQueue` + `TCP_NODELAY`)
   - Thread-local `http.client.HTTPConnection` (`threading.local` + `TCP_NODELAY`)

Uses an ephemeral loopback server (`127.0.0.1:0`) driven by `selectors` so
server-side thread creation never skews client transport measurements.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import http.client
import json
import os
import platform
import queue
import select
import selectors
import socket
import statistics
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
from typing import Any, Callable


SAMPLE_PAYLOAD = json.dumps(
    {
        "request_id": "0102030405060708090a0b0c0d0e0f10",
        "mode": "create",
        "image": "ubuntu:slim",
        "tier": "on-demand",
        "preemption_outcome": "move",
        "cpu_millis": 1000,
        "memory_mib": 512,
        "wait_ready": True,
    },
    separators=(",", ":"),
).encode("utf-8")

RESPONSE_JSON = json.dumps(
    {
        "job_id": "job-000000000000001a",
        "state": "running",
        "worker_id": "worker-0000000000001",
        "attempt": 1,
        "epoch": 1,
        "control_endpoint": "127.0.0.1:9000",
        "tier": "on-demand",
        "preemption_outcome": "move",
    },
    separators=(",", ":"),
).encode("utf-8")

RESPONSE_KEEPALIVE = (
    b"HTTP/1.1 201 Created\r\n"
    b"Content-Type: application/json\r\n"
    b"Connection: keep-alive\r\n"
    + f"Content-Length: {len(RESPONSE_JSON)}\r\n\r\n".encode("ascii")
    + RESPONSE_JSON
)

RESPONSE_CLOSE = (
    b"HTTP/1.1 201 Created\r\n"
    b"Content-Type: application/json\r\n"
    b"Connection: close\r\n"
    + f"Content-Length: {len(RESPONSE_JSON)}\r\n\r\n".encode("ascii")
    + RESPONSE_JSON
)


class FastLoopbackServer:
    """Single-threaded non-blocking HTTP/1.1 server on 127.0.0.1:0."""

    def __init__(self) -> None:
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._sock.bind(("127.0.0.1", 0))
        self._sock.listen(256)
        self._sock.setblocking(False)
        self.host, self.port = self._sock.getsockname()
        self._sel = selectors.DefaultSelector()
        self._sel.register(self._sock, selectors.EVENT_READ, data=None)
        self._stop = threading.Event()
        self._wake_r, self._wake_w = socket.socketpair()
        self._wake_r.setblocking(False)
        self._sel.register(self._wake_r, selectors.EVENT_READ, data="wake")
        self._thread = threading.Thread(target=self._serve, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def close(self) -> None:
        self._stop.set()
        try:
            self._wake_w.send(b"x")
        except OSError:
            pass
        self._thread.join(timeout=3.0)
        for key in list(self._sel.get_map().values()):
            try:
                key.fileobj.close()  # type: ignore[union-attr]
            except OSError:
                pass
        self._sel.close()
        try:
            self._wake_w.close()
        except OSError:
            pass

    def _serve(self) -> None:
        buffers: dict[socket.socket, bytearray] = {}
        while not self._stop.is_set():
            events = self._sel.select(timeout=0.5)
            for key, _ in events:
                if key.data == "wake":
                    try:
                        self._wake_r.recv(64)
                    except OSError:
                        pass
                    continue
                if key.data is None:
                    while True:
                        try:
                            conn, _ = self._sock.accept()
                        except BlockingIOError:
                            break
                        conn.setblocking(False)
                        conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                        buffers[conn] = bytearray()
                        self._sel.register(conn, selectors.EVENT_READ, data="client")
                else:
                    conn = key.fileobj  # type: ignore[assignment]
                    buf = buffers[conn]
                    try:
                        chunk = conn.recv(65536)
                    except BlockingIOError:
                        continue
                    except (ConnectionResetError, OSError):
                        chunk = b""
                    if not chunk:
                        self._drop_conn(conn, buffers)
                        continue
                    buf.extend(chunk)
                    if not self._process_buffer(conn, buf):
                        self._drop_conn(conn, buffers)

    def _drop_conn(
        self, conn: socket.socket, buffers: dict[socket.socket, bytearray]
    ) -> None:
        buffers.pop(conn, None)
        try:
            self._sel.unregister(conn)
        except Exception:
            pass
        try:
            conn.close()
        except OSError:
            pass

    def _process_buffer(self, conn: socket.socket, buf: bytearray) -> bool:
        while True:
            header_end = buf.find(b"\r\n\r\n")
            if header_end == -1:
                return True
            header_bytes = bytes(buf[:header_end])
            content_length = 0
            close_conn = False
            for line in header_bytes.split(b"\r\n")[1:]:
                low = line.lower()
                if low.startswith(b"content-length:"):
                    content_length = int(low.split(b":", 1)[1].strip())
                elif low.startswith(b"connection:") and b"close" in low:
                    close_conn = True
            total_len = header_end + 4 + content_length
            if len(buf) < total_len:
                return True
            del buf[:total_len]
            resp = RESPONSE_CLOSE if close_conn else RESPONSE_KEEPALIVE
            try:
                conn.sendall(resp)
            except OSError:
                return False
            if close_conn:
                return False


def percentile(sorted_values: list[float], pct: float) -> float:
    if not sorted_values:
        return 0.0
    idx = int(round((pct / 100.0) * (len(sorted_values) - 1)))
    idx = max(0, min(len(sorted_values) - 1, idx))
    return sorted_values[idx]


def bench_import(statement: str, runs: int = 25) -> dict[str, float]:
    times_ms: list[float] = []
    env = os.environ.copy()
    src_path = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "src"))
    if os.path.isdir(src_path):
        existing = env.get("PYTHONPATH", "")
        env["PYTHONPATH"] = f"{src_path}:{existing}" if existing else src_path
    code = (
        "import time; t0 = time.perf_counter_ns(); "
        f"{statement}; "
        "t1 = time.perf_counter_ns(); print((t1 - t0) / 1e6)"
    )
    for _ in range(runs):
        out = subprocess.check_output([sys.executable, "-c", code], env=env, text=True)
        times_ms.append(float(out.strip()))
    times_ms.sort()
    return {
        "runs": runs,
        "median_ms": statistics.median(times_ms),
        "p95_ms": percentile(times_ms, 95),
        "min_ms": times_ms[0],
        "max_ms": times_ms[-1],
    }


def make_urllib_fn(host: str, port: int) -> tuple[Callable[[], dict[str, Any]], Callable[[], None]]:
    url = f"http://{host}:{port}/v1/sandboxes"
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "Idempotency-Key": "0102030405060708090a0b0c0d0e0f10",
    }

    def call() -> dict[str, Any]:
        req = urllib.request.Request(url, data=SAMPLE_PAYLOAD, headers=headers, method="POST")
        with urllib.request.urlopen(req, timeout=5.0) as resp:
            return json.loads(resp.read())

    return call, lambda: None


def make_fresh_http_client_fn(
    host: str, port: int
) -> tuple[Callable[[], dict[str, Any]], Callable[[], None]]:
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "Connection": "close",
        "Idempotency-Key": "0102030405060708090a0b0c0d0e0f10",
    }

    def call() -> dict[str, Any]:
        conn = http.client.HTTPConnection(host, port, timeout=5.0)
        try:
            conn.request("POST", "/v1/sandboxes", body=SAMPLE_PAYLOAD, headers=headers)
            resp = conn.getresponse()
            return json.loads(resp.read())
        finally:
            conn.close()

    return call, lambda: None


def make_pooled_http_client_fn(
    host: str,
    port: int,
    *,
    tcp_nodelay: bool = False,
    stale_check: bool = False,
    pool_size: int = 16,
) -> tuple[Callable[[], dict[str, Any]], Callable[[], None]]:
    pool: queue.LifoQueue[http.client.HTTPConnection] = queue.LifoQueue(maxsize=pool_size)
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "Connection": "keep-alive",
        "Idempotency-Key": "0102030405060708090a0b0c0d0e0f10",
    }

    def open_conn() -> http.client.HTTPConnection:
        conn = http.client.HTTPConnection(host, port, timeout=5.0)
        conn.connect()
        if tcp_nodelay and conn.sock is not None:
            conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        return conn

    def acquire() -> http.client.HTTPConnection:
        while True:
            try:
                conn = pool.get_nowait()
            except queue.Empty:
                return open_conn()
            if conn.sock is None:
                conn.close()
                continue
            if stale_check:
                r, _, _ = select.select([conn.sock], [], [], 0)
                if r:
                    conn.close()
                    continue
            return conn

    def release(conn: http.client.HTTPConnection) -> None:
        try:
            pool.put_nowait(conn)
        except queue.Full:
            conn.close()

    def call() -> dict[str, Any]:
        conn = acquire()
        try:
            conn.request("POST", "/v1/sandboxes", body=SAMPLE_PAYLOAD, headers=headers)
            resp = conn.getresponse()
            raw = resp.read()
            if resp.will_close:
                conn.close()
            else:
                release(conn)
            return json.loads(raw)
        except Exception:
            conn.close()
            raise

    def cleanup() -> None:
        while True:
            try:
                pool.get_nowait().close()
            except queue.Empty:
                break

    return call, cleanup


def _is_socket_stale(sock: socket.socket) -> bool:
    # Note: Do NOT use `sock.recv(1, MSG_PEEK | MSG_DONTWAIT)` on a socket with a
    # timeout in CPython — CPython's `internal_select` ignores MSG_DONTWAIT and
    # sleeps for the full socket timeout! `select.select(..., 0)` is genuinely non-blocking.
    r, _, _ = select.select([sock], [], [], 0)
    return bool(r)


def make_lock_list_pool_fn(
    host: str,
    port: int,
    *,
    stale_check: bool = True,
    pool_size: int = 32,
) -> tuple[Callable[[], dict[str, Any]], Callable[[], None]]:
    pool: list[http.client.HTTPConnection] = []
    lock = threading.Lock()
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "Connection": "keep-alive",
        "Idempotency-Key": "0102030405060708090a0b0c0d0e0f10",
    }

    def open_conn() -> http.client.HTTPConnection:
        conn = http.client.HTTPConnection(host, port, timeout=5.0)
        conn.connect()
        if conn.sock is not None:
            conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        return conn

    def acquire() -> http.client.HTTPConnection:
        while True:
            with lock:
                conn = pool.pop() if pool else None
            if conn is None:
                return open_conn()
            if conn.sock is None:
                conn.close()
                continue
            if stale_check and _is_socket_stale(conn.sock):
                conn.close()
                continue
            return conn

    def release(conn: http.client.HTTPConnection) -> None:
        with lock:
            if len(pool) < pool_size:
                pool.append(conn)
                return
        conn.close()

    def call() -> dict[str, Any]:
        conn = acquire()
        try:
            conn.request("POST", "/v1/sandboxes", body=SAMPLE_PAYLOAD, headers=headers)
            resp = conn.getresponse()
            raw = resp.read()
            if resp.will_close:
                conn.close()
            else:
                release(conn)
            return json.loads(raw)
        except Exception:
            conn.close()
            raise

    def cleanup() -> None:
        with lock:
            conns = list(pool)
            pool.clear()
        for c in conns:
            c.close()

    return call, cleanup


def make_threadlocal_http_client_fn(
    host: str, port: int
) -> tuple[Callable[[], dict[str, Any]], Callable[[], None]]:
    local = threading.local()
    lock = threading.Lock()
    all_conns: list[http.client.HTTPConnection] = []
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "Connection": "keep-alive",
        "Idempotency-Key": "0102030405060708090a0b0c0d0e0f10",
    }

    def call() -> dict[str, Any]:
        conn: http.client.HTTPConnection | None = getattr(local, "conn", None)
        if conn is None or conn.sock is None:
            conn = http.client.HTTPConnection(host, port, timeout=5.0)
            conn.connect()
            if conn.sock is not None:
                conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            local.conn = conn
            with lock:
                all_conns.append(conn)
        try:
            conn.request("POST", "/v1/sandboxes", body=SAMPLE_PAYLOAD, headers=headers)
            resp = conn.getresponse()
            raw = resp.read()
            if resp.will_close:
                conn.close()
                local.conn = None
            return json.loads(raw)
        except Exception:
            conn.close()
            local.conn = None
            raise

    def cleanup() -> None:
        with lock:
            for c in all_conns:
                c.close()
            all_conns.clear()

    return call, cleanup


def make_sdk_transport_fn(
    host: str, port: int, *, pool_size: int = 16
) -> tuple[Callable[[], dict[str, Any]], Callable[[], None]]:
    src_path = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "src"))
    if src_path not in sys.path:
        sys.path.insert(0, src_path)
    from rvisor.transport import HttpTransport

    transport = HttpTransport(
        f"http://{host}:{port}",
        timeout=5.0,
        pool_size=pool_size,
        keep_alive=True,
    )
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "Idempotency-Key": "0102030405060708090a0b0c0d0e0f10",
    }

    def call() -> dict[str, Any]:
        resp = transport.request("POST", "/v1/sandboxes", body=SAMPLE_PAYLOAD, headers=headers)
        return json.loads(resp.body)

    return call, transport.close


def run_serial(
    name: str,
    fn: Callable[[], dict[str, Any]],
    warmup: int,
    count: int,
) -> dict[str, Any]:
    for _ in range(warmup):
        fn()
    latencies_ms: list[float] = []
    t_start = time.perf_counter()
    for _ in range(count):
        t0 = time.perf_counter_ns()
        res = fn()
        t1 = time.perf_counter_ns()
        assert res["job_id"] == "job-000000000000001a"
        latencies_ms.append((t1 - t0) / 1e6)
    elapsed = time.perf_counter() - t_start
    latencies_ms.sort()
    return {
        "name": name,
        "threads": 1,
        "count": count,
        "elapsed_s": elapsed,
        "req_per_sec": count / elapsed,
        "mean_ms": statistics.fmean(latencies_ms),
        "p50_ms": percentile(latencies_ms, 50),
        "p95_ms": percentile(latencies_ms, 95),
        "p99_ms": percentile(latencies_ms, 99),
    }


def run_threaded(
    name: str,
    fn: Callable[[], dict[str, Any]],
    threads: int,
    per_thread: int,
    warmup: int,
) -> dict[str, Any]:
    for _ in range(warmup):
        fn()

    def worker() -> list[float]:
        lats: list[float] = []
        for _ in range(per_thread):
            t0 = time.perf_counter_ns()
            res = fn()
            t1 = time.perf_counter_ns()
            assert res["job_id"] == "job-000000000000001a"
            lats.append((t1 - t0) / 1e6)
        return lats

    t_start = time.perf_counter()
    with ThreadPoolExecutor(max_workers=threads) as ex:
        futs = [ex.submit(worker) for _ in range(threads)]
        all_lats = [lat for f in futs for lat in f.result()]
    elapsed = time.perf_counter() - t_start
    all_lats.sort()
    total = threads * per_thread
    return {
        "name": name,
        "threads": threads,
        "count": total,
        "elapsed_s": elapsed,
        "req_per_sec": total / elapsed,
        "mean_ms": statistics.fmean(all_lats),
        "p50_ms": percentile(all_lats, 50),
        "p95_ms": percentile(all_lats, 95),
        "p99_ms": percentile(all_lats, 99),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="Benchmark rvisor Python SDK stdlib HTTP transports")
    parser.add_argument("--count", type=int, default=2000, help="Serial requests per transport")
    parser.add_argument("--threads", type=int, default=8, help="Concurrent threads")
    parser.add_argument("--per-thread", type=int, default=500, help="Requests per thread")
    parser.add_argument("--import-runs", type=int, default=25, help="Cold import runs")
    parser.add_argument("--include-sdk", action="store_true", help="Also benchmark `from rvisor import rvisor` import")
    parser.add_argument("--json", action="store_true", help="Print JSON output")
    args = parser.parse_args()

    imports = {
        "urllib.request": bench_import("import urllib.request, json", args.import_runs),
        "http.client + eager ssl": bench_import("import http.client, urllib.parse, ssl, json", args.import_runs),
        "http.client + lazy ssl": bench_import("import http.client, urllib.parse, json", args.import_runs),
    }
    if args.include_sdk:
        imports["from rvisor import rvisor"] = bench_import("from rvisor import rvisor", args.import_runs)

    server = FastLoopbackServer()
    server.start()
    try:
        serial_results = []
        for name, factory in [
            ("urllib.request (new conn)", lambda: make_urllib_fn(server.host, server.port)),
            ("http.client (fresh conn)", lambda: make_fresh_http_client_fn(server.host, server.port)),
            (
                "http.client pool (default TCP)",
                lambda: make_pooled_http_client_fn(server.host, server.port, tcp_nodelay=False, stale_check=False),
            ),
            (
                "http.client pool (TCP_NODELAY)",
                lambda: make_pooled_http_client_fn(server.host, server.port, tcp_nodelay=True, stale_check=False),
            ),
            (
                "http.client pool (TCP_NODELAY + select)",
                lambda: make_pooled_http_client_fn(server.host, server.port, tcp_nodelay=True, stale_check=True),
            ),
            (
                "http.client list+Lock (TCP_NODELAY + select)",
                lambda: make_lock_list_pool_fn(server.host, server.port, stale_check=True),
            ),
            (
                "http.client list+Lock (TCP_NODELAY, lazy retry)",
                lambda: make_lock_list_pool_fn(server.host, server.port, stale_check=False),
            ),
            (
                "rvisor.transport.HttpTransport (pooled)",
                lambda: make_sdk_transport_fn(server.host, server.port, pool_size=16),
            ),
        ]:
            fn, cleanup = factory()
            try:
                serial_results.append(run_serial(name, fn, warmup=50, count=args.count))
            finally:
                cleanup()

        threaded_results = []
        for name, factory in [
            ("http.client (fresh conn)", lambda: make_fresh_http_client_fn(server.host, server.port)),
            (
                "http.client pool (LifoQueue + TCP_NODELAY + select)",
                lambda: make_pooled_http_client_fn(
                    server.host, server.port, tcp_nodelay=True, stale_check=True, pool_size=16
                ),
            ),
            (
                "http.client list+Lock (TCP_NODELAY + select)",
                lambda: make_lock_list_pool_fn(server.host, server.port, stale_check=True, pool_size=16),
            ),
            (
                "http.client list+Lock (TCP_NODELAY, lazy retry)",
                lambda: make_lock_list_pool_fn(server.host, server.port, stale_check=False, pool_size=16),
            ),
            (
                "rvisor.transport.HttpTransport (pooled)",
                lambda: make_sdk_transport_fn(server.host, server.port, pool_size=16),
            ),
            (
                "http.client thread-local (TCP_NODELAY)",
                lambda: make_threadlocal_http_client_fn(server.host, server.port),
            ),
        ]:
            fn, cleanup = factory()
            try:
                threaded_results.append(
                    run_threaded(name, fn, threads=args.threads, per_thread=args.per_thread, warmup=20)
                )
            finally:
                cleanup()
    finally:
        server.close()

    report = {
        "python": platform.python_version(),
        "platform": platform.platform(),
        "machine": platform.machine(),
        "cpu_count": os.cpu_count(),
        "imports": imports,
        "serial": serial_results,
        "threaded": threaded_results,
    }

    if args.json:
        print(json.dumps(report, indent=2))
        return

    print(f"Environment: Python {report['python']} | {report['platform']} | {report['machine']} ({report['cpu_count']} CPUs)")
    print("\n=== Cold Import Latency ===")
    print(f"{'Import':<35} {'Median (ms)':>12} {'p95 (ms)':>10} {'Min (ms)':>10}")
    for label, stats in imports.items():
        print(f"{label:<35} {stats['median_ms']:>12.2f} {stats['p95_ms']:>10.2f} {stats['min_ms']:>10.2f}")

    print(f"\n=== Loopback POST JSON (1 thread, {args.count} reqs) ===")
    print(f"{'Transport':<44} {'req/s':>10} {'p50 (ms)':>10} {'p95 (ms)':>10} {'p99 (ms)':>10}")
    for r in serial_results:
        print(
            f"{r['name']:<44} {r['req_per_sec']:>10.1f} {r['p50_ms']:>10.3f} {r['p95_ms']:>10.3f} {r['p99_ms']:>10.3f}"
        )

    print(f"\n=== Loopback POST JSON ({args.threads} threads x {args.per_thread} reqs) ===")
    print(f"{'Transport':<52} {'req/s':>10} {'p50 (ms)':>10} {'p95 (ms)':>10} {'p99 (ms)':>10}")
    for r in threaded_results:
        print(
            f"{r['name']:<52} {r['req_per_sec']:>10.1f} {r['p50_ms']:>10.3f} {r['p95_ms']:>10.3f} {r['p99_ms']:>10.3f}"
        )


if __name__ == "__main__":
    main()
