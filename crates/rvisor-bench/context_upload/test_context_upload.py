"""Unit and live-receiver tests for the build-context upload benchmark harness."""

from __future__ import annotations

import copy
import io
import json
import os
from pathlib import Path
import re
import shlex
import signal
import socket
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
from typing import Any, Callable

_HERE = Path(__file__).resolve().parent
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

from digest_client import (
    StatCache,
    batch_missing_digests,
    batch_put_files,
    iter_files_stream,
    upload_digests,
)
from run import (
    ServerProcess,
    _listen_url,
    _parse_remote_listen,
    _resolve_scenarios,
    _verify_listing,
    format_table,
    rotate_cell_order,
)
from tar_client import (
    iter_encoded_tar_stream,
    iter_tar_stream,
    upload_tar,
    zstd_available,
)
from trees import (
    BASE_MTIME,
    TreeManifest,
    WalkEntry,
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
    walk_tree,
    warm_tree_pages,
)
from wire import (
    PHASE_SUM_TOLERANCE_S,
    PHASES,
    WireClient,
    WireError,
)


def _wait_next_second() -> int:
    target = int(time.time()) + 1
    while True:
        now = time.time()
        if now >= target + 0.02:
            return int(now)
        time.sleep(min(0.05, max(0.005, target + 0.02 - now)))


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
        *,
        omit_headers: Callable[[str, str], set[str]] | None = None,
    ) -> None:
        self._handler = handler
        self._omit_headers = omit_headers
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

        def _recv_into_buf() -> bool:
            chunk = conn.recv(65536)
            if not chunk:
                return False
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
                    data = _exact(int(headers["content-length"]))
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
                omitted = self._omit_headers(method, path) if self._omit_headers else set()
                hdr_lines = [
                    f"HTTP/1.1 {status} OK",
                    "Content-Type: application/json",
                    f"Content-Length: {len(body_bytes)}",
                    f"Connection: {'close' if close_conn else 'keep-alive'}",
                ]
                if "x-rvisor-cpu-us" not in omitted:
                    hdr_lines.append(f"x-rvisor-cpu-us: {cpu_val}")
                if "x-rvisor-store-put-bytes" not in omitted:
                    hdr_lines.append(f"x-rvisor-store-put-bytes: {store_put}")
                wire = ("\r\n".join(hdr_lines) + "\r\n\r\n").encode("ascii") + body_bytes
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
        self._mode = mode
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


def _make_fake_manifest_server(
    base_manifest: TreeManifest,
    seed: int,
    *,
    ctx_id_fn: Callable[[str, int], str],
    corrupt_listing_at: int | None = None,
) -> _CountingFakeServer:
    """Serve the source listing unless a test requests a corrupt file digest for one upload."""
    # Precompute expected listings for small tree scenarios in cumulative order.
    scenario_entries: list[list[dict[str, Any]]] = []
    with tempfile.TemporaryDirectory(prefix="rvisor-ctx-sim-") as sim_td:
        sim_tree = Path(sim_td) / "tree"
        m = generate_tree(base_manifest.tree, sim_tree, seed=seed, scale=base_manifest.scale)
        scenario_entries.append([e.to_dict() for e in m.entries])  # cold
        scenario_entries.append([e.to_dict() for e in m.entries])  # unchanged
        m, _ = mutate_small_file(sim_tree, m, seed)
        scenario_entries.append([e.to_dict() for e in m.entries])  # small_edit
        m, _ = mutate_all_mtimes(sim_tree, m, seed)
        scenario_entries.append([e.to_dict() for e in m.entries])  # mtimes

    state = {"upload_idx": 0, "listings": {}}

    def _handler(
        method: str, path: str, _hdrs: dict[str, str], body: bytes
    ) -> tuple[int, dict[str, Any], int, bool]:
        if path == "/v1/contexts/missing":
            return 200, {"missing": []}, 0, False
        if path == "/v1/contexts/files":
            off, stored, total = 0, 0, 0
            while off < len(body):
                (n,) = struct.unpack_from("<I", body, off)
                off += 4 + n
                stored += 1
                total += n
            return 200, {"stored": stored, "bytes": total}, total, False
        if path in ("/v1/contexts/tar", "/v1/contexts/commit"):
            idx = state["upload_idx"]
            state["upload_idx"] += 1
            scen_idx = idx % len(scenario_entries)
            cid = ctx_id_fn(path, idx)
            entries = scenario_entries[scen_idx]
            if idx == corrupt_listing_at:
                entries = copy.deepcopy(entries)
                next(e for e in entries if e["kind"] == "file")["digest"] = "f" * 64
            state["listings"][cid] = entries
            return 200, {"context": cid}, len(body), False
        if method == "GET" and path.startswith("/v1/contexts/") and path.endswith("/listing"):
            cid = path[len("/v1/contexts/") : -len("/listing")]
            return 200, {"entries": state["listings"][cid]}, 0, False
        return 404, {"error": "not found"}, 0, False

    return _CountingFakeServer(_handler)


def _run_fake_cells(server_url: str, variants: str, modes: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            sys.executable, str(_HERE / "run.py"),
            "--tree", "small",
            "--scale", "0.0005",
            "--variants", variants,
            "--conn", modes,
            "--server", server_url,
            "--store-is-fresh",
        ],
        capture_output=True,
        text=True,
        check=False,
    )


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
                d1, d2 = root / f"{kind}-1", root / f"{kind}-2"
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
            warm_tree_pages(tree_dir)

            m_small, info_small = mutate_small_file(tree_dir, base, seed=7)
            verify(tree_dir, m_small)
            diffs = [(a, b) for a, b in zip(base.entries, m_small.entries) if a != b]
            self.assertEqual(len(diffs), 1)
            self.assertEqual(diffs[0][0].path, info_small["path"])
            self.assertNotEqual(diffs[0][0].digest, diffs[0][1].digest)

            m_mid, info_mid = mutate_large_middle(tree_dir, m_small, seed=7)
            verify(tree_dir, m_mid)
            orig_mid_path = info_mid["path"]
            diffs = [(a, b) for a, b in zip(m_small.entries, m_mid.entries) if a != b]
            self.assertEqual(len(diffs), 1)
            self.assertEqual(diffs[0][0].path, orig_mid_path)
            self.assertEqual(diffs[0][0].size, diffs[0][1].size)
            self.assertNotEqual(diffs[0][0].digest, diffs[0][1].digest)

            before_grow = (
                tree_dir / [p for p in base.large_files if p != orig_mid_path][0]
            ).read_bytes()
            m_grow, info_grow = mutate_large_front_grow(tree_dir, m_mid, seed=7)
            verify(tree_dir, m_grow)
            diffs = [(a, b) for a, b in zip(m_mid.entries, m_grow.entries) if a != b]
            self.assertEqual(len(diffs), 1)
            self.assertEqual(diffs[0][0].path, info_grow["path"])
            self.assertEqual(diffs[0][1].size, diffs[0][0].size + info_grow["prepended_bytes"])
            if info_grow["path"] != orig_mid_path:
                after_grow = (tree_dir / info_grow["path"]).read_bytes()
                self.assertEqual(after_grow[info_grow["prepended_bytes"] :], before_grow)

            m_times, info_times = mutate_all_mtimes(tree_dir, m_grow, seed=7)
            verify(tree_dir, m_times)
            self.assertEqual(info_times["changed_entries"], len(m_grow.entries))
            for a, b in zip(m_grow.entries, m_times.entries):
                self.assertEqual((a.path, a.kind, a.mode, a.size, a.digest), (b.path, b.kind, b.mode, b.size, b.digest))
                self.assertEqual(b.mtime, a.mtime + info_times["delta_s"])

            mutated = {info_small["path"], info_mid["path"], info_grow["path"]}
            restore_tree_to_base(tree_dir, base, mutated, mtimes_shifted=True)
            verify(tree_dir, base)

    def test_tar_stream_headers_order_mtime_truncation_and_size_checks(self) -> None:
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

            # Edge-case tree: order, uid/gid/uname/gname, sub-second mtime truncation, >100B, non-ASCII, symlink, empty dir/file.
            edge = Path(td) / "edge"
            long_dir = edge / ("long_" + "x" * 60) / ("sub_" + "y" * 60)
            long_dir.mkdir(parents=True)
            (edge / "empty-dir").mkdir()
            (edge / "caf\u00e9").mkdir()
            f_exec = edge / "a.sh"
            f_subsec = edge / "b.txt"
            f_empty = edge / "empty.txt"
            f_long = long_dir / "deep.txt"
            f_uni = edge / "caf\u00e9" / "\u0444\u0430\u0439\u043b.txt"
            f_exec.write_bytes(b"#!/bin/sh\n")
            f_subsec.write_bytes(b"subsecond mtime test")
            f_empty.write_bytes(b"")
            f_long.write_bytes(b"deep payload")
            f_uni.write_bytes(b"unicode payload")
            os.symlink("b.txt", edge / "link.txt")
            os.chmod(f_exec, 0o755)
            os.chmod(f_subsec, 0o644)
            subsec_ns = BASE_MTIME * 1_000_000_000 + 987_654_321
            os.utime(f_subsec, ns=(subsec_ns, subsec_ns))

            walked = walk_tree(edge)
            raw_edge = b"".join(iter_tar_stream(walked))
            with tarfile.open(fileobj=io.BytesIO(raw_edge), mode="r:") as tf:
                members = tf.getmembers()
                names = [m.name for m in members]
                self.assertEqual(names, sorted(names, key=lambda s: s.encode("utf-8")))
                self.assertEqual(names, [e.path for e in walked])
                by_name = {m.name: m for m in members}
                for m in members:
                    self.assertEqual(m.uid, 0)
                    self.assertEqual(m.gid, 0)
                    self.assertEqual(m.uname, "")
                    self.assertEqual(m.gname, "")
                self.assertEqual(by_name["b.txt"].mtime, BASE_MTIME)
                self.assertNotIn("mtime", by_name["b.txt"].pax_headers)
                self.assertEqual(by_name["a.sh"].mode, 0o755)
                self.assertTrue(by_name["empty-dir"].isdir())
                self.assertEqual(by_name["empty.txt"].size, 0)
                self.assertTrue(by_name["link.txt"].issym())
                self.assertEqual(by_name["link.txt"].linkname, "b.txt")
                self.assertIn("caf\u00e9/\u0444\u0430\u0439\u043b.txt", by_name)
                long_rel = str(f_long.relative_to(edge))
                self.assertGreater(len(long_rel), 100)
                self.assertIn(long_rel, by_name)

            # Shrink and grow detection during tar streaming.
            real_entry = [e for e in walked if e.path == "b.txt"][0]
            shrunk = WalkEntry(
                real_entry.path,
                real_entry.full_path,
                "file",
                real_entry.mode,
                real_entry.mtime,
                real_entry.mtime_ns,
                real_entry.ctime_ns,
                real_entry.size + 5,
                real_entry.dev,
                real_entry.ino,
            )
            grown = WalkEntry(
                real_entry.path,
                real_entry.full_path,
                "file",
                real_entry.mode,
                real_entry.mtime,
                real_entry.mtime_ns,
                real_entry.ctime_ns,
                real_entry.size - 5,
                real_entry.dev,
                real_entry.ino,
            )
            with self.assertRaisesRegex(RuntimeError, "shrunk"):
                b"".join(iter_tar_stream([shrunk]))
            with self.assertRaisesRegex(RuntimeError, "grew"):
                b"".join(iter_tar_stream([grown]))

    def test_files_framing_and_size_change_detection(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-frm-") as td:
            root = Path(td)
            f_empty, f_small, f_big = root / "empty.bin", root / "small.bin", root / "big.bin"
            f_empty.write_bytes(b"")
            f_small.write_bytes(b"hello world")
            big_data = bytes(range(256)) * 600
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

            with self.assertRaises(RuntimeError):
                b"".join(iter_files_stream([(f_small, 20)]))
            with self.assertRaises(RuntimeError):
                b"".join(iter_files_stream([(f_small, 5)]))

    def test_batch_missing_digests_and_batch_put_files_limits(self) -> None:
        digests = [f"{i:064x}" for i in range(10)]
        dup_digests = digests + digests[:4]

        by_count = batch_missing_digests(dup_digests, max_digests=3, max_json_bytes=1_000_000)
        self.assertEqual([len(b) for b in by_count], [3, 3, 3, 1])
        self.assertEqual([d for b in by_count for d in b], digests)

        max_json = 270  # (270 - 64) // 67 == 3
        by_bytes = batch_missing_digests(dup_digests, max_digests=100, max_json_bytes=max_json)
        self.assertEqual([len(b) for b in by_bytes], [3, 3, 3, 1])
        for b in by_bytes:
            encoded = json.dumps({"digests": b}, separators=(",", ":")).encode("utf-8")
            self.assertLessEqual(len(encoded), max_json)

        files = [(Path(f"f{i}"), sz) for i, sz in enumerate([40, 40, 40, 20, 10])]
        by_fcount = batch_put_files(files, max_count=2, max_total_bytes=10_000, max_file_bytes=1000)
        self.assertEqual([len(b) for b in by_fcount], [2, 2, 1])

        by_fbytes = batch_put_files(files, max_count=100, max_total_bytes=100, max_file_bytes=1000)
        self.assertEqual([[sz for _, sz in b] for b in by_fbytes], [[40, 40], [40, 20, 10]])
        for b in by_fbytes:
            self.assertLessEqual(sum(sz for _, sz in b), 100)

        with self.assertRaises(ValueError):
            batch_put_files([(Path("too-big"), 101)], max_file_bytes=100)

    def test_verify_listing_catches_all_mismatches(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-list-") as td:
            root = Path(td)
            (root / "dir").mkdir()
            (root / "a.txt").write_bytes(b"hello")
            os.symlink("a.txt", root / "link")
            entries = scan_tree_manifest(root)
            manifest = TreeManifest("small", 1, 1.0, entries, ["a.txt"], [], {})
            good = [e.to_dict() for e in entries]
            _verify_listing(good, manifest, context_id="0" * 64, label="ok")

            file_idx = next(i for i, e in enumerate(good) if e["kind"] == "file")
            sym_idx = next(i for i, e in enumerate(good) if e["kind"] == "symlink")

            mutations: list[tuple[str, Callable[[list[dict[str, Any]]], None]]] = [
                ("mode", lambda l: l[file_idx].__setitem__("mode", l[file_idx]["mode"] ^ 0o111)),
                ("mtime", lambda l: l[file_idx].__setitem__("mtime", l[file_idx]["mtime"] + 1)),
                ("kind", lambda l: l[file_idx].__setitem__("kind", "dir")),
                ("size", lambda l: l[file_idx].__setitem__("size", l[file_idx]["size"] + 1)),
                ("digest", lambda l: l[file_idx].__setitem__("digest", "f" * 64)),
                ("target", lambda l: l[sym_idx].__setitem__("target", "other.txt")),
                ("missing", lambda l: l.pop()),
                ("extra", lambda l: l.append(copy.deepcopy(l[0]))),
            ]
            for name, mut in mutations:
                bad = copy.deepcopy(good)
                mut(bad)
                pat = "listing entry count mismatch" if name in ("missing", "extra") else "listing mismatch"
                with self.subTest(mutation=name):
                    with self.assertRaisesRegex(RuntimeError, pat):
                        _verify_listing(bad, manifest, context_id="0" * 64, label=name)

    def test_stat_cache_v2_rules_and_racy_window(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-cache-") as td:
            root = Path(td)
            tree = root / "tree"
            tree.mkdir()
            cache_path = root / "stat-cache.json"

            f_a, f_b = tree / "a.txt", tree / "b.txt"
            f_a.write_bytes(b"aaaa")
            f_b.write_bytes(b"bbbb")
            old_t = BASE_MTIME
            os.utime(f_a, (old_t, old_t))
            os.utime(f_b, (old_t, old_t))

            # Old v1 cache format must be ignored cleanly, not misread.
            cache_path.write_text(
                json.dumps(
                    {
                        "version": 1,
                        "entries": {"a.txt": [4, old_t * 1_000_000_000, 1, "0" * 64]},
                    }
                ),
                encoding="utf-8",
            )
            self.assertEqual(StatCache.load(cache_path)._entries, {})

            seen_commits: list[list[dict[str, Any]]] = []

            def _handler(
                _method: str, path: str, _hdrs: dict[str, str], body: bytes
            ) -> tuple[int, dict[str, Any], int, bool]:
                if path == "/v1/contexts/missing":
                    return 200, {"missing": []}, 0, False
                if path == "/v1/contexts/commit":
                    seen_commits.append(json.loads(body.decode("utf-8"))["entries"])
                    return 200, {"context": "a" * 64}, 0, False
                return 404, {"error": "not found"}, 0, False

            # Advance past file creation second so files' ctime_ns is strictly older than scan_start_ns.
            _wait_next_second()

            with _CountingFakeServer(_handler) as srv:
                with WireClient(srv.url) as client:
                    # 1. Cold cache (old v1 ignored): both files hashed.
                    r1 = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertEqual(r1.files_hashed, 2)

                    # 2. Unchanged tree: hashes nothing.
                    r2 = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertEqual(r2.files_hashed, 0)

                    # 3. Same-size rewrite with mtime restored: ctime_ns changed, so MUST rehash.
                    orig_mtime_ns = os.stat(f_b).st_mtime_ns
                    with open(f_b, "r+b") as fh:
                        fh.seek(0)
                        fh.write(b"CCCC")
                    os.utime(f_b, ns=(orig_mtime_ns, orig_mtime_ns))
                    r3 = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertEqual(r3.files_hashed, 1)
                    b_entry = [e for e in seen_commits[-1] if e["path"] == "b.txt"][0]
                    self.assertEqual(b_entry["digest"], blob_digest_bytes(b"CCCC"))

                    # 4. Edit in the same second as the scan -> rehashed on the next run;
                    #    unchanged tree hashes nothing on the run after next.
                    # The edit and the scan must share a second; under a stall they may not, so
                    # the pair is repeated until the cache says they did.
                    for _ in range(8):
                        _wait_next_second()
                        f_a.write_bytes(b"same-sec-edit")
                        r_scan = upload_digests(client, tree, stat_cache_path=cache_path)
                        self.assertGreaterEqual(r_scan.files_hashed, 1)
                        scan_ns = json.loads(cache_path.read_text(encoding="utf-8"))["scan_start_ns"]
                        if scan_ns // 1_000_000_000 == os.stat(f_a).st_ctime_ns // 1_000_000_000:
                            break
                    else:
                        self.fail("no edit and scan within one second in eight attempts")
                    # Push cache file mtime into the future to verify min(scan_start_ns, cache_mtime_ns).
                    future_ns = scan_ns + 5_000_000_000
                    os.utime(cache_path, ns=(future_ns, future_ns))

                    _wait_next_second()
                    r_next = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertGreaterEqual(r_next.files_hashed, 1)
                    # Now cache holds scan_start_ns in S+1 while f_a/f_b times are <= S: run after next hashes 0.
                    r_after_next = upload_digests(client, tree, stat_cache_path=cache_path)
                    self.assertEqual(r_after_next.files_hashed, 0)

                    # 5. ctime/device/inode mismatch invalidates lookup.
                    loaded = StatCache.load(cache_path)
                    a_walk = [e for e in walk_tree(tree) if e.path == "a.txt"][0]
                    self.assertIsNotNone(loaded.lookup(a_walk))
                    wrong_ctime = WalkEntry(
                        a_walk.path, a_walk.full_path, a_walk.kind, a_walk.mode,
                        a_walk.mtime, a_walk.mtime_ns, a_walk.ctime_ns - 1, a_walk.size,
                        a_walk.dev, a_walk.ino,
                    )
                    wrong_dev = WalkEntry(
                        a_walk.path, a_walk.full_path, a_walk.kind, a_walk.mode,
                        a_walk.mtime, a_walk.mtime_ns, a_walk.ctime_ns, a_walk.size,
                        a_walk.dev + 1, a_walk.ino,
                    )
                    wrong_ino = WalkEntry(
                        a_walk.path, a_walk.full_path, a_walk.kind, a_walk.mode,
                        a_walk.mtime, a_walk.mtime_ns, a_walk.ctime_ns, a_walk.size,
                        a_walk.dev, a_walk.ino + 1,
                    )
                    self.assertIsNone(loaded.lookup(wrong_ctime))
                    self.assertIsNone(loaded.lookup(wrong_dev))
                    self.assertIsNone(loaded.lookup(wrong_ino))

                    # 6. Deleted file removed from cache; new file hashed and cached.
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

    def test_socket_byte_counts_phase_sums_reconnect_409_and_missing_headers(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-wire-") as td:
            tree = Path(td) / "tree"
            generate_tree("small", tree, seed=3, scale=0.0005)
            return_409 = {"flag": False}

            def _handler(
                _method: str, path: str, _hdrs: dict[str, str], body: bytes
            ) -> tuple[int, dict[str, Any], int, bool]:
                if path == "/v1/contexts/tar":
                    return 200, {"context": "1" * 64}, len(body), False
                if path == "/v1/contexts/missing":
                    doc = json.loads(body.decode("utf-8"))
                    return 200, {"missing": doc["digests"]}, 0, False
                if path == "/v1/contexts/files":
                    off, stored, total = 0, 0, 0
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
                with WireClient(srv.url) as client:
                    cpu0 = client.warm_connection()
                    srv_rx0, srv_tx0 = srv.total_bytes_received, srv.total_bytes_sent
                    res_tar = upload_tar(client, tree, codec="none", cpu_us_before=cpu0)
                    self.assertEqual(res_tar.wire_bytes_sent, srv.total_bytes_received - srv_rx0)
                    self.assertEqual(res_tar.wire_bytes_received, srv.total_bytes_sent - srv_tx0)
                    self.assertEqual(res_tar.requests, 1)
                    self.assertEqual(res_tar.server_cpu_us, 250)
                    self._assert_phase_sums(res_tar)

                with WireClient(srv.url) as client:
                    cpu0 = client.warm_connection()
                    srv_rx0, srv_tx0 = srv.total_bytes_received, srv.total_bytes_sent
                    res_dig = upload_digests(client, tree, cpu_us_before=cpu0)
                    self.assertEqual(res_dig.wire_bytes_sent, srv.total_bytes_received - srv_rx0)
                    self.assertEqual(res_dig.wire_bytes_received, srv.total_bytes_sent - srv_tx0)
                    self.assertEqual(res_dig.requests, 3)
                    self.assertEqual(res_dig.server_cpu_us, 750)
                    self._assert_phase_sums(res_dig)

                return_409["flag"] = True
                with WireClient(srv.url) as client:
                    with self.assertRaises(WireError) as ctx:
                        upload_digests(client, tree)
                    self.assertEqual(ctx.exception.status, 409)
                    self.assertIn("f" * 64, str(ctx.exception))
                return_409["flag"] = False

            # Missing x-rvisor-store-put-bytes or x-rvisor-cpu-us on each upload route must fail naming the route.
            for route, fn in (
                ("PUT /v1/contexts/tar", lambda c: upload_tar(c, tree, codec="none", cpu_us_before=100)),
                ("POST /v1/contexts/missing", lambda c: upload_digests(c, tree, cpu_us_before=100)),
                ("PUT /v1/contexts/files", lambda c: upload_digests(c, tree, cpu_us_before=100)),
                ("POST /v1/contexts/commit", lambda c: upload_digests(c, tree, cpu_us_before=100)),
            ):
                method_want, path_want = route.split(" ", 1)
                for missing_hdr in ("x-rvisor-store-put-bytes", "x-rvisor-cpu-us"):
                    with self.subTest(route=route, missing_hdr=missing_hdr):
                        with _CountingFakeServer(
                            _handler,
                            omit_headers=lambda m, p, mw=method_want, pw=path_want, h=missing_hdr: (
                                {h} if m == mw and p == pw else set()
                            ),
                        ) as srv:
                            with WireClient(srv.url) as client:
                                with self.assertRaises(WireError) as ctx:
                                    fn(client)
                                self.assertIn(route, str(ctx.exception))
                                self.assertIn(missing_hdr, str(ctx.exception))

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

    def test_external_server_refused_for_multi_cell_and_remote_listen_parsing(self) -> None:
        run_py = str(_HERE / "run.py")
        # Multi-variant/conn at repeats=1 must be refused without --store-is-fresh.
        for extra in (
            ["--repeats", "1"],
            ["--repeats", "1", "--variants", "tar/none,digests/nocache", "--conn", "fresh"],
            ["--repeats", "2", "--variants", "tar/none", "--conn", "fresh"],
        ):
            proc = subprocess.run(
                [sys.executable, run_py, "--tree", "small", "--scale", "0.001", "--server", "http://127.0.0.1:1", *extra],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 2, msg=f"args={extra} stderr={proc.stderr}")
            self.assertIn("--store-is-fresh", proc.stderr)

        self.assertEqual(_parse_remote_listen("127.0.0.1"), ("127.0.0.1:0", "loopback"))
        self.assertEqual(_parse_remote_listen("::1"), ("[::1]:0", "loopback"))
        self.assertEqual(_parse_remote_listen("10.1.2.3"), ("10.1.2.3:0", "non-loopback"))
        with self.assertRaises(ValueError):
            _parse_remote_listen("127.0.0.1:8080")

        table = format_table(
            {
                "tree": "small",
                "scale": 0.01,
                "seed": 1,
                "repeats": 1,
                "python_version": "3.14.0",
                "receiver": "remote",
                "receiver_listen_kind": "non-loopback",
                "cells": [],
            }
        )
        self.assertIn("receiver=remote(non-loopback)", table.splitlines()[0])

    def test_rotation_context_id_checks_and_run_dir_cleanup_on_failure(self) -> None:
        run_py = str(_HERE / "run.py")
        pairs = [("tar/none", "fresh"), ("tar/none", "warm"), ("digests/nocache", "fresh")]
        self.assertEqual(rotate_cell_order(pairs, 0, 5), pairs)
        self.assertEqual(rotate_cell_order(pairs, 1, 5), [pairs[1], pairs[2], pairs[0]])
        self.assertEqual(rotate_cell_order(pairs, 4, 5), [pairs[1], pairs[2], pairs[0]])
        # Fewer repeats than cells: the starts are spread over the cells, not bunched at the front.
        ten = [(f"v{i}", "fresh") for i in range(10)]
        self.assertEqual([rotate_cell_order(ten, r, 3)[0][0] for r in range(3)], ["v0", "v3", "v6"])
        self.assertEqual([rotate_cell_order(ten, r, 2)[0][0] for r in range(2)], ["v0", "v5"])
        self.assertEqual(
            sorted(rotate_cell_order(ten, r, 20)[0][0] for r in range(20)),
            sorted([f"v{i}" for i in range(10)] * 2),
        )

        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-rot-") as td:
            base_dir = Path(td)
            base_manifest = generate_tree("small", base_dir / "ref", seed=1, scale=0.0005)

            # IDs may agree or differ across transports. Each is stable across modes and repeats.
            ids = {"tar": ("a", "a", "b", "c"), "digests": ("d", "d", "e", "c")}

            def context_id(path: str, idx: int) -> str:
                transport = "tar" if path.endswith("/tar") else "digests"
                return ids[transport][idx % 4] * 64

            with _make_fake_manifest_server(base_manifest, 1, ctx_id_fn=context_id) as srv:
                out_json = base_dir / "rot.json"
                proc = subprocess.run(
                    [
                        sys.executable,
                        run_py,
                        "--tree",
                        "small",
                        "--scale",
                        "0.0005",
                        "--seed",
                        "1",
                        "--repeats",
                        "3",
                        "--variants",
                        "tar/none,digests/nocache",
                        "--conn",
                        "fresh,warm",
                        "--server",
                        srv.url,
                        "--store-is-fresh",
                        "--out",
                        str(out_json),
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, msg=proc.stderr)
                doc = json.loads(out_json.read_text(encoding="utf-8"))
                # Every upload is preceded by the wait into the next second, outside its timers.
                for rec in doc["runs"]:
                    self.assertGreater(rec["unmeasured_wait_s"], 0.04)
                    self.assertLess(rec["total_wall_s"], rec["unmeasured_wait_s"] + 30.0)
                    self.assertEqual(rec["manifest_tree_digest"], rec["listing_tree_digest"])
                    self.assertEqual(
                        rec["manifest_file_digests_sha256"], rec["listing_file_digests_sha256"]
                    )
                for row in doc["runs"] + doc["cells"]:
                    scenario_index = doc["scenarios"].index(row["scenario"])
                    transport = row["variant"].split("/", 1)[0]
                    self.assertEqual(row["context_id"], ids[transport][scenario_index] * 64)
                base_order = [
                    ["tar/none", "fresh"],
                    ["tar/none", "warm"],
                    ["digests/nocache", "fresh"],
                    ["digests/nocache", "warm"],
                ]
                self.assertEqual(
                    doc["repeat_orders"],
                    [base_order, base_order[1:] + base_order[:1], base_order[2:] + base_order[:2]],
                )
                for r in range(3):
                    cold_order = [
                        [rec["variant"], rec["conn_mode"]]
                        for rec in doc["runs"]
                        if rec["repeat"] == r and rec["scenario"] == "cold"
                    ]
                    self.assertEqual(cold_order, doc["repeat_orders"][r])

            # Cross-repeat context_id mismatch fails loudly AND cleans up auto-created run_dir.
            with _make_fake_manifest_server(
                base_manifest,
                1,
                ctx_id_fn=lambda _p, idx: ("a" * 64) if idx < 4 else ("c" * 64),
            ) as srv:
                isolated_tmp = base_dir / "tmp-clean"
                isolated_tmp.mkdir()
                env = dict(os.environ, TMPDIR=str(isolated_tmp))
                proc = subprocess.run(
                    [
                        sys.executable,
                        run_py,
                        "--tree",
                        "small",
                        "--scale",
                        "0.0005",
                        "--seed",
                        "1",
                        "--repeats",
                        "2",
                        "--variants",
                        "tar/none",
                        "--conn",
                        "fresh",
                        "--server",
                        srv.url,
                        "--store-is-fresh",
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                    env=env,
                )
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("context id mismatch for scenario=cold transport=tar", proc.stderr)
                self.assertEqual(list(isolated_tmp.iterdir()), [])

    def test_context_id_mismatch_across_digest_variants_or_connections(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-ids-") as td:
            manifest = generate_tree("small", Path(td) / "ref", seed=1, scale=0.0005)
            for variants, modes in [
                ("digests/nocache,digests/cache", "fresh"),
                ("digests/cache", "fresh,warm"),
            ]:
                with self.subTest(variants=variants, modes=modes), _make_fake_manifest_server(
                    manifest, 1, ctx_id_fn=lambda _path, idx: f"{idx:064x}"
                ) as srv:
                    proc = _run_fake_cells(srv.url, variants, modes)
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn("context id mismatch for scenario=cold transport=digests", proc.stderr)

    def test_bad_listing_fails_with_equal_or_different_transport_ids(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-bad-listing-") as td:
            manifest = generate_tree("small", Path(td) / "ref", seed=1, scale=0.0005)
            for digest_id in ("a" * 64, "b" * 64):
                with self.subTest(digest_id=digest_id), _make_fake_manifest_server(
                    manifest, 1,
                    ctx_id_fn=lambda path, _idx: "a" * 64 if path.endswith("/tar") else digest_id,
                    corrupt_listing_at=4,  # first digest upload, after all four tar scenarios
                ) as srv:
                    proc = _run_fake_cells(srv.url, "tar/none,digests/cache", "fresh")
                    self.assertNotEqual(proc.returncode, 0)
                    self.assertIn("digests_cache-fresh/cold: listing mismatch", proc.stderr)

    def test_keyboard_interrupt_waiting_for_listening_leaves_no_receiver(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-int-") as td:
            base = Path(td)
            fake_bin = base / "slow-receiver.sh"
            fake_bin.write_text("#!/bin/sh\nexec sleep 60\n", encoding="utf-8")
            os.chmod(fake_bin, stat.S_IRWXU)

            # Local ServerProcess interrupted while waiting for listening=.
            srv = ServerProcess(fake_bin, base / "store-local", base / "local.log")
            captured: dict[str, int] = {}

            def _interrupt_local() -> None:
                deadline = time.monotonic() + 5.0
                while srv._proc is None and time.monotonic() < deadline:
                    time.sleep(0.01)
                if srv._proc is not None:
                    captured["pid"] = srv._proc.pid
                    time.sleep(0.05)
                    os.kill(os.getpid(), signal.SIGINT)

            t = threading.Thread(target=_interrupt_local, daemon=True)
            t.start()
            with self.assertRaises(KeyboardInterrupt):
                with srv:
                    pass
            t.join(timeout=5.0)
            self.assertIn("pid", captured)
            self.assertIsNone(srv._proc)
            self.assertIsNone(srv._log_fh)
            with self.assertRaises(ProcessLookupError):
                os.kill(captured["pid"], 0)

            # Remote-shell ServerProcess interrupted while waiting for listening=.
            remote_root = base / "remote-scratch"
            remote_root.mkdir()
            rsrv = ServerProcess(
                fake_bin,
                None,
                base / "remote.log",
                remote_shell=["sh", "-c"],
                remote_listen="127.0.0.1:0",
                remote_dir=str(remote_root),
            )
            rcap: dict[str, int] = {}

            def _interrupt_remote() -> None:
                deadline = time.monotonic() + 5.0
                while (rsrv._proc is None or rsrv.pid is None) and time.monotonic() < deadline:
                    time.sleep(0.01)
                if rsrv._proc is not None and rsrv.pid is not None:
                    rcap["shell_pid"] = rsrv._proc.pid
                    rcap["recv_pid"] = rsrv.pid
                    time.sleep(0.05)
                    os.kill(os.getpid(), signal.SIGINT)

            t2 = threading.Thread(target=_interrupt_remote, daemon=True)
            t2.start()
            with self.assertRaises(KeyboardInterrupt):
                with rsrv:
                    pass
            t2.join(timeout=5.0)
            self.assertIn("recv_pid", rcap)
            self.assertIsNone(rsrv._proc)
            self.assertIsNone(rsrv._log_fh)
            with self.assertRaises(ProcessLookupError):
                os.kill(rcap["shell_pid"], 0)
            with self.assertRaises(ProcessLookupError):
                os.kill(rcap["recv_pid"], 0)
            self.assertEqual(list(remote_root.iterdir()), [])


    def _stand_in_receiver(self, base: Path, body: str) -> Path:
        path = base / f"receiver-{len(list(base.iterdir()))}.sh"
        path.write_text("#!/bin/sh\n" + body, encoding="utf-8")
        os.chmod(path, stat.S_IRWXU)
        return path

    def test_remote_wrapper_removes_its_store_when_the_harness_is_killed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-kill-") as td:
            base = Path(td)
            remote_root = base / "remote-scratch"
            receiver = self._stand_in_receiver(
                base, 'touch "$2/marker"\necho listening=127.0.0.1:1\nexec sleep 120\n'
            )
            holder = (
                "import sys, time\n"
                f"sys.path.insert(0, {str(_HERE)!r})\n"
                "from pathlib import Path\n"
                "from run import ServerProcess\n"
                "srv = ServerProcess(sys.argv[1], None, Path(sys.argv[2]), remote_shell=['sh', '-c'],\n"
                "                    remote_listen='127.0.0.1:0', remote_dir=sys.argv[3])\n"
                "srv.__enter__()\n"
                "print(srv.pid, flush=True)\n"
                "time.sleep(120)\n"
            )
            proc = subprocess.Popen(
                [sys.executable, "-c", holder, str(receiver), str(base / "kill.log"), str(remote_root)],
                stdout=subprocess.PIPE,
                text=True,
            )
            receiver_pid: int | None = None
            try:
                assert proc.stdout is not None
                receiver_pid = int(proc.stdout.readline())
                stores = list(remote_root.iterdir())
                self.assertEqual(len(stores), 1)
                self.assertTrue((stores[0] / "marker").is_file())
                proc.kill()
                proc.wait(timeout=30)
                deadline = time.monotonic() + 30.0
                while time.monotonic() < deadline:
                    try:
                        os.kill(receiver_pid, 0)
                        alive = True
                    except ProcessLookupError:
                        alive = False
                    if not alive and not list(remote_root.iterdir()):
                        break
                    time.sleep(0.05)
                self.assertFalse(alive, "the receiver outlived the harness")
                self.assertEqual(list(remote_root.iterdir()), [])
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                proc.stdout.close()
                if receiver_pid is not None:
                    try:
                        os.kill(receiver_pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass

    def test_only_an_ip_and_port_is_taken_for_the_receivers_address(self) -> None:
        for good in ("127.0.0.1:1", "10.1.2.3:65535", "[::1]:8080", "[fe80::1]:9"):
            self.assertEqual(_listen_url(good), f"http://{good}", good)
        for bad in (
            "",
            "127.0.0.1",
            "127.0.0.1:",
            "127.0.0.1:0",
            "127.0.0.1:65536",
            "127.0.0.1:99999999999",
            "127.0.0.1:80/x",
            "127.0.0.1:8\u00b2",
            "/private-host-name",
            "private-host-name:80",
            "private..host:80",
            "user@127.0.0.1:80",
            "[dead.cafe]:80",
            "[:::]:80",
            "[10.20.30.40]:80",
            "[::1%private-host-name]:80",
            "::1:80",
            " 127.0.0.1:80",
        ):
            self.assertIsNone(_listen_url(bad), bad)

    def test_start_lines_in_one_write_and_the_time_given_to_stop(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-grace-") as td:
            base = Path(td)
            marker = base / "cleaned-up"

            def remote(script: str, name: str, **kw: Any) -> ServerProcess:
                # A stand-in for the remote shell: it runs `script` and ignores the wrapper.
                return ServerProcess(
                    "unused",
                    None,
                    base / f"{name}.log",
                    remote_shell=["sh", "-c", script],
                    remote_listen="127.0.0.1:0",
                    remote_dir=str(base / "unused"),
                    **kw,
                )

            # Both lines arrive in one write; after end of input the stand-in takes 7 s to finish,
            # as a wrapper removing a large store would, and is left to.
            both = (
                "printf 'pid=%s\\nlistening=127.0.0.1:9\\n' \"$$\"; cat >/dev/null; "
                f"sleep 7; : > {shlex.quote(str(marker))}"
            )
            srv = remote(both, "both")
            t0 = time.monotonic()
            with srv:
                self.assertEqual(srv.url, "http://127.0.0.1:9")
                self.assertIsNotNone(srv.pid)
                first_pid = srv.pid
            self.assertTrue(marker.is_file(), "a started wrapper was not given time to clean up")
            self.assertLess(time.monotonic() - t0, 60.0)

            # The same object can be entered again and starts from nothing.
            marker.unlink()
            with srv:
                self.assertEqual(srv.url, "http://127.0.0.1:9")
                self.assertNotEqual(srv.pid, first_pid)
            self.assertTrue(marker.is_file())

            # A shell that never reports and ignores end of input: the deadline, then 5 s, not 120.
            deaf = remote("exec sleep 120", "deaf", start_timeout=1.0)
            t0 = time.monotonic()
            with self.assertRaises(RuntimeError):
                with deaf:
                    self.fail("the receiver must not count as started")
            self.assertLess(time.monotonic() - t0, 30.0)
            self.assertIsNone(deaf._proc)

    def test_receiver_that_never_listens_or_prints_something_else_fails_without_quoting_it(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-start-") as td:
            base = Path(td)
            silent = self._stand_in_receiver(base, "echo told-on-stderr-only >&2\nexec sleep 120\n")
            chatty = self._stand_in_receiver(base, "echo private-host-name\nexec sleep 120\n")
            no_dir = self._stand_in_receiver(base, "exec sleep 120\n")
            path_for_address = self._stand_in_receiver(base, "echo listening=/private-host-name\nexec sleep 120\n")
            bad_port = self._stand_in_receiver(base, "echo listening=private-host-name:badport\nexec sleep 120\n")
            bracketed = self._stand_in_receiver(base, "echo 'listening=[private-host-name.cafe]:80'\nexec sleep 120\n")
            odd_pid = self._stand_in_receiver(base, "echo pid=\u00b2\nexec sleep 120\n")
            gone = self._stand_in_receiver(base, "echo private-host-name >&2\nexit 7\n")
            long_line = self._stand_in_receiver(base, "head -c 20000 /dev/zero | tr '\\0' x\nexec sleep 120\n")
            cases = (
                ("silent local", silent, False, base / "unused", 1.0),
                ("silent remote", silent, True, base / "scratch-silent", 1.0),
                ("chatty local", chatty, False, base / "unused", 30.0),
                ("chatty remote", chatty, True, base / "scratch-chatty", 30.0),
                ("remote directory cannot be made", no_dir, True, silent / "under-a-file", 30.0),
                ("a path for an address", path_for_address, True, base / "scratch-path", 30.0),
                ("a port that is not a number", bad_port, False, base / "unused", 30.0),
                ("brackets around something else", bracketed, False, base / "unused", 30.0),
                ("a pid that is not ASCII digits", odd_pid, True, base / "scratch-pid", 30.0),
                ("gone at once, local", gone, False, base / "unused", 30.0),
                ("gone at once, remote", gone, True, base / "scratch-gone", 30.0),
                ("a line with no end", long_line, True, base / "scratch-long", 30.0),
            )
            for name, receiver, remote, remote_root, start_timeout in cases:
                with self.subTest(name):
                    log = base / f"{name.replace(' ', '-').replace(',', '')}.log"
                    kw: dict[str, Any] = {"start_timeout": start_timeout}
                    if remote:
                        kw.update(remote_shell=["sh", "-c"], remote_listen="127.0.0.1:0", remote_dir=str(remote_root))
                    srv = ServerProcess(receiver, None if remote else base / "store", log, **kw)
                    t0 = time.monotonic()
                    with self.assertRaises(RuntimeError) as ctx:
                        with srv:
                            self.fail("the receiver must not count as started")
                    # Whatever the deadline, a receiver that is gone or wrong is not waited for.
                    self.assertLess(time.monotonic() - t0, 15.0)
                    message = str(ctx.exception)
                    self.assertIn(log.name, message)
                    for private in ("private-host-name", "told-on-stderr-only", str(base)):
                        self.assertNotIn(private, message)
                    if "chatty" in name:
                        self.assertIn("private-host-name", log.read_text(encoding="utf-8"))
                    self.assertIsNone(srv._proc)
                    if remote and remote_root.is_dir():
                        self.assertEqual(list(remote_root.iterdir()), [])

        run_py = str(_HERE / "run.py")
        proc = subprocess.run(
            [sys.executable, run_py, "--tree", "small", "--scale", "0.001", "--remote-shell", "sh -c",
             "--remote-bin", "/bin/true", "--remote-listen", "127.0.0.1", "--remote-dir", "relative/dir"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("absolute", proc.stderr)

        header = format_table(
            {"tree": "small", "scale": 0.01, "seed": 1, "repeats": 2, "python_version": "3.14.0",
             "receiver": "external", "store_is_fresh_acknowledged": True, "cells": []}
        ).splitlines()[0]
        self.assertIn("one store for every cell", header)
        self.assertNotIn("rate_limit=", header)

        header_rl = format_table(
            {"tree": "small", "scale": 0.01, "seed": 1, "repeats": 1, "python_version": "3.14.0",
             "receiver": "local", "receiver_basename": "serve-contexts",
             "rate_limit_mbps": 50.0, "cells": []}
        ).splitlines()[0]
        self.assertIn("rate_limit=50Mbps", header_rl)

    def test_rate_limit_pacer_bounds_send_rate_and_skips_warmup(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-ratelimit-") as td:
            tree = Path(td) / "tree"
            tree.mkdir()
            payload = bytes(range(256)) * 1024  # 256 KiB
            p = tree / "blob.bin"
            p.write_bytes(payload)
            os.utime(p, (BASE_MTIME, BASE_MTIME))

            def _handler(
                _method: str, path: str, _hdrs: dict[str, str], body: bytes
            ) -> tuple[int, dict[str, Any], int, bool]:
                if path == "/v1/contexts/tar":
                    return 200, {"context": "2" * 64}, len(body), False
                if path == "/v1/contexts/missing":
                    doc = json.loads(body.decode("utf-8"))
                    return 200, {"missing": doc["digests"]}, 0, False
                if path == "/v1/contexts/files":
                    return 200, {"stored": 1, "bytes": len(body)}, len(body), False
                if path == "/v1/contexts/commit":
                    return 200, {"context": "2" * 64}, 64, False
                return 404, {"error": "not found"}, 0, False

            with _CountingFakeServer(_handler) as srv:
                for bad in (0.0, -1.0, float("nan"), float("inf"), float("-inf")):
                    with self.assertRaises(ValueError):
                        WireClient(srv.url, rate_limit_mbps=bad)

                # Warmup must remain unthrottled even under a very slow upload limit
                # (0.0005 Mbit/s = 62.5 B/s: ~150 B warmup headers+body would take >2 s if paced).
                with WireClient(srv.url, rate_limit_mbps=0.0005) as slow_client:
                    t0 = time.perf_counter()
                    slow_client.warm_connection()
                    self.assertLess(time.perf_counter() - t0, 1.0)

                # 4.0 Mbit/s = 500,000 bytes/s -> >= 262 KiB takes >= ~0.52 s in `send`.
                with WireClient(srv.url, rate_limit_mbps=4.0) as client:
                    cpu0 = client.warm_connection()
                    res = upload_tar(client, tree, codec="none", cpu_us_before=cpu0)
                    expected_min_s = (res.wire_bytes_sent / 500_000.0) * 0.85
                    self.assertGreaterEqual(res.phases["send"].wall_s, expected_min_s)
                    self.assertLess(res.phases["send"].cpu_s, 0.25)
                    phase_sum = sum(pt.wall_s for pt in res.phases.values())
                    self.assertAlmostEqual(phase_sum, res.total_wall_s, delta=PHASE_SUM_TOLERANCE_S)

                    # Idle pauses between requests must not accumulate burst credit.
                    client.request(
                        "POST",
                        "/v1/contexts/missing",
                        body=b'{"digests":[]}',
                        headers={"Content-Type": "application/json"},
                    )
                    time.sleep(0.25)
                    t_burst = time.perf_counter()
                    client.request(
                        "PUT",
                        "/v1/contexts/tar",
                        body=b"x" * 131_072,  # 128 KiB -> ~0.262 s at 4 Mbps
                        headers={"Content-Type": "application/octet-stream"},
                    )
                    burst_elapsed = time.perf_counter() - t_burst
                    self.assertGreaterEqual(burst_elapsed, 0.21)

    def test_scenarios_resolution_and_cli_validation(self) -> None:
        self.assertEqual(
            _resolve_scenarios("small", None),
            ("cold", "unchanged", "small_edit", "mtimes"),
        )
        self.assertEqual(_resolve_scenarios("small", ["cold"]), ("cold",))
        self.assertEqual(
            _resolve_scenarios("mixed", ["front_grow", "cold", "small_edit"]),
            ("cold", "small_edit", "front_grow"),
        )
        for tree, req in (
            ("small", []),
            ("small", ["middle_edit"]),
            ("small", ["cold", "cold"]),
            ("small", ["unchanged"]),
            ("mixed", ["small_edit"]),
        ):
            with self.assertRaises(ValueError, msg=f"tree={tree} req={req}"):
                _resolve_scenarios(tree, req)

        run_py = str(_HERE / "run.py")
        for extra, expected_err in (
            (["--rate-limit-mbps", "0"], "--rate-limit-mbps must be finite and > 0"),
            (["--rate-limit-mbps", "-5"], "--rate-limit-mbps must be finite and > 0"),
            (["--rate-limit-mbps", "nan"], "--rate-limit-mbps must be finite and > 0"),
            (["--rate-limit-mbps", "inf"], "--rate-limit-mbps must be finite and > 0"),
            (["--scenarios", ""], "--scenarios must name at least one scenario"),
            (["--scenarios", "cold,cold"], "duplicate scenario 'cold'"),
            (["--scenarios", "unchanged"], "repeat scenarios require 'cold'"),
            (["--scenarios", "bogus"], "unknown scenario 'bogus'"),
        ):
            proc = subprocess.run(
                [sys.executable, run_py, "--tree", "small", "--scale", "0.001", *extra],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 2, msg=f"extra={extra} stderr={proc.stderr}")
            self.assertIn(expected_err, proc.stderr, msg=f"extra={extra} stderr={proc.stderr}")

        # End-to-end run.py with --scenarios cold and --rate-limit-mbps against fake server.
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-cli-rl-") as td:
            base = Path(td)
            out_json = base / "cold.json"
            listing_entries: list[dict[str, Any]] = []

            def _handler(
                method: str, path: str, _hdrs: dict[str, str], body: bytes
            ) -> tuple[int, dict[str, Any], int, bool]:
                if path == "/v1/contexts/tar":
                    return 200, {"context": "3" * 64}, len(body), False
                if path == "/v1/contexts/missing":
                    return 200, {"missing": []}, 0, False
                if method == "GET" and path.endswith("/listing"):
                    return 200, {"entries": listing_entries}, 0, False
                return 404, {"error": "not found"}, 0, False

            # Precompute exact listing entries for tree=small scale=0.001 seed=1.
            ref_manifest = generate_tree("small", base / "ref-tree", seed=1, scale=0.001)
            listing_entries.extend(e.to_dict() for e in ref_manifest.entries)

            with _CountingFakeServer(_handler) as srv:
                proc = subprocess.run(
                    [
                        sys.executable,
                        run_py,
                        "--tree",
                        "small",
                        "--scale",
                        "0.001",
                        "--seed",
                        "1",
                        "--repeats",
                        "1",
                        "--scenarios",
                        "cold",
                        "--rate-limit-mbps",
                        "2",
                        "--variants",
                        "tar/none",
                        "--conn",
                        "fresh",
                        "--server",
                        srv.url,
                        "--out",
                        str(out_json),
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, msg=proc.stderr)
                self.assertIn("rate_limit=2Mbps", proc.stdout.splitlines()[0])
                doc = json.loads(out_json.read_text(encoding="utf-8"))
                self.assertEqual(doc["scenarios"], ["cold"])
                self.assertEqual(doc["rate_limit_mbps"], 2.0)
                self.assertEqual(len(doc["runs"]), 1)
                rec = doc["runs"][0]
                self.assertEqual(rec["scenario"], "cold")
                self.assertEqual(rec["rate_limit_mbps"], 2.0)
                # 2 Mbit/s = 250,000 B/s
                expected_min_s = (rec["wire_bytes_sent"] / 250_000.0) * 0.85
                self.assertGreaterEqual(rec["phases"]["send"]["wall_s"], expected_min_s)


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

    def _collect_wrapper_pids(self, run_dir: Path) -> list[int]:
        pids: list[int] = []
        for log in sorted(run_dir.glob("server-*.log")):
            for m in re.finditer(r"^pid=(\d+)\s*$", log.read_text(encoding="utf-8", errors="replace"), re.M):
                pids.append(int(m.group(1)))
        return pids

    def test_listings_and_repeat_ids_per_transport_after_upload_and_edit(self) -> None:
        assert _SERVER_BIN is not None
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-live-") as td:
            base = Path(td)
            tree = base / "tree"
            self._build_special_tree(tree)
            expected_entries = [e.to_dict() for e in scan_tree_manifest(tree)]
            _wait_next_second()

            with (
                ServerProcess(_SERVER_BIN, base / "store-tar", base / "tar.log") as srv_tar,
                ServerProcess(_SERVER_BIN, base / "store-dig", base / "dig.log") as srv_dig,
            ):
                with WireClient(srv_tar.url) as c_tar, WireClient(srv_dig.url) as c_dig:
                    r_tar_cold = upload_tar(c_tar, tree, codec="none")
                    r_dig_cold = upload_digests(c_dig, tree, stat_cache_path=base / "cache.json")
                    self.assertGreater(r_tar_cold.store_put_bytes, 0)
                    self.assertGreater(r_dig_cold.store_put_bytes, 0)

                    self.assertEqual(c_tar.get_listing(r_tar_cold.context_id), expected_entries)
                    self.assertEqual(c_dig.get_listing(r_dig_cold.context_id), expected_entries)

                    z_ok, _ = zstd_available()
                    if z_ok:
                        r_z1 = upload_tar(c_tar, tree, codec="zstd-1")
                        r_z3 = upload_tar(c_tar, tree, codec="zstd-3")
                        self.assertEqual(r_z1.context_id, r_tar_cold.context_id)
                        self.assertEqual(r_z3.context_id, r_tar_cold.context_id)
                        self.assertEqual(r_z1.store_put_bytes, 0)
                        self.assertEqual(r_z3.store_put_bytes, 0)

                    r_tar_same = upload_tar(c_tar, tree, codec="none")
                    r_dig_same = upload_digests(c_dig, tree, stat_cache_path=base / "cache.json")
                    self.assertEqual(r_tar_same.context_id, r_tar_cold.context_id)
                    self.assertEqual(r_dig_same.context_id, r_dig_cold.context_id)
                    self.assertEqual(r_tar_same.store_put_bytes, 0)
                    self.assertEqual(r_dig_same.store_put_bytes, 0)
                    self.assertEqual(r_dig_same.files_sent, 0)
                    self.assertEqual(r_dig_same.file_bytes_sent, 0)
                    self.assertEqual(r_dig_same.files_hashed, 0)

                    (tree / "sub" / "hello.txt").write_bytes(b"updated hello context!\n")
                    os.utime(tree / "sub" / "hello.txt", (BASE_MTIME + 50, BASE_MTIME + 50))
                    r_tar_edit = upload_tar(c_tar, tree, codec="none")
                    r_dig_edit = upload_digests(c_dig, tree, stat_cache_path=base / "cache.json")
                    edited_entries = [e.to_dict() for e in scan_tree_manifest(tree)]
                    self.assertEqual(c_tar.get_listing(r_tar_edit.context_id), edited_entries)
                    self.assertEqual(c_dig.get_listing(r_dig_edit.context_id), edited_entries)
                    self.assertNotEqual(r_dig_edit.context_id, r_dig_cold.context_id)
                    self.assertNotEqual(r_tar_edit.context_id, r_tar_cold.context_id)
                    self.assertEqual(r_dig_edit.files_sent, 1)
                    self.assertEqual(r_dig_edit.files_hashed, 1)
                    self.assertGreater(r_dig_edit.store_put_bytes, 0)

    def test_run_py_fails_loudly_on_truncated_tar_and_stopped_server(self) -> None:
        assert _SERVER_BIN is not None
        run_py = str(_HERE / "run.py")
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-fail-") as td:
            base = Path(td)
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

            with ServerProcess(_SERVER_BIN, base / "store-kill", base / "kill.log") as srv:
                with _FaultProxy(
                    srv.url, mode="kill_mid_tar", kill_cb=lambda: srv.__exit__(None, None, None)
                ) as proxy:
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

    def test_run_py_local_and_remote_shell_parity_and_cleanup(self) -> None:
        assert _SERVER_BIN is not None
        run_py = str(_HERE / "run.py")
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-e2e-") as td:
            base = Path(td)
            local_dir = base / "local-run"
            remote_dir = base / "remote-run"
            remote_scratch = base / "remote-scratch"
            remote_scratch.mkdir()

            p_local = subprocess.run(
                [
                    sys.executable,
                    run_py,
                    "--tree",
                    "small",
                    "--scale",
                    "0.001",
                    "--repeats",
                    "1",
                    "--variants",
                    "tar/none,digests/cache",
                    "--run-dir",
                    str(local_dir),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_local.returncode, 0, msg=p_local.stderr)
            doc_local = json.loads((local_dir / "results.json").read_text(encoding="utf-8"))
            self.assertEqual(doc_local["receiver"], "local")
            self.assertEqual(doc_local["receiver_basename"], os.path.basename(_SERVER_BIN))

            p_remote = subprocess.run(
                [
                    sys.executable,
                    run_py,
                    "--tree",
                    "small",
                    "--scale",
                    "0.001",
                    "--repeats",
                    "1",
                    "--variants",
                    "tar/none,digests/cache",
                    "--remote-shell",
                    "sh -c",
                    "--remote-bin",
                    _SERVER_BIN,
                    "--remote-listen",
                    "127.0.0.1",
                    "--remote-dir",
                    str(remote_scratch),
                    "--run-dir",
                    str(remote_dir),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_remote.returncode, 0, msg=p_remote.stderr)
            raw_json = (remote_dir / "results.json").read_text(encoding="utf-8")
            self.assertNotIn("sh -c", raw_json)
            self.assertNotIn("sh -c", p_remote.stdout)
            self.assertIn("receiver=remote(loopback)", p_remote.stdout.splitlines()[0])

            doc_remote = json.loads(raw_json)
            self.assertEqual(doc_remote["receiver"], "remote")
            self.assertEqual(doc_remote["receiver_listen_kind"], "loopback")
            self.assertIsNone(doc_remote["receiver_basename"])

            for doc in (doc_local, doc_remote):
                hashed = {
                    (r["scenario"], r["conn_mode"]): r["files_hashed"]
                    for r in doc["runs"]
                    if r["variant"] == "digests/cache"
                }
                for conn in ("fresh", "warm"):
                    self.assertEqual(hashed[("unchanged", conn)], 0)
                    self.assertEqual(hashed[("small_edit", conn)], 1)

            def cell_ids(doc):
                return {
                    (c["scenario"], c["variant"], c["conn_mode"]): c["context_id"]
                    for c in doc["cells"]
                }

            self.assertEqual(cell_ids(doc_remote), cell_ids(doc_local))
            for rec in doc_remote["runs"]:
                self.assertEqual(rec["manifest_tree_digest"], rec["listing_tree_digest"])
                self.assertEqual(
                    rec["manifest_file_digests_sha256"], rec["listing_file_digests_sha256"]
                )
                self.assertIsNotNone(rec["peak_rss_bytes"])

            pids = self._collect_wrapper_pids(remote_dir)
            self.assertGreater(len(pids), 0)
            for pid in pids:
                with self.assertRaises(ProcessLookupError):
                    os.kill(pid, 0)
            self.assertEqual(list(remote_scratch.iterdir()), [])

    def test_remote_shell_sigint_leaves_no_receiver_or_store(self) -> None:
        assert _SERVER_BIN is not None
        run_py = str(_HERE / "run.py")
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-sigint-") as td:
            base = Path(td)
            run_dir = base / "run"
            scratch = base / "remote-scratch"
            scratch.mkdir()

            proc = subprocess.Popen(
                [
                    sys.executable,
                    run_py,
                    "--tree",
                    "small",
                    "--scale",
                    "0.01",
                    "--repeats",
                    "2",
                    "--remote-shell",
                    "sh -c",
                    "--remote-bin",
                    _SERVER_BIN,
                    "--remote-listen",
                    "127.0.0.1",
                    "--remote-dir",
                    str(scratch),
                    "--run-dir",
                    str(run_dir),
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                deadline = time.monotonic() + 20.0
                started = False
                while time.monotonic() < deadline and proc.poll() is None:
                    for log in run_dir.glob("server-*.log"):
                        txt = log.read_text(encoding="utf-8", errors="replace")
                        if "pid=" in txt and "listening=" in txt:
                            started = True
                            break
                    if started:
                        break
                    time.sleep(0.02)
                self.assertTrue(started, "remote receiver never reported pid= and listening=")
                proc.send_signal(signal.SIGINT)
                _out, _err = proc.communicate(timeout=20.0)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()

            self.assertEqual(proc.returncode, 130)
            pids = self._collect_wrapper_pids(run_dir)
            self.assertGreater(len(pids), 0)
            for pid in pids:
                with self.assertRaises(ProcessLookupError):
                    os.kill(pid, 0)
            self.assertEqual(list(scratch.iterdir()), [])

    def test_run_py_cold_only_and_rate_limit_against_live_receiver(self) -> None:
        assert _SERVER_BIN is not None
        run_py = str(_HERE / "run.py")
        with tempfile.TemporaryDirectory(prefix="rvisor-ctx-live-rl-") as td:
            out_json = Path(td) / "cold-rl.json"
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
                    "--scenarios",
                    "cold",
                    "--rate-limit-mbps",
                    "4",
                    "--variants",
                    "tar/none,digests/nocache",
                    "--conn",
                    "fresh",
                    "--out",
                    str(out_json),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertIn("rate_limit=4Mbps", proc.stdout.splitlines()[0])
            doc = json.loads(out_json.read_text(encoding="utf-8"))
            self.assertEqual(doc["scenarios"], ["cold"])
            self.assertEqual(doc["rate_limit_mbps"], 4.0)
            self.assertEqual(len(doc["runs"]), 2)
            for rec in doc["runs"]:
                self.assertEqual(rec["scenario"], "cold")
                self.assertEqual(rec["rate_limit_mbps"], 4.0)
                expected_min_s = (rec["wire_bytes_sent"] / 500_000.0) * 0.85
                self.assertGreaterEqual(rec["phases"]["send"]["wall_s"], expected_min_s)


if __name__ == "__main__":
    unittest.main()
