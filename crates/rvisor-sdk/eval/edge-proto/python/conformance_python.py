#!/usr/bin/env python3
"""Shared Python conformance suite for Issue #98.

Verifies the same core protocol guarantees from Python clients against BOTH:
  - Candidate 1 (`cand-grpc` via `grpcio` + `protobuf`)
  - Candidate 2 (`cand-rvisor-rpc` via pure-stdlib `rvrpc_client`, 0 wheels)

Properties verified on BOTH candidates from Python:
  01_mux_independent_ordering
  02_flow_control_per_stream_isolation
  03_deadline_propagation_and_enforcement
  04_far_end_cancellation
  05_explicit_end_stream_truncation
  06_half_close_bidi_stream
  07_keepalive_liveness
  08_graceful_drain_goaway
  09_max_message_bytes_cap
  10_auth_and_metadata_over_tls13
  11_versioning_and_unknown_field_skip
"""

from __future__ import annotations

import concurrent.futures
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import List, Tuple

SCRIPT_DIR = Path(__file__).resolve().parent
EVAL_DIR = SCRIPT_DIR.parent
sys.path.insert(0, str(SCRIPT_DIR))
sys.path.insert(0, str(SCRIPT_DIR / "generated"))

import grpc  # type: ignore  # noqa: E402
import rvisor_edge_pb2 as pb  # type: ignore  # noqa: E402
import rvisor_edge_pb2_grpc as pb_grpc  # type: ignore  # noqa: E402
import rvisor_edge_rvrpc as rvrpc_pb  # noqa: E402
import rvrpc_client  # noqa: E402
from bench_python import generate_tls_certs, start_server, stop_server  # noqa: E402

AUTH_TOKEN = "rvisor-eval-secret-token"
REL = EVAL_DIR / "target" / "release"


class TruncatingProxy:
    """Forwards traffic until `cut_after` s2c bytes, then abruptly drops both sockets."""

    def __init__(self, up_host: str, up_port: int, cut_after: int) -> None:
        self._up = (up_host, up_port)
        self._cut_after = cut_after
        self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._srv.bind(("127.0.0.1", 0))
        self._srv.listen(8)
        self._srv.settimeout(0.05)
        self.host, self.port = self._srv.getsockname()
        self._stop = False
        self._t = threading.Thread(target=self._loop, daemon=True)
        self._t.start()

    def _loop(self) -> None:
        while not self._stop:
            try:
                c, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            try:
                u = socket.create_connection(self._up, timeout=5.0)
                u.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                c.close()
                continue
            cut = threading.Event()

            def c2s() -> None:
                try:
                    while not cut.is_set():
                        d = c.recv(4096)
                        if not d:
                            break
                        u.sendall(d)
                except OSError:
                    pass

            def s2c() -> None:
                total = 0
                try:
                    while not cut.is_set():
                        d = u.recv(4096)
                        if not d:
                            break
                        rem = self._cut_after - total
                        if rem <= 0:
                            cut.set()
                            break
                        chunk = d[:rem]
                        c.sendall(chunk)
                        total += len(chunk)
                        if total >= self._cut_after:
                            cut.set()
                            break
                except OSError:
                    pass
                finally:
                    for s in (c, u):
                        try:
                            s.shutdown(socket.SHUT_RDWR)
                        except OSError:
                            pass
                        try:
                            s.close()
                        except OSError:
                            pass

            threading.Thread(target=c2s, daemon=True).start()
            threading.Thread(target=s2c, daemon=True).start()

    def close(self) -> None:
        self._stop = True
        try:
            self._srv.close()
        except OSError:
            pass
        self._t.join(timeout=1.0)


# ============================================================================
# Python gRPC conformance tests
# ============================================================================

def py_grpc_01_mux() -> None:
    proc, h, p = start_server([str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        ch = grpc.insecure_channel(f"{h}:{p}")
        stub = pb_grpc.EdgeServiceStub(ch)
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]
        slow_done = threading.Event()

        def run_slow() -> int:
            req = pb.ExecStreamRequest(job_shard=0, job_seq=1, chunk_count=6, chunk_bytes=64, delay_ms=40)
            got = sum(1 for _ in stub.StreamExec(iter([req]), metadata=md))
            slow_done.set()
            return got

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            fut = pool.submit(run_slow)
            time.sleep(0.02)
            for _ in range(15):
                sb = stub.GetSandbox(pb.GetSandboxRequest(job_shard=0, job_seq=1), metadata=md)
                assert sb.job_seq == 1
            assert not slow_done.is_set(), "HOL blocking detected"
            assert fut.result(timeout=5.0) == 6
        ch.close()
    finally:
        stop_server(proc)


def py_grpc_02_flow_control() -> None:
    proc, h, p = start_server([
        str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0",
        "--stream-window", "32768", "--conn-window", "524288",
    ])
    try:
        ch = grpc.insecure_channel(f"{h}:{p}", options=[
            ("grpc.http2.lookahead_bytes", 32768),
        ])
        stub = pb_grpc.EdgeServiceStub(ch)
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]
        st_a = stub.StreamExec(
            iter([pb.ExecStreamRequest(job_shard=0, job_seq=1, chunk_count=256, chunk_bytes=4096)]),
            metadata=md,
        )
        first = next(st_a)
        assert len(first.data) == 4096
        time.sleep(0.03)
        got_b = sum(
            1 for _ in stub.StreamExec(
                iter([pb.ExecStreamRequest(job_shard=0, job_seq=1, chunk_count=50, chunk_bytes=1024)]),
                metadata=md,
                timeout=2.0,
            )
        )
        assert got_b == 50
        st_a.cancel()
        ch.close()
    finally:
        stop_server(proc)


def py_grpc_03_deadline() -> None:
    proc, h, p = start_server([str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        ch = grpc.insecure_channel(f"{h}:{p}")
        stub = pb_grpc.EdgeServiceStub(ch)
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]
        t0 = time.monotonic()
        try:
            for _ in stub.StreamExec(
                iter([pb.ExecStreamRequest(job_shard=0, job_seq=1, chunk_count=50, chunk_bytes=64, delay_ms=100)]),
                metadata=md,
                timeout=0.12,
            ):
                pass
            raise AssertionError("expected DEADLINE_EXCEEDED")
        except grpc.RpcError as exc:
            assert exc.code() == grpc.StatusCode.DEADLINE_EXCEEDED, exc.code()
            assert time.monotonic() - t0 < 2.0
        ch.close()
    finally:
        stop_server(proc)


def py_grpc_04_cancellation() -> None:
    proc, h, p = start_server([str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        ch = grpc.insecure_channel(f"{h}:{p}")
        stub = pb_grpc.EdgeServiceStub(ch)
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]
        st = stub.StreamExec(
            iter([pb.ExecStreamRequest(job_shard=0, job_seq=1, chunk_count=100, chunk_bytes=64, delay_ms=40)]),
            metadata=md,
        )
        _ = next(st)
        st.cancel()
        # Connection remains healthy after cancel
        sb = stub.GetSandbox(pb.GetSandboxRequest(job_shard=0, job_seq=1), metadata=md)
        assert sb.job_seq == 1
        ch.close()
    finally:
        stop_server(proc)


def py_grpc_05_truncation() -> None:
    proc, h, p = start_server([str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0"])
    proxy = TruncatingProxy(h, p, cut_after=8192)
    try:
        ch = grpc.insecure_channel(f"{proxy.host}:{proxy.port}")
        stub = pb_grpc.EdgeServiceStub(ch)
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]
        try:
            got = sum(
                1 for _ in stub.StreamExec(
                    iter([pb.ExecStreamRequest(job_shard=0, job_seq=1, chunk_count=64, chunk_bytes=1024)]),
                    metadata=md,
                    timeout=5.0,
                )
            )
            raise AssertionError(f"truncated stream reported clean EOF after {got}/64 chunks")
        except grpc.RpcError as exc:
            assert exc.code() != grpc.StatusCode.OK
        ch.close()
    finally:
        proxy.close()
        stop_server(proc)


def py_grpc_06_half_close() -> None:
    proc, h, p = start_server([str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        ch = grpc.insecure_channel(f"{h}:{p}")
        stub = pb_grpc.EdgeServiceStub(ch)
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]

        def gen():
            for idx in range(4):
                yield pb.ExecStreamRequest(
                    job_shard=0,
                    job_seq=1,
                    chunk_count=5 if idx == 0 else 0,
                    chunk_bytes=64 if idx == 0 else 0,
                    stdin_chunk=f"stdin-{idx}".encode(),
                )

        got = sum(1 for _ in stub.StreamExec(gen(), metadata=md))
        assert got == 5
        ch.close()
    finally:
        stop_server(proc)


def py_grpc_07_keepalive() -> None:
    proc, h, p = start_server([str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        ch = grpc.insecure_channel(f"{h}:{p}", options=[
            ("grpc.keepalive_time_ms", 100),
            ("grpc.keepalive_timeout_ms", 2000),
            ("grpc.keepalive_permit_without_calls", 1),
        ])
        stub = pb_grpc.EdgeServiceStub(ch)
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]
        assert stub.GetSandbox(pb.GetSandboxRequest(job_shard=0, job_seq=1), metadata=md).job_seq == 1
        time.sleep(0.15)
        assert stub.GetSandbox(pb.GetSandboxRequest(job_shard=0, job_seq=1), metadata=md).job_seq == 1
        ch.close()
    finally:
        stop_server(proc)


def py_grpc_08_graceful_drain() -> None:
    proc, h, p = start_server([str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        ch = grpc.insecure_channel(f"{h}:{p}")
        stub = pb_grpc.EdgeServiceStub(ch)
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]
        st = stub.StreamExec(
            iter([pb.ExecStreamRequest(job_shard=0, job_seq=1, chunk_count=8, chunk_bytes=64, delay_ms=25)]),
            metadata=md,
        )
        _ = next(st)
        # Close stdin to trigger server graceful shutdown (GOAWAY).
        assert proc.stdin is not None
        proc.stdin.close()
        got = 1 + sum(1 for _ in st)
        assert got == 8, f"in-flight stream got {got}/8"
        assert proc.wait(timeout=3.0) == 0
        ch.close()
    finally:
        stop_server(proc)


def py_grpc_09_max_message_bytes() -> None:
    proc, h, p = start_server([
        str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0", "--max-msg-bytes", "4096",
    ])
    try:
        ch = grpc.insecure_channel(f"{h}:{p}")
        stub = pb_grpc.EdgeServiceStub(ch)
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]
        try:
            stub.CreateSandbox(
                pb.CreateSandboxRequest(request_id=b"\x11" * 16, name="x" * 16384),
                metadata=md,
            )
            raise AssertionError("oversized message succeeded")
        except grpc.RpcError as exc:
            assert exc.code() in (grpc.StatusCode.RESOURCE_EXHAUSTED, grpc.StatusCode.OUT_OF_RANGE)
        assert stub.GetSandbox(pb.GetSandboxRequest(job_shard=0, job_seq=1), metadata=md).job_seq == 1
        ch.close()
    finally:
        stop_server(proc)


def py_grpc_10_auth_tls() -> None:
    with tempfile.TemporaryDirectory(prefix="rvisor-py-grpc-tls-") as td:
        ca, cert, key = generate_tls_certs(Path(td))
        proc, h, p = start_server([
            str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0",
            "--tls", "--cert", str(cert), "--key", str(key),
        ])
        try:
            creds = grpc.ssl_channel_credentials(root_certificates=ca.read_bytes())
            ch = grpc.secure_channel(
                f"{h}:{p}",
                creds,
                options=[("grpc.ssl_target_name_override", "localhost")],
            )
            stub = pb_grpc.EdgeServiceStub(ch)
            md = [("authorization", f"Bearer {AUTH_TOKEN}"), ("x-rvisor-trace", "eval-py")]
            assert stub.GetSandbox(pb.GetSandboxRequest(job_shard=0, job_seq=1), metadata=md).job_seq == 1
            try:
                stub.GetSandbox(pb.GetSandboxRequest(job_shard=0, job_seq=1))
                raise AssertionError("missing auth succeeded")
            except grpc.RpcError as exc:
                assert exc.code() == grpc.StatusCode.UNAUTHENTICATED
            ch.close()
        finally:
            stop_server(proc)


def py_grpc_11_versioning() -> None:
    orig = pb.CreateSandboxResponse(job_shard=3, job_seq=42, state=1, deduplicated=True, worker_id=7, attempt=2, epoch=9)
    raw = orig.SerializeToString() + bytes([0x98, 0x06, 0x7B])
    dec = pb.CreateSandboxResponse()
    dec.ParseFromString(raw)
    assert dec.job_seq == 42 and dec.epoch == 9 and dec.deduplicated

    # Wire-level version check: unsupported /rvisor.edge.v99.EdgeService/GetSandbox -> UNIMPLEMENTED.
    proc, h, p = start_server([str(REL / "cand-grpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        ch = grpc.insecure_channel(f"{h}:{p}")
        v99_call = ch.unary_unary(
            "/rvisor.edge.v99.EdgeService/GetSandbox",
            request_serializer=pb.GetSandboxRequest.SerializeToString,
            response_deserializer=pb.SandboxRecord.FromString,
        )
        try:
            v99_call(pb.GetSandboxRequest(job_shard=0, job_seq=1))
            raise AssertionError("v99 service path succeeded")
        except grpc.RpcError as exc:
            assert exc.code() == grpc.StatusCode.UNIMPLEMENTED, exc.code()
        ch.close()
    finally:
        stop_server(proc)


# ============================================================================
# Python RVRP (pure stdlib, 0 wheels) conformance tests
# ============================================================================

def py_rvrpc_01_mux() -> None:
    proc, h, p = start_server([str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        conn = rvrpc_client.RvrpClientConn(h, p)
        cli = rvrpc_pb.EdgeServiceClient(conn, auth_token=AUTH_TOKEN)
        slow_done = threading.Event()

        def run_slow() -> int:
            st = cli.open_stream_exec()
            st.send(rvrpc_pb.ExecStreamRequest(0, 1, 6, 64, 40, b"").encode())
            st.close_send()
            got = 0
            while st.recv_next() is not None:
                got += 1
            slow_done.set()
            return got

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            fut = pool.submit(run_slow)
            time.sleep(0.02)
            for _ in range(15):
                sb = cli.get_sandbox(rvrpc_pb.GetSandboxRequest(0, 1))
                assert sb.job_seq == 1
            assert not slow_done.is_set(), "HOL blocking detected"
            assert fut.result(timeout=5.0) == 6
        conn.close()
    finally:
        stop_server(proc)


def py_rvrpc_02_flow_control() -> None:
    proc, h, p = start_server([
        str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0",
        "--stream-window", "32768", "--conn-window", "524288",
    ])
    try:
        conn = rvrpc_client.RvrpClientConn(
            h, p, initial_stream_window=32768, initial_conn_window=524288
        )
        cli = rvrpc_pb.EdgeServiceClient(conn, auth_token=AUTH_TOKEN)
        st_a = cli.open_stream_exec()
        st_a.send(rvrpc_pb.ExecStreamRequest(0, 1, 256, 4096, 0, b"").encode())
        st_a.close_send()
        first = st_a.recv_next()
        assert first is not None
        time.sleep(0.03)

        st_b = cli.open_stream_exec(deadline_ms=2000)
        st_b.send(rvrpc_pb.ExecStreamRequest(0, 1, 50, 1024, 0, b"").encode())
        st_b.close_send()
        got_b = 0
        while st_b.recv_next() is not None:
            got_b += 1
        assert got_b == 50
        st_a.cancel()
        conn.close()
    finally:
        stop_server(proc)


def py_rvrpc_03_deadline() -> None:
    proc, h, p = start_server([str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        conn = rvrpc_client.RvrpClientConn(h, p)
        cli = rvrpc_pb.EdgeServiceClient(conn, auth_token=AUTH_TOKEN)
        t0 = time.monotonic()
        st = cli.open_stream_exec(deadline_ms=120)
        st.send(rvrpc_pb.ExecStreamRequest(0, 1, 50, 64, 100, b"").encode())
        st.close_send()
        try:
            while st.recv_next() is not None:
                pass
            raise AssertionError("expected DEADLINE_EXCEEDED")
        except rvrpc_client.RvrpError as exc:
            assert exc.code == rvrpc_client.StatusCode.DEADLINE_EXCEEDED, exc.code
            assert time.monotonic() - t0 < 2.0
        conn.close()
    finally:
        stop_server(proc)


def py_rvrpc_04_cancellation() -> None:
    proc, h, p = start_server([str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        conn = rvrpc_client.RvrpClientConn(h, p)
        cli = rvrpc_pb.EdgeServiceClient(conn, auth_token=AUTH_TOKEN)
        st = cli.open_stream_exec()
        st.send(rvrpc_pb.ExecStreamRequest(0, 1, 100, 64, 40, b"").encode())
        st.close_send()
        assert st.recv_next() is not None
        st.cancel()
        assert cli.get_sandbox(rvrpc_pb.GetSandboxRequest(0, 1)).job_seq == 1
        conn.close()
    finally:
        stop_server(proc)


def py_rvrpc_05_truncation() -> None:
    proc, h, p = start_server([str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0"])
    proxy = TruncatingProxy(h, p, cut_after=8192)
    try:
        conn = rvrpc_client.RvrpClientConn(proxy.host, proxy.port)
        cli = rvrpc_pb.EdgeServiceClient(conn, auth_token=AUTH_TOKEN)
        st = cli.open_stream_exec(deadline_ms=5000)
        st.send(rvrpc_pb.ExecStreamRequest(0, 1, 64, 1024, 0, b"").encode())
        st.close_send()
        try:
            got = 0
            while st.recv_next() is not None:
                got += 1
            raise AssertionError(f"truncated stream reported clean EOF after {got}/64 chunks")
        except rvrpc_client.RvrpError as exc:
            assert exc.code == rvrpc_client.StatusCode.UNAVAILABLE, exc.code
        conn.close()
    finally:
        proxy.close()
        stop_server(proc)


def py_rvrpc_06_half_close() -> None:
    proc, h, p = start_server([str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        conn = rvrpc_client.RvrpClientConn(h, p)
        cli = rvrpc_pb.EdgeServiceClient(conn, auth_token=AUTH_TOKEN)
        st = cli.open_stream_exec()
        for idx in range(4):
            st.send(
                rvrpc_pb.ExecStreamRequest(
                    0, 1, 5 if idx == 0 else 0, 64 if idx == 0 else 0, 0, f"stdin-{idx}".encode()
                ).encode()
            )
        st.close_send()
        got = 0
        while st.recv_next() is not None:
            got += 1
        assert got == 5
        conn.close()
    finally:
        stop_server(proc)


def py_rvrpc_07_keepalive() -> None:
    proc, h, p = start_server([str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        conn = rvrpc_client.RvrpClientConn(h, p)
        rtt = conn.ping(timeout=2.0)
        assert rtt < 1.0
        conn.close()
    finally:
        stop_server(proc)


def py_rvrpc_08_graceful_drain() -> None:
    proc, h, p = start_server([str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        conn = rvrpc_client.RvrpClientConn(h, p)
        cli = rvrpc_pb.EdgeServiceClient(conn, auth_token=AUTH_TOKEN)
        st = cli.open_stream_exec()
        st.send(rvrpc_pb.ExecStreamRequest(0, 1, 8, 64, 25, b"").encode())
        st.close_send()
        assert st.recv_next() is not None
        assert proc.stdin is not None
        proc.stdin.write("drain\n")
        proc.stdin.flush()
        deadline = time.monotonic() + 1.0
        while conn.goaway_last_stream_id is None and time.monotonic() < deadline:
            time.sleep(0.005)
        assert conn.goaway_last_stream_id is not None
        try:
            cli.get_sandbox(rvrpc_pb.GetSandboxRequest(0, 1))
            raise AssertionError("new RPC after GOAWAY succeeded")
        except rvrpc_client.RvrpError as exc:
            assert exc.code == rvrpc_client.StatusCode.UNAVAILABLE
        got = 1
        while st.recv_next() is not None:
            got += 1
        assert got == 8
        conn.close()
    finally:
        stop_server(proc)


def py_rvrpc_09_max_message_bytes() -> None:
    proc, h, p = start_server([
        str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0", "--max-msg-bytes", "4096",
    ])
    try:
        # Disable client pre-send check so the 16 KiB payload crosses TCP to exercise server enforcement.
        conn = rvrpc_client.RvrpClientConn(h, p, enforce_client_max_send=False)
        cli = rvrpc_pb.EdgeServiceClient(conn, auth_token=AUTH_TOKEN)
        try:
            cli.create_sandbox(
                rvrpc_pb.CreateSandboxRequest(
                    request_id=b"\x11" * 16,
                    spec_digest=b"\x22" * 32,
                    image_digest=b"\x33" * 32,
                    tier=rvrpc_pb.JobTier.ON_DEMAND,
                    preemption=rvrpc_pb.PreemptionOutcome.MOVE,
                    wait_ready=True,
                    cpu_millis=500,
                    memory_mib=256,
                    name="x" * 16384,
                )
            )
            raise AssertionError("oversized message succeeded")
        except rvrpc_client.RvrpError as exc:
            assert exc.code == rvrpc_client.StatusCode.RESOURCE_EXHAUSTED
        assert cli.get_sandbox(rvrpc_pb.GetSandboxRequest(0, 1)).job_seq == 1
        conn.close()
    finally:
        stop_server(proc)


def py_rvrpc_10_auth_tls() -> None:
    with tempfile.TemporaryDirectory(prefix="rvisor-py-rvrpc-tls-") as td:
        ca, cert, key = generate_tls_certs(Path(td))
        proc, h, p = start_server([
            str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0",
            "--tls", "--cert", str(cert), "--key", str(key),
        ])
        try:
            conn = rvrpc_client.RvrpClientConn(h, p, ca_cert_path=str(ca), server_hostname="localhost")
            cli = rvrpc_pb.EdgeServiceClient(conn, auth_token=AUTH_TOKEN)
            assert cli.get_sandbox(
                rvrpc_pb.GetSandboxRequest(0, 1), metadata=[("x-rvisor-trace", "eval-py")]
            ).job_seq == 1
            cli_noauth = rvrpc_pb.EdgeServiceClient(conn, auth_token=None)
            try:
                cli_noauth.get_sandbox(rvrpc_pb.GetSandboxRequest(0, 1))
                raise AssertionError("missing auth succeeded")
            except rvrpc_client.RvrpError as exc:
                assert exc.code == rvrpc_client.StatusCode.UNAUTHENTICATED
            conn.close()
        finally:
            stop_server(proc)


def py_rvrpc_11_versioning() -> None:
    proc, h, p = start_server([str(REL / "cand-rvisor-rpc"), "serve", "--listen", "127.0.0.1:0"])
    try:
        c1 = rvrpc_client.RvrpClientConn(h, p, min_version=1, max_version=1)
        assert c1.negotiated_version == 1
        c1.close()
        c2 = rvrpc_client.RvrpClientConn(h, p, min_version=1, max_version=2)
        assert c2.negotiated_version == 2
        c2.close()
        try:
            rvrpc_client.RvrpClientConn(h, p, min_version=99, max_version=99)
            raise AssertionError("v99 succeeded")
        except rvrpc_client.RvrpError:
            pass
    finally:
        stop_server(proc)

    orig = rvrpc_pb.CreateSandboxResponse(3, 42, rvrpc_pb.SandboxState.RUNNING, True, 7, 2, 9)
    raw = bytearray(orig.encode())
    old_len = struct.unpack_from("<I", raw, 0)[0]
    struct.pack_into("<I", raw, 0, old_len + 12)
    raw.extend(b"\xde\xad\xbe\xef" + bytes(range(8)))
    dec = rvrpc_pb.CreateSandboxResponse.decode(bytes(raw))
    assert dec.job_seq == 42 and dec.epoch == 9 and dec.deduplicated


TESTS = [
    ("01_mux_independent_ordering", py_grpc_01_mux, py_rvrpc_01_mux),
    ("02_flow_control_per_stream_isolation", py_grpc_02_flow_control, py_rvrpc_02_flow_control),
    ("03_deadline_propagation_and_enforcement", py_grpc_03_deadline, py_rvrpc_03_deadline),
    ("04_far_end_cancellation", py_grpc_04_cancellation, py_rvrpc_04_cancellation),
    ("05_explicit_end_stream_truncation", py_grpc_05_truncation, py_rvrpc_05_truncation),
    ("06_half_close_bidi_stream", py_grpc_06_half_close, py_rvrpc_06_half_close),
    ("07_keepalive_liveness", py_grpc_07_keepalive, py_rvrpc_07_keepalive),
    ("08_graceful_drain_goaway", py_grpc_08_graceful_drain, py_rvrpc_08_graceful_drain),
    ("09_max_message_bytes_cap", py_grpc_09_max_message_bytes, py_rvrpc_09_max_message_bytes),
    ("10_auth_and_metadata_over_tls13", py_grpc_10_auth_tls, py_rvrpc_10_auth_tls),
    ("11_versioning_and_unknown_field_skip", py_grpc_11_versioning, py_rvrpc_11_versioning),
]


def main() -> None:
    print("=== Shared Python Conformance Suite (11 properties x 2 candidates) ===")
    print(f"{'property':<42} | {'cand-grpc':<10} | {'cand-rvrpc':<10}")
    print("-" * 68)
    failed = 0
    for name, g_fn, r_fn in TESTS:
        g_err = None
        r_err = None
        try:
            g_fn()
        except Exception as exc:
            g_err = repr(exc)
        try:
            r_fn()
        except Exception as exc:
            r_err = repr(exc)
        print(f"{name:<42} | {'PASS' if g_err is None else 'FAIL':<10} | {'PASS' if r_err is None else 'FAIL':<10}")
        if g_err is not None:
            print(f"  [py cand-grpc FAIL] {name}: {g_err}", file=sys.stderr)
            failed += 1
        if r_err is not None:
            print(f"  [py cand-rvrpc FAIL] {name}: {r_err}", file=sys.stderr)
            failed += 1
    print("-" * 68)
    if failed:
        print(f"PYTHON CONFORMANCE FAILED: {failed} failure(s)", file=sys.stderr)
        sys.exit(1)
    print("PYTHON CONFORMANCE PASSED: 11/11 cand-grpc, 11/11 cand-rvisor-rpc")


if __name__ == "__main__":
    main()
