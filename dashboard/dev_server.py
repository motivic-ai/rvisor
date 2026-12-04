#!/usr/bin/env python3
"""Static server + read-only API proxy / synthetic data server for the rvisor dashboard.

Standard library only (Python 3.10+). Serves the built app from `dashboard/dist/` and either:
  (a) forwards GET/HEAD `/v1/*` to `RVISOR_API_URL` with `Authorization: Bearer`
      from `RVISOR_API_KEY` or `RVISOR_API_KEY_FILE` (for production / native CLI use,
      prefer `rvisor local dashboard` in `crates/rvisor`), or
  (b) with `--synthetic N --churn R` serves deterministic generated responses in
      the JSON shapes emitted by `rvisor-infra-api`'s `/v1/*` routes.
"""

from __future__ import annotations

import argparse
import http.client
import os
import sys
import time
import urllib.parse
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from synthetic import (
    EXIT_REASONS,
    PREEMPTION_OUTCOMES,
    RUNTIMES,
    TIERS,
    SyntheticDataset,
    _error_json,
    _format_job_id,
    _format_worker_id,
    _json_bytes,
    _parse_job_id,
)

DASHBOARD_DIR = Path(__file__).resolve().parent
DIST_DIR = DASHBOARD_DIR / "dist"
DEFAULT_MAX_UPSTREAM_BYTES = 64 * 1024 * 1024
DEFAULT_UPSTREAM_DEADLINE_SECONDS = 30.0
UPSTREAM_READ_CHUNK_BYTES = 65536

ALLOWED_STATIC_EXTENSIONS = {
    ".html": "text/html; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".js": "application/javascript; charset=utf-8",
    ".mjs": "application/javascript; charset=utf-8",
    ".json": "application/json; charset=utf-8",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".ico": "image/x-icon",
    ".woff2": "font/woff2",
    ".txt": "text/plain; charset=utf-8",
}

DISALLOWED_FILENAMES = frozenset(
    {
        "package.json",
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "tsconfig.json",
        "vite.config.ts",
        "dev_server.py",
        "synthetic.py",
        "test_dev_server.py",
        "test_job_ids.py",
    }
)

MISSING_DIST_MESSAGE = (
    b"Dashboard build directory (dashboard/dist) is missing. "
    b"Run `npm run build` in dashboard/ first.\n"
)


def load_api_key(
    env_key: str | None = None,
    key_file: str | None = None,
) -> str | None:
    """Resolve bearer key from explicit arg / env var or key file; never logs it."""
    if env_key is None:
        env_key = os.environ.get("RVISOR_API_KEY")
    if env_key is not None and env_key.strip():
        return env_key.strip()

    if key_file is None:
        key_file = os.environ.get("RVISOR_API_KEY_FILE")
    if key_file:
        text = Path(key_file).read_text(encoding="utf-8").strip()
        if text:
            return text
    return None


class _UpstreamTooLargeError(Exception):
    pass


class _UpstreamTimeoutError(Exception):
    pass


def parse_api_url(api_url: str) -> urllib.parse.SplitResult:
    raw = api_url.strip()
    if not raw:
        raise ValueError("RVISOR_API_URL is empty")
    parsed = urllib.parse.urlsplit(raw)
    if parsed.scheme.lower() not in ("http", "https"):
        raise ValueError(f"unsupported RVISOR_API_URL scheme: {parsed.scheme or '(none)'}")
    if not parsed.hostname:
        raise ValueError("RVISOR_API_URL must include a host")
    try:
        _ = parsed.port
    except ValueError as exc:
        raise ValueError("RVISOR_API_URL has an invalid port") from exc
    if parsed.query or parsed.fragment:
        raise ValueError("RVISOR_API_URL must not include a query or fragment")
    return parsed


def _read_bounded_body(
    conn: http.client.HTTPConnection,
    resp: http.client.HTTPResponse,
    *,
    max_bytes: int,
    deadline: float,
) -> bytes:
    content_length = resp.getheader("Content-Length")
    if content_length is not None:
        try:
            if int(content_length) > max_bytes:
                raise _UpstreamTooLargeError()
        except ValueError:
            pass

    chunks: list[bytes] = []
    total = 0
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise _UpstreamTimeoutError()
        if conn.sock is not None:
            conn.sock.settimeout(remaining)
        to_read = min(UPSTREAM_READ_CHUNK_BYTES, max_bytes - total + 1)
        try:
            chunk = resp.read1(to_read)
        except TimeoutError as exc:
            raise _UpstreamTimeoutError() from exc
        if not chunk:
            break
        total += len(chunk)
        if total > max_bytes:
            raise _UpstreamTooLargeError()
        chunks.append(chunk)
    return b"".join(chunks)


def _has_control_chars(value: str) -> bool:
    return any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value)


class DashboardServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(
        self,
        server_address: tuple[str, int],
        *,
        static_dir: Path = DIST_DIR,
        api_url: str | None = None,
        internal_url: str | None = None,
        api_key: str | None = None,
        synthetic: SyntheticDataset | None = None,
        quiet: bool = False,
        max_upstream_bytes: int = DEFAULT_MAX_UPSTREAM_BYTES,
        upstream_deadline_seconds: float = DEFAULT_UPSTREAM_DEADLINE_SECONDS,
    ) -> None:
        if max_upstream_bytes <= 0:
            raise ValueError("max_upstream_bytes must be > 0")
        if upstream_deadline_seconds <= 0:
            raise ValueError("upstream_deadline_seconds must be > 0")
        self.static_dir = static_dir.resolve()
        self.api_parsed = parse_api_url(api_url) if api_url is not None else None
        self.api_url = api_url.strip().rstrip("/") if api_url is not None else None
        self.internal_parsed = parse_api_url(internal_url) if internal_url is not None else None
        self.internal_url = internal_url.strip().rstrip("/") if internal_url is not None else None
        self.api_key = api_key
        self.synthetic = synthetic
        self.quiet = quiet
        self.max_upstream_bytes = max_upstream_bytes
        self.upstream_deadline_seconds = float(upstream_deadline_seconds)
        super().__init__(server_address, DashboardRequestHandler)


class DashboardRequestHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server: DashboardServer

    def log_message(self, format: str, *args: object) -> None:
        if self.server.quiet:
            return
        sys.stderr.write(f"[dashboard] {self.command} {self.path.split('?', 1)[0]}\n")

    def _send_bytes(
        self,
        status: int,
        content_type: str,
        body: bytes,
        *,
        head_only: bool = False,
        extra_headers: dict[str, str] | None = None,
    ) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        self.end_headers()
        if not head_only and body:
            self.wfile.write(body)

    def _reject_method(self) -> None:
        self.close_connection = True
        body = _error_json("method_not_allowed", "dashboard server is read-only; use GET or HEAD")
        self._send_bytes(
            HTTPStatus.METHOD_NOT_ALLOWED,
            "application/json",
            body,
            extra_headers={"Allow": "GET, HEAD", "Connection": "close"},
        )

    def __getattr__(self, name: str) -> object:
        if name.startswith("do_"):
            return self._reject_method
        raise AttributeError(name)

    def do_HEAD(self) -> None:
        self._handle_read(head_only=True)

    def do_GET(self) -> None:
        self._handle_read(head_only=False)

    @staticmethod
    def _is_valid_api_path(raw_path: str, decoded_path: str) -> bool:
        if "\\" in decoded_path:
            return False
        if "%2f" in raw_path.lower() or "%2f" in decoded_path.lower():
            return False
        if any(seg in (".", "..") for seg in decoded_path.split("/")):
            return False
        return True

    def _handle_read(self, *, head_only: bool) -> None:
        parsed = urllib.parse.urlsplit(self.path)
        raw_path = parsed.path
        decoded_path = urllib.parse.unquote(raw_path)
        is_api = (
            decoded_path == "/v1"
            or decoded_path.startswith("/v1/")
            or decoded_path == "/internal/v1"
            or decoded_path.startswith("/internal/v1/")
        )

        if _has_control_chars(decoded_path) or _has_control_chars(parsed.query):
            if is_api:
                self._send_bytes(
                    400,
                    "application/json",
                    _error_json("bad_request", "invalid request path"),
                    head_only=head_only,
                )
            else:
                self._send_bytes(
                    400,
                    "text/plain; charset=utf-8",
                    b"bad path",
                    head_only=head_only,
                )
            return

        if is_api:
            if not self._is_valid_api_path(raw_path, decoded_path):
                self._send_bytes(
                    400,
                    "application/json",
                    _error_json("bad_request", "invalid API request path"),
                    head_only=head_only,
                )
                return
            if self.server.synthetic is not None:
                self._handle_synthetic_api(decoded_path, parsed.query, head_only=head_only)
            else:
                self._handle_proxy_api(decoded_path, parsed.query, head_only=head_only)
            return
        self._handle_static(decoded_path, head_only=head_only)

    def _handle_synthetic_api(self, path: str, query: str, *, head_only: bool) -> None:
        ds = self.server.synthetic
        assert ds is not None
        if path == "/v1/sandboxes":
            params = urllib.parse.parse_qs(query, keep_blank_values=False)
            raw_limit = params.get("limit", [None])[0]
            limit: int | None = None
            if raw_limit is not None:
                try:
                    limit = int(raw_limit)
                except ValueError:
                    self._send_bytes(
                        400,
                        "application/json",
                        _error_json("invalid_request", "invalid limit query parameter"),
                        head_only=head_only,
                    )
                    return
                if limit <= 0:
                    self._send_bytes(
                        400,
                        "application/json",
                        _error_json("invalid_request", "limit must be > 0"),
                        head_only=head_only,
                    )
                    return
            cursor = params.get("cursor", [None])[0]
            state_filter = params.get("state", [None])[0]
            body = ds.render_sandboxes_json(
                limit=limit, cursor=cursor, state_filter=state_filter
            )
            self._send_bytes(200, "application/json", body, head_only=head_only)
            return
        if path.startswith("/v1/sandboxes/"):
            id_str = path[len("/v1/sandboxes/") :]
            if not id_str or "/" in id_str:
                self._send_bytes(
                    404,
                    "application/json",
                    _error_json("not_found", "unknown route"),
                    head_only=head_only,
                )
                return
            status, body = ds.render_sandbox_detail_json(id_str)
            self._send_bytes(status, "application/json", body, head_only=head_only)
            return
        if path == "/internal/v1/workers":
            body = ds.render_workers_json()
            self._send_bytes(200, "application/json", body, head_only=head_only)
            return
        if path == "/v1/quotas":
            params = urllib.parse.parse_qs(query, keep_blank_values=True)
            tid_param = params.get("tenant_id", [None])[0]
            status, body = ds.render_quotas_json(tid_param)
            self._send_bytes(status, "application/json", body, head_only=head_only)
            return
        self._send_bytes(
            404,
            "application/json",
            _error_json("not_found", "unknown route"),
            head_only=head_only,
        )

    def _handle_proxy_api(self, path: str, query: str, *, head_only: bool) -> None:
        is_internal = path == "/internal/v1" or path.startswith("/internal/v1/")
        api_parsed = (
            self.server.internal_parsed or self.server.api_parsed
            if is_internal
            else self.server.api_parsed
        )
        if api_parsed is None or api_parsed.hostname is None:
            self._send_bytes(
                503,
                "application/json",
                _error_json("upstream_unconfigured", "RVISOR_API_URL is not set"),
                head_only=head_only,
            )
            return

        base_path = api_parsed.path.rstrip("/")
        safe_path = urllib.parse.quote(path, safe="/:@!$&'()*+,;=-._~")
        target_path = f"{base_path}{safe_path}"
        if query:
            target_path = f"{target_path}?{query}"

        headers = {"Accept": "application/json", "Connection": "close"}
        if self.server.api_key:
            headers["Authorization"] = f"Bearer {self.server.api_key}"

        method = "HEAD" if head_only else "GET"
        deadline = time.monotonic() + self.server.upstream_deadline_seconds
        remaining = deadline - time.monotonic()
        conn_cls = (
            http.client.HTTPSConnection
            if api_parsed.scheme.lower() == "https"
            else http.client.HTTPConnection
        )
        conn = conn_cls(api_parsed.hostname, api_parsed.port, timeout=max(0.001, remaining))

        try:
            conn.request(method, target_path, headers=headers)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise _UpstreamTimeoutError()
            if conn.sock is not None:
                conn.sock.settimeout(remaining)
            resp = conn.getresponse()
            status = resp.status
            if 300 <= status < 400:
                self._send_bytes(
                    502,
                    "application/json",
                    _json_bytes({"error": "upstream_redirect"}),
                    head_only=head_only,
                )
                return

            ctype = resp.getheader("Content-Type", "application/json")
            body = (
                b""
                if head_only
                else _read_bounded_body(
                    conn,
                    resp,
                    max_bytes=self.server.max_upstream_bytes,
                    deadline=deadline,
                )
            )
            if self.server.api_key and body:
                key_bytes = self.server.api_key.encode("utf-8")
                if key_bytes in body:
                    body = body.replace(key_bytes, b"[redacted]")
            self._send_bytes(status, ctype, body, head_only=head_only)
        except _UpstreamTooLargeError:
            self._send_bytes(
                502,
                "application/json",
                _json_bytes({"error": "upstream_too_large"}),
                head_only=head_only,
            )
        except (_UpstreamTimeoutError, TimeoutError):
            self._send_bytes(
                504,
                "application/json",
                _json_bytes({"error": "upstream_timeout"}),
                head_only=head_only,
            )
        except (http.client.HTTPException, OSError):
            self._send_bytes(
                502,
                "application/json",
                _error_json("bad_gateway", "upstream API request failed"),
                head_only=head_only,
            )
        finally:
            conn.close()

    def _is_navigation_request(self, rel: str) -> bool:
        """True only for browser HTML navigation requests to non-asset SPA paths."""
        normalized = rel.lstrip("/")
        if normalized == "assets" or normalized.startswith("assets/"):
            return False
        leaf = normalized.rsplit("/", 1)[-1]
        if "." in leaf:
            return False
        sec_fetch_mode = (self.headers.get("Sec-Fetch-Mode") or "").strip().lower()
        if sec_fetch_mode and sec_fetch_mode != "navigate":
            return False
        accept = (self.headers.get("Accept") or "").lower()
        return "text/html" in accept

    def _handle_static(self, decoded: str, *, head_only: bool) -> None:
        if not self.server.static_dir.is_dir():
            self._send_bytes(
                503,
                "text/plain; charset=utf-8",
                MISSING_DIST_MESSAGE,
                head_only=head_only,
            )
            return

        if "\\" in decoded:
            self._send_bytes(400, "text/plain; charset=utf-8", b"bad path", head_only=head_only)
            return

        rel = "index.html" if decoded in ("", "/") else decoded.lstrip("/")
        candidate = (self.server.static_dir / rel).resolve()
        try:
            rel_resolved = candidate.relative_to(self.server.static_dir)
        except ValueError:
            self._send_bytes(403, "text/plain; charset=utf-8", b"forbidden", head_only=head_only)
            return

        resolved_parts = rel_resolved.parts
        if any(p.startswith(".") for p in resolved_parts):
            self._send_bytes(404, "text/plain; charset=utf-8", b"not found", head_only=head_only)
            return
        if resolved_parts and resolved_parts[-1].lower() in DISALLOWED_FILENAMES:
            self._send_bytes(404, "text/plain; charset=utf-8", b"not found", head_only=head_only)
            return

        if candidate.is_file():
            ctype = ALLOWED_STATIC_EXTENSIONS.get(candidate.suffix.lower())
            if ctype is None:
                self._send_bytes(404, "text/plain; charset=utf-8", b"not found", head_only=head_only)
                return
            self._send_bytes(200, ctype, candidate.read_bytes(), head_only=head_only)
            return

        index_path = self.server.static_dir / "index.html"
        rel_posix = rel_resolved.as_posix()
        if rel_posix == "index.html":
            self._send_bytes(
                503,
                "text/plain; charset=utf-8",
                MISSING_DIST_MESSAGE,
                head_only=head_only,
            )
            return

        if self._is_navigation_request(rel_posix):
            if not index_path.is_file():
                self._send_bytes(
                    503,
                    "text/plain; charset=utf-8",
                    MISSING_DIST_MESSAGE,
                    head_only=head_only,
                )
                return
            self._send_bytes(
                200,
                "text/html; charset=utf-8",
                index_path.read_bytes(),
                head_only=head_only,
            )
            return

        self._send_bytes(404, "text/plain; charset=utf-8", b"not found", head_only=head_only)


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Serve the static rvisor dashboard and read-only /v1/* proxy or synthetic data."
    )
    p.add_argument("--host", default="127.0.0.1", help="Bind address (default: 127.0.0.1)")
    p.add_argument("--port", type=int, default=0, help="Bind port (default: 0 for ephemeral)")
    p.add_argument(
        "--api-url",
        default=None,
        help="Upstream control-plane API URL (defaults to RVISOR_API_URL)",
    )
    p.add_argument(
        "--internal-url",
        default=None,
        help="Optional upstream internal control-plane URL for /internal/v1/* (defaults to RVISOR_INTERNAL_URL or --api-url)",
    )
    p.add_argument(
        "--synthetic",
        type=int,
        default=None,
        metavar="N",
        help="Serve N synthetic sandboxes instead of proxying RVISOR_API_URL",
    )
    p.add_argument(
        "--churn",
        type=float,
        default=0.0,
        metavar="R",
        help="Synthetic churn rate in sandbox events per second (default: 0)",
    )
    p.add_argument("--seed", type=int, default=1, help="RNG seed for synthetic mode (default: 1)")
    p.add_argument(
        "--shards", type=int, default=4, help="Shard count for synthetic mode (default: 4)"
    )
    p.add_argument(
        "--max-upstream-bytes",
        type=int,
        default=DEFAULT_MAX_UPSTREAM_BYTES,
        metavar="BYTES",
        help=f"Maximum upstream response body size in bytes (default: {DEFAULT_MAX_UPSTREAM_BYTES})",
    )
    p.add_argument(
        "--upstream-deadline-seconds",
        type=float,
        default=DEFAULT_UPSTREAM_DEADLINE_SECONDS,
        metavar="SECONDS",
        help=f"Total upstream request deadline in seconds (default: {DEFAULT_UPSTREAM_DEADLINE_SECONDS:g})",
    )
    p.add_argument("--quiet", action="store_true", help="Suppress per-request stderr logs")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_arg_parser().parse_args(argv)

    if args.max_upstream_bytes <= 0:
        sys.stderr.write("error: --max-upstream-bytes must be > 0\n")
        return 2
    if args.upstream_deadline_seconds <= 0:
        sys.stderr.write("error: --upstream-deadline-seconds must be > 0\n")
        return 2

    synthetic: SyntheticDataset | None = None
    api_url: str | None = None
    internal_url: str | None = None
    api_key: str | None = None

    if args.synthetic is not None:
        synthetic = SyntheticDataset(
            args.synthetic,
            args.churn,
            seed=args.seed,
            shard_count=args.shards,
        )
    else:
        raw_api_url = args.api_url or os.environ.get("RVISOR_API_URL")
        if not raw_api_url:
            sys.stderr.write(
                "error: RVISOR_API_URL must be set to an http:// or https:// URL with a host\n"
            )
            return 2
        try:
            parse_api_url(raw_api_url)
        except ValueError as exc:
            sys.stderr.write(f"error: {exc}\n")
            return 2
        api_url = raw_api_url
        raw_internal_url = args.internal_url or os.environ.get("RVISOR_INTERNAL_URL")
        if raw_internal_url:
            try:
                parse_api_url(raw_internal_url)
            except ValueError as exc:
                sys.stderr.write(f"error: {exc}\n")
                return 2
            internal_url = raw_internal_url
        api_key = load_api_key()

    if not args.quiet and (not DIST_DIR.is_dir() or not (DIST_DIR / "index.html").is_file()):
        sys.stderr.write(
            "[dashboard] warning: dashboard/dist is missing; "
            "run `npm run build` in dashboard/ to build the UI (/v1/* routes remain active).\n"
        )

    server = DashboardServer(
        (args.host, args.port),
        static_dir=DIST_DIR,
        api_url=api_url,
        internal_url=internal_url,
        api_key=api_key,
        synthetic=synthetic,
        quiet=args.quiet,
        max_upstream_bytes=args.max_upstream_bytes,
        upstream_deadline_seconds=args.upstream_deadline_seconds,
    )
    host, port = server.server_address[:2]
    print(f"http://{host}:{port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


__all__ = [
    "ALLOWED_STATIC_EXTENSIONS",
    "DASHBOARD_DIR",
    "DEFAULT_MAX_UPSTREAM_BYTES",
    "DEFAULT_UPSTREAM_DEADLINE_SECONDS",
    "DISALLOWED_FILENAMES",
    "DIST_DIR",
    "EXIT_REASONS",
    "MISSING_DIST_MESSAGE",
    "PREEMPTION_OUTCOMES",
    "RUNTIMES",
    "TIERS",
    "DashboardRequestHandler",
    "DashboardServer",
    "SyntheticDataset",
    "_format_job_id",
    "_format_worker_id",
    "_parse_job_id",
    "build_arg_parser",
    "load_api_key",
    "main",
    "parse_api_url",
]


if __name__ == "__main__":
    raise SystemExit(main())
