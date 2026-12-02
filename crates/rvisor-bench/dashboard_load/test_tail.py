#!/usr/bin/env python3
"""Tests for tail.py against a deterministic in-process fake output server."""

from __future__ import annotations

import http.server
import json
import os
from pathlib import Path
import signal
import ssl
import subprocess
import sys
import tempfile
import threading
from typing import Any, Callable
import unittest
import unittest.mock
import urllib.parse

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

import tail as tail_mod
from test_chatter_check import format_chatter_line


class _FakeClock:
    """Deterministic monotonic + wall clock for open-loop schedule tests."""

    def __init__(self, start_s: float = 1000.0, start_unix_ms: int = 1_700_000_000_000) -> None:
        self._lock = threading.Lock()
        self.now_s = start_s
        self.unix_ms = start_unix_ms

    def monotonic(self) -> float:
        with self._lock:
            return self.now_s

    def wall_ms(self) -> int:
        with self._lock:
            return self.unix_ms

    def advance(self, seconds: float) -> None:
        with self._lock:
            self.now_s += seconds
            self.unix_ms += int(round(seconds * 1000.0))

    def sleep(self, seconds: float) -> bool:
        self.advance(seconds)
        return False


class _BoundedChatterRing:
    """Explicitly-driven bounded ring mirroring rvisor-worker Console::read."""

    def __init__(
        self,
        ring_bytes: int = 65_536,
        *,
        base_unix_ms: int = 1_700_000_000_000,
    ) -> None:
        self._lock = threading.Lock()
        self.ring_bytes = ring_bytes
        self._buf = bytearray()
        self.end = 0
        self.seq = 0
        self.base_unix_ms = base_unix_ms

    def write_lines(self, count: int, *, tag: str = "tail") -> tuple[int, int]:
        with self._lock:
            before = self.end
            for _ in range(count):
                mono_ns = self.seq * 1_000_000
                unix_ms = self.base_unix_ms + self.seq * 10
                body = f"{tag} payload seq={self.seq} {'x' * ((self.seq * 7) % 29 + 12)}".encode(
                    "ascii"
                )
                line = format_chatter_line(self.seq, self.end, mono_ns, unix_ms, body)
                self.seq += 1
                self.end += len(line)
                self._buf.extend(line)
            if len(self._buf) > self.ring_bytes:
                del self._buf[: len(self._buf) - self.ring_bytes]
            return before, self.end

    @property
    def start(self) -> int:
        with self._lock:
            return self.end - len(self._buf)

    def read(self, offset: int) -> tuple[int, bytes]:
        with self._lock:
            start = self.end - len(self._buf)
            clamped = max(start, min(offset, self.end))
            skip = clamped - start
            return clamped, bytes(self._buf[skip:])


class _FakeOutputServer:
    """In-process HTTP/1.1 keep-alive fake for GET /v1/sandboxes/<id>/output."""

    def __init__(
        self,
        ring: _BoundedChatterRing,
        *,
        job_id: str = "job-0000000000000001",
        api_key: str | None = None,
        on_request: Callable[[int, int], dict[str, Any] | None] | None = None,
        base_path: str = "",
    ) -> None:
        self.ring = ring
        self.job_id = job_id
        self.base_path = base_path
        self.api_key = api_key
        self.on_request = on_request
        self._lock = threading.Lock()
        self.calls: list[dict[str, Any]] = []
        self.connections = 0
        self._server: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    @property
    def url(self) -> str:
        assert self._server is not None
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def __enter__(self) -> _FakeOutputServer:
        parent = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, _fmt: str, *_args: Any) -> None:
                return

            def setup(self) -> None:
                super().setup()
                with parent._lock:
                    parent.connections += 1

            def do_GET(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                expected_path = f"{parent.base_path}/v1/sandboxes/{parent.job_id}/output"
                if parsed.path != expected_path:
                    self._send_text(404, "Not Found", "error=not_found\nmessage=unknown route\n")
                    return

                if parent.api_key is not None:
                    if self.headers.get("Authorization") != f"Bearer {parent.api_key}":
                        self._send_text(
                            401,
                            "Unauthorized",
                            "error=unauthorized\nmessage=invalid bearer key\n",
                        )
                        return

                qs = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                raw_off = qs.get("offset", ["0"])[-1]
                asked = int(raw_off)

                with parent._lock:
                    call_idx = len(parent.calls)
                    parent.calls.append({"path": self.path, "asked": asked})

                action: dict[str, Any] = {}
                if parent.on_request is not None:
                    res = parent.on_request(call_idx, asked)
                    if res is not None:
                        action = res

                if action.get("drop"):
                    self.close_connection = True
                    try:
                        self.connection.close()
                    except OSError:
                        pass
                    return

                if "status" in action:
                    status = int(action["status"])
                    reason = str(action.get("reason", "Error"))
                    body = action.get("body", b"")
                    if isinstance(body, str):
                        body = body.encode("utf-8")
                    ctype = str(action.get("content_type", "text/plain; charset=utf-8"))
                    self._send_bytes(status, reason, ctype, body, {})
                    return

                served, data = parent.ring.read(asked)
                if "served_override" in action:
                    served = int(action["served_override"])
                if "data_override" in action:
                    data = bytes(action["data_override"])

                if action.get("silent_join"):
                    header_served = asked
                    header_next = asked + len(data)
                else:
                    header_served = served
                    header_next = int(action.get("next_override", served + len(data)))

                headers: dict[str, str | None] = {
                    "X-Rvisor-Output-Offset": str(header_served),
                    "X-Rvisor-Output-Next": str(header_next),
                }
                headers.update(action.get("headers_override", {}))
                sent = {k: v for k, v in headers.items() if v is not None}
                if "cut_after" in action:
                    # No Content-Length: the body ends when the connection does, here after a part of it.
                    self.send_response(200, "OK")
                    self.send_header("Content-Type", "application/octet-stream")
                    for k, v in sent.items():
                        self.send_header(k, v)
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.write(data[: int(action["cut_after"])])
                    self.wfile.flush()
                    self.close_connection = True
                    return
                self._send_bytes(200, "OK", "application/octet-stream", data, sent)

            def _send_text(self, status: int, reason: str, text: str) -> None:
                self._send_bytes(
                    status,
                    reason,
                    "text/plain; charset=utf-8",
                    text.encode("utf-8"),
                    {},
                )

            def _send_bytes(
                self,
                status: int,
                reason: str,
                content_type: str,
                body: bytes,
                extra_headers: dict[str, str],
            ) -> None:
                self.send_response(status, reason)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                for k, v in extra_headers.items():
                    self.send_header(k, v)
                self.end_headers()
                if body:
                    self.wfile.write(body)
                self.wfile.flush()

        class _Server(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = _Server(("127.0.0.1", 0), _Handler)
        self._thread = threading.Thread(
            target=self._server.serve_forever,
            kwargs={"poll_interval": 0.02},
            name="fake-output-server",
            daemon=True,
        )
        self._thread.start()
        return self

    def __exit__(self, *_args: Any) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=5.0)


def _tail_env(env_overrides: dict[str, str | None]) -> dict[str, str]:
    env = dict(os.environ)
    for k in ("RVISOR_API_URL", "RVISOR_GATEWAY_URL", "RVISOR_PLATFORM_GATEWAY_URL", "RVISOR_API_KEY", "RVISOR_API_KEY_FILE"):
        env.pop(k, None)
    for k, v in env_overrides.items():
        if v is None:
            env.pop(k, None)
        else:
            env[k] = v
    return env


def _run_tail_cli(
    args: list[str],
    *,
    env_overrides: dict[str, str | None],
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(_THIS_DIR / "tail.py"), *args],
        capture_output=True,
        text=True,
        env=_tail_env(env_overrides),
        check=False,
    )


class OutputTailerTests(unittest.TestCase):
    def test_clean_tail_from_zero_to_known_end(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        clock = _FakeClock()

        def on_req(call_idx: int, _asked: int) -> None:
            if call_idx == 0:
                ring.write_lines(5)
            elif call_idx == 1:
                ring.write_lines(7)
            elif call_idx == 2:
                ring.write_lines(8)
            clock.advance(0.005)

        records: list[dict[str, Any]] = []
        with _FakeOutputServer(ring, on_request=on_req) as srv:
            tailer = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.4,
                interval=0.1,
                on_record=records.append,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            )
            complete = tailer.run()
            self.assertEqual(srv.connections, 1)

        reads = [r for r in records if r["type"] == "read"]
        self.assertEqual(len(reads), 4)
        self.assertEqual(records[-1], complete)
        self.assertTrue(complete["ok"], complete)
        self.assertEqual(complete["polls_sent"], 4)
        self.assertEqual(complete["polls_skipped"], 0)
        self.assertEqual(complete["polls_late"], 0)
        self.assertEqual(complete["failed_by_kind"], {})
        self.assertEqual(complete["bytes"], ring.end)
        self.assertEqual(complete["gaps_told"], {"count": 0, "bytes": 0})
        self.assertEqual(complete["route_violations_total"], 0)
        self.assertEqual(complete["route_violations"], {})
        self.assertEqual(complete["read_latency_ms"]["count"], 4)
        self.assertIsNotNone(complete["read_latency_ms"]["p50"])
        self.assertLessEqual(complete["read_latency_ms"]["p50"], complete["read_latency_ms"]["p99"])
        self.assertLessEqual(complete["read_latency_ms"]["p99"], complete["read_latency_ms"]["max"])
        self.assertTrue(complete["checker"]["ok"])
        self.assertEqual(complete["checker"]["bytes"], ring.end)
        self.assertEqual(complete["checker"]["lines"], 20)
        self.assertEqual(complete["checker"]["gaps"], 0)

        # Verify CLI exits 0 on a clean stream.
        with _FakeOutputServer(ring) as srv:
            res = _run_tail_cli(
                ["job-0000000000000001", "--duration", "0.05", "--interval", "0.05"],
                env_overrides={"RVISOR_API_URL": srv.url},
            )
        self.assertEqual(res.returncode, 0, res.stderr)
        lines = [json.loads(line) for line in res.stdout.strip().splitlines()]
        self.assertEqual(lines[-1]["type"], "complete")
        self.assertTrue(lines[-1]["ok"])
        self.assertEqual(lines[-1]["bytes"], ring.end)
        self.assertEqual(lines[-1]["checker"]["lines"], 20)

    def test_held_back_reader_past_ring_records_exact_gap_and_stays_ok(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=400)
        clock = _FakeClock()
        gap_info: dict[str, int] = {}

        def on_req(call_idx: int, asked: int) -> None:
            if call_idx == 0:
                ring.write_lines(3)
            elif call_idx == 1:
                # Overflow the 400-byte ring well past what poll 0 read.
                ring.write_lines(25)
                gap_info["asked"] = asked
                gap_info["served"] = ring.start
            elif call_idx == 2:
                ring.write_lines(2)
            clock.advance(0.002)

        records: list[dict[str, Any]] = []
        with _FakeOutputServer(ring, on_request=on_req) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.3,
                interval=0.1,
                on_record=records.append,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()

        expected_gap = gap_info["served"] - gap_info["asked"]
        self.assertGreater(expected_gap, 0)
        self.assertTrue(complete["ok"], complete)
        self.assertTrue(complete["checker"]["ok"], complete["checker"])
        self.assertEqual(complete["gaps_told"], {"count": 1, "bytes": expected_gap})
        self.assertEqual(complete["checker"]["gaps"], 1)
        self.assertEqual(complete["checker"]["gap_bytes"], expected_gap)
        self.assertEqual(complete["route_violations_total"], 0)
        self.assertGreater(complete["checker"]["lines"], 3)

        reads = [r for r in records if r["type"] == "read"]
        self.assertEqual(reads[1]["offset_asked"], gap_info["asked"])
        self.assertEqual(reads[1]["offset_served"], gap_info["served"])

    def test_silent_join_reported_by_checker_and_cli_exits_one(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=400)
        clock = _FakeClock()

        def on_req(call_idx: int, _asked: int) -> dict[str, Any] | None:
            if call_idx == 0:
                ring.write_lines(3)
                return None
            if call_idx == 1:
                ring.write_lines(25)
                return {"silent_join": True}
            return None

        with _FakeOutputServer(ring, on_request=on_req) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.2,
                interval=0.1,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()

        self.assertFalse(complete["ok"])
        self.assertFalse(complete["checker"]["ok"])
        self.assertGreater(complete["checker"]["violations_total"], 0)
        self.assertEqual(complete["gaps_told"]["count"], 0)
        self.assertEqual(complete["route_violations_total"], 0)

        # CLI must exit 1 when the server silently joins bytes from a later offset.
        cli_ring = _BoundedChatterRing(ring_bytes=400)
        cli_ring.write_lines(25)

        def on_cli_req(_call_idx: int, _asked: int) -> dict[str, Any]:
            return {"silent_join": True}

        with _FakeOutputServer(cli_ring, on_request=on_cli_req) as srv:
            res = _run_tail_cli(
                ["job-0000000000000001", "--duration", "0.05", "--interval", "0.05"],
                env_overrides={"RVISOR_API_URL": srv.url},
            )
        self.assertEqual(res.returncode, 1, res.stderr)
        lines = [json.loads(line) for line in res.stdout.strip().splitlines()]
        self.assertEqual(lines[-1]["type"], "complete")
        self.assertFalse(lines[-1]["ok"])
        self.assertFalse(lines[-1]["checker"]["ok"])

    def test_next_disagrees_with_served_plus_length_is_route_violation(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        ring.write_lines(4)
        clock = _FakeClock()

        def on_req(call_idx: int, _asked: int) -> dict[str, Any] | None:
            if call_idx == 0:
                return {"next_override": ring.end + 7}
            return None

        with _FakeOutputServer(ring, on_request=on_req) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.1,
                interval=0.1,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()

        self.assertFalse(complete["ok"])
        self.assertGreaterEqual(complete["route_violations_total"], 1)
        self.assertEqual(complete["route_violations"]["next_mismatch"]["count"], 1)
        sample = complete["route_violations"]["next_mismatch"]["samples"][0]
        self.assertEqual(sample["expected_next"], ring.end)
        self.assertEqual(sample["next"], ring.end + 7)
        # Checker itself still checked the bytes fed at offset 0.
        self.assertTrue(complete["checker"]["ok"])

        # CLI must exit 1 on a route violation even when the checker is ok.
        with _FakeOutputServer(ring, on_request=on_req) as srv:
            res = _run_tail_cli(
                ["job-0000000000000001", "--duration", "0.05", "--interval", "0.05"],
                env_overrides={"RVISOR_API_URL": srv.url},
            )
        self.assertEqual(res.returncode, 1, res.stderr)

        # Route violation samples are capped at five per kind.
        clock2 = _FakeClock()

        def always_bad_next(_call_idx: int, asked: int) -> dict[str, Any]:
            return {"next_override": asked + 1}

        with _FakeOutputServer(ring, on_request=always_bad_next) as srv:
            c2 = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.7,
                interval=0.1,
                clock=clock2.monotonic,
                wall_clock_ms=clock2.wall_ms,
                sleep_fn=clock2.sleep,
            ).run()
        self.assertEqual(c2["route_violations"]["next_mismatch"]["count"], 7)
        self.assertEqual(len(c2["route_violations"]["next_mismatch"]["samples"]), 5)

    def _tail(
        self,
        srv: _FakeOutputServer,
        clock: _FakeClock,
        polls: int,
        on_record: Callable[[dict[str, Any]], None] | None = None,
        **kw: Any,
    ) -> dict[str, Any]:
        return tail_mod.OutputTailer(
            "job-0000000000000001",
            url=srv.url,
            duration=0.1 * polls,
            interval=0.1,
            clock=clock.monotonic,
            wall_clock_ms=clock.wall_ms,
            sleep_fn=clock.sleep,
            **kw,
        ).run(on_record=on_record)

    def test_reader_continues_from_what_it_fed_whatever_next_says(self) -> None:
        for name, first in (
            ("next far ahead", lambda end: {"next_override": end + 500}),
            ("next behind", lambda end: {"next_override": 0}),
            ("body cut after part of it", lambda end: {"cut_after": end // 3}),
        ):
            with self.subTest(name):
                ring = _BoundedChatterRing(ring_bytes=65_536)
                ring.write_lines(6)
                first_end = ring.end
                fed_by_first = first_end // 3 if name.startswith("body") else first_end

                def on_req(call_idx: int, _asked: int) -> dict[str, Any] | None:
                    if call_idx == 0:
                        return first(first_end)
                    if call_idx == 1:
                        ring.write_lines(3)
                    return None

                with _FakeOutputServer(ring, on_request=on_req) as srv:
                    complete = self._tail(srv, _FakeClock(), 3)
                    asked = [c["asked"] for c in srv.calls]
                self.assertEqual(asked[:3], [0, fed_by_first, ring.end])
                self.assertTrue(complete["checker"]["ok"], complete["checker"])
                self.assertEqual(complete["bytes"], ring.end)
                self.assertEqual(complete["checker"]["bytes"], ring.end)
                self.assertEqual(complete["route_violations"]["next_mismatch"]["count"], 1)

    def test_offset_headers_missing_or_not_numbers(self) -> None:
        key = "rv-tail-key-0123456789"
        long_value = "x\ty" * 100
        cases = (
            ("offset not a number", {"X-Rvisor-Output-Offset": f"oops {key}"}, ("invalid_offset_header",)),
            ("offset missing", {"X-Rvisor-Output-Offset": None}, ("invalid_offset_header",)),
            ("offset long", {"X-Rvisor-Output-Offset": long_value}, ("invalid_offset_header",)),
            ("next not a number", {"X-Rvisor-Output-Next": f"-1 {key}"}, ("invalid_next_header",)),
            ("next missing", {"X-Rvisor-Output-Next": None}, ("invalid_next_header",)),
            ("next long", {"X-Rvisor-Output-Next": long_value}, ("invalid_next_header",)),
            (
                "both missing",
                {"X-Rvisor-Output-Offset": None, "X-Rvisor-Output-Next": None},
                ("invalid_offset_header", "invalid_next_header"),
            ),
        )
        for name, override, kinds in cases:
            with self.subTest(name):
                ring = _BoundedChatterRing(ring_bytes=65_536)
                ring.write_lines(5)

                def on_req(call_idx: int, _asked: int) -> dict[str, Any] | None:
                    return {"headers_override": override} if call_idx == 0 else None

                records: list[dict[str, Any]] = []
                with _FakeOutputServer(ring, api_key=key, on_request=on_req) as srv:
                    complete = self._tail(srv, _FakeClock(), 2, on_record=records.append, api_key=key)
                    asked = [c["asked"] for c in srv.calls]
                # Bytes that cannot be placed are asked for again and not counted; bytes that can are not.
                unplaced = "invalid_offset_header" in kinds
                self.assertEqual(asked[:2], [0, 0] if unplaced else [0, ring.end])
                reads = [r for r in records if r["type"] == "read"]
                self.assertEqual(reads[0]["bytes"], 0 if unplaced else ring.end)
                self.assertEqual(sum(r["bytes"] for r in reads), complete["bytes"])
                self.assertEqual(sorted(complete["route_violations"]), sorted(kinds))
                for kind in kinds:
                    violation = complete["route_violations"][kind]
                    self.assertEqual(violation["count"], 1)
                    value = violation["samples"][0]["value"]
                    if value is not None:
                        self.assertLessEqual(len(value), 64)
                        self.assertTrue(value.isprintable(), value)
                self.assertFalse(complete["ok"])
                self.assertTrue(complete["checker"]["ok"], complete["checker"])
                self.assertEqual(complete["bytes"], ring.end)
                self.assertEqual(complete["checker"]["bytes"], ring.end)
                self.assertNotIn(key, json.dumps(complete))

    def test_read_latency_percentiles_are_nearest_rank(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        ring.write_lines(2)
        clock = _FakeClock()

        def on_req(call_idx: int, _asked: int) -> dict[str, Any] | None:
            clock.advance(0.001 * (200 - call_idx))
            return None

        with _FakeOutputServer(ring, on_request=on_req) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=200.0,
                interval=1.0,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()
        lat = complete["read_latency_ms"]
        self.assertEqual(lat["count"], 200)
        self.assertAlmostEqual(lat["p50"], 100.0, places=3)
        self.assertAlmostEqual(lat["p99"], 198.0, places=3)
        self.assertAlmostEqual(lat["max"], 200.0, places=3)

    def test_api_url_that_could_hold_a_credential_is_refused_and_never_echoed(self) -> None:
        urls = (
            "http://user:hunter2pass@127.0.0.1:9",
            "ftp://user:hunter2pass@127.0.0.1",
            "user:hunter2pass@127.0.0.1:9",
            "http://user:hunter2pass",
            "http://user:hunter2pass%40127.0.0.1:8080",
            "http://[::1]:hunter2pass",
            "http://127.0.0.1:9/?key=hunter2pass",
            "http://127.0.0.1:9/#hunter2pass",
            "http://@127.0.0.1:9",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://my hunter2pass host:80",
            "http://my\x01hunter2pass:80",
            "http://127.0.0.1:9/hunter2pass path",
            "http://127.0.0.1:9/hunter2pass\tpath",
            "http://127.0.0.1:9/hunter2pass\x7fpath",
            "http://127.0.0.1:9/a\nb",
            "http://127.0.0.1:9/a\x00b",
            "http://:8080",
            "http:///hunter2pass",
        )
        for url in urls:
            with self.subTest(url):
                with self.assertRaises(ValueError) as ctx:
                    tail_mod.resolve_api_url(url)
                self.assertNotIn("hunter2pass", str(ctx.exception))
                self.assertNotIn("127.0.0.1", str(ctx.exception))
        for url in urls[:4]:
            with self.subTest(f"cli {url}"):
                res = _run_tail_cli(
                    ["job-0000000000000001", "--duration", "0.05", "--interval", "0.05"],
                    env_overrides={"RVISOR_API_URL": url},
                )
                self.assertEqual(res.returncode, 2, res.stderr)
                self.assertNotIn("hunter2pass", res.stderr + res.stdout)
        for url in ("http://127.0.0.1:9", "https://example.test/base/", "HTTP://[::1]:8080"):
            self.assertEqual(tail_mod.resolve_api_url(url), url)
        # Each of the three variables is read, in order, and `--url` wins over all of them.
        keys = tail_mod.ENV_API_URL_KEYS
        self.assertEqual(len(keys), 3)
        for i, key in enumerate(keys):
            env = {k: f"http://127.0.0.1:{9 + j}" for j, k in enumerate(keys) if j >= i}
            self.assertEqual(tail_mod.resolve_api_url(None, env), f"http://127.0.0.1:{9 + i}", key)
            self.assertEqual(tail_mod.resolve_api_url("http://127.0.0.1:1", env), "http://127.0.0.1:1")
        res = _run_tail_cli(
            ["job-0000000000000001", "--url", "http://my hunter2pass host:80", "--duration", "0.05", "--interval", "0.05"],
            env_overrides={},
        )
        self.assertEqual(res.returncode, 2, res.stderr)
        self.assertNotIn("hunter2pass", res.stderr + res.stdout)

    def test_transport_error_text_keeps_nothing_the_exception_says(self) -> None:
        import errno
        import http.client

        cases = (
            (
                ssl.SSLCertVerificationError(
                    1, "certificate verify failed: certificate is not valid for 'hunter2pass.internal'"
                ),
                "os_error",
                "SSLCertVerificationError",
            ),
            (
                http.client.InvalidURL("URL can't contain control characters. '/hunter2pass path'"),
                "http_error",
                "InvalidURL",
            ),
            (ConnectionRefusedError(errno.ECONNREFUSED, "refused by hunter2pass"), "connection_refused", "ConnectionRefusedError: ECONNREFUSED"),
            (OSError(errno.EHOSTUNREACH, "no route to hunter2pass"), "os_error", "OSError: EHOSTUNREACH"),
            (TimeoutError("timed out reading hunter2pass"), "timeout", "TimeoutError"),
            (ValueError("hunter2pass"), "transport_error", "ValueError"),
        )
        for exc, kind, text in cases:
            with self.subTest(type(exc).__name__):
                got_kind, got_text = tail_mod.format_transport_error(exc)
                self.assertEqual(got_kind, kind)
                self.assertNotIn("hunter2pass", got_text)
                self.assertTrue(got_text.startswith(text), got_text)

        # A read that cannot connect is a record with that text, not a traceback.
        ring = _BoundedChatterRing(ring_bytes=65_536)
        with _FakeOutputServer(ring) as srv:
            closed_url = srv.url
        records: list[dict[str, Any]] = []
        complete = tail_mod.OutputTailer(
            "job-0000000000000001", url=closed_url, duration=0.1, interval=0.1, timeout=2.0
        ).run(on_record=records.append)
        reads = [r for r in records if r["type"] == "read"]
        self.assertEqual([r["error_kind"] for r in reads], ["connection_refused"] * len(reads))
        self.assertTrue(reads and all(r["error"] == "ConnectionRefusedError: ECONNREFUSED" for r in reads), reads)
        self.assertEqual(complete["failed_by_kind"], {"connection_refused": len(reads)})

        # So is a connection that cannot even be set up.
        records.clear()
        with unittest.mock.patch.object(
            tail_mod, "_NoDelayHTTPConnection", side_effect=http.client.InvalidURL("hunter2pass")
        ):
            tail_mod.OutputTailer("job-0000000000000001", url="http://127.0.0.1:9", duration=0.1, interval=0.1).run(
                on_record=records.append
            )
        reads = [r for r in records if r["type"] == "read"]
        self.assertTrue(reads and all(r["error"] == "InvalidURL" for r in reads), reads)

    def test_requests_go_under_the_base_path_of_the_url(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        ring.write_lines(3)
        with _FakeOutputServer(ring, base_path="/base") as srv:
            clock = _FakeClock()
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url + "/base/",
                duration=0.2,
                interval=0.1,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()
            paths = [c["path"] for c in srv.calls]
        self.assertEqual(complete["failed_by_kind"], {})
        self.assertEqual(complete["bytes"], ring.end)
        self.assertTrue(paths and all(p.startswith("/base/v1/sandboxes/job-0000000000000001/output?offset=") for p in paths), paths)

    def test_a_signal_after_the_end_record_does_not_change_the_exit_status(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        ring.write_lines(3)
        for sig in (signal.SIGINT, signal.SIGTERM):
            self.addCleanup(signal.signal, sig, signal.getsignal(sig))
        real_run = tail_mod.OutputTailer.run

        def run_then_signal(self_: Any, *args: Any, **kw: Any) -> dict[str, Any]:
            complete = real_run(self_, *args, **kw)
            os.kill(os.getpid(), signal.SIGINT)
            return complete

        with tempfile.TemporaryDirectory(prefix="rvisor-tail-test-") as td, _FakeOutputServer(ring) as srv:
            out = Path(td) / "tail.jsonl"
            with unittest.mock.patch.dict(os.environ, _tail_env({}), clear=True), unittest.mock.patch.object(
                tail_mod.OutputTailer, "run", run_then_signal
            ):
                status = tail_mod.main(
                    ["job-0000000000000001", "--url", srv.url, "--duration", "0.1", "--interval", "0.05", "--out", str(out)]
                )
            last = json.loads(out.read_text(encoding="utf-8").strip().splitlines()[-1])
        self.assertFalse(last["interrupted"])
        self.assertEqual(status, 0, last)

    def test_main_puts_the_signal_handlers_back(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        ring.write_lines(3)
        before = {sig: signal.getsignal(sig) for sig in (signal.SIGINT, signal.SIGTERM)}
        for sig, prev in before.items():
            self.addCleanup(signal.signal, sig, prev)
        with tempfile.TemporaryDirectory(prefix="rvisor-tail-test-") as td, _FakeOutputServer(ring) as srv:
            out = Path(td) / "tail.jsonl"
            with unittest.mock.patch.dict(os.environ, _tail_env({}), clear=True):
                status = tail_mod.main(
                    ["job-0000000000000001", "--url", srv.url, "--duration", "0.1", "--interval", "0.05", "--out", str(out)]
                )
            last = json.loads(out.read_text(encoding="utf-8").strip().splitlines()[-1])
        self.assertEqual(status, 0, last)
        self.assertFalse(last["interrupted"])
        self.assertEqual({sig: signal.getsignal(sig) for sig in before}, before)

    def test_a_signal_ends_the_run_with_its_record_and_the_shell_status(self) -> None:
        for sig, status in ((signal.SIGINT, 130), (signal.SIGTERM, 143)):
            with self.subTest(sig.name):
                ring = _BoundedChatterRing(ring_bytes=65_536)
                ring.write_lines(3)
                seen = threading.Event()

                def on_req(_call_idx: int, _asked: int) -> dict[str, Any] | None:
                    seen.set()
                    return None

                with _FakeOutputServer(ring, on_request=on_req) as srv:
                    proc = subprocess.Popen(
                        [sys.executable, str(_THIS_DIR / "tail.py"), "job-0000000000000001", "--duration", "600", "--interval", "0.05"],
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        env=_tail_env({"RVISOR_API_URL": srv.url}),
                    )
                    try:
                        self.assertTrue(seen.wait(30), "the reader never asked")
                        proc.send_signal(sig)
                        out, err = proc.communicate(timeout=30)
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                            proc.communicate()
                self.assertEqual(proc.returncode, status, err)
                last = json.loads(out.strip().splitlines()[-1])
                self.assertEqual(last["type"], "complete")
                self.assertTrue(last["interrupted"])

    def test_served_before_asked_is_route_violation_and_feeds_bytes(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        _, end0 = ring.write_lines(4)
        clock = _FakeClock()

        def on_req(call_idx: int, asked: int) -> dict[str, Any] | None:
            if call_idx == 1:
                # Serve from offset 0 even though the reader asked for end0.
                _, data = ring.read(0)
                return {"served_override": 0, "data_override": data, "next_override": len(data)}
            return None

        with _FakeOutputServer(ring, on_request=on_req) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.2,
                interval=0.1,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()

        self.assertFalse(complete["ok"])
        self.assertEqual(complete["route_violations"]["served_before_asked"]["count"], 1)
        sample = complete["route_violations"]["served_before_asked"]["samples"][0]
        self.assertEqual(sample["asked"], end0)
        self.assertEqual(sample["served"], 0)
        # Bytes were still fed as labelled, so the checker saw the duplicate run as step_backwards.
        self.assertFalse(complete["checker"]["ok"])
        self.assertEqual(complete["checker"]["violations"]["step_backwards"]["count"], 1)
        self.assertEqual(complete["checker"]["bytes"], 2 * end0)

    def test_503_and_dropped_connection_recorded_and_reconnect_cleanly(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        clock = _FakeClock()
        marks: dict[str, int] = {}

        def on_req(call_idx: int, _asked: int) -> dict[str, Any] | None:
            if call_idx == 0:
                _, marks["a"] = ring.write_lines(4)
                return None
            if call_idx == 1:
                _, marks["b"] = ring.write_lines(4)
                return {
                    "status": 503,
                    "reason": "Service Unavailable",
                    "body": "error=worker_unavailable\nmessage=worker busy\n",
                }
            if call_idx == 2:
                return None
            if call_idx == 3:
                _, marks["c"] = ring.write_lines(4)
                return {"drop": True}
            return None

        records: list[dict[str, Any]] = []
        with _FakeOutputServer(ring, on_request=on_req) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.5,
                interval=0.1,
                on_record=records.append,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()
            self.assertGreaterEqual(srv.connections, 2)

        reads = [r for r in records if r["type"] == "read"]
        self.assertEqual(len(reads), 5)
        self.assertTrue(complete["ok"], complete)
        self.assertTrue(complete["checker"]["ok"], complete["checker"])
        self.assertEqual(complete["bytes"], marks["c"])
        self.assertEqual(complete["checker"]["bytes"], marks["c"])
        self.assertEqual(complete["checker"]["lines"], 12)
        self.assertEqual(complete["failed_by_kind"], {"connection_closed": 1, "http_503": 1})

        # Failed polls must not advance the offset asked on the next poll.
        self.assertEqual(reads[1]["status"], 503)
        self.assertEqual(reads[1]["error_kind"], "http_503")
        self.assertIn("worker_unavailable", reads[1]["error"])
        self.assertEqual(reads[1]["offset_asked"], marks["a"])
        self.assertEqual(reads[2]["status"], 200)
        self.assertEqual(reads[2]["offset_asked"], marks["a"])
        self.assertEqual(reads[2]["offset_served"], marks["a"])

        self.assertEqual(reads[3]["status"], 0)
        self.assertEqual(reads[3]["error_kind"], "connection_closed")
        self.assertEqual(reads[3]["offset_asked"], marks["b"])
        self.assertEqual(reads[4]["status"], 200)
        self.assertEqual(reads[4]["offset_asked"], marks["b"])
        self.assertEqual(reads[4]["offset_served"], marks["b"])

    def test_api_key_never_appears_in_any_record_or_output(self) -> None:
        secret = "rvisor-secret-api-key-987654321"
        ring = _BoundedChatterRing(ring_bytes=65_536)
        ring.write_lines(3)
        clock = _FakeClock()

        def on_req(call_idx: int, _asked: int) -> dict[str, Any] | None:
            if call_idx == 0:
                # Server deliberately echoes the key and bad control chars in an error body.
                return {
                    "status": 503,
                    "reason": "Service Unavailable",
                    "body": f"error=bad code! {secret}\nmessage=failed with {secret}\x07\x01\n",
                }
            return None

        records: list[dict[str, Any]] = []
        with _FakeOutputServer(ring, api_key=secret, on_request=on_req) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                api_key=secret,
                duration=0.2,
                interval=0.1,
                on_record=records.append,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()

        self.assertTrue(complete["ok"], complete)
        serialized = "\n".join(json.dumps(r) for r in records)
        self.assertNotIn(secret, serialized)
        # Invalid code shape must be rejected and control chars filtered out.
        err_text = records[0]["error"]
        self.assertTrue(err_text.startswith("HTTP 503: "), err_text)
        self.assertNotIn("\x07", err_text)
        self.assertNotIn("\x01", err_text)

        # Also test CLI with RVISOR_API_KEY_FILE in a fresh temp directory.
        with tempfile.TemporaryDirectory() as tmpdir:
            key_path = os.path.join(tmpdir, "api.key")
            out_path = os.path.join(tmpdir, "tail.jsonl")
            with open(key_path, "w", encoding="utf-8") as fh:
                fh.write(f"{secret}\n")

            with _FakeOutputServer(ring, api_key=secret) as srv:
                res = _run_tail_cli(
                    ["job-0000000000000001", "--duration", "0.05", "--interval", "0.05", "--out", out_path],
                    env_overrides={
                        "RVISOR_API_URL": srv.url,
                        "RVISOR_API_KEY_FILE": key_path,
                    },
                )
            self.assertEqual(res.returncode, 0, res.stderr)
            out_text = Path(out_path).read_text(encoding="utf-8")
            self.assertNotIn(secret, out_text)
            self.assertNotIn(secret, res.stdout)
            self.assertNotIn(secret, res.stderr)

    def test_open_loop_schedule_records_lateness_with_fake_clock(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        ring.write_lines(2)
        clock = _FakeClock(start_s=500.0)

        def on_req(call_idx: int, _asked: int) -> None:
            if call_idx == 0:
                clock.advance(0.25)
            else:
                clock.advance(0.01)

        records: list[dict[str, Any]] = []
        with _FakeOutputServer(ring, on_request=on_req) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.5,
                interval=0.1,
                on_record=records.append,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()

        reads = [r for r in records if r["type"] == "read"]
        self.assertEqual(len(reads), 5)
        self.assertEqual(complete["polls_sent"], 5)
        self.assertEqual(complete["polls_late"], 2)
        self.assertEqual(complete["polls_skipped"], 0)

        # Poll 0: intended 500.0, actual 500.0, done 500.25.
        self.assertFalse(reads[0]["late"])
        self.assertAlmostEqual(reads[0]["lateness_s"], 0.0, places=6)
        self.assertAlmostEqual(reads[0]["actual_latency_s"], 0.25, places=6)
        self.assertAlmostEqual(reads[0]["intended_latency_s"], 0.25, places=6)

        # Poll 1: intended 500.1, actual 500.25 (late by 0.15s), done 500.26.
        self.assertTrue(reads[1]["late"])
        self.assertAlmostEqual(reads[1]["intended_send_s"], 500.1, places=6)
        self.assertAlmostEqual(reads[1]["actual_send_s"], 500.25, places=6)
        self.assertAlmostEqual(reads[1]["lateness_s"], 0.15, places=6)
        self.assertAlmostEqual(reads[1]["actual_latency_s"], 0.01, places=6)
        self.assertAlmostEqual(reads[1]["intended_latency_s"], 0.16, places=6)

        # Poll 2: intended 500.2, actual 500.26 (late by 0.06s), done 500.27.
        self.assertTrue(reads[2]["late"])
        self.assertAlmostEqual(reads[2]["lateness_s"], 0.06, places=6)

        # Polls 3 and 4 catch back up to the original 500.3 and 500.4 schedule.
        self.assertFalse(reads[3]["late"])
        self.assertAlmostEqual(reads[3]["actual_send_s"], 500.3, places=6)
        self.assertFalse(reads[4]["late"])
        self.assertAlmostEqual(reads[4]["actual_send_s"], 500.4, places=6)

    def test_open_loop_schedule_event_held_answer_makes_next_poll_late(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        ring.write_lines(2)
        clock = _FakeClock(start_s=700.0)
        poll0_entered = threading.Event()
        release_poll0 = threading.Event()
        stop_event = threading.Event()
        records: list[dict[str, Any]] = []

        def on_req(call_idx: int, _asked: int) -> None:
            if call_idx == 0:
                poll0_entered.set()
                release_poll0.wait(timeout=10.0)
            else:
                clock.advance(0.01)

        def on_record(rec: dict[str, Any]) -> None:
            records.append(rec)
            if rec["type"] == "read" and rec["poll"] >= 1:
                stop_event.set()

        interval = 0.1
        with _FakeOutputServer(ring, on_request=on_req) as srv:
            result_box: list[dict[str, Any]] = []
            tailer = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=1.0,
                interval=interval,
                on_record=on_record,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
                stop_event=stop_event,
            )
            t = threading.Thread(target=lambda: result_box.append(tailer.run()), daemon=True)
            t.start()
            self.assertTrue(poll0_entered.wait(timeout=10.0))
            clock.advance(0.17)
            release_poll0.set()
            t.join(timeout=10.0)
            self.assertFalse(t.is_alive())

        reads = [r for r in records if r["type"] == "read"]
        self.assertEqual(len(reads), 2)
        self.assertAlmostEqual(reads[1]["intended_send_s"] - reads[0]["intended_send_s"], interval, places=6)
        self.assertTrue(reads[1]["late"])
        self.assertAlmostEqual(reads[1]["lateness_s"], 0.07, places=6)
        self.assertAlmostEqual(reads[1]["actual_latency_s"], 0.01, places=6)
        self.assertAlmostEqual(reads[1]["intended_latency_s"], 0.08, places=6)
        self.assertEqual(result_box[0]["polls_late"], 1)

    def test_stall_after_skips_polls_and_counts_them_not_as_late(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=400)
        clock = _FakeClock(start_s=200.0)

        def on_req(call_idx: int, _asked: int) -> None:
            if call_idx == 0:
                ring.write_lines(2)
            elif call_idx == 1:
                ring.write_lines(2)
            elif call_idx == 2:
                # First poll after the stall: ring has moved past the reader.
                ring.write_lines(25)
            clock.advance(0.002)

        records: list[dict[str, Any]] = []
        with _FakeOutputServer(ring, on_request=on_req) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=1.0,
                interval=0.1,
                stall_after=0.2,
                stall_for=0.5,
                on_record=records.append,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()

        reads = [r for r in records if r["type"] == "read"]
        self.assertEqual([r["poll"] for r in reads], [0, 1, 7, 8, 9])
        self.assertEqual(complete["polls_sent"], 5)
        self.assertEqual(complete["polls_skipped"], 5)
        self.assertEqual(complete["polls_late"], 0)
        self.assertTrue(all(not r["late"] for r in reads))
        self.assertEqual(complete["gaps_told"]["count"], 1)
        self.assertTrue(complete["ok"], complete)

        # If a slow pre-stall poll finishes inside the stall window, post-stall polls still run.
        ring2 = _BoundedChatterRing(ring_bytes=65_536)
        ring2.write_lines(2)
        clock2 = _FakeClock(start_s=300.0)

        def on_req_slow(call_idx: int, _asked: int) -> None:
            if call_idx == 0:
                clock2.advance(0.25)

        records2: list[dict[str, Any]] = []
        with _FakeOutputServer(ring2, on_request=on_req_slow) as srv:
            complete2 = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.7,
                interval=0.1,
                stall_after=0.2,
                stall_for=0.3,
                on_record=records2.append,
                clock=clock2.monotonic,
                wall_clock_ms=clock2.wall_ms,
                sleep_fn=clock2.sleep,
            ).run()

        reads2 = [r for r in records2 if r["type"] == "read"]
        self.assertEqual([r["poll"] for r in reads2], [0, 5, 6])
        self.assertEqual(complete2["polls_skipped"], 4)
        self.assertEqual(complete2["polls_late"], 0)

    def test_from_offset_midstream_attach_and_usage_errors(self) -> None:
        ring = _BoundedChatterRing(ring_bytes=65_536)
        ring.write_lines(10)
        clock = _FakeClock()

        # Attach mid-line inside the stream.
        mid_offset = 17
        with _FakeOutputServer(ring) as srv:
            complete = tail_mod.OutputTailer(
                "job-0000000000000001",
                url=srv.url,
                duration=0.1,
                interval=0.1,
                from_offset=mid_offset,
                clock=clock.monotonic,
                wall_clock_ms=clock.wall_ms,
                sleep_fn=clock.sleep,
            ).run()

        self.assertTrue(complete["ok"], complete)
        self.assertEqual(complete["checker"]["lines"], 9)
        self.assertGreater(complete["checker"]["discarded_partial_bytes"], 0)

        # CLI usage errors exit 2.
        for bad_args, env in (
            (["bad-id", "--duration", "0.1"], {"RVISOR_API_URL": "http://127.0.0.1:1"}),
            (["job-0000000000000001", "--stall-after", "1.0"], {"RVISOR_API_URL": "http://127.0.0.1:1"}),
            (["job-0000000000000001", "--stall-for", "1.0"], {"RVISOR_API_URL": "http://127.0.0.1:1"}),
            (["job-0000000000000001", "--from-offset", "-1"], {"RVISOR_API_URL": "http://127.0.0.1:1"}),
            (["job-0000000000000001", "--duration", "0.1"], {}),
        ):
            res = _run_tail_cli(bad_args, env_overrides=env)
            self.assertEqual(res.returncode, 2, (bad_args, res.stderr))


if __name__ == "__main__":
    unittest.main()
