#!/usr/bin/env python3
"""Same-run benchmark of Python SDK sandbox lifecycle calls over HTTP/1.1 vs `RVRP` v2.

All three arms drive one real `rvisor-infra-api --rpc-listen` process (release build,
state-dir backend, API key):
- `http`: `Client(http_url)` (pooled `http.client` keep-alive, pool_size=16).
- `rvrp-mux`: `Client(rpc_url)` (one multiplexed `RvrpClientConn` with reader thread).
- `rvrp-pool`: bounded LIFO pool (`pool_size=16`) of blocking `RVRP` v2 connections
  with no reader thread, reusing the production `rvisor_edge_rvrpc` codecs and
  `SandboxInfo` mapping.

    cargo build --release --bin rvisor-infra-api && \\
      PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 python/benchmarks/rpc_bench.py
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import itertools
import os
import platform
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from typing import Callable, Optional, Sequence, Tuple

from rvisor import rvisor_edge_rvrpc as edge
from rvisor.client import Client, generate_request_id
from rvisor.errors import NotFoundError, TransportError
from rvisor.ids import format_job_id, parse_job_id
from rvisor.rpc import (
    _PREEMPTION,
    _STATE,
    _TIER,
    _info_from_record,
    _placement,
    map_rpc_error,
    parse_rpc_url,
)
from rvisor.rvrpc_runtime import (
    CURRENT_PROTOCOL_VERSION,
    DEFAULT_CONN_WINDOW,
    DEFAULT_MAX_MSG_BYTES,
    DEFAULT_STREAM_WINDOW,
    FLAG_ACK,
    FLAG_END_STREAM,
    FLAG_HALF_CLOSE,
    FLAG_NO_META,
    FRAME_DATA,
    FRAME_END_STREAM,
    FRAME_GOAWAY,
    FRAME_HEADER_LEN,
    FRAME_HELLO,
    FRAME_OPEN,
    FRAME_PING,
    FRAME_WINDOW_UPDATE,
    HEADER_STRUCT,
    HELLO_STRUCT,
    MAX_HARD_FRAME_PAYLOAD,
    MIN_PROTOCOL_VERSION,
    RVRP_MAGIC,
    RvrpError,
    StatusCode,
    _clamp_deadline_ms,
    _recv_exact,
    decode_end_stream_payload,
    encode_open_payload,
    validate_frame_header,
)
from rvisor.types import (
    CreateMode,
    JobTier,
    PreemptionOutcome,
    SandboxInfo,
    validate_digest,
    validate_job_id,
    validate_request_id,
)

_REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
_KEY = "rvk_py_bench_rpc_key"
_TMP_COUNTER = itertools.count(1)


class _SyncRvrpConn:
    """Single blocking `RVRP` v2 connection (no reader thread, one in-flight unary call)."""

    def __init__(
        self,
        host: str,
        port: int,
        *,
        timeout: float = 30.0,
        connect_timeout: float = 5.0,
    ) -> None:
        sock = socket.create_connection((host, port), timeout=connect_timeout)
        try:
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            sock.settimeout(connect_timeout)
            self._sock = sock
            self._closed = False
            self._draining = False
            self._next_stream_id = 1
            self.max_message_bytes = DEFAULT_MAX_MSG_BYTES
            self._local_stream_window = DEFAULT_STREAM_WINDOW
            self._local_conn_window = DEFAULT_CONN_WINDOW
            self._conn_recv_unacked = 0
            self.negotiated_version = self._handshake()
            sock.settimeout(timeout)
        except BaseException:
            self._closed = True
            try:
                sock.close()
            except OSError:
                pass
            raise

    def _write_frame(
        self,
        frame_type: int,
        flags: int,
        method_id: int,
        stream_id: int,
        aux: int,
        payload: bytes,
    ) -> None:
        hdr = HEADER_STRUCT.pack(frame_type, flags, method_id, stream_id, len(payload), aux)
        self._sock.sendall(hdr + payload if payload else hdr)

    def _read_frame(self) -> tuple[int, int, int, int, int, bytes]:
        hdr_bytes = _recv_exact(self._sock, FRAME_HEADER_LEN)
        ftype, flags, mid, sid, plen, aux = HEADER_STRUCT.unpack(hdr_bytes)
        hdr_err = validate_frame_header(
            ftype, flags, sid, plen, self.max_message_bytes + 4096
        )
        if hdr_err is not None:
            raise RvrpError(StatusCode.UNAVAILABLE, f"invalid frame header from server: {hdr_err}")
        payload = _recv_exact(self._sock, plen) if plen > 0 else b""
        return ftype, flags, mid, sid, aux, payload

    def _handshake(self) -> int:
        hello_payload = HELLO_STRUCT.pack(
            RVRP_MAGIC,
            MIN_PROTOCOL_VERSION,
            CURRENT_PROTOCOL_VERSION,
            DEFAULT_MAX_MSG_BYTES,
            DEFAULT_STREAM_WINDOW,
            DEFAULT_CONN_WINDOW,
        )
        try:
            self._write_frame(FRAME_HELLO, 0, 0, 0, 0, hello_payload)
            while True:
                ftype, flags, _mid, _sid, _aux, payload = self._read_frame()
                if ftype == FRAME_HELLO:
                    if not (flags & FLAG_ACK):
                        raise RvrpError(
                            StatusCode.UNAVAILABLE, "unexpected non-ACK HELLO frame from server"
                        )
                    if len(payload) < HELLO_STRUCT.size:
                        raise RvrpError(StatusCode.INVALID_ARGUMENT, "short HELLO ACK")
                    magic, minv, maxv, srv_max_msg, srv_sw, srv_cw = HELLO_STRUCT.unpack_from(
                        payload, 0
                    )
                    if magic != RVRP_MAGIC:
                        raise RvrpError(StatusCode.INVALID_ARGUMENT, "bad magic in HELLO ACK")
                    if (
                        minv == 0
                        or minv != maxv
                        or maxv < MIN_PROTOCOL_VERSION
                        or maxv > CURRENT_PROTOCOL_VERSION
                    ):
                        raise RvrpError(
                            StatusCode.INVALID_ARGUMENT,
                            f"server negotiated out-of-range version {minv}..={maxv}",
                        )
                    if srv_max_msg == 0 or srv_max_msg > MAX_HARD_FRAME_PAYLOAD:
                        raise RvrpError(
                            StatusCode.INVALID_ARGUMENT,
                            f"invalid HELLO max_message_bytes {srv_max_msg}",
                        )
                    if srv_sw == 0 or srv_cw == 0:
                        raise RvrpError(
                            StatusCode.INVALID_ARGUMENT,
                            "HELLO initial flow-control windows must be non-zero",
                        )
                    self.max_message_bytes = min(self.max_message_bytes, srv_max_msg)
                    return maxv
                if ftype == FRAME_GOAWAY:
                    msg = payload.decode("utf-8", errors="replace") or "GOAWAY during handshake"
                    raise RvrpError(StatusCode.INVALID_ARGUMENT, msg)
                raise RvrpError(
                    StatusCode.UNAVAILABLE, f"unexpected frame type {ftype} during HELLO"
                )
        except (OSError, EOFError) as exc:
            raise RvrpError(StatusCode.UNAVAILABLE, str(exc)) from exc

    def is_usable(self) -> bool:
        return not self._closed and not self._draining

    def call_unary(
        self,
        method_id: int,
        body: bytes,
        *,
        deadline_ms: int = 5000,
        auth_token: Optional[str] = None,
        metadata: Optional[Sequence[Tuple[str, str]]] = None,
    ) -> bytes:
        d_ms = _clamp_deadline_ms(deadline_ms)
        if not auth_token and not metadata:
            flags = FLAG_HALF_CLOSE | FLAG_NO_META
            payload = body
        else:
            flags = FLAG_HALF_CLOSE
            payload = encode_open_payload(auth_token, metadata, body)

        if len(payload) > self.max_message_bytes:
            raise RvrpError(
                StatusCode.RESOURCE_EXHAUSTED,
                f"request payload {len(payload)} exceeds max_message_bytes {self.max_message_bytes}",
            )

        sid = self._next_stream_id
        nxt = (sid + 2) & 0xFFFF_FFFF
        self._next_stream_id = nxt if nxt != 0 else 1

        try:
            self._write_frame(FRAME_OPEN, flags, method_id, sid, d_ms, payload)
            chunks: list[bytes] = []
            stream_unacked = 0
            while True:
                ftype, rflags, _mid, rsid, aux, rpayload = self._read_frame()
                if ftype == FRAME_DATA:
                    if rsid != sid:
                        continue
                    if (rflags & FLAG_END_STREAM) and aux == int(StatusCode.OK):
                        if not chunks:
                            return rpayload
                        chunks.append(rpayload)
                        return b"".join(chunks)
                    if rpayload:
                        chunks.append(rpayload)
                        if not (rflags & FLAG_END_STREAM):
                            stream_unacked += len(rpayload)
                            self._conn_recv_unacked += len(rpayload)
                            if stream_unacked >= max(self._local_stream_window // 2, 1):
                                self._write_frame(FRAME_WINDOW_UPDATE, 0, 0, sid, stream_unacked, b"")
                                stream_unacked = 0
                            if self._conn_recv_unacked >= max(self._local_conn_window // 2, 1):
                                self._write_frame(
                                    FRAME_WINDOW_UPDATE, 0, 0, 0, self._conn_recv_unacked, b""
                                )
                                self._conn_recv_unacked = 0
                    if rflags & FLAG_END_STREAM:
                        code = StatusCode.from_u32(aux)
                        if code == StatusCode.OK:
                            return b"".join(chunks)
                        raise RvrpError(code, "")
                elif ftype == FRAME_END_STREAM:
                    if rsid != sid:
                        continue
                    code = StatusCode.from_u32(aux)
                    msg, details = decode_end_stream_payload(rflags, rpayload)
                    if code == StatusCode.OK:
                        return b"".join(chunks)
                    raise RvrpError(code, msg, details)
                elif ftype == FRAME_PING:
                    if not (rflags & FLAG_ACK):
                        self._write_frame(FRAME_PING, FLAG_ACK, 0, 0, aux, b"")
                elif ftype == FRAME_WINDOW_UPDATE:
                    continue
                elif ftype == FRAME_GOAWAY:
                    self._draining = True
        except RvrpError:
            raise
        except (OSError, EOFError) as exc:
            self.close()
            raise RvrpError(StatusCode.UNAVAILABLE, str(exc)) from exc

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        try:
            self._sock.close()
        except OSError:
            pass


class _SyncRvrpPool:
    """Bounded LIFO pool of blocking `_SyncRvrpConn` connections (`list + threading.Lock`)."""

    def __init__(
        self,
        url: str,
        *,
        api_key: str | None = None,
        timeout: float = 30.0,
        pool_size: int = 16,
    ) -> None:
        host, port, tls = parse_rpc_url(url)
        if tls:
            raise ValueError("benchmark _SyncRvrpPool supports plaintext rvrp:// only")
        self._host = host
        self._port = port
        self._api_key = api_key
        self._timeout = timeout
        self._deadline_ms = max(1, int(timeout * 1000))
        self._connect_timeout = min(timeout, 5.0)
        self._pool_size = max(1, pool_size)
        self._lock = threading.Lock()
        self._idle: list[_SyncRvrpConn] = []
        self._closed = False

    def _acquire(self) -> tuple[_SyncRvrpConn, bool]:
        with self._lock:
            while self._idle:
                conn = self._idle.pop()
                if conn.is_usable():
                    return conn, True
                conn.close()
        try:
            return (
                _SyncRvrpConn(
                    self._host,
                    self._port,
                    timeout=self._timeout,
                    connect_timeout=self._connect_timeout,
                ),
                False,
            )
        except RvrpError as exc:
            raise map_rpc_error(exc, "connect") from exc
        except OSError as exc:
            raise TransportError(f"RVRP connect {self._host}:{self._port}: {exc}") from exc

    def _release(self, conn: _SyncRvrpConn) -> None:
        if not conn.is_usable():
            conn.close()
            return
        with self._lock:
            if not self._closed and len(self._idle) < self._pool_size:
                self._idle.append(conn)
                return
        conn.close()

    def _call(self, method: int, body: bytes, what: str) -> bytes:
        conn, reused = self._acquire()
        try:
            raw = conn.call_unary(
                method, body, deadline_ms=self._deadline_ms, auth_token=self._api_key
            )
            self._release(conn)
            return raw
        except RvrpError as exc:
            if exc.code == StatusCode.UNAVAILABLE:
                conn.close()
                if not reused:
                    raise map_rpc_error(exc, what) from exc
            else:
                self._release(conn)
                raise map_rpc_error(exc, what) from exc

        fresh, _ = self._acquire()
        try:
            raw = fresh.call_unary(
                method, body, deadline_ms=self._deadline_ms, auth_token=self._api_key
            )
            self._release(fresh)
            return raw
        except RvrpError as exc:
            if exc.code == StatusCode.UNAVAILABLE:
                fresh.close()
            else:
                self._release(fresh)
            raise map_rpc_error(exc, what) from exc

    def create_sandbox(
        self,
        *,
        request_id: str | None = None,
        mode: str | CreateMode = CreateMode.CREATE,
        spec_digest: str | None = None,
        image_digest: str | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        preemption_outcome: str | PreemptionOutcome = PreemptionOutcome.MOVE,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        wait_ready: bool | None = None,
    ) -> SandboxInfo:
        req_id = validate_request_id(request_id) if request_id else generate_request_id()
        CreateMode.coerce(mode)
        tier_enum = JobTier.coerce(tier)
        po_enum = PreemptionOutcome.coerce(preemption_outcome)
        sd = validate_digest(spec_digest, "spec_digest") if spec_digest else None
        im = validate_digest(image_digest, "image_digest") if image_digest else None
        req = edge.CreateSandboxRequest(
            request_id=bytes.fromhex(req_id),
            spec_digest=bytes.fromhex(sd) if sd else bytes(32),
            image_digest=bytes.fromhex(im) if im else bytes(32),
            tier=_TIER[tier_enum],
            preemption=_PREEMPTION[po_enum],
            wait_ready=bool(wait_ready),
            cpu_millis=int(cpu_millis or 0),
            memory_mib=int(memory_mib or 0),
            name="",
        )
        raw = self._call(edge.METHOD_CREATE_SANDBOX, req.encode(), "CreateSandbox")
        resp = edge.CreateSandboxResponse.decode(raw)
        return SandboxInfo(
            job_id=format_job_id(resp.job_shard, resp.job_seq),
            state=_STATE[resp.state],
            tier=tier_enum,
            preemption_outcome=po_enum,
            spec_digest=sd,
            image_digest=im,
            **_placement(resp.worker_id, resp.attempt, resp.epoch),
        )

    def get_sandbox(self, job_id: str) -> SandboxInfo:
        jid = validate_job_id(job_id)
        shard, seq = parse_job_id(jid)
        req = edge.GetSandboxRequest(job_shard=shard, job_seq=seq)
        raw = self._call(edge.METHOD_GET_SANDBOX, req.encode(), "GetSandbox")
        return _info_from_record(edge.SandboxRecord.decode(raw))

    def close(self) -> None:
        with self._lock:
            self._closed = True
            conns = self._idle
            self._idle = []
        for conn in conns:
            conn.close()


def start_api(tmp: str) -> tuple[subprocess.Popen[str], str, str]:
    binary = os.path.join(_REPO, "target", "release", "rvisor-infra-api")
    if not os.access(binary, os.X_OK):
        sys.exit("build first: cargo build --release --bin rvisor-infra-api")
    proc = subprocess.Popen(
        [
            binary,
            "--listen",
            "127.0.0.1:0",
            "--rpc-listen",
            "127.0.0.1:0",
            "--state-dir",
            os.path.join(tmp, "state"),
            "--api-key",
            _KEY,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        start_new_session=True,
    )
    http = rpc = None
    assert proc.stdout is not None
    while http is None or rpc is None:
        line = proc.stdout.readline()
        if not line:
            _stop_process_group(proc)
            sys.exit("rvisor-infra-api exited before reporting its addresses")
        if line.startswith("listening="):
            http = "http://" + line.split("=", 1)[1].strip()
        elif line.startswith("rpc_listen="):
            rpc = "rvrp://" + line.split("=", 1)[1].strip()
    return proc, http, rpc


def _stop_process_group(proc: subprocess.Popen[str]) -> None:
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        except OSError:
            proc.kill()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)
    if proc.stdout is not None:
        proc.stdout.close()


def verify_arms(arms: dict[str, object]) -> str:
    """Verify all three arms agree on CreateSandbox, GetSandbox, and NotFoundError."""
    http_client: Client = arms["http"]  # type: ignore[assignment]
    mux_client: Client = arms["rvrp-mux"]  # type: ignore[assignment]
    pool_client: _SyncRvrpPool = arms["rvrp-pool"]  # type: ignore[assignment]

    created_pool = pool_client.create_sandbox(wait_ready=False)
    jid = created_pool.id
    for name, client in (("http", http_client), ("rvrp-mux", mux_client), ("rvrp-pool", pool_client)):
        got = client.get_sandbox(jid)
        if got.id != jid or got.state != created_pool.state:
            raise AssertionError(
                f"{name}.get_sandbox({jid}) mismatch: got ({got.id}, {got.state}), "
                f"expected ({jid}, {created_pool.state})"
            )

    # Verify idempotent CreateSandbox returns the exact same job_id and state across all arms.
    req_id = generate_request_id()
    c_http = http_client.create_sandbox(request_id=req_id, wait_ready=False)
    c_mux = mux_client.create_sandbox(request_id=req_id, wait_ready=False)
    c_pool = pool_client.create_sandbox(request_id=req_id, wait_ready=False)
    if not (c_http.id == c_mux.id == c_pool.id and c_http.state == c_mux.state == c_pool.state):
        raise AssertionError(
            f"CreateSandbox mismatch across arms: http=({c_http.id}, {c_http.state}), "
            f"rvrp-mux=({c_mux.id}, {c_mux.state}), rvrp-pool=({c_pool.id}, {c_pool.state})"
        )

    # Verify error handling leaves pooled connection healthy.
    try:
        pool_client.get_sandbox("job-0000000000xsnjfz")
    except NotFoundError:
        pass
    else:
        raise AssertionError("rvrp-pool.get_sandbox('job-0000000000xsnjfz') did not raise NotFoundError")

    after_err = pool_client.get_sandbox(jid)
    if after_err.id != jid or after_err.state != created_pool.state:
        raise AssertionError("rvrp-pool connection unhealthy after NotFoundError")

    return jid


def run(threads: int, iters: int, op: Callable[[], object]) -> dict[str, float]:
    def batch(n: int) -> list[float]:
        out = []
        for _ in range(n):
            t0 = time.perf_counter_ns()
            op()
            out.append((time.perf_counter_ns() - t0) / 1000.0)
        return out

    warmup = min(20, max(1, iters // threads))
    with ThreadPoolExecutor(threads) as pool:
        list(pool.map(batch, [warmup] * threads))
        t0 = time.perf_counter()
        lats = sorted(x for part in pool.map(batch, [iters // threads] * threads) for x in part)
        elapsed = time.perf_counter() - t0
    pick = lambda q: lats[int((len(lats) - 1) * q)]  # noqa: E731
    return {
        "rps": len(lats) / elapsed,
        "mean": sum(lats) / len(lats),
        "p50": pick(0.50),
        "p95": pick(0.95),
        "p99": pick(0.99),
    }


def row(workload: str, arm: str, s: dict[str, float]) -> None:
    print(
        f"{workload:<20} | {arm:<9} | {s['rps']:>8.0f} req/s | mean {s['mean']:>8.1f} us | "
        f"p50 {s['p50']:>8.1f} us | p95 {s['p95']:>8.1f} us | p99 {s['p99']:>8.1f} us",
        flush=True,
    )


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--iters", type=int, default=4000)
    ap.add_argument("--create-iters", type=int, default=400)
    ap.add_argument("--threads", type=int, default=16)
    ap.add_argument("--pool-size", type=int, default=16)
    ap.add_argument(
        "--smoke",
        action="store_true",
        help="run a quick correctness + smoke pass (64 get iters, 16 create iters, 4 threads)",
    )
    args = ap.parse_args()
    if args.smoke:
        args.iters = 64
        args.create_iters = 16
        args.threads = 4

    tmp = tempfile.mkdtemp(prefix=f"rvisor-py-rpc-bench-{os.getpid()}-{next(_TMP_COUNTER)}-")
    proc, http_url, rpc_url = start_api(tmp)
    arms: dict[str, object] = {}
    try:
        arms = {
            "http": Client(http_url, api_key=_KEY, pool_size=args.pool_size),
            "rvrp-mux": Client(rpc_url, api_key=_KEY),
            "rvrp-pool": _SyncRvrpPool(rpc_url, api_key=_KEY, pool_size=args.pool_size),
        }
        jid = verify_arms(arms)
        load1, load5, load15 = os.getloadavg()
        print(
            f"python={platform.python_version()} iters={args.iters} create_iters={args.create_iters} "
            f"threads={args.threads} pool_size={args.pool_size} "
            f"loadavg=({load1:.2f}, {load5:.2f}, {load15:.2f}) "
            f"server=rvisor-infra-api (release, state-dir backend, api key)",
            flush=True,
        )
        for n in (1, args.threads):
            for arm, c in arms.items():
                row(f"{n}T GetSandbox", arm, run(n, args.iters, lambda c=c: c.get_sandbox(jid)))  # type: ignore[attr-defined]
        for n in (1, args.threads):
            for arm, c in arms.items():
                row(
                    f"{n}T CreateSandbox",
                    arm,
                    run(n, args.create_iters, lambda c=c: c.create_sandbox(wait_ready=False)),  # type: ignore[attr-defined]
                )
    finally:
        for c in arms.values():
            try:
                c.close()  # type: ignore[attr-defined]
            except Exception:
                pass
        _stop_process_group(proc)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
