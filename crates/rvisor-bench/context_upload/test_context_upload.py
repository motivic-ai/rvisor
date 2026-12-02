"""Unit and live-receiver tests for the build-context upload benchmark harness."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import unittest
from typing import Any, Callable

_HERE = Path(__file__).resolve().parent
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

from digest_client import StatCache, iter_files_stream, upload_digests
from run import ServerProcess
from tar_client import (
    iter_encoded_tar_stream,
    iter_tar_stream,
    upload_tar,
    walk_tree,
    zstd_available,
)
from trees import (
    BASE_MTIME,
    blob_digest_bytes,
    blob_digest_file,
    generate_tree,
    mutate_all_mtimes,
    mutate_large_front_grow,
    mutate_large_middle,
    mutate_small_file,
    restore_tree_to_base,
    scan_tree_manifest,
    verify,
)
from wire import (
    PHASE_SUM_TOLERANCE_S,
    PHASES,
    WireClient,
    WireError,
)


def _read_exact(conn: socket.socket, buf: bytearray, n: int) -> bytes:
    while len(buf) < n:
        chunk = conn.recv(65536)
        if not chunk:
            raise EOFError("unexpected EOF")
        buf.extend(chunk)
    out = bytes(buf[:n])
    del buf[:n]
    return out


def _read_until(conn: socket.socket, buf: bytearray, marker: bytes) -> bytes:
    while True:
        idx = buf.find(marker)
        if idx != -1:
            end = idx + len(marker)
            out = bytes(buf[:end])
            del buf[:end]
            return out
        chunk = conn.recv(65536)
        if not chunk:
            raise EOFError("unexpected EOF before delimiter")
        buf.extend(chunk)


class _CountingFakeServer:
    """Tiny in-test HTTP/1.1 server counting exact wire bytes and returning canned JSON."""

    def __init__(
        self,
        handler: Callable[[str, str, dict[str, str], bytes], tuple[int, dict[str, Any], int, bool]],
    ) -> None:
        self._handler = handler
        self._sock = socket.create_server(("127.0.0.1", 0))
        self._sock.settimeout(0.2)
        self.host, self.port = self._sock.getsockname()
        self.url = f"http://{self.host}:{self.port}"
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self.total_bytes_received = 0
        self.total_bytes_sent = 0
        self.requests_seen: list[tuple[str, str]] = []
        self._cpu_us = 1000
        self._threads: list[threading.Thread] = []
        self._accept_thread = threading.Thread(target=self._accept_loop, daemon=True)
        self._accept_thread.start()

    def _accept_loop(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            t = threading.Thread(target=self._serve_conn, args=(conn,), daemon=True)
            self._threads.append(t)
            t.start()

    def _serve_conn(self, conn: socket.socket) -> None:
        conn.settimeout(5.0)
        buf = bytearray()
        rx_total = 0

        def _recv_into_buf() -> bool:
            nonlocal rx_total
            chunk = conn.recv(65536)
            if not chunk:
                return False
            rx_total += len(chunk)
            with self._lock:
                self.total_bytes_received += len(chunk)
            buf.extend(chunk)
            return True

        def _until(marker: bytes) -> bytes | None:
            while True:
                idx = buf.find(marker)
                if idx != -1:
                    end = idx + len(marker)
                    out = bytes(buf[:end])
                    del buf[:end]
                    return out
                if not _recv_into_buf():
                    return None

        def _exact(n: int) -> bytes | None:
            while len(buf) < n:
                if not _recv_into_buf():
                    return None
            out = bytes(buf[:n])
            del buf[:n]
            return out

        try:
            while not self._stop.is_set():
                head = _until(b"\r\n\r\n")
                if head is None:
                    return
                lines = head[:-4].decode("utf-8").split("\r\n")
                method, path, _ = lines[0].split(" ", 2)
                headers: dict[str, str] = {}
                for line in lines[1:]:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()

                body = bytearray()
                if headers.get("transfer-encoding", "").lower() == "chunked":
                    while True:
                        size_line = _until(b"\r\n")
                        if size_line is None:
                            return
                        size_hex = size_line[:-2].decode("ascii").split(";", 1)[0].strip()
                        chunk_len = int(size_hex, 16)
                        if chunk_len == 0:
                            # Consume trailing CRLF after 0-chunk.
                            if _until(b"\r\n") is None:
                                return
                            break
                        data = _exact(chunk_len)
                        if data is None:
                            return
                        body.extend(data)
                        if _exact(2) is None:
                            return
                elif "content-length" in headers:
                    cl = int(headers["content-length"])
                    data = _exact(cl)
                    if data is None:
                        return
                    body.extend(data)

                with self._lock:
                    self.requests_seen.append((method, path))
                    self._cpu_us += 250
                    cpu_val = self._cpu_us

                status, payload, store_put, force_close = self._handler(
                    method, path, headers, bytes(body)
                )
                close_conn = force_close or headers.get("connection", "").lower() == "close"
                body_bytes = json.dumps(payload, separators=(",", ":")).encode("utf-8")
                resp_head = (
                    f"HTTP/1.1 {status} OK\r\n"
                    f"Content-Type: application/json\r\n"
                    f"Content-Length: {len(body_bytes)}\r\n"
                    f"Connection: {'close' if close_conn else 'keep-alive'}\r\n"
                    f"x-rvisor-cpu-us: {cpu_val}\r\n"
                    f"x-rvisor-store-put-bytes: {store_put}\r\n"
                    f"\r\n"
                ).encode("ascii")
                wire = resp_head + body_bytes
                with self._lock:
                    self.total_bytes_sent += len(wire)
                conn.sendall(wire)
                if close_conn:
                    return
        except OSError:
            pass
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def close(self) -> None:
        self._stop.set()
        try:
            self._sock.close()
        except OSError:
            pass
        self._accept_thread.join(timeout=2.0)
        for t in self._threads:
            t.join(timeout=2.0)

    def __enter__(self) -> _CountingFakeServer:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()


class _FaultProxy:
    """In-test TCP proxy in front of a live receiver for deterministic fault injection."""

    def __init__(self, upstream_url: str, mode: str, kill_cb: Callable[[], None] | None = None) -> None:
        assert upstream_url.startswith("http://")
        host, port_s = upstream_url[len("http://") :].split(":", 1)
        self._up_host = host
        self._up_port = int(port_s)
        self._mode = mode  # "truncate_tar" | "kill_mid_tar"
        self._kill_cb = kill_cb
        self._sock = socket.create_server(("127.0.0.1", 0))
        self._sock.settimeout(0.2)
        self.url = f"http://127.0.0.1:{self._sock.getsockname()[1]}"
        self._stop = threading.Event()
        self._threads: list[threading.Thread] = []
        self._accept_thread = threading.Thread(target=self._accept_loop, daemon=True)
        self._accept_thread.start()

    def _accept_loop(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            t = threading.Thread(target=self._handle, args=(conn,), daemon=True)
            self._threads.append(t)
            t.start()

    def _handle(self, client: socket.socket) -> None:
        client.settimeout(10.0)
        buf = bytearray()
        try:
            head = _read_until(client, buf, b"\r\n\r\n")
            req_line = head.split(b"\r\n", 1)[0].decode("ascii")
            method, path, _ = req_line.split(" ", 2)
            headers: dict[str, str] = {}
            for line in head[:-4].decode("ascii").split("\r\n")[1:]:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()

            if path == "/v1/contexts/tar" and method == "PUT":
                if self._mode == "kill_mid_tar":
                    # Read only the first chunk from client, then stop upstream receiver and drop socket.
                    if headers.get("transfer-encoding", "").lower() == "chunked":
                        size_line = _read_until(client, buf, b"\r\n")
                        sz = int(size_line[:-2].decode("ascii").split(";", 1)[0], 16)
                        if sz > 0:
                            _read_exact(client, buf, min(sz, 1024))
                    if self._kill_cb is not None:
                        self._kill_cb()
                    return

                if self._mode == "truncate_tar":
                    raw_body = bytearray()
                    if headers.get("transfer-encoding", "").lower() == "chunked":
                        while True:
                            size_line = _read_until(client, buf, b"\r\n")
                            sz = int(size_line[:-2].decode("ascii").split(";", 1)[0], 16)
                            if sz == 0:
                                _read_until(client, buf, b"\r\n")
                                break
                            raw_body.extend(_read_exact(client, buf, sz))
                            _read_exact(client, buf, 2)
                    # Truncate the tar payload in half and forward cleanly to real serve-contexts.
                    half = bytes(raw_body[: max(1, len(raw_body) // 2)])
                    with socket.create_connection((self._up_host, self._up_port), timeout=5.0) as up:
                        up_req = (
                            f"PUT /v1/contexts/tar HTTP/1.1\r\n"
                            f"Host: {self._up_host}:{self._up_port}\r\n"
                            f"Content-Length: {len(half)}\r\n"
                            f"Connection: close\r\n\r\n"
                        ).encode("ascii") + half
                        up.sendall(up_req)
                        resp = bytearray()
                        while True:
                            c = up.recv(65536)
                            if not c:
                                break
                            resp.extend(c)
                    client.sendall(bytes(resp))
                    return

            # Pass through non-tar requests (such as CPU probe) directly to real serve-contexts.
            body = b""
            if "content-length" in headers:
                body = _read_exact(client, buf, int(headers["content-length"]))
            with socket.create_connection((self._up_host, self._up_port), timeout=5.0) as up:
                up.sendall(head + body)
                up.shutdown(socket.SHUT_WR)
                while True:
                    c = up.recv(65536)
                    if not c:
                        break
                    client.sendall(c)
        except (OSError, EOFError):
            pass
        finally:
            try:
                client.close()
            except OSError:
                pass

    def close(self) -> None:
        self._stop.set()
        try:
            self._sock.close()
        except OSError:
            pass
        self._accept_thread.join(timeout=2.0)
        for t in self._threads:
            t.join(timeout=2.0)

    def __enter__(self) -> _FaultProxy:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()


class ContextUploadUnitTests(unittest.TestCase):
    def test_blob_digest_vectors(self) -> None:
        vectors = [
            (b"", "d74199485cf4e3393edc09d7a25985801a5bc99758746032227aee2342880e11"),
            (b"abc", "1def0187bbcf8f610ca726aefb12bb57180d73106f22f8916909d95c92dadf0f"),
            (
                bytes(range(256)) * 400,
                "021e06d53bf75c9f935889de8a69677d2de4534e128808983e41fe018df0e7fe",
            ),
        ]
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-vec-") as td:
            for idx, (payload, expected) in enumerate(vectors):
                self.assertEqual(blob_digest_bytes(payload), expected)
                p = Path(td) / f"vec-{idx}.bin"
                p.write_bytes(payload)
                got_digest, got_size = blob_digest_file(p, expected_size=len(payload))
                self.assertEqual(got_digest, expected)
                self.assertEqual(got_size, len(payload))

    def test_deterministic_trees_and_manifests(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-det-") as td:
            root = Path(td)
            for kind, scale in (("small", 0.001), ("mixed", 0.001)):
                d1 = root / f"{kind}-1"
                d2 = root / f"{kind}-2"
                m1 = generate_tree(kind, d1, seed=42, scale=scale)
                m2 = generate_tree(kind, d2, seed=42, scale=scale)
                self.assertEqual(m1.to_dict(), m2.to_dict())
                verify(d1, m1)
                verify(d2, m2)
                for e in m1.entries:
                    if e.kind == "file":
                        self.assertEqual((d1 / e.path).read_bytes(), (d2 / e.path).read_bytes())

    def test_mutations_change_exact_targets_and_restore(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-mut-") as td:
            tree_dir = Path(td) / "mixed"
            base = generate_tree("mixed", tree_dir, seed=7, scale=0.001)
            verify(tree_dir, base)

            # 1. small_edit
            m_small, info_small = mutate_small_file(tree_dir, base, seed=7)
            verify(tree_dir, m_small)
            diffs = [
                (a, b)
                for a, b in zip(base.entries, m_small.entries)
                if a != b
            ]
            self.assertEqual(len(diffs), 1)
            self.assertEqual(diffs[0][0].path, info_small["path"])
            self.assertNotEqual(diffs[0][0].digest, diffs[0][1].digest)

            # 2. middle_edit (same length, 16 bytes flipped in middle)
            orig_mid_path = None
            m_mid, info_mid = mutate_large_middle(tree_dir, m_small, seed=7)
            verify(tree_dir, m_mid)
            orig_mid_path = info_mid["path"]
            diffs = [(a, b) for a, b in zip(m_small.entries, m_mid.entries) if a != b]
            self.assertEqual(len(diffs), 1)
            self.assertEqual(diffs[0][0].path, orig_mid_path)
            self.assertEqual(diffs[0][0].size, diffs[0][1].size)
            self.assertNotEqual(diffs[0][0].digest, diffs[0][1].digest)

            # 3. front_grow (prepended 16 bytes, suffix matches original bytes)
            before_grow_bytes = (tree_dir / [p for p in base.large_files if p != orig_mid_path][0]).read_bytes()
            m_grow, info_grow = mutate_large_front_grow(tree_dir, m_mid, seed=7)
            verify(tree_dir, m_grow)
            diffs = [(a, b) for a, b in zip(m_mid.entries, m_grow.entries) if a != b]
            self.assertEqual(len(diffs), 1)
            self.assertEqual(diffs[0][0].path, info_grow["path"])
            self.assertEqual(diffs[0][1].size, diffs[0][0].size + info_grow["prepended_bytes"])
            after_grow_bytes = (tree_dir / info_grow["path"]).read_bytes()
            if info_grow["path"] != orig_mid_path:
                self.assertEqual(after_grow_bytes[info_grow["prepended_bytes"] :], before_grow_bytes)

            # 4. mtimes (all mtimes shifted, no sizes/digests changed)
            m_times, info_times = mutate_all_mtimes(tree_dir, m_grow, seed=7)
            verify(tree_dir, m_times)
            self.assertEqual(info_times["changed_entries"], len(m_grow.entries))
            for a, b in zip(m_grow.entries, m_times.entries):
                self.assertEqual(a.path, b.path)
                self.assertEqual(a.kind, b.kind)
                self.assertEqual(a.mode, b.mode)
                self.assertEqual(a.size, b.size)
                self.assertEqual(a.digest, b.digest)
                self.assertEqual(b.mtime, a.mtime + info_times["delta_s"])

            # Restore back to base and verify exact equality.
            mutated = {info_small["path"], info_mid["path"], info_grow["path"]}
            restore_tree_to_base(tree_dir, base, mutated, mtimes_shifted=True)
            verify(tree_dir, base)

    def test_tar_stream_byte_identical_across_directories(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-tar-") as td:
            d1 = Path(td) / "alpha" / "tree"
            d2 = Path(td) / "beta" / "nested" / "tree"
            generate_tree("small", d1, seed=11, scale=0.001)
            generate_tree("small", d2, seed=11, scale=0.001)

            raw1 = b"".join(iter_tar_stream(walk_tree(d1)))
            raw2 = b"".join(iter_tar_stream(walk_tree(d2)))
            self.assertEqual(raw1, raw2)
            self.assertGreater(len(raw1), 1024)

            ok, _ = zstd_available()
            if ok:
                z1 = b"".join(iter_encoded_tar_stream(walk_tree(d1), codec="zstd-1"))
                z2 = b"".join(iter_encoded_tar_stream(walk_tree(d2), codec="zstd-1"))
                self.assertEqual(z1, z2)

    def test_files_framing_and_size_change_detection(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-frm-") as td:
            root = Path(td)
            f_empty = root / "empty.bin"
            f_small = root / "small.bin"
            f_big = root / "big.bin"
            f_empty.write_bytes(b"")
            f_small.write_bytes(b"hello world")
            big_data = bytes(range(256)) * 600  # 153,600 bytes (> 64 KiB)
            f_big.write_bytes(big_data)

            framed = b"".join(
                iter_files_stream([(f_empty, 0), (f_small, 11), (f_big, len(big_data))])
            )
            expected = (
                struct.pack("<I", 0)
                + struct.pack("<I", 11)
                + b"hello world"
                + struct.pack("<I", len(big_data))
                + big_data
            )
            self.assertEqual(framed, expected)

            # Shrunk or grown file vs stat length must fail loudly.
            with self.assertRaises(RuntimeError):
                b"".join(iter_files_stream([(f_small, 20)]))
            with self.assertRaises(RuntimeError):
                b"".join(iter_files_stream([(f_small, 5)]))

    def test_stat_cache_behavior_and_racy_window(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-cache-") as td:
            root = Path(td)
            tree = root / "tree"
            tree.mkdir()
            cache_path = root / "stat-cache.json"

            f_a = tree / "a.txt"
            f_b = tree / "b.txt"
            f_a.write_bytes(b"aaaa")
            f_b.write_bytes(b"bbbb")
            old_t = BASE_MTIME
            os.utime(f_a, (old_t, old_t))
            os.utime(f_b, (old_t, old_t))

            seen_commits: list[list[dict[str, Any]]] = []

            def _handler(
                method: str, path: str, _hdrs: dict[str, str], body: bytes
            ) -> tuple[int, dict[str, Any], int, bool]:
                if path == "/v1/contexts/missing":
                    return 200, {"missing": []}, 0, False
                if path == "/v1/contexts/commit":
                    doc = json.loads(body.decode("utf-8"))
                    seen_commits.append(doc["entries"])
                    return 200, {"context": "a" * 64}, 0, False
                return 404, {"error": "not found"}, 0, False

            with _CountingFakeServer(_handler) as srv:
                with WireClient(srv.url) as client:
                    # 1. Cold cache: both files hashed.
                    r1 = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertEqual(r1.files_hashed, 2)

                    # 2. Unchanged tree (files older than cache): hashes nothing.
                    r2 = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertEqual(r2.files_hashed, 0)

                    # 3. Changed file: only changed file is rehashed.
                    f_a.write_bytes(b"changed-content")
                    os.utime(f_a, (old_t + 5, old_t + 5))
                    r3 = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertEqual(r3.files_hashed, 1)

                    # 4. Same-size same-mtime rewrite INSIDE racy window (file mtime == cache mtime):
                    #    cache must NOT trust it and must rehash f_b and send the new digest.
                    racy_ns = os.stat(f_b).st_mtime_ns
                    os.utime(cache_path, ns=(racy_ns, racy_ns))
                    with open(f_b, "r+b") as fh:
                        fh.seek(0)
                        fh.write(b"CCCC")
                    os.utime(f_b, ns=(racy_ns, racy_ns))
                    r4 = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertGreaterEqual(r4.files_hashed, 1)
                    b_entry = [e for e in seen_commits[-1] if e["path"] == "b.txt"][0]
                    self.assertEqual(b_entry["digest"], blob_digest_bytes(b"CCCC"))

                    # 5. Deleted file removed from cache; new file hashed and cached.
                    f_a.unlink()
                    f_c = tree / "c.txt"
                    f_c.write_bytes(b"new-file")
                    os.utime(f_c, (old_t, old_t))
                    r5 = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertEqual(r5.files_hashed, 1)
                    loaded = StatCache.load(cache_path)
                    self.assertNotIn("a.txt", loaded._entries)
                    self.assertIn("b.txt", loaded._entries)
                    self.assertIn("c.txt", loaded._entries)

    def test_socket_byte_counts_phase_sums_reconnect_and_409(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-wire-") as td:
            tree = Path(td) / "tree"
            generate_tree("small", tree, seed=3, scale=0.0005)
            close_next = {"flag": False}
            return_409 = {"flag": False}

            def _handler(
                method: str, path: str, _hdrs: dict[str, str], body: bytes
            ) -> tuple[int, dict[str, Any], int, bool]:
                if path == "/v1/contexts/tar":
                    return 200, {"context": "1" * 64}, len(body), False
                if path == "/v1/contexts/missing":
                    doc = json.loads(body.decode("utf-8"))
                    force_close = close_next["flag"]
                    close_next["flag"] = False
                    return 200, {"missing": doc["digests"]}, 0, force_close
                if path == "/v1/contexts/files":
                    off = 0
                    stored = 0
                    total = 0
                    while off < len(body):
                        (n,) = struct.unpack_from("<I", body, off)
                        off += 4 + n
                        stored += 1
                        total += n
                    return 200, {"stored": stored, "bytes": total}, total, False
                if path == "/v1/contexts/commit":
                    if return_409["flag"]:
                        return 409, {"missing": ["f" * 64]}, 0, False
                    return 200, {"context": "1" * 64}, 128, False
                return 404, {"error": "not found"}, 0, False

            with _CountingFakeServer(_handler) as srv:
                # Tar upload byte counts + phase sum check.
                with WireClient(srv.url) as client:
                    cpu0 = client.warm_connection()
                    srv_rx0 = srv.total_bytes_received
                    srv_tx0 = srv.total_bytes_sent
                    res_tar = upload_tar(client, tree, codec="none", cpu_us_before=cpu0)
                    self.assertEqual(res_tar.wire_bytes_sent, srv.total_bytes_received - srv_rx0)
                    self.assertEqual(res_tar.wire_bytes_received, srv.total_bytes_sent - srv_tx0)
                    self.assertEqual(res_tar.requests, 1)
                    self.assertEqual(res_tar.server_cpu_us, 250)
                    self._assert_phase_sums(res_tar)

                # Digest upload byte counts + phase sum check.
                with WireClient(srv.url) as client:
                    cpu0 = client.warm_connection()
                    srv_rx0 = srv.total_bytes_received
                    srv_tx0 = srv.total_bytes_sent
                    res_dig = upload_digests(client, tree, cpu_us_before=cpu0)
                    self.assertEqual(res_dig.wire_bytes_sent, srv.total_bytes_received - srv_rx0)
                    self.assertEqual(res_dig.wire_bytes_received, srv.total_bytes_sent - srv_tx0)
                    self.assertEqual(res_dig.requests, 3)
                    self.assertEqual(res_dig.server_cpu_us, 750)
                    self._assert_phase_sums(res_dig)

                # 409 Conflict must fail loudly with missing digest in error message.
                return_409["flag"] = True
                with WireClient(srv.url) as client:
                    with self.assertRaises(WireError) as ctx:
                        upload_digests(client, tree)
                    self.assertEqual(ctx.exception.status, 409)
                    self.assertIn("f" * 64, str(ctx.exception))
                return_409["flag"] = False

            # Idle-closed socket reconnect check: server accepts, answers once with keep-alive
            # header then immediately closes the socket (simulating idle timeout).
            self._test_idle_reconnect_counts_one()

    def _test_idle_reconnect_counts_one(self) -> None:
        srv_sock = socket.create_server(("127.0.0.1", 0))
        port = srv_sock.getsockname()[1]
        accepted = 0

        def _serve() -> None:
            nonlocal accepted
            for idx in range(2):
                conn, _ = srv_sock.accept()
                accepted += 1
                buf = bytearray()
                try:
                    head = _read_until(conn, buf, b"\r\n\r\n")
                    headers = {}
                    for line in head[:-4].decode("ascii").split("\r\n")[1:]:
                        k, v = line.split(":", 1)
                        headers[k.strip().lower()] = v.strip()
                    if "content-length" in headers:
                        _read_exact(conn, buf, int(headers["content-length"]))
                    body = b'{"missing":[]}'
                    resp = (
                        f"HTTP/1.1 200 OK\r\n"
                        f"Content-Length: {len(body)}\r\n"
                        f"Connection: keep-alive\r\n"
                        f"x-rvisor-cpu-us: {100 + idx * 10}\r\n"
                        f"x-rvisor-store-put-bytes: 0\r\n\r\n"
                    ).encode("ascii") + body
                    conn.sendall(resp)
                    # Close immediately after first response without telling client!
                    conn.shutdown(socket.SHUT_RDWR)
                finally:
                    conn.close()
            srv_sock.close()

        t = threading.Thread(target=_serve, daemon=True)
        t.start()
        try:
            with WireClient(f"http://127.0.0.1:{port}") as client:
                r1 = client.request("POST", "/v1/contexts/missing", body=b'{"digests":[]}')
                self.assertEqual(r1.status, 200)
                self.assertEqual(client.reconnects, 0)
                r2 = client.request("POST", "/v1/contexts/missing", body=b'{"digests":[]}')
                self.assertEqual(r2.status, 200)
                self.assertEqual(client.reconnects, 1)
        finally:
            t.join(timeout=5.0)
        self.assertEqual(accepted, 2)

    def _assert_phase_sums(self, res: Any) -> None:
        self.assertEqual(set(res.phases.keys()), set(PHASES))
        wall_sum = sum(p.wall_s for p in res.phases.values())
        cpu_sum = sum(p.cpu_s for p in res.phases.values())
        self.assertAlmostEqual(wall_sum, res.total_wall_s, delta=PHASE_SUM_TOLERANCE_S)
        self.assertAlmostEqual(cpu_sum, res.total_cpu_s, delta=PHASE_SUM_TOLERANCE_S)

    def test_run_py_external_server_requires_repeats_one_or_flag(self) -> None:
        run_py = str(_HERE / "run.py")
        proc = subprocess.run(
            [
                sys.executable,
                run_py,
                "--tree",
                "small",
                "--scale",
                "0.001",
                "--repeats",
                "2",
                "--server",
                "http://127.0.0.1:1",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 2)
        self.assertIn("--store-is-fresh", proc.stderr)


_SERVER_BIN = os.environ.get("RVISOR_CONTEXT_SERVER_BIN")


@unittest.skipUnless(
    bool(_SERVER_BIN),
    "RVISOR_CONTEXT_SERVER_BIN is not set; skipping live receiver tests",
)
class LiveReceiverTests(unittest.TestCase):
    def _build_special_tree(self, root: Path) -> None:
        root.mkdir(parents=True, exist_ok=True)
        (root / "empty-dir").mkdir()
        (root / "sub").mkdir()
        (root / "empty.txt").write_bytes(b"")
        (root / "sub" / "hello.txt").write_bytes(b"hello context\n")
        (root / "sub" / "big.bin").write_bytes(bytes(range(256)) * 300)
        os.symlink("hello.txt", root / "sub" / "link")

        os.chmod(root / "empty-dir", 0o750)
        os.chmod(root / "sub", 0o755)
        os.chmod(root / "empty.txt", 0o644)
        os.chmod(root / "sub" / "hello.txt", 0o644)
        os.chmod(root / "sub" / "big.bin", 0o600)

        for rel, mt in (
            ("empty.txt", BASE_MTIME + 1),
            ("sub/hello.txt", BASE_MTIME + 2),
            ("sub/big.bin", BASE_MTIME + 3),
            ("sub/link", BASE_MTIME + 4),
            ("empty-dir", BASE_MTIME + 5),
            ("sub", BASE_MTIME + 6),
        ):
            p = root / rel
            try:
                os.utime(p, (mt, mt), follow_symlinks=False)
            except NotImplementedError:
                if not p.is_symlink():
                    os.utime(p, (mt, mt))

    def test_same_context_id_listing_unchanged_and_single_file_edit(self) -> None:
        assert _SERVER_BIN is not None
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-live-") as td:
            base = Path(td)
            tree = base / "tree"
            self._build_special_tree(tree)
            expected_entries = [e.to_dict() for e in scan_tree_manifest(tree)]

            with (
                ServerProcess(_SERVER_BIN, base / "store-tar", base / "tar.log") as srv_tar,
                ServerProcess(_SERVER_BIN, base / "store-dig", base / "dig.log") as srv_dig,
            ):
                with WireClient(srv_tar.url) as c_tar, WireClient(srv_dig.url) as c_dig:
                    # 1. Cold upload by both transports -> identical context_id and exact listing.
                    r_tar_cold = upload_tar(c_tar, tree, codec="none")
                    r_dig_cold = upload_digests(
                        c_dig, tree, stat_cache_path=base / "cache.json"
                    )
                    self.assertEqual(r_tar_cold.context_id, r_dig_cold.context_id)
                    self.assertGreater(r_tar_cold.store_put_bytes, 0)
                    self.assertGreater(r_dig_cold.store_put_bytes, 0)

                    list_tar = c_tar.get_listing(r_tar_cold.context_id)
                    list_dig = c_dig.get_listing(r_dig_cold.context_id)
                    self.assertEqual(list_tar, expected_entries)
                    self.assertEqual(list_dig, expected_entries)

                    # Also verify zstd-1/zstd-3 produce the same context_id when available.
                    z_ok, _ = zstd_available()
                    if z_ok:
                        r_z1 = upload_tar(c_tar, tree, codec="zstd-1")
                        r_z3 = upload_tar(c_tar, tree, codec="zstd-3")
                        self.assertEqual(r_z1.context_id, r_tar_cold.context_id)
                        self.assertEqual(r_z3.context_id, r_tar_cold.context_id)
                        self.assertEqual(r_z1.store_put_bytes, 0)
                        self.assertEqual(r_z3.store_put_bytes, 0)

                    # 2. Unchanged tree -> 0 file data by digests, 0 store bytes by both.
                    r_tar_same = upload_tar(c_tar, tree, codec="none")
                    r_dig_same = upload_digests(
                        c_dig, tree, stat_cache_path=base / "cache.json"
                    )
                    self.assertEqual(r_tar_same.context_id, r_tar_cold.context_id)
                    self.assertEqual(r_dig_same.context_id, r_dig_cold.context_id)
                    self.assertEqual(r_tar_same.store_put_bytes, 0)
                    self.assertEqual(r_dig_same.store_put_bytes, 0)
                    self.assertEqual(r_dig_same.files_sent, 0)
                    self.assertEqual(r_dig_same.file_bytes_sent, 0)
                    self.assertEqual(r_dig_same.files_hashed, 0)

                    # 3. Edit one file -> digests sends exactly 1 file, both agree on new context_id.
                    (tree / "sub" / "hello.txt").write_bytes(b"updated hello context!\n")
                    os.utime(tree / "sub" / "hello.txt", (BASE_MTIME + 50, BASE_MTIME + 50))
                    r_tar_edit = upload_tar(c_tar, tree, codec="none")
                    r_dig_edit = upload_digests(
                        c_dig, tree, stat_cache_path=base / "cache.json"
                    )
                    self.assertEqual(r_tar_edit.context_id, r_dig_edit.context_id)
                    self.assertNotEqual(r_tar_edit.context_id, r_tar_cold.context_id)
                    self.assertEqual(r_dig_edit.files_sent, 1)
                    self.assertEqual(r_dig_edit.files_hashed, 1)
                    self.assertGreater(r_dig_edit.store_put_bytes, 0)

    def test_run_py_fails_loudly_on_truncated_tar_and_stopped_server(self) -> None:
        assert _SERVER_BIN is not None
        run_py = str(_HERE / "run.py")
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-fail-") as td:
            base = Path(td)

            # 1. Truncated tar forwarded to real serve-contexts -> run.py exits non-zero.
            with ServerProcess(_SERVER_BIN, base / "store-trunc", base / "trunc.log") as srv:
                with _FaultProxy(srv.url, mode="truncate_tar") as proxy:
                    proc = subprocess.run(
                        [
                            sys.executable,
                            run_py,
                            "--tree",
                            "small",
                            "--scale",
                            "0.001",
                            "--repeats",
                            "1",
                            "--server",
                            proxy.url,
                            "--variants",
                            "tar/none",
                            "--conn",
                            "fresh",
                            "--run-dir",
                            str(base / "run-trunc"),
                        ],
                        capture_output=True,
                        text=True,
                        check=False,
                    )
            self.assertNotEqual(proc.returncode, 0)
            self.assertTrue(
                "400" in proc.stderr or "truncated" in proc.stderr.lower(),
                f"expected clear truncated-tar error in stderr, got: {proc.stderr!r}",
            )

            # 2. Server stopped mid-upload -> run.py exits non-zero with clear message.
            with ServerProcess(_SERVER_BIN, base / "store-kill", base / "kill.log") as srv:
                def _stop_server() -> None:
                    srv.__exit__(None, None, None)

                with _FaultProxy(srv.url, mode="kill_mid_tar", kill_cb=_stop_server) as proxy:
                    proc = subprocess.run(
                        [
                            sys.executable,
                            run_py,
                            "--tree",
                            "small",
                            "--scale",
                            "0.001",
                            "--repeats",
                            "1",
                            "--server",
                            proxy.url,
                            "--variants",
                            "tar/none",
                            "--conn",
                            "fresh",
                            "--run-dir",
                            str(base / "run-kill"),
                        ],
                        capture_output=True,
                        text=True,
                        check=False,
                    )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("error", proc.stderr.lower())

    def test_run_py_end_to_end_tiny_tree(self) -> None:
        assert _SERVER_BIN is not None
        run_py = str(_HERE / "run.py")
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-e2e-") as td:
            run_dir = Path(td) / "run"
            proc = subprocess.run(
                [
                    sys.executable,
                    run_py,
                    "--tree",
                    "small",
                    "--scale",
                    "0.001",
                    "--repeats",
                    "1",
                    "--run-dir",
                    str(run_dir),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=f"stderr: {proc.stderr}\nstdout: {proc.stdout}")
            doc = json.loads((run_dir / "results.json").read_text(encoding="utf-8"))
            self.assertEqual(doc["tree"], "small")
            self.assertEqual(doc["receiver_basename"], os.path.basename(_SERVER_BIN))
            self.assertGreater(len(doc["runs"]), 0)
            self.assertGreater(len(doc["cells"]), 0)
            for rec in doc["runs"]:
                self.assertEqual(rec["manifest_tree_digest"], rec["listing_tree_digest"])
                self.assertEqual(
                    rec["manifest_file_digests_sha256"], rec["listing_file_digests_sha256"]
                )
                self.assertIsNotNone(rec["peak_rss_bytes"])


if __name__ == "__main__":
    unittest.main()
