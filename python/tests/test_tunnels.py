"""Unit, strict-parsing, race/retry, and secret-redaction tests for sandbox tunnels."""

from __future__ import annotations

import ast
import inspect
import json
import secrets
import socket
import threading
import time
import unittest
from typing import Any
from urllib.parse import parse_qs, urlsplit

from rvisor import (
    ApiError,
    Client,
    NotFoundError,
    Sandbox,
    TransportError,
    Tunnel,
    errors as rvisor_errors,
)
from rvisor.errors import (
    TunnelConflictError,
    TunnelGenerationConflictError,
    TunnelGoneError,
    TunnelLimitError,
    TunnelNotTokenAuthError,
)
from rvisor.types import (
    DeleteTunnelResponse,
    MAX_TUNNELS_PER_SANDBOX,
    TunnelAuth,
    TunnelCurrent,
    TunnelGenerationCurrent,
    TunnelInfo,
    TunnelList,
    validate_tunnel_id,
    validate_tunnel_port,
)
from rvisor.ids import format_job_id

TEST_JOB_ID = "job-0000000000000001"


def _read_http_request(conn: socket.socket) -> tuple[str, str, dict[str, str], bytes] | None:
    """Read one HTTP/1.1 request from a raw TCP socket; return None on clean EOF."""
    buf = b""
    while b"\r\n\r\n" not in buf:
        try:
            chunk = conn.recv(4096)
        except OSError:
            return None
        if not chunk:
            return None
        buf += chunk
    head, rest = buf.split(b"\r\n\r\n", 1)
    lines = head.decode("latin-1").split("\r\n")
    parts = lines[0].split(" ", 2)
    if len(parts) < 2:
        return None
    method, target = parts[0], parts[1]
    headers: dict[str, str] = {}
    for line in lines[1:]:
        k, _, v = line.partition(":")
        headers[k.strip().lower()] = v.strip()
    content_length = int(headers.get("content-length", "0"))
    body = rest
    while len(body) < content_length:
        chunk = conn.recv(4096)
        if not chunk:
            break
        body += chunk
    return method, target, headers, body[:content_length]


def _send_http_json(
    conn: socket.socket,
    status: int,
    reason: str,
    payload: dict[str, Any],
    *,
    keep_alive: bool = True,
) -> None:
    body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    conn_hdr = "keep-alive" if keep_alive else "close"
    head = (
        f"HTTP/1.1 {status} {reason}\r\n"
        f"Content-Type: application/json\r\n"
        f"Content-Length: {len(body)}\r\n"
        f"Connection: {conn_hdr}\r\n\r\n"
    ).encode("latin-1")
    conn.sendall(head + body)


class _FakeTunnelApiServer:
    """Raw-socket HTTP/1.1 fake implementing the exact #1478 tunnel route table,
    with hooks to drop sockets after acting (on fresh or reused connections)."""

    def __init__(self, *, limit_error_status: int = 409, limit_error_code: str = "too_many_tunnels") -> None:
        self._lock = threading.Lock()
        self.sandboxes: dict[str, dict[str, Any]] = {
            TEST_JOB_ID: {"job_id": TEST_JOB_ID, "state": "running"}
        }
        # (job_id, port) -> tunnel dict
        self.tunnels: dict[tuple[str, int], dict[str, Any]] = {}
        self.requests: list[tuple[str, str, int]] = []  # (method, target, status_or_0_if_dropped)
        self.accepted_connections = 0
        self.limit_error_status = limit_error_status
        self.limit_error_code = limit_error_code
        # Drop-after-act triggers: list of (method, path_substring, require_reused_bool_or_None)
        self.drop_after_act: list[tuple[str, str, bool | None]] = []
        # Mid-body truncation triggers: list of (method, path_substring)
        self.truncate_body: list[tuple[str, str]] = []
        # Raw-bytes response triggers: list of (method, path_substring, require_reused_bool_or_None, raw_bytes)
        self.raw_responses: list[tuple[str, str, bool | None, bytes]] = []
        # Hold-before-send hooks: list of (method, path_substring, entered_event, release_event)
        self.hold_responses: list[tuple[str, str, threading.Event, threading.Event]] = []
        # Optional one-shot status override for PUT (e.g., 404 or 405 for E2E skip testing)
        self.put_tunnel_override_status: int | None = None
        # Optional failure override for POST .../rotate
        self.rotate_override_status: int | None = None
        # Optional one-shot response payload override: list of (method, path_substring, status, payload)
        self.response_overrides: list[tuple[str, str, int, dict[str, Any]]] = []
        self._seq = 0

        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._sock.bind(("127.0.0.1", 0))
        self._sock.listen(32)
        self._sock.settimeout(0.05)
        self.port = self._sock.getsockname()[1]
        self.url = f"http://127.0.0.1:{self.port}"
        self._stop = threading.Event()
        self._conn_threads: list[threading.Thread] = []
        self._accept_thread = threading.Thread(target=self._accept_loop, daemon=True)

    def __enter__(self) -> _FakeTunnelApiServer:
        self._accept_thread.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self._stop.set()
        try:
            with socket.create_connection(("127.0.0.1", self.port), timeout=0.5):
                pass
        except OSError:
            pass
        self._accept_thread.join(timeout=5.0)
        for t in list(self._conn_threads):
            t.join(timeout=5.0)
        self._sock.close()

    def _accept_loop(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            if self._stop.is_set():
                conn.close()
                break
            with self._lock:
                self.accepted_connections += 1
            t = threading.Thread(target=self._serve_conn, args=(conn,), daemon=True)
            self._conn_threads.append(t)
            t.start()

    def _should_drop(self, method: str, target: str, reused: bool) -> bool:
        for idx, (m, sub, req_reused) in enumerate(self.drop_after_act):
            if m == method and sub in target and (req_reused is None or req_reused == reused):
                self.drop_after_act.pop(idx)
                return True
        return False

    def _should_truncate(self, method: str, target: str) -> bool:
        for idx, (m, sub) in enumerate(self.truncate_body):
            if m == method and sub in target:
                self.truncate_body.pop(idx)
                return True
        return False

    def _pop_raw_response(self, method: str, target: str, reused: bool) -> bytes | None:
        for idx, (m, sub, req_reused, raw) in enumerate(self.raw_responses):
            if m == method and sub in target and (req_reused is None or req_reused == reused):
                self.raw_responses.pop(idx)
                return raw
        return None

    def _pop_hold(
        self, method: str, target: str
    ) -> tuple[threading.Event, threading.Event] | None:
        for idx, (m, sub, entered, release) in enumerate(self.hold_responses):
            if m == method and sub in target:
                self.hold_responses.pop(idx)
                return entered, release
        return None

    def _pop_override(self, method: str, target: str) -> tuple[int, dict[str, Any]] | None:
        for idx, (m, sub, status, payload) in enumerate(self.response_overrides):
            if m == method and sub in target:
                self.response_overrides.pop(idx)
                return status, payload
        return None

    def _new_tunnel_id(self) -> str:
        self._seq += 1
        return f"{self._seq:032x}"

    def _new_token(self, tid: str, gen: int) -> str:
        return f"rvt_secret_{tid[:8]}_g{gen}_{secrets.token_hex(8)}"

    def _serve_conn(self, conn: socket.socket) -> None:
        conn.settimeout(5.0)
        req_count = 0
        try:
            while not self._stop.is_set():
                req = _read_http_request(conn)
                if req is None:
                    break
                method, target, headers, body = req
                reused = req_count > 0
                req_count += 1
                keep_alive = headers.get("connection", "").lower() != "close"

                with self._lock:
                    raw = self._pop_raw_response(method, target, reused)
                    if raw is not None:
                        self.requests.append((method, target, 0))
                if raw is not None:
                    try:
                        conn.sendall(raw)
                    except OSError:
                        pass
                    return

                with self._lock:
                    override = self._pop_override(method, target)
                if override is not None:
                    status, payload = override
                    reason = "OK"
                else:
                    status, reason, payload = self._dispatch(method, target, body)

                with self._lock:
                    hold = self._pop_hold(method, target)
                    if self._should_drop(method, target, reused):
                        self.requests.append((method, target, 0))
                        return
                    truncate = self._should_truncate(method, target)
                    self.requests.append((method, target, 0 if truncate else status))

                if hold is not None:
                    entered, release = hold
                    entered.set()
                    release.wait(timeout=5.0)

                if truncate:
                    encoded = json.dumps(payload, separators=(",", ":")).encode("utf-8")
                    half = max(1, len(encoded) // 2)
                    head = (
                        f"HTTP/1.1 {status} {reason}\r\n"
                        f"Content-Type: application/json\r\n"
                        f"Content-Length: {len(encoded)}\r\n"
                        f"Connection: close\r\n\r\n"
                    ).encode("latin-1")
                    try:
                        conn.sendall(head + encoded[:half])
                    except OSError:
                        pass
                    return

                try:
                    _send_http_json(conn, status, reason, payload, keep_alive=keep_alive)
                except OSError:
                    break
                if not keep_alive:
                    break
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def _dispatch(
        self, method: str, target: str, raw_body: bytes
    ) -> tuple[int, str, dict[str, Any]]:
        parsed = urlsplit(target)
        path = parsed.path
        qs = parse_qs(parsed.query)
        body: dict[str, Any] = json.loads(raw_body.decode("utf-8")) if raw_body else {}

        with self._lock:
            if method == "GET" and path == "/healthz":
                return 200, "OK", {"status": "ok"}

            if method == "POST" and path == "/v1/sandboxes":
                jid = format_job_id(0, len(self.sandboxes) + 10)
                rec = {"job_id": jid, "state": "running"}
                self.sandboxes[jid] = rec
                return 201, "Created", rec

            if method == "POST" and path.startswith("/v1/sandboxes/") and path.endswith("/terminate"):
                jid = path.removeprefix("/v1/sandboxes/").removesuffix("/terminate")
                if jid not in self.sandboxes:
                    return 404, "Not Found", {"error": "not_found", "message": "sandbox not found"}
                self.sandboxes.pop(jid, None)
                # Remove tunnels belonging to terminated sandbox too if desired; keep separate to test cleanup!
                return 200, "OK", {"job_id": jid, "outcome": "delivered"}

            if method == "GET" and path.startswith("/v1/sandboxes/") and "/tunnels" not in path:
                jid = path.removeprefix("/v1/sandboxes/")
                rec = self.sandboxes.get(jid)
                if rec is None:
                    return 404, "Not Found", {"error": "not_found", "message": "sandbox not found"}
                return 200, "OK", rec

            # Tunnel routes: /v1/sandboxes/<id>/tunnels[/<port>[/rotate]]
            if not path.startswith("/v1/sandboxes/"):
                return 404, "Not Found", {"error": "not_found", "message": "unknown path"}
            rest = path.removeprefix("/v1/sandboxes/")
            parts = rest.split("/")
            if len(parts) < 2 or parts[1] != "tunnels":
                return 404, "Not Found", {"error": "not_found", "message": "unknown path"}

            jid = parts[0]
            if jid not in self.sandboxes:
                return 404, "Not Found", {"error": "not_found", "message": "sandbox not found"}

            # GET /v1/sandboxes/<id>/tunnels
            if method == "GET" and len(parts) == 2:
                items = [
                    dict(t)
                    for (k_jid, _), t in sorted(self.tunnels.items())
                    if k_jid == jid
                ]
                return 200, "OK", {"tunnels": items}

            if len(parts) == 3:
                port = int(parts[2])
                key = (jid, port)

                if method == "PUT":
                    if self.put_tunnel_override_status is not None:
                        st = self.put_tunnel_override_status
                        return (
                            st,
                            "Not Found" if st == 404 else "Method Not Allowed",
                            {"error": "not_found" if st == 404 else "method_not_allowed", "message": "no tunnel routes"},
                        )
                    req_auth = body.get("auth", "token")
                    existing = self.tunnels.get(key)
                    if existing is not None:
                        if existing["auth"] == req_auth:
                            return 200, "OK", dict(existing)
                        return (
                            409,
                            "Conflict",
                            {
                                "error": "tunnel_conflict",
                                "message": f"port {port} already has a {existing['auth']} tunnel",
                                "current": {
                                    "tunnel_id": existing["tunnel_id"],
                                    "auth": existing["auth"],
                                },
                            },
                        )
                    active_count = sum(1 for (k_jid, _) in self.tunnels if k_jid == jid)
                    if active_count >= MAX_TUNNELS_PER_SANDBOX:
                        return (
                            self.limit_error_status,
                            "Too Many Requests",
                            {
                                "error": self.limit_error_code,
                                "message": f"sandbox {jid} already has {MAX_TUNNELS_PER_SANDBOX} tunnels",
                            },
                        )
                    tid = self._new_tunnel_id()
                    hostname = f"{tid[:12]}.tunnels.rvisor.test"
                    tok = None if req_auth == "public" else self._new_token(tid, 1)
                    rec = {
                        "tunnel_id": tid,
                        "port": port,
                        "url": f"https://{hostname}",
                        "hostname": hostname,
                        "auth": req_auth,
                        "token": tok,
                        "generation": 1,
                        "created_at_unix_ms": int(time.time() * 1000),
                    }
                    self.tunnels[key] = rec
                    return 201, "Created", dict(rec)

                if method == "GET":
                    existing = self.tunnels.get(key)
                    if existing is None:
                        return 404, "Not Found", {"error": "not_found", "message": "tunnel not found"}
                    return 200, "OK", dict(existing)

                if method == "DELETE":
                    existing = self.tunnels.get(key)
                    if existing is None:
                        return 200, "OK", {"removed": False}
                    req_tid = qs.get("tunnel_id", [None])[0]
                    if req_tid is not None and existing["tunnel_id"] != req_tid:
                        return 200, "OK", {"removed": False}
                    del self.tunnels[key]
                    return 200, "OK", {"removed": True}

            if method == "POST" and len(parts) == 4 and parts[3] == "rotate":
                if self.rotate_override_status is not None:
                    return (
                        self.rotate_override_status,
                        "Internal Server Error",
                        {"error": "internal_error", "message": "injected rotate failure"},
                    )
                port = int(parts[2])
                key = (jid, port)
                existing = self.tunnels.get(key)
                if existing is None:
                    return 404, "Not Found", {"error": "not_found", "message": "tunnel not found"}
                req_tid = body.get("tunnel_id")
                from_gen = body.get("from_generation")
                if req_tid != existing["tunnel_id"]:
                    return 404, "Not Found", {"error": "not_found", "message": "tunnel not found"}
                if existing["auth"] != "token":
                    return (
                        409,
                        "Conflict",
                        {
                            "error": "tunnel_not_token_auth",
                            "message": "cannot rotate a public tunnel",
                        },
                    )
                if existing["generation"] == from_gen:
                    new_gen = from_gen + 1
                    existing["generation"] = new_gen
                    existing["token"] = self._new_token(existing["tunnel_id"], new_gen)
                    return 200, "OK", dict(existing)
                if existing["generation"] == from_gen + 1:
                    return 200, "OK", dict(existing)
                return (
                    409,
                    "Conflict",
                    {
                        "error": "tunnel_generation_conflict",
                        "message": f"tunnel generation is {existing['generation']}, expected {from_gen}",
                        "current": {
                            "tunnel_id": existing["tunnel_id"],
                            "generation": existing["generation"],
                        },
                    },
                )

            return 404, "Not Found", {"error": "not_found", "message": "unknown tunnel route"}


class TunnelSdkTests(unittest.TestCase):
    def test_get_or_create_returns_201_then_200_and_two_clients_share_tunnel(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c1 = Client(url=srv.url)
            c2 = Client(url=srv.url)
            try:
                sb1 = Sandbox.from_id(TEST_JOB_ID, client=c1)
                sb2 = Sandbox.from_id(TEST_JOB_ID, client=c2)

                t1 = sb1.tunnel(8080)
                t2 = sb1.tunnel(8080)
                t_other = sb2.tunnel(8080)

                put_statuses = [st for (m, p, st) in srv.requests if m == "PUT" and "/tunnels/8080" in p]
                self.assertEqual(put_statuses, [201, 200, 200])

                self.assertEqual(t1.tunnel_id, t2.tunnel_id)
                self.assertEqual(t1.url, t2.url)
                self.assertEqual(t1.token, t2.token)
                self.assertEqual(t1.auth, TunnelAuth.TOKEN)
                self.assertEqual(t1.generation, 1)
                self.assertIsNotNone(t1.token)

                # Two independent clients get the exact same tunnel.
                self.assertEqual(t_other.tunnel_id, t1.tunnel_id)
                self.assertEqual(t_other.url, t1.url)
                self.assertEqual(t_other.token, t1.token)

                # Public tunnel on another port has token=None.
                pub = sb1.tunnel(9090, public=True)
                self.assertEqual(pub.auth, TunnelAuth.PUBLIC)
                self.assertIsNone(pub.token)
                self.assertEqual(len(sb1.tunnels()), 2)
            finally:
                c1.close()
                c2.close()

    def test_conflicting_exposure_raises_conflict_with_current_and_changes_nothing(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                tok_t = sb.tunnel(8080, public=False)
                with self.assertRaises(TunnelConflictError) as ctx:
                    sb.tunnel(8080, public=True)
                self.assertEqual(ctx.exception.status, 409)
                self.assertEqual(ctx.exception.code, "tunnel_conflict")
                self.assertEqual(ctx.exception.current.tunnel_id, tok_t.tunnel_id)
                self.assertEqual(ctx.exception.current.auth, TunnelAuth.TOKEN)

                # Existing tunnel is unchanged.
                still = c.get_tunnel(TEST_JOB_ID, 8080)
                self.assertEqual(still.tunnel_id, tok_t.tunnel_id)
                self.assertEqual(still.auth, TunnelAuth.TOKEN)
                self.assertEqual(still.token, tok_t.token)
                self.assertEqual(still.generation, 1)

                # Reverse direction: public -> token conflict.
                pub_t = sb.tunnel(8081, public=True)
                with self.assertRaises(TunnelConflictError) as ctx2:
                    sb.tunnel(8081, public=False)
                self.assertEqual(ctx2.exception.current.tunnel_id, pub_t.tunnel_id)
                self.assertEqual(ctx2.exception.current.auth, TunnelAuth.PUBLIC)
            finally:
                c.close()

    def test_lost_response_on_create_stop_rotate_fresh_and_reused_converges(self) -> None:
        with _FakeTunnelApiServer() as srv:
            # 1) Fresh connection drops on create, rotate, and stop.
            c_fresh = Client(url=srv.url, keep_alive=False)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c_fresh)
                srv.drop_after_act.append(("PUT", "/tunnels/8001", False))
                t = sb.tunnel(8001)
                self.assertEqual(t.port, 8001)
                self.assertEqual(t.generation, 1)
                put_reqs = [st for (m, p, st) in srv.requests if m == "PUT" and "/tunnels/8001" in p]
                self.assertEqual(put_reqs, [0, 200])

                # Fresh connection drop on rotate: rotates ONCE (gen 1 -> 2, not 3!).
                srv.drop_after_act.append(("POST", "/tunnels/8001/rotate", False))
                old_tok = t.token
                t.rotate()
                self.assertEqual(t.generation, 2)
                self.assertNotEqual(t.token, old_tok)
                rot_reqs = [st for (m, p, st) in srv.requests if m == "POST" and "/tunnels/8001/rotate" in p]
                self.assertEqual(rot_reqs, [0, 200])

                # Fresh connection drop on stop: converges cleanly (first dropped after deleting, retry gets removed=False).
                srv.drop_after_act.append(("DELETE", "/tunnels/8001", False))
                res = t.stop()
                self.assertFalse(res)
                self.assertNotIn((TEST_JOB_ID, 8001), srv.tunnels)
            finally:
                c_fresh.close()

            # 2) Reused keep-alive connection drops on create, rotate, and stop.
            c_reused = Client(url=srv.url, keep_alive=True)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c_reused)
                # Warm up the pooled keep-alive socket.
                self.assertTrue(c_reused.health().ok)
                srv.drop_after_act.append(("PUT", "/tunnels/8002", True))
                t2 = sb.tunnel(8002)
                self.assertEqual(t2.port, 8002)
                self.assertEqual(t2.generation, 1)
                put_reqs2 = [st for (m, p, st) in srv.requests if m == "PUT" and "/tunnels/8002" in p]
                self.assertEqual(put_reqs2, [0, 200])

                # Warm pool again, then drop reused socket on rotate.
                self.assertTrue(c_reused.health().ok)
                srv.drop_after_act.append(("POST", "/tunnels/8002/rotate", True))
                old_tok2 = t2.token
                t2.rotate()
                self.assertEqual(t2.generation, 2)
                self.assertNotEqual(t2.token, old_tok2)
                rot_reqs2 = [st for (m, p, st) in srv.requests if m == "POST" and "/tunnels/8002/rotate" in p]
                self.assertEqual(rot_reqs2, [0, 200])

                # Warm pool again, then drop reused socket on GET list and GET single.
                self.assertTrue(c_reused.health().ok)
                srv.drop_after_act.append(("GET", "/tunnels/8002", True))
                self.assertEqual(c_reused.get_tunnel(TEST_JOB_ID, 8002).tunnel_id, t2.tunnel_id)
                self.assertTrue(c_reused.health().ok)
                srv.drop_after_act.append(("GET", f"/v1/sandboxes/{TEST_JOB_ID}/tunnels", True))
                self.assertEqual(len(sb.tunnels()), 1)

                # Warm pool again, then drop reused socket on stop.
                self.assertTrue(c_reused.health().ok)
                srv.drop_after_act.append(("DELETE", "/tunnels/8002", True))
                self.assertFalse(t2.stop())
                self.assertNotIn((TEST_JOB_ID, 8002), srv.tunnels)
            finally:
                c_reused.close()

    def test_stale_handle_stop_and_refresh_and_untunnel(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                t_old = sb.tunnel(8080)
                t_old_other = sb.tunnel(8080)
                self.assertTrue(t_old.stop())
                # Stopping again returns False quietly.
                self.assertFalse(t_old.stop())
                # Refresh on stopped handle raises TunnelGoneError.
                with self.assertRaises(TunnelGoneError) as gone_empty:
                    t_old.refresh()
                self.assertIsNone(gone_empty.exception.replaced_by)

                # Recreate on the same port -> new tunnel_id.
                t_new = sb.tunnel(8080)
                self.assertNotEqual(t_new.tunnel_id, t_old.tunnel_id)

                # Stale handle's stop() returns False and leaves new tunnel live!
                self.assertFalse(t_old.stop())
                self.assertEqual(c.get_tunnel(TEST_JOB_ID, 8080).tunnel_id, t_new.tunnel_id)

                # Another unstopped stale handle's refresh() raises TunnelGoneError with replaced_by.
                with self.assertRaises(TunnelGoneError) as gone_replaced:
                    t_old_other.refresh()
                self.assertEqual(gone_replaced.exception.replaced_by, t_new.tunnel_id)

                # And its rotate() against the replaced tunnel (server 404) raises TunnelGoneError.
                with self.assertRaises(TunnelGoneError):
                    t_old_other.rotate()

                # untunnel stops whoever owns the port, and is quiet when empty.
                self.assertTrue(sb.untunnel(8080))
                self.assertFalse(sb.untunnel(8080))
                self.assertEqual(sb.tunnels(), [])
            finally:
                c.close()

    def test_retried_rotate_stale_generation_409_and_other_holder_refresh(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c1 = Client(url=srv.url)
            c2 = Client(url=srv.url)
            try:
                sb1 = Sandbox.from_id(TEST_JOB_ID, client=c1)
                sb2 = Sandbox.from_id(TEST_JOB_ID, client=c2)
                t1 = sb1.tunnel(8080)
                t2 = sb2.tunnel(8080)
                orig_token = t1.token

                # Direct idempotent replay of rotate(from_generation=1) rotates ONCE.
                r1 = c1.rotate_tunnel(TEST_JOB_ID, 8080, t1.tunnel_id, 1)
                r2 = c1.rotate_tunnel(TEST_JOB_ID, 8080, t1.tunnel_id, 1)
                self.assertEqual(r1.generation, 2)
                self.assertEqual(r2.generation, 2)
                self.assertEqual(r1.token, r2.token)
                self.assertNotEqual(r1.token, orig_token)

                # Another holder picks up the rotated token via refresh().
                t2.refresh()
                self.assertEqual(t2.generation, 2)
                self.assertEqual(t2.token, r1.token)

                # Rotate again to generation 3 via t2.
                t2.rotate()
                self.assertEqual(t2.generation, 3)

                # Rotating from stale generation 1 (while current is 3) returns 409 tunnel_generation_conflict!
                with self.assertRaises(TunnelGenerationConflictError) as stale_exc:
                    t1.rotate()
                self.assertEqual(stale_exc.exception.status, 409)
                self.assertEqual(stale_exc.exception.code, "tunnel_generation_conflict")
                self.assertEqual(stale_exc.exception.current.tunnel_id, t1.tunnel_id)
                self.assertEqual(stale_exc.exception.current.generation, 3)
                self.assertEqual(t1.generation, 1)

                # t1 refreshes and catches up to generation 3.
                t1.refresh()
                self.assertEqual(t1.generation, 3)
                self.assertEqual(t1.token, t2.token)
            finally:
                c1.close()
                c2.close()

    def test_limit_error_mapped_to_tunnel_limit_error(self) -> None:
        for status, code, limit in (
            (409, "too_many_tunnels", True),
            (429, "too_many_tunnels", False),
            (409, "tunnel_limit_exceeded", False),
            (403, "quota_exceeded", False),
        ):
            with _FakeTunnelApiServer(limit_error_status=status, limit_error_code=code) as srv:
                c = Client(url=srv.url)
                try:
                    sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                    for i in range(MAX_TUNNELS_PER_SANDBOX):
                        sb.tunnel(8000 + i)
                    with self.assertRaises(ApiError) as ctx:
                        sb.tunnel(8000 + MAX_TUNNELS_PER_SANDBOX)
                    self.assertEqual(isinstance(ctx.exception, TunnelLimitError), limit)
                    self.assertEqual(ctx.exception.status, status)
                    self.assertEqual(ctx.exception.code, code)
                finally:
                    c.close()

    def test_strict_parsing_of_every_malformed_field(self) -> None:
        valid_token: dict[str, Any] = {
            "tunnel_id": "a" * 32,
            "port": 8080,
            "url": "https://aaaaaaaaaaaa.tunnels.rvisor.test",
            "hostname": "aaaaaaaaaaaa.tunnels.rvisor.test",
            "auth": "token",
            "token": "rvt_super_secret_token_value",
            "generation": 1,
            "created_at_unix_ms": 1700000000000,
        }
        parsed = TunnelInfo.from_dict(valid_token)
        self.assertEqual(parsed.tunnel_id, "a" * 32)
        self.assertEqual(parsed.auth, TunnelAuth.TOKEN)

        valid_public = dict(valid_token, auth="public", token=None)
        parsed_pub = TunnelInfo.from_dict(valid_public)
        self.assertIsNone(parsed_pub.token)
        # Missing "token" key on a public tunnel is also accepted.
        valid_public_omitted = dict(valid_token, auth="public")
        del valid_public_omitted["token"]
        self.assertIsNone(TunnelInfo.from_dict(valid_public_omitted).token)

        # Missing each required field.
        for key in (
            "tunnel_id",
            "port",
            "url",
            "hostname",
            "auth",
            "token",
            "generation",
            "created_at_unix_ms",
        ):
            bad = dict(valid_token)
            del bad[key]
            with self.assertRaises(ValueError, msg=f"missing {key} must fail"):
                TunnelInfo.from_dict(bad)

        # Malformed field values (wrong types, out-of-range, bad hex, bad auth, token mismatch).
        bad_overrides: list[tuple[str, Any]] = [
            ("tunnel_id", "a" * 31),
            ("tunnel_id", "a" * 33),
            ("tunnel_id", "A" * 32),  # uppercase rejected
            ("tunnel_id", "g" * 32),  # non-hex rejected
            ("tunnel_id", 12345),
            ("port", 0),
            ("port", -1),
            ("port", 65536),
            ("port", True),
            ("port", "8080"),
            ("port", 8080.0),
            ("url", ""),
            ("url", "ftp://example.com"),
            ("url", "https://"),
            ("url", "https://bad host"),
            ("url", 123),
            ("hostname", ""),
            ("hostname", "bad host"),
            ("hostname", "bad\nhost"),
            ("hostname", 123),
            ("auth", "TOKEN"),
            ("auth", " token "),
            ("auth", "bearer"),
            ("auth", 1),
            ("token", None),
            ("token", ""),
            ("token", "tok\nnewline"),
            ("token", 12345),
            ("token", True),
            ("generation", 0),
            ("generation", -1),
            ("generation", True),
            ("generation", "1"),
            ("generation", (1 << 64)),
            ("created_at_unix_ms", -1),
            ("created_at_unix_ms", False),
            ("created_at_unix_ms", "100"),
            ("created_at_unix_ms", (1 << 64)),
        ]
        for key, bad_val in bad_overrides:
            bad = dict(valid_token, **{key: bad_val})
            with self.assertRaises(ValueError, msg=f"{key}={bad_val!r} must fail"):
                TunnelInfo.from_dict(bad)

        # Public tunnel with any non-null token must fail AND never leak the token!
        for bad_tok in ("rvt_leaked_secret_xyz", "", 123, False):
            bad = dict(valid_public, token=bad_tok)
            with self.assertRaises(ValueError) as exc:
                TunnelInfo.from_dict(bad)
            self.assertNotIn("rvt_leaked_secret_xyz", str(exc.exception))

        # Non-object / malformed list / malformed delete / malformed current.
        with self.assertRaises(ValueError):
            TunnelInfo.from_dict("not-a-dict")  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            TunnelList.from_dict({"tunnels": "not-a-list"})
        with self.assertRaises(ValueError):
            DeleteTunnelResponse.from_dict({"removed": "true"})
        with self.assertRaises(ValueError):
            DeleteTunnelResponse.from_dict({"removed": 1})
        with self.assertRaises(ValueError):
            TunnelCurrent.from_dict({"tunnel_id": "short", "auth": "token"})
        with self.assertRaises(ValueError):
            TunnelCurrent.from_dict({"tunnel_id": "a" * 32, "auth": "invalid"})

        # Client-side validation helpers.
        with self.assertRaises(ValueError):
            validate_tunnel_port(0)
        with self.assertRaises(ValueError):
            validate_tunnel_port(65536)
        with self.assertRaises(ValueError):
            validate_tunnel_port(True)  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            validate_tunnel_id("A" * 32)

    def test_token_absent_from_repr_str_and_error_messages(self) -> None:
        secret = "rvt_ULTRA_SECRET_999999999999"
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                t = sb.tunnel(8080)
                # Replace server's token with a known sentinel so we can assert absence everywhere.
                srv.tunnels[(TEST_JOB_ID, 8080)]["token"] = secret
                t.refresh()
                self.assertEqual(t.token, secret)

                self.assertNotIn(secret, repr(t))
                self.assertNotIn(secret, str(t))
                self.assertNotIn(secret, repr(t.info))
                self.assertNotIn(secret, str(t.info))
                listing = c.list_tunnels(TEST_JOB_ID)
                self.assertNotIn(secret, repr(listing))
                self.assertNotIn(secret, str(listing))

                # Conflict error message must not contain secret.
                with self.assertRaises(TunnelConflictError) as conflict_ctx:
                    sb.tunnel(8080, public=True)
                self.assertNotIn(secret, str(conflict_ctx.exception))
                self.assertNotIn(secret, repr(conflict_ctx.exception))

                # TunnelGoneError message must not contain secret.
                self.assertTrue(t.stop())
                with self.assertRaises(TunnelGoneError) as gone_ctx:
                    t.refresh()
                self.assertNotIn(secret, str(gone_ctx.exception))
                self.assertNotIn(secret, repr(gone_ctx.exception))

                # Parse error when token contains control chars must not echo the secret.
                bad_secret = secret + "\n"
                with self.assertRaises(ValueError) as parse_ctx:
                    TunnelInfo.from_dict(
                        {
                            "tunnel_id": "b" * 32,
                            "port": 8080,
                            "url": "https://bbbbbbbbbbbb.tunnels.rvisor.test",
                            "hostname": "bbbbbbbbbbbb.tunnels.rvisor.test",
                            "auth": "token",
                            "token": bad_secret,
                            "generation": 1,
                            "created_at_unix_ms": 1700000000000,
                        }
                    )
                self.assertNotIn(secret, str(parse_ctx.exception))
            finally:
                c.close()

    def test_malformed_tunnel_conflict_missing_current_is_rejected(self) -> None:
        # Start a one-shot server returning 409 tunnel_conflict without `current`.
        srv_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv_sock.bind(("127.0.0.1", 0))
        srv_sock.listen(4)
        port = srv_sock.getsockname()[1]

        def serve_once() -> None:
            conn, _ = srv_sock.accept()
            try:
                _read_http_request(conn)
                _send_http_json(
                    conn,
                    409,
                    "Conflict",
                    {"error": "tunnel_conflict", "message": "conflict without current"},
                    keep_alive=False,
                )
            finally:
                conn.close()

        t = threading.Thread(target=serve_once, daemon=True)
        t.start()
        c = Client(url=f"http://127.0.0.1:{port}")
        try:
            with self.assertRaises(ValueError):
                c.create_tunnel(TEST_JOB_ID, 8080)
        finally:
            c.close()
            t.join(timeout=5.0)
            srv_sock.close()

    def test_errors_module_defines_each_public_name_once_and_gone_wording(self) -> None:
        src_path = inspect.getsourcefile(rvisor_errors)
        self.assertIsNotNone(src_path)
        assert src_path is not None
        with open(src_path, "r", encoding="utf-8") as fh:
            tree = ast.parse(fh.read(), filename=src_path)
        counts: dict[str, int] = {}
        for node in tree.body:
            if isinstance(node, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)):
                if not node.name.startswith("_"):
                    counts[node.name] = counts.get(node.name, 0) + 1
            elif isinstance(node, ast.Assign):
                for target in node.targets:
                    if isinstance(target, ast.Name) and not target.id.startswith("_"):
                        counts[target.id] = counts.get(target.id, 0) + 1
            elif isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
                if not node.target.id.startswith("_"):
                    counts[node.target.id] = counts.get(node.target.id, 0) + 1
        duplicates = {name: n for name, n in counts.items() if n > 1}
        self.assertEqual(duplicates, {})

        gone = TunnelGoneError(TEST_JOB_ID, 8080, "a" * 32)
        self.assertIn("is no longer live", gone.message)
        self.assertIn("is no longer live", str(gone))

    def test_slow_refresh_does_not_overwrite_concurrent_rotate(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                t = sb.tunnel(8080)
                orig_token = t.token

                entered = threading.Event()
                release = threading.Event()
                srv.hold_responses.append(("GET", "/tunnels/8080", entered, release))

                result: list[Tunnel] = []
                errors: list[BaseException] = []

                def do_refresh() -> None:
                    try:
                        result.append(t.refresh())
                    except BaseException as exc:  # pragma: no cover - surfaced below
                        errors.append(exc)

                refresh_thread = threading.Thread(target=do_refresh)
                refresh_thread.start()
                try:
                    self.assertTrue(
                        entered.wait(timeout=5.0),
                        "expected refresh GET to be dispatched on fake server",
                    )
                    t.rotate()
                    rotated_info = t.info
                    self.assertEqual(rotated_info.generation, 2)
                    self.assertTrue(rotated_info.token != orig_token)
                finally:
                    release.set()
                    refresh_thread.join(timeout=5.0)

                self.assertFalse(refresh_thread.is_alive())
                self.assertEqual(errors, [])
                self.assertEqual(len(result), 1)
                self.assertIs(result[0], t)
                self.assertEqual(result[0].generation, 2)
                self.assertEqual(t.generation, 2)
                self.assertEqual(t.info.generation, 2)
                self.assertTrue(t.token == rotated_info.token)
                self.assertTrue(t.info.token == rotated_info.token)
            finally:
                c.close()

    def test_garbage_status_line_on_reused_socket_is_not_retried(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url, keep_alive=True)
            try:
                c.create_tunnel(TEST_JOB_ID, 8080)
                srv.raw_responses.append(
                    ("GET", "/tunnels/8080", True, b"GARBAGE NOT-HTTP\r\n\r\n")
                )
                with self.assertRaises(TransportError):
                    c.get_tunnel(TEST_JOB_ID, 8080)
                get_reqs = [
                    r for r in srv.requests if r[0] == "GET" and "/tunnels/8080" in r[1]
                ]
                self.assertEqual(len(get_reqs), 1)
            finally:
                c.close()

    def test_both_lost_attempts_raise_transport_error_after_two_requests(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url, keep_alive=False)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                srv.drop_after_act.append(("PUT", "/tunnels/8010", None))
                srv.drop_after_act.append(("PUT", "/tunnels/8010", None))
                with self.assertRaises(TransportError):
                    sb.tunnel(8010)
                put_reqs = [
                    st for (m, p, st) in srv.requests if m == "PUT" and "/tunnels/8010" in p
                ]
                self.assertEqual(put_reqs, [0, 0])
            finally:
                c.close()

    def test_mid_body_truncation_is_retried_once(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                srv.truncate_body.append(("PUT", "/tunnels/8011"))
                t = sb.tunnel(8011)
                self.assertEqual(t.port, 8011)
                self.assertEqual(t.generation, 1)
                put_reqs = [
                    st for (m, p, st) in srv.requests if m == "PUT" and "/tunnels/8011" in p
                ]
                self.assertEqual(put_reqs, [0, 200])
            finally:
                c.close()

    def test_handle_operations_after_sandbox_is_gone_404(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                t_stop = sb.tunnel(8080)
                t_live = sb.tunnel(8080)
                del srv.sandboxes[TEST_JOB_ID]

                self.assertFalse(t_stop.stop())

                with self.assertRaises(TunnelGoneError) as gone_ctx:
                    t_live.refresh()
                self.assertIsNone(gone_ctx.exception.replaced_by)
                self.assertIn("is no longer live", str(gone_ctx.exception))

                # High-level Tunnel.rotate converts 404 to TunnelGoneError;
                # low-level Client.rotate_tunnel still raises NotFoundError.
                with self.assertRaises(TunnelGoneError):
                    t_live.rotate()
                with self.assertRaises(NotFoundError):
                    c.rotate_tunnel(TEST_JOB_ID, 8080, t_live.tunnel_id, t_live.generation)
            finally:
                c.close()

    def test_cross_field_response_guards_reject_mismatches(self) -> None:
        tid_a = "a" * 32
        tid_b = "b" * 32

        def make_rec(
            *,
            tunnel_id: str = tid_a,
            port: int = 8080,
            auth: str = "token",
            generation: int = 1,
        ) -> dict[str, Any]:
            return {
                "tunnel_id": tunnel_id,
                "port": port,
                "url": f"https://{tunnel_id[:12]}.tunnels.rvisor.test",
                "hostname": f"{tunnel_id[:12]}.tunnels.rvisor.test",
                "auth": auth,
                "token": None if auth == "public" else "rvt_guard_test_value",
                "generation": generation,
                "created_at_unix_ms": 1700000000000,
            }

        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                # create_tunnel: mismatched port
                srv.response_overrides.append(("PUT", "/tunnels/8080", 201, make_rec(port=9090)))
                with self.assertRaises(ValueError):
                    c.create_tunnel(TEST_JOB_ID, 8080, auth=TunnelAuth.TOKEN)

                # create_tunnel: mismatched auth
                srv.response_overrides.append(
                    ("PUT", "/tunnels/8080", 201, make_rec(auth="public"))
                )
                with self.assertRaises(ValueError):
                    c.create_tunnel(TEST_JOB_ID, 8080, auth=TunnelAuth.TOKEN)

                # get_tunnel: mismatched port
                srv.response_overrides.append(("GET", "/tunnels/8080", 200, make_rec(port=9090)))
                with self.assertRaises(ValueError):
                    c.get_tunnel(TEST_JOB_ID, 8080)

                # rotate_tunnel: mismatched port
                srv.response_overrides.append(
                    ("POST", "/tunnels/8080/rotate", 200, make_rec(port=9090, generation=2))
                )
                with self.assertRaises(ValueError):
                    c.rotate_tunnel(TEST_JOB_ID, 8080, tid_a, 1)

                # rotate_tunnel: mismatched tunnel_id
                srv.response_overrides.append(
                    ("POST", "/tunnels/8080/rotate", 200, make_rec(tunnel_id=tid_b, generation=2))
                )
                with self.assertRaises(ValueError):
                    c.rotate_tunnel(TEST_JOB_ID, 8080, tid_a, 1)

                # rotate_tunnel: generation != n + 1 (both n and n + 2)
                for bad_gen in (1, 3):
                    srv.response_overrides.append(
                        ("POST", "/tunnels/8080/rotate", 200, make_rec(generation=bad_gen))
                    )
                    with self.assertRaises(ValueError):
                        c.rotate_tunnel(TEST_JOB_ID, 8080, tid_a, 1)
            finally:
                c.close()

    def test_rotate_from_generation_bounds_and_u64_max_no_overflow(self) -> None:
        u64_max = (1 << 64) - 1
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                t = c.create_tunnel(TEST_JOB_ID, 8080)
                before = len(srv.requests)

                with self.assertRaises(ValueError):
                    c.rotate_tunnel(TEST_JOB_ID, 8080, t.tunnel_id, 0)
                with self.assertRaises(ValueError):
                    c.rotate_tunnel(TEST_JOB_ID, 8080, t.tunnel_id, u64_max)
                with self.assertRaises(ValueError):
                    c.rotate_tunnel(TEST_JOB_ID, 8080, t.tunnel_id, u64_max + 1)
                self.assertEqual(len(srv.requests), before)

                # u64_max - 1 advances cleanly to u64_max without overflow.
                srv.tunnels[(TEST_JOB_ID, 8080)]["generation"] = u64_max - 1
                rotated = c.rotate_tunnel(TEST_JOB_ID, 8080, t.tunnel_id, u64_max - 1)
                self.assertEqual(rotated.generation, u64_max)
            finally:
                c.close()

    def test_stopped_handle_refuses_refresh_and_rotate_and_races_with_in_flight_calls(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                t = sb.tunnel(8080)
                self.assertTrue(t.stop())
                reqs_after_stop = len(srv.requests)

                with self.assertRaises(TunnelGoneError):
                    t.refresh()
                with self.assertRaises(TunnelGoneError):
                    t.rotate()
                # Stopped handle must not hit the server.
                self.assertEqual(len(srv.requests), reqs_after_stop)

                # Concurrent in-flight refresh() racing with stop() raises TunnelGoneError
                # and does NOT overwrite _info.
                t_race = sb.tunnel(8081)
                orig_info = t_race.info
                srv.tunnels[(TEST_JOB_ID, 8081)]["generation"] = 5
                entered = threading.Event()
                release = threading.Event()
                srv.hold_responses.append(("GET", "/tunnels/8081", entered, release))
                errors: list[BaseException] = []

                def do_refresh() -> None:
                    try:
                        t_race.refresh()
                    except BaseException as exc:
                        errors.append(exc)

                th = threading.Thread(target=do_refresh)
                th.start()
                try:
                    self.assertTrue(entered.wait(timeout=5.0))
                    self.assertTrue(t_race.stop())
                finally:
                    release.set()
                    th.join(timeout=5.0)
                self.assertEqual(len(errors), 1)
                self.assertIsInstance(errors[0], TunnelGoneError)
                self.assertEqual(t_race.info, orig_info)

                # Concurrent in-flight rotate() racing with stop() raises TunnelGoneError
                # and does NOT overwrite _info.
                t_race2 = sb.tunnel(8082)
                orig_info2 = t_race2.info
                entered2 = threading.Event()
                release2 = threading.Event()
                srv.hold_responses.append(("POST", "/tunnels/8082/rotate", entered2, release2))
                errors2: list[BaseException] = []

                def do_rotate() -> None:
                    try:
                        t_race2.rotate()
                    except BaseException as exc:
                        errors2.append(exc)

                th2 = threading.Thread(target=do_rotate)
                th2.start()
                try:
                    self.assertTrue(entered2.wait(timeout=5.0))
                    self.assertTrue(t_race2.stop())
                finally:
                    release2.set()
                    th2.join(timeout=5.0)
                self.assertEqual(len(errors2), 1)
                self.assertIsInstance(errors2[0], TunnelGoneError)
                self.assertEqual(t_race2.info, orig_info2)
            finally:
                c.close()

    def test_rotate_public_tunnel_raises_tunnel_not_token_auth(self) -> None:
        with _FakeTunnelApiServer() as srv:
            c = Client(url=srv.url)
            try:
                sb = Sandbox.from_id(TEST_JOB_ID, client=c)
                pub = sb.tunnel(9090, public=True)
                with self.assertRaises(TunnelNotTokenAuthError) as ctx:
                    pub.rotate()
                self.assertEqual(ctx.exception.status, 409)
                self.assertEqual(ctx.exception.code, "tunnel_not_token_auth")
                self.assertIsInstance(ctx.exception, ApiError)

                with self.assertRaises(TunnelNotTokenAuthError):
                    c.rotate_tunnel(TEST_JOB_ID, 9090, pub.tunnel_id, pub.generation)
            finally:
                c.close()

    def test_tunnel_generation_conflict_parsing_and_malformed_current_rejected(self) -> None:
        valid = TunnelGenerationCurrent.from_dict({"tunnel_id": "a" * 32, "generation": 4})
        self.assertEqual(valid.tunnel_id, "a" * 32)
        self.assertEqual(valid.generation, 4)
        self.assertEqual(valid.to_dict(), {"tunnel_id": "a" * 32, "generation": 4})

        for bad in (
            {"tunnel_id": "short", "generation": 2},
            {"tunnel_id": "A" * 32, "generation": 2},
            {"tunnel_id": "a" * 32, "generation": 0},
            {"tunnel_id": "a" * 32, "generation": True},
            {"tunnel_id": "a" * 32},
            {"generation": 2},
        ):
            with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                TunnelGenerationCurrent.from_dict(bad)

        for payload in (
            {"error": "tunnel_generation_conflict", "message": "missing current"},
            {
                "error": "tunnel_generation_conflict",
                "message": "bad current",
                "current": {"tunnel_id": "a" * 32, "generation": 0},
            },
        ):
            srv_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            srv_sock.bind(("127.0.0.1", 0))
            srv_sock.listen(4)
            port = srv_sock.getsockname()[1]

            def serve_once(p: dict[str, Any] = payload) -> None:
                conn, _ = srv_sock.accept()
                try:
                    _read_http_request(conn)
                    _send_http_json(conn, 409, "Conflict", p, keep_alive=False)
                finally:
                    conn.close()

            th = threading.Thread(target=serve_once, daemon=True)
            th.start()
            c = Client(url=f"http://127.0.0.1:{port}")
            try:
                with self.assertRaises(ValueError):
                    c.rotate_tunnel(TEST_JOB_ID, 8080, "a" * 32, 1)
            finally:
                c.close()
                th.join(timeout=5.0)
                srv_sock.close()


if __name__ == "__main__":
    unittest.main()
