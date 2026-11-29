#!/usr/bin/env python3
"""Python client benchmark across all three Issue #98 arms on the same host:

  1. Baseline (`baseline-http-json`): HTTP/1.1 keep-alive + JSON (stdlib `http.client`)
  2. Candidate 1 (`cand-grpc`): gRPC over HTTP/2 + Protobuf (`grpcio` + `protobuf`)
  3. Candidate 2 (`cand-rvisor-rpc`): RVRP multiplexed binary frames (pure stdlib, 0 wheels)

Spawns each Rust `--release` server binary on an ephemeral loopback port (`127.0.0.1:0`),
measures exact wire bytes via a transparent TCP byte-counting proxy (same mechanism as Rust),
fixed-rate latency + Python process CPU us/call, max calls/sec on one connection (sequential
and 16-thread multiplexed), and multi-stream concurrent streaming!
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import http.client
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Dict, List, Optional, Tuple

SCRIPT_DIR = Path(__file__).resolve().parent
EVAL_DIR = SCRIPT_DIR.parent
sys.path.insert(0, str(SCRIPT_DIR))
sys.path.insert(0, str(SCRIPT_DIR / "generated"))

import rvrpc_client  # noqa: E402
import rvisor_edge_rvrpc as rvrpc_pb  # noqa: E402

AUTH_TOKEN = "rvisor-eval-secret-token"


class ByteCountingProxy:
    """Transparent loopback TCP proxy counting exact bytes on the wire in both directions."""

    def __init__(self, upstream_host: str, upstream_port: int) -> None:
        self._up = (upstream_host, upstream_port)
        self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._srv.bind(("127.0.0.1", 0))
        self._srv.listen(32)
        self._srv.settimeout(0.05)
        self.host, self.port = self._srv.getsockname()
        self._lock = threading.Lock()
        self._c2s = 0
        self._s2c = 0
        self._stop = False
        self._threads: List[threading.Thread] = []
        self._accept_thread = threading.Thread(target=self._accept_loop, daemon=True)
        self._accept_thread.start()

    def _accept_loop(self) -> None:
        while not self._stop:
            try:
                client, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            client.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            try:
                up = socket.create_connection(self._up, timeout=5.0)
                up.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                client.close()
                continue
            t1 = threading.Thread(
                target=self._pump, args=(client, up, True), daemon=True
            )
            t2 = threading.Thread(
                target=self._pump, args=(up, client, False), daemon=True
            )
            t1.start()
            t2.start()
            self._threads.extend([t1, t2])

    def _pump(self, src: socket.socket, dst: socket.socket, is_c2s: bool) -> None:
        try:
            while True:
                data = src.recv(16384)
                if not data:
                    break
                with self._lock:
                    if is_c2s:
                        self._c2s += len(data)
                    else:
                        self._s2c += len(data)
                dst.sendall(data)
        except OSError:
            pass
        finally:
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    def reset(self) -> None:
        with self._lock:
            self._c2s = 0
            self._s2c = 0

    def counts(self) -> Tuple[int, int, int]:
        with self._lock:
            return self._c2s, self._s2c, self._c2s + self._s2c

    def close(self) -> None:
        self._stop = True
        try:
            self._srv.close()
        except OSError:
            pass
        self._accept_thread.join(timeout=1.0)


def generate_tls_certs(tmpdir: Path) -> Tuple[Path, Path, Path]:
    ca_key = tmpdir / "ca-key.pem"
    ca_crt = tmpdir / "ca.pem"
    srv_key = tmpdir / "key.pem"
    srv_csr = tmpdir / "srv.csr"
    srv_crt = tmpdir / "cert.pem"
    ext = tmpdir / "leaf.ext"
    ext.write_text(
        "basicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature,keyEncipherment\n"
        "extendedKeyUsage=serverAuth\n"
        "subjectAltName=DNS:localhost,IP:127.0.0.1\n"
    )
    subprocess.check_call(
        [
            "openssl", "req", "-x509", "-newkey", "ec",
            "-pkeyopt", "ec_paramgen_curve:prime256v1",
            "-keyout", str(ca_key), "-out", str(ca_crt),
            "-days", "1", "-nodes", "-subj", "/CN=rvisor-eval-ca",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    subprocess.check_call(
        [
            "openssl", "req", "-newkey", "ec",
            "-pkeyopt", "ec_paramgen_curve:prime256v1",
            "-keyout", str(srv_key), "-out", str(srv_csr),
            "-nodes", "-subj", "/CN=localhost",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    subprocess.check_call(
        [
            "openssl", "x509", "-req", "-in", str(srv_csr),
            "-CA", str(ca_crt), "-CAkey", str(ca_key), "-CAcreateserial",
            "-out", str(srv_crt), "-days", "1", "-extfile", str(ext),
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return ca_crt, srv_crt, srv_key


def start_server(cmd: List[str]) -> Tuple[subprocess.Popen, str, int]:
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert proc.stdout is not None
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        line = proc.stdout.readline()
        if not line:
            err = proc.stderr.read() if proc.stderr else ""
            raise RuntimeError(f"server {cmd} exited early: {err}")
        line = line.strip()
        if line.startswith("listening="):
            addr = line.split("=", 1)[1].strip()
            host, port_s = addr.rsplit(":", 1)
            return proc, host, int(port_s)
    proc.kill()
    proc.wait()
    raise RuntimeError(f"server {cmd} did not print listening= within 10s")


def stop_server(proc: subprocess.Popen) -> None:
    try:
        if proc.stdin:
            proc.stdin.close()
    except OSError:
        pass
    try:
        proc.wait(timeout=3.0)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=2.0)


def summarize(lats_ns: List[int], wall_sec: float, cpu_ns: int) -> Dict[str, float]:
    lats_ns.sort()
    n = len(lats_ns)

    def pct(p: float) -> float:
        if n == 0:
            return 0.0
        idx = min(n - 1, round((p / 100.0) * (n - 1)))
        return lats_ns[idx] / 1000.0

    return {
        "calls": n,
        "calls_per_sec": n / max(wall_sec, 1e-9),
        "p50_us": pct(50.0),
        "p95_us": pct(95.0),
        "p99_us": pct(99.0),
        "max_us": (lats_ns[-1] / 1000.0) if n else 0.0,
        "cpu_us_per_call": (cpu_ns / 1000.0) / max(n, 1),
    }


def bench_fixed_rate(fn, calls: int, rate_rps: int) -> Dict[str, float]:
    interval = 1.0 / max(rate_rps, 1)
    start = time.perf_counter()
    lats: List[int] = []
    rpc_cpu_ns = 0
    for idx in range(calls):
        sched = start + idx * interval
        rem = sched - time.perf_counter()
        if rem > 0.00005:
            time.sleep(rem)
        c0 = time.process_time_ns()
        fn()
        rpc_cpu_ns += time.process_time_ns() - c0
        lats.append(int((time.perf_counter() - sched) * 1e9))
    wall = time.perf_counter() - start
    return summarize(lats, wall, rpc_cpu_ns)


def bench_http_json(
    bin_path: Path, calls: int, fixed_rate: int, stream_chunks: int, chunk_bytes: int
) -> None:
    proc, host, port = start_server([str(bin_path), "serve", "--listen", "127.0.0.1:0"])
    proxy = ByteCountingProxy(host, port)
    try:
        hdrs = {
            "Authorization": f"Bearer {AUTH_TOKEN}",
            "Content-Type": "application/json",
            "Accept": "application/json",
        }
        pconn = http.client.HTTPConnection(proxy.host, proxy.port, timeout=10)
        pconn.connect()
        pconn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

        def req_json(method: str, path: str, body_obj=None) -> dict:
            raw = json.dumps(body_obj).encode("utf-8") if body_obj is not None else None
            pconn.request(method, path, body=raw, headers=hdrs)
            resp = pconn.getresponse()
            data = resp.read()
            assert resp.status in (200, 201), f"HTTP {resp.status}: {data!r}"
            return json.loads(data)

        # Warmup
        req_json("GET", "/v1/sandboxes/0:1")

        def measure(fn) -> Tuple[int, int, int]:
            proxy.reset()
            fn()
            return proxy.counts()

        create_body = {
            "request_id": "11" * 16,
            "spec_digest": "22" * 32,
            "image_digest": "33" * 32,
            "tier": "on-demand",
            "preemption_outcome": "move",
            "cpu_millis": 500,
            "memory_mib": 256,
            "wait_ready": True,
            "name": "eval-sandbox",
        }
        b_create = measure(lambda: req_json("POST", "/v1/sandboxes", create_body))
        b_get = measure(lambda: req_json("GET", "/v1/sandboxes/0:1"))
        b_list1 = measure(lambda: req_json("GET", "/v1/sandboxes?limit=1"))
        b_list10 = measure(lambda: req_json("GET", "/v1/sandboxes?limit=10"))
        b_list100 = measure(lambda: req_json("GET", "/v1/sandboxes?limit=100"))
        b_term = measure(
            lambda: req_json("POST", "/v1/sandboxes/0:1/terminate", {"grace_ms": 5000})
        )

        def run_stream_100() -> None:
            raw = json.dumps({"chunk_count": 100, "chunk_bytes": 1024, "delay_ms": 0}).encode()
            pconn.request("POST", "/v1/sandboxes/0:1/exec", body=raw, headers=hdrs)
            resp = pconn.getresponse()
            data = resp.read()
            assert resp.status == 200
            lines = [ln for ln in data.splitlines() if ln.strip()]
            assert len(lines) == 100

        b_stream = measure(run_stream_100)
        pconn.close()

        # Direct keep-alive connection for latency & throughput
        conn = http.client.HTTPConnection(host, port, timeout=10)
        conn.connect()
        conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

        def do_get() -> None:
            conn.request("GET", "/v1/sandboxes/0:1", headers=hdrs)
            r = conn.getresponse()
            _ = json.loads(r.read())

        for _ in range(30):
            do_get()

        fixed = bench_fixed_rate(do_get, min(calls, 1000), fixed_rate)

        lats: List[int] = []
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()
        for _ in range(calls):
            c0 = time.perf_counter()
            do_get()
            lats.append(int((time.perf_counter() - c0) * 1e9))
        seq_get = summarize(lats, time.perf_counter() - t0, time.process_time_ns() - cpu0)

        lats = []
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()
        for idx in range(calls):
            body = dict(create_body, request_id=f"{idx + 1000:032x}")
            raw = json.dumps(body).encode("utf-8")
            c0 = time.perf_counter()
            conn.request("POST", "/v1/sandboxes", body=raw, headers=hdrs)
            r = conn.getresponse()
            _ = json.loads(r.read())
            lats.append(int((time.perf_counter() - c0) * 1e9))
        seq_create = summarize(lats, time.perf_counter() - t0, time.process_time_ns() - cpu0)
        conn.close()

        overhead = (b_stream[2] - 100 * 1024) / 100.0
        print("=== python baseline-http-json (tls=false) ===")
        print(f"wire_bytes.create       : c2s={b_create[0]} s2c={b_create[1]} total={b_create[2]}")
        print(f"wire_bytes.get          : c2s={b_get[0]} s2c={b_get[1]} total={b_get[2]}")
        print(f"wire_bytes.list_1       : c2s={b_list1[0]} s2c={b_list1[1]} total={b_list1[2]}")
        print(f"wire_bytes.list_10      : c2s={b_list10[0]} s2c={b_list10[1]} total={b_list10[2]}")
        print(f"wire_bytes.list_100     : c2s={b_list100[0]} s2c={b_list100[1]} total={b_list100[2]}")
        print(f"wire_bytes.terminate    : c2s={b_term[0]} s2c={b_term[1]} total={b_term[2]}")
        print(f"wire_bytes.stream_100x1k: c2s={b_stream[0]} s2c={b_stream[1]} total={b_stream[2]} overhead_per_chunk={overhead:.1f} B")
        print(
            f"fixed_rate.get@{fixed_rate}rps : calls={fixed['calls']} p50={fixed['p50_us']:.1f}us p95={fixed['p95_us']:.1f}us p99={fixed['p99_us']:.1f}us max={fixed['max_us']:.1f}us cpu={fixed['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"max_1conn_seq.get       : {seq_get['calls_per_sec']:.0f} calls/s p50={seq_get['p50_us']:.1f}us p99={seq_get['p99_us']:.1f}us cpu={seq_get['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"max_1conn_seq.create    : {seq_create['calls_per_sec']:.0f} calls/s p50={seq_create['p50_us']:.1f}us p99={seq_create['p99_us']:.1f}us cpu={seq_create['cpu_us_per_call']:.2f}us/call"
        )
        print("max_1conn_mux16.get     : N/A (HTTP/1.1 does not multiplex streams on 1 connection)")
        print("stream_mux16            : N/A (HTTP/1.1 requires 1 TCP connection per concurrent stream)")
    finally:
        proxy.close()
        stop_server(proc)


def bench_grpc(
    bin_path: Path,
    calls: int,
    fixed_rate: int,
    stream_chunks: int,
    chunk_bytes: int,
    concurrent_streams: int,
    tls: bool,
    certs: Optional[Tuple[Path, Path, Path]],
) -> None:
    import grpc  # type: ignore
    import rvisor_edge_pb2 as pb  # type: ignore
    import rvisor_edge_pb2_grpc as pb_grpc  # type: ignore

    cmd = [str(bin_path), "serve", "--listen", "127.0.0.1:0"]
    if tls:
        assert certs is not None
        cmd += ["--tls", "--cert", str(certs[1]), "--key", str(certs[2])]
    proc, host, port = start_server(cmd)
    proxy = ByteCountingProxy(host, port)
    try:
        md = [("authorization", f"Bearer {AUTH_TOKEN}")]

        def make_channel(h: str, p: int):
            target = f"{h}:{p}"
            if tls:
                assert certs is not None
                creds = grpc.ssl_channel_credentials(
                    root_certificates=certs[0].read_bytes()
                )
                return grpc.secure_channel(
                    target,
                    creds,
                    options=[("grpc.ssl_target_name_override", "localhost")],
                )
            return grpc.insecure_channel(target)

        pchan = make_channel(proxy.host, proxy.port)
        pstub = pb_grpc.EdgeServiceStub(pchan)
        pstub.GetSandbox(pb.GetSandboxRequest(job_shard=0, job_seq=1), metadata=md)

        def measure(fn) -> Tuple[int, int, int]:
            proxy.reset()
            fn()
            time.sleep(0.005)
            return proxy.counts()

        create_req = pb.CreateSandboxRequest(
            request_id=bytes([0x11] * 16),
            spec_digest=bytes([0x22] * 32),
            image_digest=bytes([0x33] * 32),
            tier=pb.JOB_TIER_ON_DEMAND,
            preemption=pb.PREEMPTION_MOVE,
            cpu_millis=500,
            memory_mib=256,
            wait_ready=True,
            name="eval-sandbox",
        )
        b_create = measure(lambda: pstub.CreateSandbox(create_req, metadata=md))
        b_get = measure(
            lambda: pstub.GetSandbox(
                pb.GetSandboxRequest(job_shard=0, job_seq=1), metadata=md
            )
        )
        b_list1 = measure(
            lambda: pstub.ListSandboxes(pb.ListSandboxesRequest(limit=1), metadata=md)
        )
        b_list10 = measure(
            lambda: pstub.ListSandboxes(pb.ListSandboxesRequest(limit=10), metadata=md)
        )
        b_list100 = measure(
            lambda: pstub.ListSandboxes(pb.ListSandboxesRequest(limit=100), metadata=md)
        )
        b_term = measure(
            lambda: pstub.TerminateSandbox(
                pb.TerminateSandboxRequest(job_shard=0, job_seq=1, grace_ms=5000),
                metadata=md,
            )
        )

        def run_stream_100() -> None:
            def req_iter():
                yield pb.ExecStreamRequest(
                    job_shard=0, job_seq=1, chunk_count=100, chunk_bytes=1024, delay_ms=0
                )

            got = 0
            for c in pstub.StreamExec(req_iter(), metadata=md):
                assert len(c.data) == 1024
                got += 1
            assert got == 100

        b_stream = measure(run_stream_100)
        pchan.close()

        chan = make_channel(host, port)
        stub = pb_grpc.EdgeServiceStub(chan)
        get_req = pb.GetSandboxRequest(job_shard=0, job_seq=1)
        for _ in range(30):
            stub.GetSandbox(get_req, metadata=md)

        fixed = bench_fixed_rate(
            lambda: stub.GetSandbox(get_req, metadata=md), min(calls, 1000), fixed_rate
        )

        lats: List[int] = []
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()
        for _ in range(calls):
            c0 = time.perf_counter()
            stub.GetSandbox(get_req, metadata=md)
            lats.append(int((time.perf_counter() - c0) * 1e9))
        seq_get = summarize(lats, time.perf_counter() - t0, time.process_time_ns() - cpu0)

        lats = []
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()
        for idx in range(calls):
            r = pb.CreateSandboxRequest(
                request_id=(idx + 1000).to_bytes(16, "little"),
                spec_digest=bytes([0x22] * 32),
                image_digest=bytes([0x33] * 32),
                tier=pb.JOB_TIER_ON_DEMAND,
                preemption=pb.PREEMPTION_MOVE,
                cpu_millis=500,
                memory_mib=256,
                wait_ready=True,
                name="eval-sandbox",
            )
            c0 = time.perf_counter()
            stub.CreateSandbox(r, metadata=md)
            lats.append(int((time.perf_counter() - c0) * 1e9))
        seq_create = summarize(lats, time.perf_counter() - t0, time.process_time_ns() - cpu0)

        # 16 concurrent threads sharing ONE gRPC HTTP/2 channel
        mux_each = max(40, calls // 16)
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()

        def worker_get() -> List[int]:
            loc = []
            for _ in range(mux_each):
                c0 = time.perf_counter()
                stub.GetSandbox(get_req, metadata=md)
                loc.append(int((time.perf_counter() - c0) * 1e9))
            return loc

        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            futs = [pool.submit(worker_get) for _ in range(16)]
            mux_lats = [x for f in futs for x in f.result()]
        mux16 = summarize(mux_lats, time.perf_counter() - t0, time.process_time_ns() - cpu0)

        # Concurrent streams on ONE gRPC channel
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()

        def worker_stream() -> None:
            def req_iter():
                yield pb.ExecStreamRequest(
                    job_shard=0,
                    job_seq=1,
                    chunk_count=stream_chunks,
                    chunk_bytes=chunk_bytes,
                    delay_ms=0,
                )

            got = 0
            for _ in stub.StreamExec(req_iter(), metadata=md):
                got += 1
            assert got == stream_chunks

        with concurrent.futures.ThreadPoolExecutor(max_workers=concurrent_streams) as pool:
            futs = [pool.submit(worker_stream) for _ in range(concurrent_streams)]
            for f in futs:
                f.result()
        swall = time.perf_counter() - t0
        scpu = time.process_time_ns() - cpu0
        chan.close()

        total_chunks = concurrent_streams * stream_chunks
        total_mb = (total_chunks * chunk_bytes) / (1024.0 * 1024.0)
        overhead = (b_stream[2] - 100 * 1024) / 100.0
        print(f"=== python cand-grpc (tls={str(tls).lower()}) ===")
        print(f"wire_bytes.create       : c2s={b_create[0]} s2c={b_create[1]} total={b_create[2]}")
        print(f"wire_bytes.get          : c2s={b_get[0]} s2c={b_get[1]} total={b_get[2]}")
        print(f"wire_bytes.list_1       : c2s={b_list1[0]} s2c={b_list1[1]} total={b_list1[2]}")
        print(f"wire_bytes.list_10      : c2s={b_list10[0]} s2c={b_list10[1]} total={b_list10[2]}")
        print(f"wire_bytes.list_100     : c2s={b_list100[0]} s2c={b_list100[1]} total={b_list100[2]}")
        print(f"wire_bytes.terminate    : c2s={b_term[0]} s2c={b_term[1]} total={b_term[2]}")
        print(f"wire_bytes.stream_100x1k: c2s={b_stream[0]} s2c={b_stream[1]} total={b_stream[2]} overhead_per_chunk={overhead:.1f} B")
        print(
            f"fixed_rate.get@{fixed_rate}rps : calls={fixed['calls']} p50={fixed['p50_us']:.1f}us p95={fixed['p95_us']:.1f}us p99={fixed['p99_us']:.1f}us max={fixed['max_us']:.1f}us cpu={fixed['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"max_1conn_seq.get       : {seq_get['calls_per_sec']:.0f} calls/s p50={seq_get['p50_us']:.1f}us p99={seq_get['p99_us']:.1f}us cpu={seq_get['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"max_1conn_seq.create    : {seq_create['calls_per_sec']:.0f} calls/s p50={seq_create['p50_us']:.1f}us p99={seq_create['p99_us']:.1f}us cpu={seq_create['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"max_1conn_mux16.get     : {mux16['calls_per_sec']:.0f} calls/s p50={mux16['p50_us']:.1f}us p99={mux16['p99_us']:.1f}us cpu={mux16['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"stream_mux{concurrent_streams}             : chunks={total_chunks} payload={total_mb:.2f}MiB wall={swall*1000:.2f}ms throughput={total_mb/max(swall,1e-9):.1f}MiB/s cpu={(scpu/1000.0)/total_chunks:.2f}us/chunk"
        )
    finally:
        proxy.close()
        stop_server(proc)


def bench_rvrpc(
    bin_path: Path,
    calls: int,
    fixed_rate: int,
    stream_chunks: int,
    chunk_bytes: int,
    concurrent_streams: int,
    tls: bool,
    certs: Optional[Tuple[Path, Path, Path]],
) -> None:
    cmd = [str(bin_path), "serve", "--listen", "127.0.0.1:0"]
    if tls:
        assert certs is not None
        cmd += ["--tls", "--cert", str(certs[1]), "--key", str(certs[2])]
    proc, host, port = start_server(cmd)
    proxy = ByteCountingProxy(host, port)
    try:
        ca_path = str(certs[0]) if tls and certs else None
        pconn = rvrpc_client.RvrpClientConn(proxy.host, proxy.port, ca_cert_path=ca_path)
        pcli = rvrpc_pb.EdgeServiceClient(pconn)
        pcli.get_sandbox(
            rvrpc_pb.GetSandboxRequest(job_shard=0, job_seq=1), auth_token=AUTH_TOKEN
        )

        def measure(fn) -> Tuple[int, int, int]:
            proxy.reset()
            fn()
            time.sleep(0.005)
            return proxy.counts()

        create_req = rvrpc_pb.CreateSandboxRequest(
            request_id=bytes([0x11] * 16),
            spec_digest=bytes([0x22] * 32),
            image_digest=bytes([0x33] * 32),
            tier=rvrpc_pb.JobTier.ON_DEMAND,
            preemption=rvrpc_pb.PreemptionOutcome.MOVE,
            wait_ready=True,
            cpu_millis=500,
            memory_mib=256,
            name="eval-sandbox",
        )
        b_create = measure(lambda: pcli.create_sandbox(create_req, auth_token=AUTH_TOKEN))
        b_get = measure(
            lambda: pcli.get_sandbox(
                rvrpc_pb.GetSandboxRequest(job_shard=0, job_seq=1), auth_token=AUTH_TOKEN
            )
        )
        b_list1 = measure(
            lambda: pcli.list_sandboxes(
                rvrpc_pb.ListSandboxesRequest(limit=1), auth_token=AUTH_TOKEN
            )
        )
        b_list10 = measure(
            lambda: pcli.list_sandboxes(
                rvrpc_pb.ListSandboxesRequest(limit=10), auth_token=AUTH_TOKEN
            )
        )
        b_list100 = measure(
            lambda: pcli.list_sandboxes(
                rvrpc_pb.ListSandboxesRequest(limit=100), auth_token=AUTH_TOKEN
            )
        )
        b_term = measure(
            lambda: pcli.terminate_sandbox(
                rvrpc_pb.TerminateSandboxRequest(job_shard=0, job_seq=1, grace_ms=5000),
                auth_token=AUTH_TOKEN,
            )
        )

        def run_stream_100() -> None:
            st = pcli.open_stream_exec(auth_token=AUTH_TOKEN)
            st.send(
                rvrpc_pb.ExecStreamRequest(
                    job_shard=0,
                    job_seq=1,
                    chunk_count=100,
                    chunk_bytes=1024,
                    delay_ms=0,
                    stdin_chunk=b"",
                ).encode()
            )
            st.close_send()
            got = 0
            while True:
                raw = st.recv_next()
                if raw is None:
                    break
                c = rvrpc_pb.ExecStreamChunk.decode(raw)
                assert len(c.data) == 1024
                got += 1
            assert got == 100

        b_stream = measure(run_stream_100)
        pconn.close()

        conn = rvrpc_client.RvrpClientConn(host, port, ca_cert_path=ca_path)
        cli = rvrpc_pb.EdgeServiceClient(conn)
        get_req = rvrpc_pb.GetSandboxRequest(job_shard=0, job_seq=1)
        for _ in range(30):
            cli.get_sandbox(get_req, auth_token=AUTH_TOKEN)

        fixed = bench_fixed_rate(
            lambda: cli.get_sandbox(get_req, auth_token=AUTH_TOKEN),
            min(calls, 1000),
            fixed_rate,
        )

        lats: List[int] = []
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()
        for _ in range(calls):
            c0 = time.perf_counter()
            cli.get_sandbox(get_req, auth_token=AUTH_TOKEN)
            lats.append(int((time.perf_counter() - c0) * 1e9))
        seq_get = summarize(lats, time.perf_counter() - t0, time.process_time_ns() - cpu0)

        lats = []
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()
        for idx in range(calls):
            r = rvrpc_pb.CreateSandboxRequest(
                request_id=(idx + 1000).to_bytes(16, "little"),
                spec_digest=bytes([0x22] * 32),
                image_digest=bytes([0x33] * 32),
                tier=rvrpc_pb.JobTier.ON_DEMAND,
                preemption=rvrpc_pb.PreemptionOutcome.MOVE,
                wait_ready=True,
                cpu_millis=500,
                memory_mib=256,
                name="eval-sandbox",
            )
            c0 = time.perf_counter()
            cli.create_sandbox(r, auth_token=AUTH_TOKEN)
            lats.append(int((time.perf_counter() - c0) * 1e9))
        seq_create = summarize(lats, time.perf_counter() - t0, time.process_time_ns() - cpu0)

        # 16 concurrent threads sharing ONE RVRP socket
        mux_each = max(40, calls // 16)
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()

        def worker_get() -> List[int]:
            loc = []
            for _ in range(mux_each):
                c0 = time.perf_counter()
                cli.get_sandbox(get_req, auth_token=AUTH_TOKEN)
                loc.append(int((time.perf_counter() - c0) * 1e9))
            return loc

        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            futs = [pool.submit(worker_get) for _ in range(16)]
            mux_lats = [x for f in futs for x in f.result()]
        mux16 = summarize(mux_lats, time.perf_counter() - t0, time.process_time_ns() - cpu0)

        # Concurrent streams on ONE RVRP socket
        cpu0 = time.process_time_ns()
        t0 = time.perf_counter()

        def worker_stream() -> None:
            st = cli.open_stream_exec(auth_token=AUTH_TOKEN)
            st.send(
                rvrpc_pb.ExecStreamRequest(
                    job_shard=0,
                    job_seq=1,
                    chunk_count=stream_chunks,
                    chunk_bytes=chunk_bytes,
                    delay_ms=0,
                    stdin_chunk=b"",
                ).encode()
            )
            st.close_send()
            got = 0
            while True:
                raw = st.recv_next()
                if raw is None:
                    break
                _ = rvrpc_pb.ExecStreamChunk.decode(raw)
                got += 1
            assert got == stream_chunks

        with concurrent.futures.ThreadPoolExecutor(max_workers=concurrent_streams) as pool:
            futs = [pool.submit(worker_stream) for _ in range(concurrent_streams)]
            for f in futs:
                f.result()
        swall = time.perf_counter() - t0
        scpu = time.process_time_ns() - cpu0
        conn.close()

        total_chunks = concurrent_streams * stream_chunks
        total_mb = (total_chunks * chunk_bytes) / (1024.0 * 1024.0)
        overhead = (b_stream[2] - 100 * 1024) / 100.0
        print(f"=== python cand-rvisor-rpc (tls={str(tls).lower()}) ===")
        print(f"wire_bytes.create       : c2s={b_create[0]} s2c={b_create[1]} total={b_create[2]}")
        print(f"wire_bytes.get          : c2s={b_get[0]} s2c={b_get[1]} total={b_get[2]}")
        print(f"wire_bytes.list_1       : c2s={b_list1[0]} s2c={b_list1[1]} total={b_list1[2]}")
        print(f"wire_bytes.list_10      : c2s={b_list10[0]} s2c={b_list10[1]} total={b_list10[2]}")
        print(f"wire_bytes.list_100     : c2s={b_list100[0]} s2c={b_list100[1]} total={b_list100[2]}")
        print(f"wire_bytes.terminate    : c2s={b_term[0]} s2c={b_term[1]} total={b_term[2]}")
        print(f"wire_bytes.stream_100x1k: c2s={b_stream[0]} s2c={b_stream[1]} total={b_stream[2]} overhead_per_chunk={overhead:.1f} B")
        print(
            f"fixed_rate.get@{fixed_rate}rps : calls={fixed['calls']} p50={fixed['p50_us']:.1f}us p95={fixed['p95_us']:.1f}us p99={fixed['p99_us']:.1f}us max={fixed['max_us']:.1f}us cpu={fixed['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"max_1conn_seq.get       : {seq_get['calls_per_sec']:.0f} calls/s p50={seq_get['p50_us']:.1f}us p99={seq_get['p99_us']:.1f}us cpu={seq_get['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"max_1conn_seq.create    : {seq_create['calls_per_sec']:.0f} calls/s p50={seq_create['p50_us']:.1f}us p99={seq_create['p99_us']:.1f}us cpu={seq_create['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"max_1conn_mux16.get     : {mux16['calls_per_sec']:.0f} calls/s p50={mux16['p50_us']:.1f}us p99={mux16['p99_us']:.1f}us cpu={mux16['cpu_us_per_call']:.2f}us/call"
        )
        print(
            f"stream_mux{concurrent_streams}             : chunks={total_chunks} payload={total_mb:.2f}MiB wall={swall*1000:.2f}ms throughput={total_mb/max(swall,1e-9):.1f}MiB/s cpu={(scpu/1000.0)/total_chunks:.2f}us/chunk"
        )
    finally:
        proxy.close()
        stop_server(proc)


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("--calls", type=int, default=1000)
    p.add_argument("--fixed-rate", type=int, default=2000)
    p.add_argument("--stream-chunks", type=int, default=100)
    p.add_argument("--chunk-bytes", type=int, default=1024)
    p.add_argument("--concurrent-streams", type=int, default=16)
    p.add_argument("--tls", action="store_true")
    p.add_argument("--arms", default="http,grpc,rvrpc")
    args = p.parse_args()

    arms = [a.strip() for a in args.arms.split(",") if a.strip()]
    rel = EVAL_DIR / "target" / "release"

    with tempfile.TemporaryDirectory(prefix="rvisor-py-edge-bench-") as td:
        certs = generate_tls_certs(Path(td)) if args.tls else None
        if "http" in arms and not args.tls:
            bench_http_json(
                rel / "baseline-http-json",
                args.calls,
                args.fixed_rate,
                args.stream_chunks,
                args.chunk_bytes,
            )
        if "grpc" in arms:
            bench_grpc(
                rel / "cand-grpc",
                args.calls,
                args.fixed_rate,
                args.stream_chunks,
                args.chunk_bytes,
                args.concurrent_streams,
                args.tls,
                certs,
            )
        if "rvrpc" in arms:
            bench_rvrpc(
                rel / "cand-rvisor-rpc",
                args.calls,
                args.fixed_rate,
                args.stream_chunks,
                args.chunk_bytes,
                args.concurrent_streams,
                args.tls,
                certs,
            )


if __name__ == "__main__":
    main()
