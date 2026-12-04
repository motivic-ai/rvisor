"""Unit and loopback integration tests for the zero-dependency rvisor Python SDK.

Shared-machine isolation:
- Ephemeral loopback sockets (`127.0.0.1:0`) only.
- Zero external runtime dependencies (pure Python 3.10+ stdlib).
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import dataclasses
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import select
import socket
import tempfile
import threading
import time
from typing import Any
import unittest

import rvisor
from rvisor.admin import AdminClient
from rvisor.client import generate_request_id, resolve_api_key, resolve_api_url
from rvisor.errors import ConfigurationError, UnsupportedOperationError
from rvisor.ids import format_job_id, parse_job_id
from rvisor.sdk import reset_default_client
from rvisor.types import (
    CreateMode,
    ExitReason,
    JobTier,
    PreemptionOutcome,
    SandboxInfo,
    SnapshotMode,
    TerminateOutcome,
    WorkerInfo,
    parse_kv_lines,
)


class _MockControlPlane:
    """In-process Issue #4 HTTP API v1 server on an ephemeral loopback port."""

    def __init__(
        self,
        *,
        strict_g1: bool = False,
        api_key: str | None = None,
        plaintext_mode: bool = False,
        close_after_first: bool = False,
    ) -> None:
        self.strict_g1 = strict_g1
        self.api_key = api_key
        self.plaintext_mode = plaintext_mode
        self.close_after_first = close_after_first

        self._lock = threading.Lock()
        self._next_seq = 1
        self._next_snap = 1
        self.snapshots: dict[str, str] = {}
        self.sandboxes: dict[str, dict[str, Any]] = {}
        self.sandbox_resources: dict[str, tuple[int, int]] = {}
        self.idempotency: dict[str, str] = {}
        self.aliases: dict[str, dict[str, Any]] = {}
        self.tenants: dict[int, dict[str, Any]] = {
            1: {
                "tenant_id": 1,
                "name": "default",
                "quota_mode": "home_shard",
                "enabled": True,
                "on_demand": {
                    "max_concurrent_jobs": 1024,
                    "max_create_rate_per_sec": 500,
                    "burst": 1000,
                    "max_memory_mib": 262144,
                },
                "spot": {
                    "max_concurrent_jobs": 2048,
                    "max_create_rate_per_sec": 1000,
                    "burst": 2000,
                    "max_memory_mib": 524288,
                },
                "created_at_unix_ms": int(time.time() * 1000),
            }
        }
        self.tenant_keys: dict[int, list[dict[str, Any]]] = {1: []}
        self.ingress_domains: dict[str, dict[str, Any]] = {}
        self.ingress_routes: dict[str, dict[str, Any]] = {}
        self.ingress_certs: dict[tuple[int, int], dict[str, Any]] = {}
        self.acme_challenges: dict[tuple[str, str], str] = {}
        self.service_tokens: dict[tuple[int, str, str], dict[str, Any]] = {}
        self._next_service_token = 1
        self._dir_version = 1
        self._next_key_seq = 1
        self.requests: list[dict[str, Any]] = []
        self.accepted_connections = 0
        self._request_count = 0

        parent = self

        class CountingHTTPServer(ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

            def get_request(self) -> tuple[socket.socket, Any]:
                sock, addr = super().get_request()
                with parent._lock:
                    parent.accepted_connections += 1
                return sock, addr

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            disable_nagle_algorithm = True

            def log_message(self, format: str, *args: Any) -> None:
                pass

            def _send(
                self,
                status: int,
                body: bytes,
                content_type: str = "application/json",
                *,
                force_close: bool = False,
                extra_headers: dict[str, str] | None = None,
            ) -> None:
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                if extra_headers:
                    for hk, hv in extra_headers.items():
                        self.send_header(hk, hv)
                if force_close:
                    self.send_header("Connection", "close")
                    self.close_connection = True
                else:
                    self.send_header("Connection", "keep-alive")
                self.end_headers()
                self.wfile.write(body)

            def _send_json(
                self,
                status: int,
                obj: Any,
                *,
                force_close: bool = False,
                extra_headers: dict[str, str] | None = None,
            ) -> None:
                raw = json.dumps(obj, separators=(",", ":")).encode("utf-8")
                self._send(
                    status,
                    raw,
                    "application/json",
                    force_close=force_close,
                    extra_headers=extra_headers,
                )

            def _send_text(self, status: int, text: str, *, force_close: bool = False) -> None:
                self._send(status, text.encode("utf-8"), "text/plain; charset=utf-8", force_close=force_close)

            def _read_body(self) -> bytes:
                cl = int(self.headers.get("Content-Length", "0"))
                return self.rfile.read(cl) if cl > 0 else b""

            def _query_tenant_id(self, default: int = 1) -> int:
                qs = self.path.split("?", 1)[1] if "?" in self.path else ""
                for part in qs.split("&"):
                    if part.startswith("tenant_id="):
                        try:
                            return int(part.split("=", 1)[1])
                        except ValueError:
                            return default
                return default

            def _check_auth(self) -> bool:
                if parent.api_key is None:
                    return True
                expected = f"Bearer {parent.api_key}"
                if self.headers.get("Authorization") != expected:
                    self._send_json(401, {"error": "unauthorized", "message": "invalid API key"})
                    return False
                return True

            def _record(self, method: str, path: str, body: bytes) -> bool:
                with parent._lock:
                    parent._request_count += 1
                    count = parent._request_count
                    parent.requests.append(
                        {
                            "method": method,
                            "path": path,
                            "headers": {k.lower(): v for k, v in self.headers.items()},
                            "body": body.decode("utf-8", errors="replace"),
                        }
                    )
                return parent.close_after_first and count == 1

            def do_GET(self) -> None:
                path = self.path.split("?", 1)[0]
                force_close = self._record("GET", self.path, b"")

                if path == "/healthz":
                    if parent.plaintext_mode:
                        self._send_text(200, "ok\n", force_close=force_close)
                    else:
                        self._send_json(200, {"status": "ok"}, force_close=force_close)
                    return

                if not self._check_auth():
                    return

                if path == "/v1/sandboxes":
                    with parent._lock:
                        items = [dict(s) for s in parent.sandboxes.values()]
                    self._send_json(200, {"sandboxes": items}, force_close=force_close)
                    return

                if path == "/v1/workers":
                    with parent._lock:
                        active = sum(1 for s in parent.sandboxes.values() if s["state"] == "running")
                    worker: dict[str, Any] = {
                        "worker_id": "worker-0000000000001",
                        "state": "ready",
                        "endpoint": "sim://worker-1",
                        "arch": "x86_64",
                        "reclaimable": False,
                        "draining": False,
                        "cpu_millis_total": 4000,
                        "cpu_millis_available": 4000,
                        "memory_mib_total": 4096,
                        "memory_mib_available": 4096,
                        "capacity": 64,
                        "lease_term": 1,
                    }
                    worker["active_jobs"] = active
                    self._send_json(200, {"workers": [worker]}, force_close=force_close)
                    return

                if path == "/v1/frontend/sandboxes":
                    with parent._lock:
                        sbs = list(parent.sandboxes.values())
                    items = []
                    counts = {"pending": 0, "placed": 0, "running": 0, "exited": 0}
                    for s in sbs:
                        st = s.get("state", "exited")
                        if st in counts:
                            counts[st] += 1
                        else:
                            counts["exited"] += 1
                        item = dict(s)
                        item["tenant_id"] = 1
                        items.append(item)
                    self._send_json(
                        200,
                        {
                            "surface": "frontend_readonly_v1",
                            "sandboxes": items,
                            "summary": {
                                "total": len(sbs),
                                **counts,
                                "shard_count": 1,
                            },
                        },
                        force_close=force_close,
                    )
                    return

                if path.startswith("/v1/frontend/sandboxes/"):
                    jid = path.removeprefix("/v1/frontend/sandboxes/")
                    try:
                        parse_job_id(jid)
                        bad_jid = False
                    except ValueError:
                        bad_jid = True
                    if bad_jid:
                        self._send_json(
                            400,
                            {"error": "invalid_job_id", "message": f"invalid job_id {jid!r}"},
                            force_close=force_close,
                        )
                        return
                    with parent._lock:
                        sb = parent.sandboxes.get(jid)
                        cpu_m, mem_m = parent.sandbox_resources.get(jid, (1000, 512))
                    if sb is None:
                        self._send_json(
                            404,
                            {"error": "not_found", "message": f"sandbox {jid} not found"},
                            force_close=force_close,
                        )
                        return
                    item = dict(sb)
                    item["surface"] = "frontend_readonly_v1"
                    item["tenant_id"] = 1
                    item["cpu_millis"] = cpu_m
                    item["memory_mib"] = mem_m
                    self._send_json(200, item, force_close=force_close)
                    return

                if path == "/v1/frontend/workers":
                    with parent._lock:
                        active = sum(1 for s in parent.sandboxes.values() if s["state"] == "running")
                    worker = {
                        "worker_id": "worker-0000000000001",
                        "state": "ready",
                        "endpoint": "sim://worker-1",
                        "arch": "x86_64",
                        "reclaimable": False,
                        "draining": False,
                        "cpu_millis_total": 4000,
                        "cpu_millis_available": 4000,
                        "memory_mib_total": 4096,
                        "memory_mib_available": 4096,
                        "active_jobs": active,
                        "capacity": 64,
                        "lease_term": 1,
                    }
                    self._send_json(
                        200,
                        {
                            "surface": "frontend_readonly_v1",
                            "workers": [worker],
                            "summary": {
                                "total": 1,
                                "ready": 1,
                                "draining": 0,
                                "reclaimable": 0,
                            },
                        },
                        force_close=force_close,
                    )
                    return

                if path == "/v1/frontend/quotas":
                    query = self.path.split("?", 1)[1] if "?" in self.path else ""
                    req_tid: int | None = None
                    for pair in query.split("&"):
                        if not pair:
                            continue
                        k, sep, v = pair.partition("=")
                        if k == "tenant_id":
                            raw_tid = v.strip() if sep else ""
                            if not raw_tid.isascii() or not raw_tid.isdigit():
                                self._send_json(
                                    400,
                                    {"error": "invalid_request", "message": "invalid tenant_id"},
                                    force_close=force_close,
                                )
                                return
                            parsed_tid = int(raw_tid)
                            if parsed_tid > 0xFFFF_FFFF_FFFF_FFFF:
                                self._send_json(
                                    400,
                                    {"error": "invalid_request", "message": "invalid tenant_id"},
                                    force_close=force_close,
                                )
                                return
                            req_tid = parsed_tid
                    if req_tid is not None and req_tid != 1:
                        self._send_json(
                            404,
                            {"error": "not_found", "message": f"tenant {req_tid} not found"},
                            force_close=force_close,
                        )
                        return
                    with parent._lock:
                        od_jobs = sum(
                            1
                            for s in parent.sandboxes.values()
                            if s.get("exit") is None and s.get("tier", "on-demand") == "on-demand"
                        )
                        od_mem = sum(
                            parent.sandbox_resources.get(jid, (1000, 512))[1]
                            for jid, s in parent.sandboxes.items()
                            if s.get("exit") is None and s.get("tier", "on-demand") == "on-demand"
                        )
                        sp_jobs = sum(
                            1
                            for s in parent.sandboxes.values()
                            if s.get("exit") is None and s.get("tier") == "spot"
                        )
                        sp_mem = sum(
                            parent.sandbox_resources.get(jid, (1000, 512))[1]
                            for jid, s in parent.sandboxes.items()
                            if s.get("exit") is None and s.get("tier") == "spot"
                        )
                    self._send_json(
                        200,
                        {
                            "surface": "frontend_readonly_v1",
                            "quotas": [
                                {
                                    "tenant_id": 1,
                                    "name": "default",
                                    "quota_mode": "home_shard",
                                    "enabled": True,
                                    "shard_count": 1,
                                    "home_shard": 0,
                                    "on_demand": {
                                        "configured": {
                                            "max_concurrent_jobs": 1024,
                                            "max_create_rate_per_sec": 1000,
                                            "burst": 2000,
                                            "max_memory_mib": 262144,
                                        },
                                        "per_shard_max_concurrent_jobs": 1024,
                                        "per_shard_max_memory_mib": 262144,
                                        "active_jobs": od_jobs,
                                        "active_memory_mib": od_mem,
                                        "per_shard": {
                                            "0": {"active_jobs": od_jobs, "active_memory_mib": od_mem}
                                        },
                                    },
                                    "spot": {
                                        "configured": {
                                            "max_concurrent_jobs": 2048,
                                            "max_create_rate_per_sec": 1000,
                                            "burst": 2000,
                                            "max_memory_mib": 524288,
                                        },
                                        "per_shard_max_concurrent_jobs": 2048,
                                        "per_shard_max_memory_mib": 524288,
                                        "active_jobs": sp_jobs,
                                        "active_memory_mib": sp_mem,
                                        "per_shard": {
                                            "0": {"active_jobs": sp_jobs, "active_memory_mib": sp_mem}
                                        },
                                    },
                                }
                            ],
                        },
                        force_close=force_close,
                    )
                    return

                if path == "/v1/aliases":
                    with parent._lock:
                        items = list(parent.aliases.values())
                    self._send_json(200, {"tenant_id": 1, "aliases": items}, force_close=force_close)
                    return

                if path.startswith("/v1/aliases/"):
                    alias = path.removeprefix("/v1/aliases/")
                    with parent._lock:
                        b = parent.aliases.get(alias)
                    if b is None:
                        self._send_json(404, {"error": "not_found", "message": f"alias `{alias}` not found"})
                        return
                    self._send_json(200, b, force_close=force_close)
                    return

                if path == "/v1/tenants":
                    with parent._lock:
                        items = list(parent.tenants.values())
                    self._send_json(200, {"tenants": items}, force_close=force_close)
                    return

                if path.startswith("/v1/tenants/"):
                    rest = path.removeprefix("/v1/tenants/")
                    if "/" in rest:
                        tid_s, sub = rest.split("/", 1)
                        try:
                            tid = int(tid_s)
                        except ValueError:
                            self._send_json(400, {"error": "invalid_tenant_id", "message": "bad tenant_id"})
                            return
                        with parent._lock:
                            trec = parent.tenants.get(tid)
                            keys = list(parent.tenant_keys.get(tid, []))
                        if trec is None:
                            self._send_json(404, {"error": "not_found", "message": f"tenant {tid} not found"})
                            return
                        if sub == "keys":
                            self._send_json(200, {"tenant_id": tid, "keys": keys}, force_close=force_close)
                            return
                        if sub == "quotas":
                            self._send_json(
                                200,
                                {
                                    "tenant_id": tid,
                                    "name": trec["name"],
                                    "quota_mode": trec["quota_mode"],
                                    "enabled": trec["enabled"],
                                    "shard_count": 1,
                                    "home_shard": 0,
                                    "on_demand": {
                                        "configured": trec["on_demand"],
                                        "per_shard_max_concurrent_jobs": trec["on_demand"]["max_concurrent_jobs"],
                                        "per_shard_max_memory_mib": trec["on_demand"]["max_memory_mib"],
                                        "active_jobs": 0,
                                        "active_memory_mib": 0,
                                        "per_shard": {"0": {"active_jobs": 0, "active_memory_mib": 0}},
                                    },
                                    "spot": {
                                        "configured": trec["spot"],
                                        "per_shard_max_concurrent_jobs": trec["spot"]["max_concurrent_jobs"],
                                        "per_shard_max_memory_mib": trec["spot"]["max_memory_mib"],
                                        "active_jobs": 0,
                                        "active_memory_mib": 0,
                                        "per_shard": {"0": {"active_jobs": 0, "active_memory_mib": 0}},
                                    },
                                },
                                force_close=force_close,
                            )
                            return
                    else:
                        try:
                            tid = int(rest)
                        except ValueError:
                            self._send_json(400, {"error": "invalid_tenant_id", "message": "bad tenant_id"})
                            return
                        with parent._lock:
                            trec = parent.tenants.get(tid)
                            keys = list(parent.tenant_keys.get(tid, []))
                        if trec is None:
                            self._send_json(404, {"error": "not_found", "message": f"tenant {tid} not found"})
                            return
                        out = dict(trec)
                        out["keys"] = keys
                        self._send_json(200, out, force_close=force_close)
                        return

                if path == "/v1/ingress/lookup":
                    qs = self.path.split("?", 1)[1] if "?" in self.path else ""
                    host = ""
                    for part in qs.split("&"):
                        if part.startswith("host=") or part.startswith("hostname="):
                            host = part.split("=", 1)[1]
                    with parent._lock:
                        route = parent.ingress_routes.get(host)
                        dom = parent.ingress_domains.get(host)
                        dver = parent._dir_version
                    if route is None:
                        self._send_json(404, {"error": "not_found", "routable": False, "directory_version": dver})
                        return
                    if dom is not None and dom["ownership_state"] != "verified":
                        err_code = (
                            "domain_revoked"
                            if dom["ownership_state"] == "revoked"
                            else "domain_not_verified"
                        )
                        self._send_json(403, {"error": err_code, "routable": False, "directory_version": dver})
                        return
                    lookup_target = dict(route["target"])
                    if lookup_target.get("kind") == "single_job":
                        lookup_target.pop("auth_mode", None)
                    self._send_json(
                        200,
                        {
                            "routable": True,
                            "hostname": route["hostname"],
                            "directory_version": dver,
                            "tenant_id": route["tenant_id"],
                            "domain_kind": route["domain_kind"],
                            "exposure_mode": route["exposure_mode"],
                            "target": lookup_target,
                            "cert_id": route.get("cert_id") or 0,
                            "cert_tenant_id": route["tenant_id"],
                            "ownership_state": dom["ownership_state"] if dom else "platform_wildcard",
                        },
                        force_close=force_close,
                    )
                    return

                if path.startswith("/v1/ingress/acme/"):
                    rest = path.removeprefix("/v1/ingress/acme/")
                    if "/" in rest:
                        host, token = rest.split("/", 1)
                        host_norm = host.lower()
                        with parent._lock:
                            dver = parent._dir_version
                            dom = parent.ingress_domains.get(host_norm)
                            key_auth = (
                                None
                                if (dom is not None and dom.get("ownership_state") == "revoked")
                                else parent.acme_challenges.get((host_norm, token))
                            )
                        if key_auth is None:
                            self._send_json(
                                404,
                                {
                                    "error": "not_found",
                                    "message": "ACME HTTP-01 challenge not found or domain revoked",
                                    "directory_version": dver,
                                },
                                force_close=force_close,
                            )
                            return
                        self._send_json(
                            200,
                            {
                                "hostname": host_norm,
                                "token": token,
                                "key_authorization": key_auth,
                                "directory_version": dver,
                            },
                            force_close=force_close,
                        )
                        return

                if path == "/v1/ingress/certs":
                    tid = self._query_tenant_id()
                    with parent._lock:
                        items = [m for (t, _), m in parent.ingress_certs.items() if t == tid]
                    self._send_json(200, {"tenant_id": tid, "certificates": items}, force_close=force_close)
                    return

                if path.startswith("/v1/ingress/certs/"):
                    cid_raw = path.removeprefix("/v1/ingress/certs/")
                    try:
                        cid = int(cid_raw)
                    except ValueError:
                        self._send_json(400, {"error": "invalid_request", "message": "cert_id must be a u64"})
                        return
                    tid = self._query_tenant_id()
                    with parent._lock:
                        meta = parent.ingress_certs.get((tid, cid))
                    if meta is None:
                        self._send_json(404, {"error": "not_found", "message": "certificate not found"})
                        return
                    self._send_json(200, meta, force_close=force_close)
                    return

                if path == "/v1/service-tokens":
                    tid = self._query_tenant_id()
                    with parent._lock:
                        items = [
                            m for (t, scope_key, _), m in parent.service_tokens.items()
                            if t == tid and scope_key == "workspace"
                        ]
                    self._send_json(200, {"tenant_id": tid, "tokens": items}, force_close=force_close)
                    return

                if path.startswith("/v1/services/") and path.endswith("/tokens"):
                    svc_id = path.removeprefix("/v1/services/").removesuffix("/tokens")
                    tid = self._query_tenant_id()
                    with parent._lock:
                        items = [
                            m for (t, scope_key, _), m in parent.service_tokens.items()
                            if t == tid and scope_key == f"service:{svc_id}"
                        ]
                    self._send_json(200, {"tenant_id": tid, "tokens": items}, force_close=force_close)
                    return

                if path.startswith("/v1/ingress/domains/"):
                    host = path.removeprefix("/v1/ingress/domains/")
                    with parent._lock:
                        dom = parent.ingress_domains.get(host)
                    if dom is None:
                        self._send_json(404, {"error": "not_found", "message": f"domain `{host}` not found"})
                        return
                    self._send_json(200, dom, force_close=force_close)
                    return

                if path.startswith("/v1/sandboxes/"):
                    jid = path.removeprefix("/v1/sandboxes/")
                    with parent._lock:
                        sb = parent.sandboxes.get(jid)
                    if sb is None:
                        self._send_json(404, {"error": "not_found", "message": f"sandbox {jid} not found"})
                        return
                    if parent.plaintext_mode:
                        lines = [f"job_id={sb['job_id']}", f"state={sb['state']}"]
                        if sb.get("exit"):
                            lines.append(f"exit_code={sb['exit']['exit_code']}")
                            lines.append(f"exit_count={sb['exit']['exit_count']}")
                        self._send_text(200, "\n".join(lines) + "\n", force_close=force_close)
                    else:
                        self._send_json(200, dict(sb), force_close=force_close)
                    return

                self._send_json(404, {"error": "not_found", "message": "unknown path"})

            def do_POST(self) -> None:
                body = self._read_body()
                path = self.path.split("?", 1)[0]
                force_close = self._record("POST", self.path, body)

                if not self._check_auth():
                    return

                if path == "/v1/frontend" or path.startswith("/v1/frontend/"):
                    self._send_json(
                        405,
                        {
                            "error": "method_not_allowed",
                            "message": "/v1/frontend/* is read-only; use GET",
                        },
                        force_close=force_close,
                        extra_headers={"Allow": "GET, HEAD"},
                    )
                    return

                payload: dict[str, Any] = json.loads(body.decode("utf-8")) if body else {}

                if path == "/v1/sandboxes":
                    req_id = payload.get("request_id") or self.headers.get("Idempotency-Key") or ""
                    mode = payload.get("mode", "create")
                    with parent._lock:
                        if req_id and req_id in parent.idempotency:
                            existing = parent.sandboxes[parent.idempotency[req_id]]
                            self._send_json(200, dict(existing), force_close=force_close)
                            return

                        if mode == "clone" and not payload.get("manifest_digest"):
                            self._send_json(
                                400,
                                {
                                    "error": "invalid_request",
                                    "message": "manifest_digest is required when mode is `clone`",
                                },
                                force_close=force_close,
                            )
                            return

                        if mode == "resume":
                            jid = payload.get("job_id")
                            sb = parent.sandboxes.get(jid)
                            if sb is None:
                                self._send_json(404, {"error": "not_found", "message": "missing resume target"})
                                return
                            if sb["state"] != "stopped":
                                live = sb["state"] == "running"
                                reason = "already live" if live else f"{sb['state']}, not stopped"
                                self._send_json(
                                    409,
                                    {
                                        "error": "conflict" if live else "resume_conflict",
                                        "message": f"job {jid} is {reason}",
                                    },
                                    force_close=force_close,
                                )
                                return
                            sb["state"] = "running"
                            sb["attempt"] = sb.get("attempt", 1) + 1
                            sb.pop("exit", None)
                            if req_id:
                                parent.idempotency[req_id] = jid
                            self._send_json(201, dict(sb), force_close=force_close)
                            return

                        seq = parent._next_seq
                        parent._next_seq += 1
                        jid = format_job_id(0, seq)
                        sb = {
                            "job_id": jid,
                            "state": "running",
                            "worker_id": "worker-0000000000001",
                            "attempt": 1,
                            "epoch": 1,
                            "control_endpoint": f"sim://worker-1/{jid}",
                            "tier": payload.get("tier", "on-demand"),
                            "preemption_outcome": payload.get("preemption_outcome", "move"),
                            "image": payload.get("image"),
                            "spec_digest": payload.get("spec_digest"),
                            "image_digest": payload.get("image_digest"),
                            "manifest_digest": payload.get("manifest_digest"),
                        }
                        if payload.get("tier") == "batch" and payload.get("within_ms") is not None:
                            sb["batch_start_deadline_unix_ms"] = int(time.time() * 1000) + int(
                                payload["within_ms"]
                            )
                        parent.sandboxes[jid] = sb
                        parent.sandbox_resources[jid] = (
                            int(payload.get("cpu_millis") or 1000),
                            int(payload.get("memory_mib") or 512),
                        )
                        if req_id:
                            parent.idempotency[req_id] = jid

                    if parent.plaintext_mode:
                        self._send_text(201, f"job_id={jid}\nstate=running\nworker_id=worker-0000000000001\n", force_close=force_close)
                    else:
                        self._send_json(201, dict(sb), force_close=force_close)
                    return

                if path.startswith("/v1/sandboxes/"):
                    rest = path.removeprefix("/v1/sandboxes/")
                    parts = rest.split("/", 1)
                    if len(parts) != 2:
                        self._send_json(404, {"error": "not_found", "message": "unknown sandbox action"})
                        return
                    jid, action = parts
                    with parent._lock:
                        sb = parent.sandboxes.get(jid)
                    if sb is None:
                        self._send_json(404, {"error": "not_found", "message": f"sandbox {jid} not found"})
                        return

                    if action == "terminate":
                        with parent._lock:
                            if sb.get("exit") is not None:
                                status = "already_exited"
                            else:
                                sb["state"] = "exited"
                                sb["exit"] = {
                                    "reason": "exited",
                                    "exit_code": 0,
                                    "exited_at_unix_ms": int(time.time() * 1000),
                                    "exit_count": 1,
                                }
                                status = "delivered"
                        self._send_json(200, {"job_id": jid, "status": status}, force_close=force_close)
                        return

                    if parent.strict_g1 and action in ("exec", "snapshot", "fork"):
                        self._send_json(
                            501,
                            {"error": "not_implemented", "message": f"{action} not enabled in G1"},
                        )
                        return

                    if action == "exec":
                        cmd = payload.get("cmd", [])
                        stdout = (" ".join(cmd[1:]) + "\n") if cmd and cmd[0] == "echo" else ""
                        snap_id = None
                        if payload.get("snapshot"):
                            with parent._lock:
                                snap_id = f"snap-{parent._next_snap}"
                                parent._next_snap += 1
                        self._send_json(
                            200,
                            {
                                "exit_code": 0,
                                "stdout": stdout,
                                "stderr": "",
                                "snapshot_id": snap_id,
                            },
                        )
                        return

                    if action == "snapshot":
                        snap_mode = payload.get("mode", "fork")
                        with parent._lock:
                            if sb["state"] == "stopped" and snap_mode == "stop":
                                digest = sb.get("last_snapshot")
                                snap_id = parent.snapshots.get(digest)
                                if snap_id is None:
                                    self._send_json(
                                        409,
                                        {
                                            "error": "stop_not_recorded",
                                            "message": f"sandbox {jid} has no recorded stop manifest",
                                        },
                                        force_close=force_close,
                                    )
                                    return
                            elif sb["state"] == "running":
                                n = parent._next_snap
                                parent._next_snap += 1
                                digest = f"{n:064x}"
                                snap_id = f"snap-{n}"
                                sb["last_snapshot"] = digest
                                parent.snapshots[digest] = snap_id
                                if snap_mode == "stop":
                                    sb["state"] = "stopped"
                            else:
                                self._send_json(
                                    409,
                                    {"error": "not_running", "message": f"sandbox {jid} is {sb['state']}"},
                                    force_close=force_close,
                                )
                                return
                        self._send_json(
                            200,
                            {
                                "job_id": jid,
                                "mode": snap_mode,
                                "snapshot_id": snap_id,
                                "manifest_digest": digest,
                                "captured_parts": 3,
                            },
                        )
                        return

                    if action == "fork":
                        req_id = payload.get("request_id") or self.headers.get("Idempotency-Key") or ""
                        with parent._lock:
                            if req_id and req_id in parent.idempotency:
                                child, status = parent.sandboxes[parent.idempotency[req_id]], 200
                            else:
                                seq = parent._next_seq
                                parent._next_seq += 1
                                new_id = format_job_id(0, seq)
                                child = dict(sb)
                                child["job_id"] = new_id
                                child["state"] = "running"
                                child.pop("exit", None)
                                if payload.get("tier"):
                                    child["tier"] = payload["tier"]
                                parent.sandboxes[new_id] = child
                                if req_id:
                                    parent.idempotency[req_id] = new_id
                                status = 201
                        self._send_json(status, dict(child))
                        return

                if path == "/v1/tenants":
                    tid = payload.get("tenant_id")
                    if not isinstance(tid, int) or tid <= 0:
                        self._send_json(400, {"error": "invalid_request", "message": "bad tenant_id"})
                        return
                    with parent._lock:
                        if tid in parent.tenants:
                            self._send_json(409, {"error": "conflict", "message": "tenant exists"})
                            return
                        now_ms = int(time.time() * 1000)
                        rec = {
                            "tenant_id": tid,
                            "name": payload.get("name") or f"tenant-{tid}",
                            "quota_mode": payload.get("quota_mode") or "home_shard",
                            "enabled": bool(payload.get("enabled", True)),
                            "on_demand": {
                                "max_concurrent_jobs": 1024,
                                "max_create_rate_per_sec": 500,
                                "burst": 1000,
                                "max_memory_mib": 262144,
                            },
                            "spot": {
                                "max_concurrent_jobs": 2048,
                                "max_create_rate_per_sec": 1000,
                                "burst": 2000,
                                "max_memory_mib": 524288,
                            },
                            "created_at_unix_ms": now_ms,
                        }
                        parent.tenants[tid] = rec
                        parent.tenant_keys[tid] = []
                        out = dict(rec)
                        if payload.get("issue_key") or payload.get("api_key"):
                            kid = f"key-{parent._next_key_seq}"
                            parent._next_key_seq += 1
                            raw_key = payload.get("api_key") or f"rvk_test_{tid}_{kid}"
                            parent.tenant_keys[tid].append(
                                {
                                    "key_id": kid,
                                    "tenant_id": tid,
                                    "label": "initial",
                                    "revoked": False,
                                    "created_at_unix_ms": now_ms,
                                }
                            )
                            out["key_id"] = kid
                            out["api_key"] = raw_key
                    self._send_json(201, out, force_close=force_close)
                    return

                if path.startswith("/v1/tenants/") and path.endswith("/keys"):
                    tid_s = path.removeprefix("/v1/tenants/").removesuffix("/keys")
                    try:
                        tid = int(tid_s)
                    except ValueError:
                        self._send_json(400, {"error": "invalid_tenant_id", "message": "bad tenant_id"})
                        return
                    with parent._lock:
                        if tid not in parent.tenants:
                            self._send_json(404, {"error": "not_found", "message": "missing tenant"})
                            return
                        now_ms = int(time.time() * 1000)
                        kid = f"key-{parent._next_key_seq}"
                        parent._next_key_seq += 1
                        label = payload.get("label") or "default"
                        raw_key = payload.get("api_key") or f"rvk_test_{tid}_{kid}"
                        parent.tenant_keys.setdefault(tid, []).append(
                            {
                                "key_id": kid,
                                "tenant_id": tid,
                                "label": label,
                                "revoked": False,
                                "created_at_unix_ms": now_ms,
                            }
                        )
                    self._send_json(
                        201,
                        {
                            "key_id": kid,
                            "tenant_id": tid,
                            "label": label,
                            "api_key": raw_key,
                            "created_at_unix_ms": now_ms,
                        },
                        force_close=force_close,
                    )
                    return

                if path == "/v1/ingress/routes":
                    host = payload.get("hostname") or payload.get("host")
                    target = payload.get("target") or payload
                    kind = (target.get("kind") or "single_job").lower()
                    if not host:
                        self._send_json(400, {"error": "invalid_request", "message": "missing hostname"})
                        return
                    tid = int(payload.get("tenant_id") or 1)
                    if kind == "replica_pool":
                        svc_id = target.get("service_id")
                        if not svc_id:
                            self._send_json(400, {"error": "invalid_request", "message": "missing service_id"})
                            return
                        target_rec: dict[str, Any] = {
                            "kind": "replica_pool",
                            "service_id": svc_id,
                            "tenant_id": int(target.get("tenant_id") or tid),
                            "network_id": int(target.get("network_id") or tid),
                            "replicas": list(target.get("replicas") or []),
                            "auth_mode": target.get("auth_mode") or "public",
                        }
                    else:
                        if not target.get("job_id"):
                            self._send_json(400, {"error": "invalid_request", "message": "missing job_id"})
                            return
                        target_rec = {
                            "kind": "single_job",
                            "job_id": target["job_id"],
                            "network_id": int(target.get("network_id") or tid),
                            "port": int(target.get("port") or 8080),
                            "tls_mode": target.get("tls_mode") or "terminate",
                            "auth_mode": target.get("auth_mode") or "public",
                        }
                    with parent._lock:
                        parent._dir_version += 1
                        rec = {
                            "hostname": host,
                            "tenant_id": tid,
                            "domain_kind": "custom" if host in parent.ingress_domains else "platform_wildcard",
                            "exposure_mode": payload.get("exposure_mode") or "shared_proxy",
                            "target": target_rec,
                            "cert_id": payload.get("cert_id"),
                            "directory_version": parent._dir_version,
                            "updated_at_unix_ms": int(time.time() * 1000),
                        }
                        parent.ingress_routes[host] = rec
                    self._send_json(201, rec, force_close=force_close)
                    return

                if path == "/v1/ingress/certs":
                    cid = int(payload.get("cert_id") or 0)
                    pem = payload.get("cert_chain_pem") or ""
                    pkey = payload.get("private_key") or ""
                    if cid <= 0 or not pem.strip() or not pkey.strip():
                        self._send_json(400, {"error": "invalid_request", "message": "invalid cert fields"})
                        return
                    is_wc = bool(payload.get("is_wildcard", False))
                    tid = 0 if is_wc else int(payload.get("tenant_id") or self._query_tenant_id())
                    meta: dict[str, Any] = {
                        "tenant_id": tid,
                        "cert_id": cid,
                        "is_wildcard": is_wc,
                        "cert_chain_pem": pem,
                        "private_key": "<redacted-private-key>",
                        "created_at_unix_ms": int(time.time() * 1000),
                    }
                    if is_wc:
                        meta["hostname"] = "*.apps.rvisor.local"
                    elif payload.get("hostname"):
                        meta["hostname"] = str(payload["hostname"]).lower()
                    if payload.get("expires_at_unix_ms") is not None:
                        meta["expires_at_unix_ms"] = int(payload["expires_at_unix_ms"])
                    with parent._lock:
                        parent.ingress_certs[(tid, cid)] = meta
                    self._send_json(201, meta, force_close=force_close)
                    return

                if path == "/v1/service-tokens":
                    tid = self._query_tenant_id()
                    label = str(payload.get("label") or "")
                    with parent._lock:
                        seq = parent._next_service_token
                        parent._next_service_token += 1
                        tok_id = f"tok-{seq:06d}"
                        meta = {
                            "token_id": tok_id,
                            "tenant_id": tid,
                            "scope": "workspace",
                            "label": label,
                            "created_at_unix_ms": int(time.time() * 1000),
                        }
                        parent.service_tokens[(tid, "workspace", tok_id)] = meta
                    issued = dict(meta)
                    issued["token"] = f"rvst_{tok_id}.mocksecret{seq:08x}"
                    self._send_json(201, issued, force_close=force_close)
                    return

                if path.startswith("/v1/services/") and path.endswith("/tokens"):
                    svc_id = path.removeprefix("/v1/services/").removesuffix("/tokens")
                    tid = self._query_tenant_id()
                    label = str(payload.get("label") or "")
                    with parent._lock:
                        seq = parent._next_service_token
                        parent._next_service_token += 1
                        tok_id = f"tok-{seq:06d}"
                        meta = {
                            "token_id": tok_id,
                            "tenant_id": tid,
                            "scope": "service",
                            "service_id": svc_id,
                            "label": label,
                            "created_at_unix_ms": int(time.time() * 1000),
                        }
                        parent.service_tokens[(tid, f"service:{svc_id}", tok_id)] = meta
                    issued = dict(meta)
                    issued["token"] = f"rvst_{tok_id}.mocksecret{seq:08x}"
                    self._send_json(201, issued, force_close=force_close)
                    return

                if path == "/v1/ingress/domains":
                    host = payload.get("hostname") or payload.get("host")
                    if not host:
                        self._send_json(400, {"error": "invalid_request", "message": "hostname required"})
                        return
                    with parent._lock:
                        parent._dir_version += 1
                        rec = {
                            "hostname": host,
                            "tenant_id": 1,
                            "ownership_state": "pending_ownership",
                            "txt_token": f"rvisor-verify-{parent._dir_version}",
                            "directory_version": parent._dir_version,
                            "updated_at_unix_ms": int(time.time() * 1000),
                        }
                        parent.ingress_domains[host] = rec
                    self._send_json(201, rec, force_close=force_close)
                    return

                if path.startswith("/v1/ingress/domains/") and path.endswith("/verify"):
                    host = path.removeprefix("/v1/ingress/domains/").removesuffix("/verify")
                    tok = payload.get("txt_token")
                    with parent._lock:
                        dom = parent.ingress_domains.get(host)
                        if dom is None:
                            self._send_json(404, {"error": "not_found", "message": "domain not found"})
                            return
                        if dom.get("txt_token") != tok:
                            self._send_json(
                                403,
                                {"error": "invalid_verification_token", "message": "txt_token mismatch"},
                            )
                            return
                        parent._dir_version += 1
                        now_ms = int(time.time() * 1000)
                        dom = {
                            "hostname": host,
                            "tenant_id": dom["tenant_id"],
                            "ownership_state": "verified",
                            "owner_since_unix_ms": now_ms,
                            "directory_version": parent._dir_version,
                            "updated_at_unix_ms": now_ms,
                        }
                        parent.ingress_domains[host] = dom
                    self._send_json(200, dom, force_close=force_close)
                    return

                if path.startswith("/v1/ingress/domains/") and path.endswith("/revoke"):
                    host = path.removeprefix("/v1/ingress/domains/").removesuffix("/revoke")
                    with parent._lock:
                        dom = parent.ingress_domains.get(host)
                        if dom is None:
                            self._send_json(404, {"error": "not_found", "message": "domain not found"})
                            return
                        parent._dir_version += 1
                        dom = {
                            "hostname": host,
                            "tenant_id": dom["tenant_id"],
                            "ownership_state": "revoked",
                            "directory_version": parent._dir_version,
                            "updated_at_unix_ms": int(time.time() * 1000),
                        }
                        parent.ingress_domains[host] = dom
                    self._send_json(200, dom, force_close=force_close)
                    return

                self._send_json(404, {"error": "not_found", "message": "unknown path"})

            def do_PUT(self) -> None:
                body = self._read_body()
                path = self.path.split("?", 1)[0]
                force_close = self._record("PUT", self.path, body)
                if not self._check_auth():
                    return
                if path == "/v1/frontend" or path.startswith("/v1/frontend/"):
                    self._send_json(
                        405,
                        {
                            "error": "method_not_allowed",
                            "message": "/v1/frontend/* is read-only; use GET",
                        },
                        force_close=force_close,
                        extra_headers={"Allow": "GET, HEAD"},
                    )
                    return
                payload: dict[str, Any] = json.loads(body.decode("utf-8")) if body else {}
                if path.startswith("/v1/aliases/"):
                    alias = path.removeprefix("/v1/aliases/")
                    jid = payload.get("job_id")
                    if not jid:
                        self._send_json(400, {"error": "invalid_request", "message": "job_id required"})
                        return
                    with parent._lock:
                        binding = {
                            "alias": alias,
                            "tenant_id": 1,
                            "network_id": int(payload.get("network_id") or 1),
                            "job_id": jid,
                            "updated_at_unix_ms": int(time.time() * 1000),
                        }
                        parent.aliases[alias] = binding
                    self._send_json(200, binding, force_close=force_close)
                    return
                if path.startswith("/v1/ingress/acme/"):
                    rest = path.removeprefix("/v1/ingress/acme/")
                    if "/" in rest:
                        host, token = rest.split("/", 1)
                        host_norm = host.lower()
                        key_auth = payload.get("key_authorization")
                        if not isinstance(key_auth, str) or not key_auth.strip():
                            self._send_json(
                                400, {"error": "invalid_request", "message": "`key_authorization` is required"}
                            )
                            return
                        with parent._lock:
                            parent._dir_version += 1
                            dver = parent._dir_version
                            parent.acme_challenges[(host_norm, token)] = key_auth
                        self._send_json(
                            200,
                            {
                                "hostname": host_norm,
                                "token": token,
                                "key_authorization": key_auth,
                                "directory_version": dver,
                            },
                            force_close=force_close,
                        )
                        return
                self._send_json(404, {"error": "not_found", "message": "unknown PUT path"})

            def do_DELETE(self) -> None:
                path = self.path.split("?", 1)[0]
                force_close = self._record("DELETE", self.path, b"")
                if not self._check_auth():
                    return
                if path == "/v1/frontend" or path.startswith("/v1/frontend/"):
                    self._send_json(
                        405,
                        {
                            "error": "method_not_allowed",
                            "message": "/v1/frontend/* is read-only; use GET",
                        },
                        force_close=force_close,
                        extra_headers={"Allow": "GET, HEAD"},
                    )
                    return
                if path.startswith("/v1/aliases/"):
                    alias = path.removeprefix("/v1/aliases/")
                    with parent._lock:
                        removed = parent.aliases.pop(alias, None)
                    if removed is None:
                        self._send_json(404, {"error": "not_found", "message": f"alias `{alias}` not found"})
                        return
                    self._send_json(
                        200,
                        {
                            "deleted": True,
                            "alias": removed["alias"],
                            "tenant_id": removed["tenant_id"],
                            "job_id": removed["job_id"],
                        },
                        force_close=force_close,
                    )
                    return
                if path == "/v1/ingress/routes":
                    qs = self.path.split("?", 1)[1] if "?" in self.path else ""
                    host = ""
                    for part in qs.split("&"):
                        if part.startswith("host=") or part.startswith("hostname="):
                            host = part.split("=", 1)[1]
                    with parent._lock:
                        removed = parent.ingress_routes.pop(host, None)
                        parent._dir_version += 1
                        dver = parent._dir_version
                    if removed is None:
                        self._send_json(404, {"error": "not_found", "message": "route not found"})
                        return
                    self._send_json(
                        200,
                        {"deleted": True, "hostname": host, "directory_version": dver},
                        force_close=force_close,
                    )
                    return
                if path.startswith("/v1/service-tokens/"):
                    tok_id = path.removeprefix("/v1/service-tokens/")
                    tid = self._query_tenant_id()
                    with parent._lock:
                        removed = parent.service_tokens.pop((tid, "workspace", tok_id), None)
                    if removed is None:
                        self._send_json(404, {"error": "not_found", "message": "service token not found"})
                        return
                    self._send_json(200, {"revoked": True, "token_id": tok_id}, force_close=force_close)
                    return
                if path.startswith("/v1/services/") and "/tokens/" in path:
                    rest = path.removeprefix("/v1/services/")
                    svc_id, tok_id = rest.split("/tokens/", 1)
                    tid = self._query_tenant_id()
                    with parent._lock:
                        removed = parent.service_tokens.pop((tid, f"service:{svc_id}", tok_id), None)
                    if removed is None:
                        self._send_json(404, {"error": "not_found", "message": "service token not found"})
                        return
                    self._send_json(200, {"revoked": True, "token_id": tok_id}, force_close=force_close)
                    return
                if path.startswith("/v1/snapshots/"):
                    raw_digest = path.removeprefix("/v1/snapshots/")
                    if "/" in raw_digest or not raw_digest:
                        self._send_json(404, {"error": "not_found", "message": "unknown route"})
                        return
                    digest = raw_digest.lower()
                    if len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest) or digest == "0" * 64:
                        self._send_json(
                            400,
                            {
                                "error": "invalid_manifest_digest",
                                "message": "manifest_digest must be a non-zero 64-hex digest",
                            },
                        )
                        return
                    with parent._lock:
                        snapshot_id = parent.snapshots.pop(digest, None)
                    if snapshot_id is None:
                        self._send_json(
                            404,
                            {
                                "error": "snapshot_not_found",
                                "message": f"snapshot manifest `{digest}` not found",
                            },
                            force_close=force_close,
                        )
                        return
                    self._send_json(
                        200,
                        {"deleted": True, "manifest_digest": digest},
                        force_close=force_close,
                    )
                    return
                self._send_json(404, {"error": "not_found", "message": "unknown DELETE path"})

        self._server = CountingHTTPServer(("127.0.0.1", 0), Handler)
        host, port = self._server.server_address
        self.url = f"http://{host}:{port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=3.0)


class TestTypesAndConfig(unittest.TestCase):
    def test_env_resolution_precedence(self) -> None:
        env = {
            "RVISOR_API_URL": "http://primary:1",
            "RVISOR_GATEWAY_URL": "http://gateway:2",
            "RVISOR_PLATFORM_GATEWAY_URL": "http://legacy:3",
            "RVISOR_API_KEY": "secret-1",
        }
        self.assertEqual(resolve_api_url(None, env), "http://primary:1")
        self.assertEqual(resolve_api_url("http://explicit:9", env), "http://explicit:9")
        self.assertEqual(resolve_api_key(None, env), "secret-1")

        env.pop("RVISOR_API_URL")
        self.assertEqual(resolve_api_url(None, env), "http://gateway:2")
        env.pop("RVISOR_GATEWAY_URL")
        self.assertEqual(resolve_api_url(None, env), "http://legacy:3")
        env.pop("RVISOR_PLATFORM_GATEWAY_URL")
        with self.assertRaises(ConfigurationError):
            resolve_api_url(None, env)

    def test_api_key_file_after_api_key(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-sdk-key-") as tmp:
            good = os.path.join(tmp, "good.key")
            bad = os.path.join(tmp, "bad.key")
            with open(good, "w", encoding="utf-8") as fh:
                fh.write("file-key\n")
            with open(bad, "w", encoding="utf-8") as fh:
                fh.write("two keys\n")
            self.assertEqual(resolve_api_key(None, {"RVISOR_API_KEY_FILE": good}), "file-key")
            self.assertEqual(
                resolve_api_key(None, {"RVISOR_API_KEY_FILE": good, "RVISOR_API_KEY": "env-key"}),
                "env-key",
            )
            for path in (bad, os.path.join(tmp, "missing.key")):
                with self.assertRaises(ConfigurationError):
                    resolve_api_key(None, {"RVISOR_API_KEY_FILE": path})

    def test_types_aliases_and_kv_parser(self) -> None:
        sb = SandboxInfo.from_dict({"job_id": "job-0010000000000033", "state": "running", "tier": "spot"})
        self.assertEqual(sb.id, "job-0010000000000033")
        self.assertEqual(sb.job_id, "job-0010000000000033")
        self.assertEqual(sb.tier, JobTier.SPOT)

        w1 = WorkerInfo.from_dict({"worker_id": "worker-0000000000001", "state": "ready", "active_jobs": 4})
        self.assertEqual(w1.active_jobs, 4)
        self.assertIsNone(w1.region_id)
        self.assertIsNone(w1.az_id)
        self.assertIsNone(w1.vpc_id)
        self.assertIsNone(w1.cpus)
        self.assertIsNone(w1.mem_mb)

        w3 = WorkerInfo.from_dict(
            {
                "worker_id": "worker-0000000000003",
                "state": "ready",
                "region_id": "us-west-2",
                "az_id": "us-west-2a",
                "vpc_id": "vpc-abc",
                "cpus": 32,
                "mem_mb": 131072,
            }
        )
        self.assertEqual(w3.region_id, "us-west-2")
        self.assertEqual(w3.az_id, "us-west-2a")
        self.assertEqual(w3.vpc_id, "vpc-abc")
        self.assertEqual(w3.cpus, 32)
        self.assertEqual(w3.mem_mb, 131072)

        w_empty = WorkerInfo.from_dict(
            {
                "worker_id": "worker-0000000000004",
                "state": "ready",
                "region_id": "",
                "az_id": "",
                "vpc_id": "",
            }
        )
        self.assertIsNone(w_empty.region_id)
        self.assertIsNone(w_empty.az_id)
        self.assertIsNone(w_empty.vpc_id)

        kv = parse_kv_lines("job_id=job-0000000000000007\nstate=exited\nexit_code=0\nexit_count=1\n")
        self.assertEqual(kv["job_id"], "job-0000000000000007")
        sb_kv = SandboxInfo.from_kv_text("job_id=job-0000000000000008\nstate=exited\nexit_code=0\nexit_count=1\n")
        self.assertEqual(sb_kv.job_id, "job-0000000000000008")
        self.assertIsNotNone(sb_kv.exit)
        assert sb_kv.exit is not None
        self.assertEqual(sb_kv.exit.exit_code, 0)
        self.assertEqual(sb_kv.exit.exit_count, 1)
        self.assertEqual(sb_kv.exit.reason, ExitReason.EXITED)

        # Batch tier deadline parsing (JSON + KV) and to_dict roundtrip.
        deadline = 1_700_000_060_000
        sb_batch = SandboxInfo.from_dict(
            {
                "job_id": "job-0000000000000009",
                "state": "pending",
                "tier": "batch",
                "batch_start_deadline_unix_ms": deadline,
            }
        )
        self.assertEqual(sb_batch.tier, JobTier.BATCH)
        self.assertEqual(sb_batch.batch_start_deadline_unix_ms, deadline)
        self.assertEqual(sb_batch.to_dict()["batch_start_deadline_unix_ms"], deadline)
        sb_batch_kv = SandboxInfo.from_kv_text(
            f"job_id=job-0000000000000009\nstate=pending\ntier=batch\nbatch_start_deadline_unix_ms={deadline}\n"
        )
        self.assertEqual(sb_batch_kv, sb_batch)

    def test_image_builders_and_validation(self) -> None:
        img = rvisor.Image.ubuntu_slim()
        self.assertEqual(img.name, "ubuntu-slim:latest")

        cold = rvisor.Image.cold_boot(spec_digest="a" * 64, image_digest="b" * 64)
        self.assertEqual(cold.spec_digest, "a" * 64)
        self.assertEqual(cold.image_digest, "b" * 64)

        snap = rvisor.Snapshot(snapshot_id="snap-1", manifest_digest="c" * 64)
        from_snap = rvisor.Image.from_snapshot(snap)
        self.assertEqual(from_snap.manifest_digest, "c" * 64)

        with self.assertRaises(ValueError):
            rvisor.Image.from_digest("not-hex")


class TestSdkModalSurfaceAndTransport(unittest.TestCase):
    def setUp(self) -> None:
        self._old_url = os.environ.get("RVISOR_API_URL")
        self._old_key = os.environ.get("RVISOR_API_KEY")
        reset_default_client()

    def tearDown(self) -> None:
        reset_default_client()
        if self._old_url is None:
            os.environ.pop("RVISOR_API_URL", None)
        else:
            os.environ["RVISOR_API_URL"] = self._old_url
        if self._old_key is None:
            os.environ.pop("RVISOR_API_KEY", None)
        else:
            os.environ["RVISOR_API_KEY"] = self._old_key

    def test_modal_ergonomics_full_lifecycle_and_keep_alive(self) -> None:
        srv = _MockControlPlane(api_key="dev-secret")
        try:
            os.environ["RVISOR_API_URL"] = srv.url
            os.environ["RVISOR_API_KEY"] = "dev-secret"

            self.assertTrue(rvisor.Client().health().ok)
            workers = AdminClient().list_workers()
            self.assertEqual(len(workers), 1)
            self.assertEqual(workers[0].worker_id, "worker-0000000000001")
            conns_before_default = srv.accepted_connections

            # Zero-arg Sandbox() construction + context manager cleanup.
            with rvisor.Sandbox() as sb0:
                self.assertEqual(sb0.id, "job-0000000000000001")
                self.assertEqual(sb0.job_id, "job-0000000000000001")
                self.assertIsNone(sb0.poll())
            exited0 = sb0.wait(timeout=2.0)
            self.assertIsNotNone(exited0.exit)
            assert exited0.exit is not None
            self.assertEqual(exited0.exit.exit_code, 0)
            self.assertEqual(exited0.exit.exit_count, 1)
            self.assertEqual(sb0.poll(), 0)

            # Explicit create with idempotent retry, cold-boot digest, spot tier.
            req_id = generate_request_id()
            sb1 = rvisor.Sandbox.create(
                image=rvisor.Image.cold_boot(spec_digest="1" * 64, image_digest="2" * 64),
                tier=JobTier.SPOT,
                preemption_outcome=PreemptionOutcome.STOP,
                cpu_millis=500,
                memory_mib=256,
                request_id=req_id,
            )
            sb1_retry = rvisor.Sandbox.create(request_id=req_id)
            self.assertEqual(sb1.id, sb1_retry.id)

            # Exec, snapshot, Sandbox(image=snap), fork, list, from_id, resume.
            res = sb1.exec("echo", "hello", "world", env={"K": "V"}, workdir="/work", snapshot=True)
            self.assertTrue(res.ok)
            self.assertEqual(res.stdout, "hello world\n")
            self.assertEqual(res.snapshot_id, "snap-1")

            snap = sb1.snapshot(mode=SnapshotMode.TEMPLATE)
            self.assertEqual(snap.snapshot_id, "snap-2")
            self.assertEqual(snap.captured_parts, 3)
            self.assertEqual(snap.job_id, sb1.id)
            self.assertEqual(snap.to_dict()["captured_parts"], 3)

            fork_snap = sb1.snapshot(mode=SnapshotMode.FORK)
            self.assertEqual(fork_snap.mode, SnapshotMode.FORK)
            self.assertEqual(sb1.status().state, "running")
            with rvisor.Sandbox.clone(fork_snap, tier=JobTier.SPOT) as cloned:
                self.assertNotEqual(cloned.id, sb1.id)
                self.assertEqual(cloned.info.tier, JobTier.SPOT)

            stop_snap = sb1.snapshot(mode=SnapshotMode.STOP)
            self.assertEqual(stop_snap.mode, SnapshotMode.STOP)
            self.assertEqual(sb1.status().state, "stopped")
            resumed_from_snap = rvisor.Sandbox.resume(sb1.id, manifest_digest=stop_snap)
            self.assertEqual(resumed_from_snap.id, sb1.id)
            self.assertEqual(resumed_from_snap.state, "running")

            from_snap = rvisor.Sandbox(image=snap)
            self.assertEqual(from_snap.info.manifest_digest, snap.manifest_digest)

            forked = sb1.fork(tier="spot")
            self.assertNotEqual(forked.id, sb1.id)

            attached = rvisor.Sandbox.from_id(sb1.id)
            self.assertEqual(attached.id, sb1.id)

            all_sbs = rvisor.Sandbox.list()
            self.assertGreaterEqual(len(all_sbs), 4)

            term1 = sb1.terminate(grace_ms=5000)
            self.assertEqual(term1.status, TerminateOutcome.DELIVERED)
            term2 = sb1.terminate()
            self.assertEqual(term2.status, TerminateOutcome.ALREADY_EXITED)

            # Termination is final for the id: only a stopped sandbox is resumed.
            with self.assertRaises(rvisor.ApiError) as final:
                rvisor.Sandbox.resume(sb1.id)
            self.assertEqual((final.exception.status, final.exception.code), (409, "resume_conflict"))
            self.assertEqual(sb1.status().state, "exited")

            # 404 raises NotFoundError.
            with self.assertRaises(rvisor.NotFoundError) as ctx:
                rvisor.Sandbox.from_id("job-000000000000yghz")
            self.assertEqual(ctx.exception.status, 404)

            # All sequential default-client Sandbox operations reused a single keep-alive TCP connection!
            self.assertEqual(srv.accepted_connections - conns_before_default, 1)
        finally:
            srv.close()

    def test_terminated_sandbox_refuses_pause_and_resume(self) -> None:
        srv = _MockControlPlane()
        self.addCleanup(srv.close)
        with rvisor.Client(srv.url) as client, rvisor.Sandbox(client=client) as sb:
            with self.assertRaises(rvisor.ApiError) as live:
                sb.resume()
            self.assertEqual((live.exception.status, live.exception.code), (409, "conflict"))
            snap = sb.snapshot(mode=SnapshotMode.FORK)
            sb.terminate()
            final = sb.status()
            self.assertEqual((final.state, final.attempt), ("exited", 1))
            self.assertEqual(final.last_snapshot, snap.manifest_digest)
            with self.assertRaises(rvisor.ApiError) as pause:
                sb.pause()
            self.assertEqual((pause.exception.status, pause.exception.code), (409, "not_running"))
            self.assertEqual(sb.status(), final)
            with self.assertRaises(rvisor.ApiError) as resume:
                sb.resume()
            self.assertEqual((resume.exception.status, resume.exception.code), (409, "resume_conflict"))
            self.assertEqual(sb.status(), final)
            with self.assertRaises(rvisor.ApiError) as fork:
                sb.snapshot(mode=SnapshotMode.FORK)
            self.assertEqual((fork.exception.status, fork.exception.code), (409, "not_running"))
            self.assertEqual(sb.status(), final)

    def test_pause_and_both_resume_forms(self) -> None:
        srv = _MockControlPlane()
        try:
            # No default client points at this server. The bound form must use its handle.
            with rvisor.Client(srv.url) as client:
                with rvisor.Sandbox(client=client) as sb:
                    job_id = sb.id
                    snap = sb.pause()
                    self.assertEqual(sb.pause(), snap)
                    with self.assertRaises(rvisor.ApiError) as fork:
                        sb.snapshot(mode=SnapshotMode.FORK)
                    self.assertEqual((fork.exception.status, fork.exception.code), (409, "not_running"))
                    sb.status()
                    self.assertEqual(sb.state, "stopped")
                    self.assertEqual(sb.last_snapshot, snap.manifest_digest)
                self.assertEqual(client.get_sandbox(job_id).state, "stopped")
                self.assertIs(sb.resume(manifest_digest=snap, wait=True), sb)
                self.assertEqual((sb.id, sb.state), (job_id, "running"))
                sb.pause()
                # The bound form resumes with its own client and app, and from the last snapshot when none is named.
                with rvisor.Client(srv.url) as other:
                    with self.assertRaises(ValueError):
                        sb.resume(client=other)
                with self.assertRaises(ValueError):
                    sb.resume(app=rvisor.App("another"))
                self.assertEqual(sb.state, "stopped")
                self.assertIs(sb.resume(), sb)
                self.assertEqual((sb.id, sb.state), (job_id, "running"))
                sb.pause()
                with rvisor.Sandbox.resume(job_id=job_id, client=client) as by_id:
                    self.assertIsNot(by_id, sb)
                    self.assertEqual((by_id.id, by_id.state), (job_id, "running"))

                # A state reported in another case still counts as paused when the handle leaves a context.
                sb._info = dataclasses.replace(by_id.info, state="Stopped")
                before = len(srv.requests)
                with sb:
                    pass
                self.assertEqual(len(srv.requests), before)
        finally:
            srv.close()

    def test_pause_after_stop_manifest_is_deleted(self) -> None:
        srv = _MockControlPlane()
        self.addCleanup(srv.close)
        with rvisor.Client(srv.url) as client, rvisor.Sandbox(client=client) as sb:
            snap = sb.pause()
            client.delete_snapshot(snap.manifest_digest)
            with self.assertRaises(rvisor.ApiError) as pause:
                sb.pause()
            self.assertEqual((pause.exception.status, pause.exception.code), (409, "stop_not_recorded"))
            info = sb.status()
            self.assertEqual((info.state, info.last_snapshot), ("stopped", snap.manifest_digest))
            sb.terminate()

    def test_batch_tier_within_ms_and_deadline(self) -> None:
        srv = _MockControlPlane()
        try:
            os.environ["RVISOR_API_URL"] = srv.url

            with rvisor.Client(srv.url) as client:
                before_ms = int(time.time() * 1000)
                info = client.create_sandbox(tier="batch", within_ms=60_000)
                after_ms = int(time.time() * 1000)
                self.assertEqual(info.tier, JobTier.BATCH)
                self.assertIsNotNone(info.batch_start_deadline_unix_ms)
                assert info.batch_start_deadline_unix_ms is not None
                self.assertGreaterEqual(info.batch_start_deadline_unix_ms, before_ms + 60_000)
                self.assertLessEqual(info.batch_start_deadline_unix_ms, after_ms + 60_000)

                last_body = json.loads(srv.requests[-1]["body"])
                self.assertEqual(last_body["tier"], "batch")
                self.assertEqual(last_body["within_ms"], 60_000)

                # Validation errors on non-batch tiers and invalid within_ms values.
                for bad_kwargs in (
                    {"tier": "spot", "within_ms": 60_000},
                    {"tier": "on-demand", "within_ms": 60_000},
                    {"tier": "batch", "within_ms": 0},
                    {"tier": "batch", "within_ms": -5},
                    {"tier": "batch", "within_ms": True},
                    {"tier": "batch", "within_ms": 1.5},
                ):
                    with self.assertRaises(ValueError, msg=f"expected ValueError for {bad_kwargs}"):
                        client.create_sandbox(**bad_kwargs)  # type: ignore[arg-type]

                # Even with an RVRP transport attached, batch + within_ms stays on HTTP.
                class _FailRpc:
                    def create_sandbox(self, **_kwargs: Any) -> SandboxInfo:
                        raise AssertionError("batch create must bypass RVRP")

                client._rpc = _FailRpc()  # type: ignore[assignment]
                info_via_http = client.create_sandbox(tier=JobTier.BATCH, within_ms=60_000)
                self.assertEqual(info_via_http.tier, JobTier.BATCH)
                self.assertIsNotNone(info_via_http.batch_start_deadline_unix_ms)
                client._rpc = None

            sb1 = rvisor.Sandbox(tier="batch", within_ms=60_000)
            self.assertEqual(sb1.info.tier, JobTier.BATCH)
            self.assertIsNotNone(sb1.info.batch_start_deadline_unix_ms)

            sb2 = rvisor.Sandbox.create(tier=JobTier.BATCH, within_ms=60_000)
            self.assertEqual(sb2.info.tier, JobTier.BATCH)
            self.assertIsNotNone(sb2.info.batch_start_deadline_unix_ms)
        finally:
            srv.close()

    def test_app_context_manager_and_decorator_cleanup(self) -> None:
        srv = _MockControlPlane()
        try:
            os.environ["RVISOR_API_URL"] = srv.url

            created_ids: list[str] = []
            app = rvisor.App("e2e-demo")
            with app.run():
                sb = rvisor.Sandbox(image=rvisor.Image.ubuntu_slim())
                created_ids.append(sb.id)
                self.assertEqual(sb.state, "running")

            # Exiting `with app.run():` automatically terminates tracked sandboxes.
            final = rvisor.Sandbox.from_id(created_ids[0])
            self.assertTrue(final.info.is_exited)

            # `@rvisor.App("decorated")` decorator ergonomics.
            @rvisor.App("decorated")
            def run_job() -> str:
                sb = rvisor.Sandbox()
                return sb.id

            decorated_id = run_job()
            self.assertTrue(rvisor.Sandbox.from_id(decorated_id).info.is_exited)
        finally:
            srv.close()

    def test_strict_g1_501_and_plaintext_responses(self) -> None:
        srv_strict = _MockControlPlane(strict_g1=True)
        try:
            os.environ["RVISOR_API_URL"] = srv_strict.url
            reset_default_client()
            sb = rvisor.Sandbox()
            with self.assertRaises(UnsupportedOperationError):
                sb.exec("echo", "hi")
            with self.assertRaises(UnsupportedOperationError):
                sb.snapshot()
            with self.assertRaises(UnsupportedOperationError):
                sb.fork()
            workers = AdminClient().list_workers()
            self.assertEqual(workers[0].active_jobs, 1)
        finally:
            srv_strict.close()

        srv_kv = _MockControlPlane(plaintext_mode=True)
        try:
            with AdminClient(srv_kv.url) as client:
                self.assertTrue(client.health().ok)
                info = client.create_sandbox()
                self.assertEqual(info.job_id, "job-0000000000000001")
                got = client.get_sandbox("job-0000000000000001")
                self.assertEqual(got.job_id, "job-0000000000000001")
        finally:
            srv_kv.close()

    def test_stale_socket_reconnect_and_thread_safety(self) -> None:
        srv = _MockControlPlane(close_after_first=True)
        try:
            with AdminClient(srv.url) as client:
                self.assertTrue(client.health().ok)
                # Server closed connection after request 1; client reconnects transparently.
                self.assertTrue(client.health().ok)
                self.assertEqual(srv.accepted_connections, 2)

                # Multi-threaded concurrent pool reuse.
                def worker(_: int) -> bool:
                    for _ in range(15):
                        if not client.health().ok:
                            return False
                    return True

                with ThreadPoolExecutor(max_workers=6) as ex:
                    results = list(ex.map(worker, range(6)))
                self.assertTrue(all(results))
                self.assertLessEqual(srv.accepted_connections, 10)
        finally:
            srv.close()

    def test_app_list_and_from_id_do_not_terminate_unrelated_sandboxes(self) -> None:
        srv = _MockControlPlane()
        try:
            os.environ["RVISOR_API_URL"] = srv.url
            preexisting = rvisor.Sandbox()
            self.assertEqual(preexisting.state, "running")

            app = rvisor.App("inspector")
            with app.run():
                listed = rvisor.Sandbox.list()
                self.assertTrue(any(s.id == preexisting.id for s in listed))
                attached = rvisor.Sandbox.from_id(preexisting.id)
                self.assertEqual(attached.id, preexisting.id)
                owned = rvisor.Sandbox()
                owned_id = owned.id

            # Pre-existing sandbox MUST remain running; only newly created `owned` is terminated.
            self.assertEqual(rvisor.Sandbox.from_id(preexisting.id).state, "running")
            self.assertTrue(rvisor.Sandbox.from_id(owned_id).info.is_exited)
            preexisting.terminate()
        finally:
            srv.close()

    def test_app_run_is_thread_safe_and_handles_nested_and_repeated_runs(self) -> None:
        srv = _MockControlPlane()
        try:
            os.environ["RVISOR_API_URL"] = srv.url
            app = rvisor.App("concurrent-app")

            # Nested runs isolate clients and tracked sandboxes cleanly.
            with app.run():
                outer_sb = rvisor.Sandbox()
                with app.run():
                    inner_sb = rvisor.Sandbox()
                    self.assertEqual(len(app.sandboxes), 1)
                self.assertTrue(rvisor.Sandbox.from_id(inner_sb.id).info.is_exited)
                # Outer sandbox and outer client are still alive!
                self.assertEqual(outer_sb.status().state, "running")
            self.assertTrue(rvisor.Sandbox.from_id(outer_sb.id).info.is_exited)
            self.assertEqual(app.sandboxes, [])

            # Concurrent threads invoking the same App do not cross-terminate or close each other's client.
            barrier = threading.Barrier(4)

            def run_thread(_: int) -> str:
                with app.run():
                    sb = rvisor.Sandbox()
                    barrier.wait(timeout=5.0)
                    # Every thread's sandbox must still be running before exit.
                    self.assertEqual(sb.status().state, "running")
                    return sb.id

            with ThreadPoolExecutor(max_workers=4) as ex:
                ids = list(ex.map(run_thread, range(4)))
            for jid in ids:
                self.assertTrue(rvisor.Sandbox.from_id(jid).info.is_exited)
        finally:
            srv.close()

    def test_real_multi_stale_socket_recovery_and_non_idempotent_no_retry(self) -> None:
        # Custom raw TCP server that sends Connection: keep-alive so sockets enter the pool,
        # then closes all idle server-side sockets to create REAL stale pooled sockets!
        listen_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listen_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listen_sock.bind(("127.0.0.1", 0))
        listen_sock.listen(16)
        host, port = listen_sock.getsockname()

        stop = threading.Event()
        idle_conns: list[socket.socket] = []
        idle_lock = threading.Lock()
        exec_hits = 0
        drop_next_exec_after_recv = threading.Event()
        drop_next_body_midway = threading.Event()
        three_at_once: threading.Barrier | None = threading.Barrier(3)

        def handle_peer(conn: socket.socket) -> None:
            nonlocal exec_hits
            conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            conn.settimeout(0.2)
            buf = b""
            try:
                while not stop.is_set():
                    try:
                        chunk = conn.recv(4096)
                    except socket.timeout:
                        continue
                    except OSError:
                        break
                    if not chunk:
                        break
                    buf += chunk
                    while b"\r\n\r\n" in buf:
                        hdr_end = buf.index(b"\r\n\r\n")
                        hdr_block = buf[:hdr_end].decode("ascii", errors="replace")
                        lines = hdr_block.split("\r\n")
                        method, target, _ = lines[0].split(" ", 2)
                        cl = 0
                        for ln in lines[1:]:
                            if ln.lower().startswith("content-length:"):
                                cl = int(ln.split(":", 1)[1].strip())
                        total = hdr_end + 4 + cl
                        if len(buf) < total:
                            break
                        buf = buf[total:]

                        if method == "POST" and target.endswith("/exec"):
                            exec_hits += 1
                            if drop_next_exec_after_recv.is_set():
                                drop_next_exec_after_recv.clear()
                                return  # Drop right after receiving non-idempotent exec!
                            body = b'{"exit_code":0,"stdout":"ok\\n","stderr":""}'
                            resp = (
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                                b"Connection: keep-alive\r\n"
                                + f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
                                + body
                            )
                            conn.sendall(resp)
                        elif drop_next_body_midway.is_set():
                            drop_next_body_midway.clear()
                            # Send headers claiming 100 bytes, send 5 bytes, then close!
                            conn.sendall(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                                b"Connection: keep-alive\r\nContent-Length: 100\r\n\r\n{\"st"
                            )
                            return
                        else:
                            if three_at_once is not None:
                                three_at_once.wait(timeout=10.0)
                            body = b'{"status":"ok"}'
                            resp = (
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                                b"Connection: keep-alive\r\n"
                                + f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
                                + body
                            )
                            conn.sendall(resp)
            finally:
                try:
                    conn.close()
                except OSError:
                    pass

        def accept_loop() -> None:
            listen_sock.settimeout(0.1)
            while not stop.is_set():
                try:
                    c, _ = listen_sock.accept()
                except socket.timeout:
                    continue
                except OSError:
                    break
                with idle_lock:
                    idle_conns.append(c)
                threading.Thread(target=handle_peer, args=(c,), daemon=True).start()

        def close_idle_server_sockets() -> None:
            with idle_lock:
                for c in idle_conns:
                    try:
                        c.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
                idle_conns.clear()
            for pooled in client._transport._pool:
                self.assertTrue(select.select([pooled.sock], [], [], 10.0)[0])

        t = threading.Thread(target=accept_loop, daemon=True)
        t.start()
        try:
            with AdminClient(f"http://{host}:{port}") as client:
                # The server answers only once three GET /healthz are in flight, so three sockets pool.
                with ThreadPoolExecutor(max_workers=3) as ex:
                    self.assertTrue(all(ex.map(lambda _: client.health().ok, range(3))))
                three_at_once = None
                self.assertEqual(len(client._transport._pool), 3)

                # Close ALL server-side sockets while idle in the client pool, and wait for each FIN.
                close_idle_server_sockets()

                # 1. Idempotent GET recovers in 1 retry onto a FRESH socket even with >=2 stale pooled sockets!
                self.assertTrue(client.health().ok)

                # 2. Close server-side socket again while idle; non-idempotent POST /exec probes
                #    and evicts stale socket BEFORE sending, so it succeeds on a fresh socket!
                close_idle_server_sockets()
                res = client.exec_sandbox("job-0000000000000001", ["echo", "ok"])
                self.assertTrue(res.ok)
                self.assertEqual(exec_hits, 1)

                # 3. If server drops AFTER receiving non-idempotent POST /exec on a reused socket,
                #    client MUST NOT retry (exec_hits stays 2, NOT 3!).
                drop_next_exec_after_recv.set()
                with self.assertRaises(rvisor.TransportError):
                    client.exec_sandbox("job-0000000000000001", ["echo", "once"])
                self.assertEqual(exec_hits, 2)

                # 4. Mid-body truncation after response headers MUST NOT retry even on GET!
                self.assertTrue(client.health().ok)  # prime pool
                drop_next_body_midway.set()
                with self.assertRaises(rvisor.TransportError):
                    client.health()
        finally:
            stop.set()
            listen_sock.close()
            t.join(timeout=3.0)

    def test_transport_validation_closed_keep_alive_false_and_default_cache_poisoning(self) -> None:
        from rvisor.transport import HttpTransport

        for bad_url in (
            "",
            "http://[::1",
            "http://127.0.0.1:0",
            "http://user:pass@127.0.0.1:8080",
            "http://127.0.0.1:8080?x=1",
            "http://127.0.0.1:8080#frag",
            "ftp://127.0.0.1:8080",
        ):
            with self.assertRaises(ConfigurationError, msg=f"bad_url={bad_url!r}"):
                HttpTransport(bad_url)

        srv = _MockControlPlane()
        try:
            # close() must block further requests even when keep_alive=False.
            tr = HttpTransport(srv.url, keep_alive=False)
            self.assertEqual(tr.request("GET", "/healthz").status, 200)
            tr.close()
            with self.assertRaises(rvisor.TransportError):
                tr.request("GET", "/healthz")

            # Header injection & invalid timeout validation.
            tr2 = HttpTransport(srv.url)
            try:
                with self.assertRaises(ConfigurationError):
                    tr2.request("GET", "/healthz", headers={"X-Bad": "a\x00b"})
                with self.assertRaises(ConfigurationError):
                    tr2.request("GET", "/healthz", headers={"X-Bad": "a\r\nb"})
                with self.assertRaises(ConfigurationError):
                    tr2.request("GET", "/healthz", timeout=0.0)
                with self.assertRaises(ConfigurationError):
                    tr2.request("GET", "/healthz", timeout=-1.0)
                with self.assertRaises(ConfigurationError):
                    tr2.request("GET", "/healthz", timeout=float("nan"))
            finally:
                tr2.close()

            # Transient invalid RVISOR_API_URL must NOT poison the cached default client!
            os.environ["RVISOR_API_URL"] = srv.url
            self.assertTrue(rvisor.Client().health().ok)
            os.environ["RVISOR_API_URL"] = "http://[::1"
            with self.assertRaises(ConfigurationError):
                rvisor.Client().health()
            os.environ["RVISOR_API_URL"] = srv.url
            self.assertTrue(rvisor.Client().health().ok)
        finally:
            srv.close()

    def test_protocol_edge_cases_exit_reason_exec_args_and_kv_health(self) -> None:
        self.assertEqual(ExitReason.coerce("moved"), ExitReason.MOVED)
        self.assertEqual(ExitReason.coerce("killed"), ExitReason.KILLED)

        # ExecResult null stdout/stderr and required exit_code.
        er = rvisor.ExecResult.from_dict({"exit_code": 0, "stdout": None, "stderr": None})
        self.assertEqual(er.stdout, "")
        self.assertEqual(er.stderr, "")
        with self.assertRaises(ValueError):
            rvisor.ExecResult.from_dict({"stdout": "missing exit_code"})

        # ASCII-only job_id validation (rejects Arabic-Indic digits).
        with self.assertRaises(ValueError):
            SandboxInfo.from_dict({"job_id": "\u0660:\u0661", "state": "running"})

        srv = _MockControlPlane()
        try:
            with AdminClient(srv.url) as client:
                with self.assertRaises(TypeError):
                    client.exec_sandbox("job-0000000000000001", "echo hi")  # type: ignore[arg-type]
                sb = rvisor.Sandbox(client=client)
                with self.assertRaises(TypeError):
                    sb.exec(["echo", "hi"], "extra")  # type: ignore[arg-type]
                with self.assertRaises(ValueError):
                    sb.exec("echo", "hi", timeout=-1.0)
                # Very small positive timeout clamps to >= 1 ms.
                res = sb.exec("echo", "tiny", timeout=0.0001)
                self.assertTrue(res.ok)
        finally:
            srv.close()

    def test_frontend_readonly_json_surface(self) -> None:
        srv = _MockControlPlane()
        try:
            os.environ["RVISOR_API_URL"] = srv.url
            reset_default_client()

            with AdminClient() as adm, rvisor.Sandbox(
                tier="on-demand", cpu_millis=500, memory_mib=384
            ) as sb:
                fe_sbs = adm.frontend_sandboxes()
                self.assertEqual(fe_sbs.surface, "frontend_readonly_v1")
                self.assertEqual(fe_sbs.summary.total, 1)
                self.assertEqual(fe_sbs.summary.running, 1)
                self.assertEqual(fe_sbs.summary.shard_count, 1)
                self.assertEqual([item.id for item in fe_sbs.sandboxes], [sb.id])

                fe_one = adm.frontend_sandbox(sb.id)
                self.assertEqual(fe_one.surface, "frontend_readonly_v1")
                self.assertEqual(fe_one.sandbox.id, sb.id)
                self.assertEqual(fe_one.sandbox.tenant_id, 1)
                self.assertEqual(fe_one.sandbox.cpu_millis, 500)
                self.assertEqual(fe_one.sandbox.memory_mib, 384)

                fe_workers = adm.frontend_workers()
                self.assertEqual(fe_workers.surface, "frontend_readonly_v1")
                self.assertEqual(fe_workers.summary.total, 1)
                self.assertEqual(fe_workers.summary.ready, 1)

                fe_quotas = adm.frontend_quotas(tenant_id=1)
                self.assertEqual(fe_quotas.surface, "frontend_readonly_v1")
                self.assertEqual(len(fe_quotas.quotas), 1)
                self.assertEqual(fe_quotas.quotas[0].tenant_id, 1)
                self.assertEqual(fe_quotas.quotas[0].on_demand.active_jobs, 1)
                self.assertEqual(fe_quotas.quotas[0].on_demand.active_memory_mib, 384)

                with self.assertRaises(rvisor.NotFoundError):
                    adm.frontend_quotas(tenant_id=0)
                with self.assertRaises(rvisor.NotFoundError):
                    adm.frontend_quotas(tenant_id=999)

                with self.assertRaises(ValueError):
                    adm.frontend_quotas(tenant_id=-1)
                with self.assertRaises(ValueError):
                    adm.frontend_quotas(tenant_id=1.5)  # type: ignore[arg-type]
                with self.assertRaises(ValueError):
                    adm.frontend_quotas(tenant_id=1 << 64)

                # Verify read-only enforcement (POST /v1/frontend/* -> 405) and bare ?tenant_id -> 400.
                with AdminClient(srv.url) as client:
                    with self.assertRaises(rvisor.ApiError) as ctx:
                        client._request("POST", "/v1/frontend/sandboxes", json_body={})
                    self.assertEqual(ctx.exception.status, 405)
                    with self.assertRaises(rvisor.ApiError) as bad_ctx:
                        client._request("GET", "/v1/frontend/quotas?tenant_id")
                    self.assertEqual(bad_ctx.exception.status, 400)
        finally:
            srv.close()

    def test_m5_aliases_tenants_and_ingress(self) -> None:
        srv = _MockControlPlane()
        try:
            os.environ["RVISOR_API_URL"] = srv.url
            os.environ.pop("RVISOR_API_KEY", None)
            reset_default_client()
            with AdminClient() as adm, rvisor.Sandbox(tier="on-demand") as sb:
                b = sb.bind_alias("web-primary")
                self.assertEqual(b.alias, "web-primary")
                self.assertEqual(b.job_id, sb.id)
                self.assertEqual(adm.get_alias("web-primary").job_id, sb.id)
                listed = adm.list_aliases()
                self.assertEqual([a.alias for a in listed.aliases], ["web-primary"])
                deleted = adm.delete_alias("web-primary")
                self.assertTrue(deleted.deleted)
                with self.assertRaises(rvisor.NotFoundError):
                    adm.get_alias("web-primary")
                for bad in ("../etc/passwd", ".", "..", "a/b", "a?b=1"):
                    with self.assertRaises(ValueError):
                        adm.get_alias(bad)

                created_t = adm.create_tenant(42, name="acme", issue_key=True)
                self.assertEqual(created_t.tenant_id, 42)
                self.assertEqual(created_t.name, "acme")
                self.assertIsNotNone(created_t.api_key)
                self.assertIn(42, {t.tenant_id for t in adm.list_tenants()})
                issued = adm.issue_tenant_key(42, label="ci")
                self.assertEqual(issued.label, "ci")
                self.assertEqual(len(adm.list_tenant_keys(42)), 2)
                detail = adm.get_tenant(42)
                self.assertEqual(len(detail.keys), 2)
                q = adm.get_tenant_quotas(42)
                self.assertEqual(q.tenant_id, 42)

                dom = adm.register_ingress_domain("app.example.com")
                self.assertEqual(dom.ownership_state, "pending_ownership")
                assert dom.txt_token is not None
                self.assertEqual(adm.get_ingress_domain("app.example.com").txt_token, dom.txt_token)
                verified = adm.verify_ingress_domain("app.example.com", dom.txt_token)
                self.assertEqual(verified.ownership_state, "verified")

                route = adm.upsert_ingress_route("app.example.com", job_id=sb.id, port=8080)
                self.assertEqual(route.job_id, sb.id)
                self.assertEqual(route.port, 8080)
                lk = adm.lookup_ingress("app.example.com")
                self.assertTrue(lk.routable)
                self.assertEqual(lk.job_id, sb.id)
                self.assertEqual(lk.port, 8080)
                rm = adm.delete_ingress_route("app.example.com")
                self.assertTrue(rm.deleted)
                rev = adm.revoke_ingress_domain("app.example.com")
                self.assertEqual(rev.ownership_state, "revoked")
        finally:
            srv.close()

    def test_e2e_runtime_bench_table_and_comparison(self) -> None:
        import importlib.util
        import sys

        e2e_path = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", "e2e", "run_e2e.py"))
        mod_name = "rvisor_run_e2e_test_mod"
        spec = importlib.util.spec_from_file_location(mod_name, e2e_path)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        sys.modules[mod_name] = mod
        try:
            spec.loader.exec_module(mod)
        finally:
            sys.modules.pop(mod_name, None)

        disabled = mod._collect_runtime_comparison(enabled=False)
        self.assertFalse(disabled["enabled"])
        self.assertEqual(disabled["rvisor"]["status"], "skipped")

        sample_rc = {
            "enabled": True,
            "source": "rvisor-bench",
            "workload": "freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS)",
            "columns": {
                "native": {
                    "startup_ms": {"status": "measured", "value": 0.20, "unit": "ms"},
                    "syscall_ns": {"status": "measured", "value": 78.0, "unit": "ns/call"},
                    "page_fault_us": {"status": "measured", "value": 1.15, "unit": "us/4KiB"},
                    "memory_kib": {"status": "measured", "value": 20.0, "unit": "KiB"},
                    "snapshot_ms": {"status": "empty", "reason": "no meaning for native host process"},
                    "restore_ms": {"status": "empty", "reason": "no meaning for native host process"},
                },
                "runsc": {
                    "release": "runsc version release-20261123.2",
                    "platform": "systrap",
                    "startup_ms": {"status": "measured", "value": 31.86, "unit": "ms"},
                    "syscall_ns": {"status": "measured", "value": 2142.0, "unit": "ns/call"},
                    "page_fault_us": {"status": "measured", "value": 2.09, "unit": "us/4KiB"},
                    "memory_kib": {"status": "measured", "value": 48790.0, "unit": "KiB"},
                    "snapshot_ms": {"status": "empty", "reason": "unavailable under rootless runsc do"},
                    "restore_ms": {"status": "empty", "reason": "unavailable under rootless runsc do"},
                },
                "rvisor": {
                    "release": "rvisor-warden",
                    "platform": "warden-direct",
                    "startup_ms": {"status": "measured", "value": 3.64, "unit": "ms"},
                    "syscall_ns": {"status": "measured", "value": 50529.84, "unit": "ns/call"},
                    "page_fault_us": {"status": "measured", "value": 100.29, "unit": "us/4KiB"},
                    "memory_kib": {"status": "measured", "value": 3465.0, "unit": "KiB"},
                    "snapshot_ms": {"status": "empty", "reason": "not wired"},
                    "restore_ms": {"status": "empty", "reason": "not wired"},
                },
            },
        }
        table = mod._format_runtime_table(sample_rc)
        self.assertIn("| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |", table)
        self.assertIn("3.64 ms", table)
        self.assertIn("3465.00 KiB", table)

        cur_sb = {
            "create_ms": {"p50": 1.0, "p99": 2.0},
            "runtime_comparison": sample_rc,
        }
        base_sb = {
            "create_ms": {"p50": 1.0, "p99": 2.0},
            "runtime_comparison": sample_rc,
        }
        diff_lines = mod._compare_scoreboards(cur_sb, base_sb)
        self.assertTrue(any("runtime.rvisor.startup_ms" in line for line in diff_lines))
        self.assertTrue(any("runtime.native.memory_kib" in line for line in diff_lines))

        # Defensive guard when runtime_comparison is None in a saved baseline.
        self.assertEqual(
            mod._compare_scoreboards(
                {"create_ms": {"p50": 1.0, "p99": 2.0}, "runtime_comparison": None},
                {"create_ms": {"p50": 1.0, "p99": 2.0}, "runtime_comparison": None},
            )[:1],
            ["  create_ms.p50 : 1.000 ms vs 1.000 ms (+0.000 ms / +0.0%)"],
        )

        # Invalid arguments rejected cleanly when enabled=True.
        with self.assertRaises(ValueError):
            mod._collect_runtime_comparison(enabled=True, startup_iters=0)
        with self.assertRaises(ValueError):
            mod._collect_runtime_comparison(enabled=True, syscall_iters=-1)
        with self.assertRaises(ValueError):
            mod._collect_runtime_comparison(enabled=True, pagefault_pages=0)
        with self.assertRaises(ValueError):
            mod._collect_runtime_comparison(enabled=True, runsc_platform="   ")
        with self.assertRaises(ValueError):
            mod._collect_runtime_comparison(enabled=True, warden_bin="/nonexistent/rvisor-warden-missing")

        # Exercise enabled=True with mocked rvisor-bench (both JSON success and non-zero exit).
        import tempfile
        from unittest import mock

        with tempfile.TemporaryDirectory(prefix="rvisor-e2e-rt-test-") as td:
            ok_bench = os.path.join(td, "mock-bench-ok")
            payload = json.dumps(
                {
                    "scoreboard": "runtime",
                    "host_os": "linux",
                    "host_arch": "x86_64",
                    "host_cpus": 8,
                    "workload_kind": "freestanding-static-elf",
                    "startup_iters": 2,
                    "syscall_iters": 100,
                    "pagefault_pages": 8,
                    "columns": sample_rc["columns"],
                }
            )
            with open(ok_bench, "w", encoding="utf-8") as fh:
                fh.write(f"#!/bin/sh\ncat <<'EOF'\n{payload}\nEOF\n")
            os.chmod(ok_bench, 0o755)

            with mock.patch.object(mod, "_find_workspace_binary", side_effect=lambda name, **_: ok_bench if name == "rvisor-bench" else None):
                res_ok = mod._collect_runtime_comparison(
                    enabled=True, startup_iters=2, syscall_iters=100, pagefault_pages=8
                )
            self.assertEqual(res_ok["source"], "rvisor-bench")
            self.assertEqual(res_ok["host_cpus"], 8)
            self.assertEqual(res_ok["rvisor"]["status"], "measured")
            self.assertAlmostEqual(res_ok["rvisor"]["p50_ms"], 3.64)

            fail_bench = os.path.join(td, "mock-bench-fail")
            with open(fail_bench, "w", encoding="utf-8") as fh:
                fh.write("#!/bin/sh\necho 'simulated bench boom' >&2\nexit 7\n")
            os.chmod(fail_bench, 0o755)

            true_bin = mod.shutil.which("true")
            self.assertIsNotNone(true_bin)
            with (
                mock.patch.object(mod, "_find_workspace_binary", side_effect=lambda name, **_: fail_bench if name == "rvisor-bench" else None),
                mock.patch.object(mod.shutil, "which", side_effect=lambda name: true_bin if name == "true" else None),
            ):
                res_fail = mod._collect_runtime_comparison(
                    enabled=True, startup_iters=2, syscall_iters=100, pagefault_pages=8
                )
            self.assertEqual(res_fail["source"], "fallback-true")
            self.assertIn("rc=7", res_fail["rvisor_bench_error"])
            self.assertIn("simulated bench boom", res_fail["rvisor_bench_error"])
            self.assertIn("simulated bench boom", res_fail["rvisor"]["reason"])
            self.assertIn("simulated bench boom", mod._format_runtime_table(res_fail))

    def test_inline_spec_create_argv_env_tty(self) -> None:
        captured: list[dict[str, Any]] = []

        class _CaptureHandler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length).decode("utf-8"))
                captured.append(body)
                resp = json.dumps(
                    {
                        "job_id": "job-0000000000000009",
                        "state": "running",
                        "image": body.get("image"),
                        "spec_digest": "cd" * 32,
                    }
                ).encode("utf-8")
                self.send_response(201)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(resp)))
                self.end_headers()
                self.wfile.write(resp)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), _CaptureHandler)
        th = threading.Thread(target=srv.serve_forever, daemon=True)
        th.start()
        try:
            url = f"http://127.0.0.1:{srv.server_port}"
            with rvisor.Client(url=url) as client:
                info = client.create_sandbox(
                    image="ubuntu",
                    argv=["/bin/bash", "-i"],
                    env={"TERM": "xterm-256color"},
                    tty=True,
                    wait_ready=True,
                )
                self.assertEqual(info.job_id, "job-0000000000000009")
                self.assertEqual(info.image, "ubuntu")
                self.assertEqual(info.spec_digest, "cd" * 32)
                self.assertEqual(captured[-1]["image"], "ubuntu")
                self.assertEqual(captured[-1]["argv"], ["/bin/bash", "-i"])
                self.assertEqual(captured[-1]["env"], {"TERM": "xterm-256color"})
                self.assertIs(captured[-1]["tty"], True)

                sb = rvisor.Sandbox.create(client=client, image="ubuntu", tty=False, wait=True)
                self.assertEqual(sb.id, "job-0000000000000009")
                self.assertIs(captured[-1]["tty"], False)

                with self.assertRaises(ValueError):
                    client.create_sandbox(tty=True)
                with self.assertRaises(ValueError):
                    client.create_sandbox(image="ubuntu", spec_digest="ab" * 32, tty=True)
                with self.assertRaises(ValueError):
                    client.create_sandbox(image="ubuntu", argv="/bin/bash")
        finally:
            srv.shutdown()
            srv.server_close()
            th.join(timeout=2.0)

    def test_e2e_net_tier_parsing(self) -> None:
        import importlib.util
        import sys

        e2e_path = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", "e2e", "run_e2e.py"))
        mod_name = "rvisor_run_e2e_net_tier_test_mod"
        spec = importlib.util.spec_from_file_location(mod_name, e2e_path)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        sys.modules[mod_name] = mod
        try:
            spec.loader.exec_module(mod)
        finally:
            sys.modules.pop(mod_name, None)

        self.assertIn("net", mod._ALL_TIERS)
        self.assertEqual(mod._parse_tiers("net"), ["net"])
        self.assertEqual(mod._parse_tiers("g1,m5,net"), ["g1", "m5", "net"])
        self.assertIn("net", mod._parse_tiers("all"))

    def test_wave2a_ergonomic_contracts(self) -> None:
        # 1. Crisp top-level __all__ (<= 32 symbols), no redundant `rvisor.rvisor`, py.typed present.
        self.assertLessEqual(len(rvisor.__all__), 32)
        self.assertGreaterEqual(len(rvisor.__all__), 25)
        self.assertFalse(hasattr(rvisor, "rvisor"))
        self.assertTrue(os.path.isfile(os.path.join(os.path.dirname(rvisor.__file__), "py.typed")))

        # 2. RvisorTimeoutError subclasses builtin TimeoutError and does not shadow it in rvisor.errors.
        self.assertTrue(issubclass(rvisor.RvisorTimeoutError, TimeoutError))
        self.assertFalse(hasattr(rvisor.errors, "TimeoutError"))

        # 3. Snapshot.id resolves snapshot_id / manifest_digest cleanly.
        snap = rvisor.Snapshot(snapshot_id="snap-abc", manifest_digest="d" * 64)
        self.assertEqual(snap.id, "snap-abc")

        # 4. Image supports all 5 explicit kwargs and defaults to tier='spot'.
        i_name = rvisor.Image(name="ubuntu:24.04")
        i_oci = rvisor.Image(oci="ghcr.io/org/app:v1")
        i_df = rvisor.Image(dockerfile="FROM python:3.12-slim\nRUN pip install httpx")
        i_sid = rvisor.Image(snapshot_id="e" * 64)
        i_sname = rvisor.Image(snapshot_name="warm-base")
        self.assertEqual(i_name.name, "ubuntu:24.04")
        self.assertEqual(i_oci.name, "ghcr.io/org/app:v1")
        self.assertIsNotNone(i_df.build_recipe)
        self.assertEqual(i_sid.manifest_digest, "e" * 64)
        self.assertEqual(i_sname.snapshot_name, "warm-base")
        self.assertEqual(i_df.tier, JobTier.SPOT)

        # 5. Image build_recipe with steps NEVER silently drops on Sandbox.create.
        srv = _MockControlPlane()
        try:
            with rvisor.Client(srv.url) as client:
                with self.assertRaises(NotImplementedError):
                    rvisor.Sandbox.create(image=i_df, client=client)
                with self.assertRaises(NotImplementedError):
                    rvisor.Sandbox.create(
                        image=rvisor.Image.debian_slim().pip_install("numpy"),
                        client=client,
                    )
        finally:
            srv.close()

        # 6. Default tiers: Sandbox=on-demand, Function/Workflow/Step/Image=spot.
        app = rvisor.App("tier-defaults")

        @app.function()
        def f1() -> int:
            return 1

        @app.workflow()
        def w1() -> int:
            return 2

        @app.cron("*/5 * * * *")
        def c1() -> int:
            return 3

        @app.cls()
        class MyWorker:
            pass

        self.assertEqual(f1.tier, JobTier.SPOT)
        self.assertEqual(w1.tier, JobTier.SPOT)
        self.assertEqual(c1.tier, JobTier.SPOT)
        self.assertIsNotNone(c1.schedule)
        self.assertEqual(c1.schedule.expr, "*/5 * * * *")  # type: ignore[union-attr]
        self.assertEqual(MyWorker._rvisor_cls_spec["tier"], "spot")  # type: ignore[attr-defined]


if __name__ == "__main__":
    unittest.main()
