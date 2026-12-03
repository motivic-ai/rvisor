"""Unit and in-process fake-API tests for dashboard_load (load.py and report.py)."""

from __future__ import annotations

import base64
import http.server
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable
import unittest
from unittest import mock
import urllib.parse

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

import job_ids
import load as load_mod
import report as report_mod


def _dashboard_threads() -> list[threading.Thread]:
    return [t for t in threading.enumerate() if t.name.startswith("dashboard-")]


class _FakeApiState:
    def __init__(
        self,
        *,
        api_key: str = "test-bearer-key",
        inject_duplicate_id: bool = False,
        inject_duplicate_exited_id: bool = False,
        inject_drop_live_id: bool = False,
        workers_403: bool = False,
        list_status_override: int | None = None,
        list_raw_body_override: bytes | None = None,
        chunked: bool = False,
        drop_on_list_calls: set[int] | None = None,
        list_faults: list[str] | None = None,
        create_failures: list[str] | None = None,
        create_failure_plans: list[list[str]] | None = None,
        first_attempt_create_failures: list[str] | None = None,
        terminate_failures: list[str] | None = None,
        fail_writes_after: int | None = None,
        slow_list_delay_s: float = 0.0,
        create_delay_s: float = 0.0,
        terminate_delay_s: float = 0.0,
        paged_inject_repeat: bool = False,
        paged_inject_skip: bool = False,
        paged_refuse_cursor: bool = False,
        serve_metrics: bool = False,
        metrics_status_override: int | None = None,
        metrics_statuses: list[int] | None = None,
        on_create: Callable[[str | None, str | None], None] | None = None,
        on_terminate: Callable[[str], None] | None = None,
        on_list: Callable[[int], None] | None = None,
        on_workers: Callable[[int], None] | None = None,
        on_detail: Callable[[str], None] | None = None,
        on_metrics: Callable[[str], None] | None = None,
    ) -> None:
        self.api_key = api_key
        self.inject_duplicate_id = inject_duplicate_id
        self.inject_duplicate_exited_id = inject_duplicate_exited_id
        self.inject_drop_live_id = inject_drop_live_id
        self.workers_403 = workers_403
        self.list_status_override = list_status_override
        self.list_raw_body_override = list_raw_body_override
        self.chunked = chunked
        self.drop_on_list_calls = set(drop_on_list_calls or ())
        self.list_faults = list(list_faults or [])
        self.create_failures = list(create_failures or [])
        self.create_failure_plans = [list(p) for p in (create_failure_plans or [])]
        self.create_failures_by_request: dict[str, list[str]] = {}
        self.first_attempt_create_failures = list(first_attempt_create_failures or [])
        self.terminate_failures = list(terminate_failures or [])
        self.served_faults: dict[tuple[str, str], int] = {}
        self.fail_writes_after = fail_writes_after
        self.slow_list_delay_s = slow_list_delay_s
        self.create_delay_s = create_delay_s
        self.terminate_delay_s = terminate_delay_s
        self.paged_inject_repeat = paged_inject_repeat
        self.paged_inject_skip = paged_inject_skip
        self.paged_refuse_cursor = paged_refuse_cursor
        self.serve_metrics = serve_metrics
        self.metrics_status_override = metrics_status_override
        self.metrics_statuses = list(metrics_statuses or [])
        self.on_create = on_create
        self.on_terminate = on_terminate
        self.on_list = on_list
        self.on_workers = on_workers
        self.on_detail = on_detail
        self.on_metrics = on_metrics

        self.lock = threading.Lock()
        self.next_seq = 1
        self.jobs: dict[str, dict[str, Any]] = {}
        self.request_id_map: dict[str, str] = {}
        self.seen_create_request_ids: set[str] = set()
        self.create_request_ids: list[str | None] = []
        self.create_idempotency_keys: list[str | None] = []
        self.create_headers: list[dict[str, str]] = []
        self.sent_wire_bytes: dict[str, list[int]] = {}
        self.event_trace: list[tuple[str, Any]] = []
        self.write_trace: list[tuple[str, Any]] = []
        self.request_log: list[tuple[str, str, str, str]] = []
        self.workers_hits = 0
        self.list_hits = 0
        self.detail_hits = 0
        self.metrics_hits = 0
        self.write_hits = 0
        self._gates: list[threading.Event] = []

    def register_gate(self, ev: threading.Event) -> threading.Event:
        with self.lock:
            self._gates.append(ev)
        return ev

    def release_all_gates(self) -> None:
        with self.lock:
            gates = list(self._gates)
        for ev in gates:
            ev.set()

    def record_event(self, kind: str, detail: Any) -> None:
        with self.lock:
            self.event_trace.append((kind, detail))

    def live_ids(self) -> list[str]:
        with self.lock:
            return [jid for jid, job in self.jobs.items() if job["state"] != "exited"]

    def live_count(self) -> int:
        return len(self.live_ids())

    def record_wire(self, path: str, nbytes: int) -> None:
        with self.lock:
            self.sent_wire_bytes.setdefault(path, []).append(nbytes)


def _make_handler(state: _FakeApiState) -> type[http.server.BaseHTTPRequestHandler]:
    class _Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, _fmt: str, *_args: Any) -> None:
            return

        def _send_raw(
            self,
            status: int,
            reason: str,
            body: bytes,
            *,
            record_path: str | None = None,
            use_chunked: bool = False,
        ) -> None:
            conn_hdr = "close" if self.close_connection else "keep-alive"
            if use_chunked:
                mid = max(1, len(body) // 2)
                parts = [body[:mid], body[mid:]] if len(body) > 1 else ([body] if body else [])
                wire_body = b"".join(f"{len(p):x}\r\n".encode("ascii") + p + b"\r\n" for p in parts)
                wire_body += b"0\r\n\r\n"
                head = (
                    f"HTTP/1.1 {status} {reason}\r\n"
                    f"Content-Type: application/json\r\n"
                    f"Transfer-Encoding: chunked\r\n"
                    f"Connection: {conn_hdr}\r\n"
                    f"\r\n"
                ).encode("ascii")
                raw = head + wire_body
            else:
                raw = (
                    f"HTTP/1.1 {status} {reason}\r\n"
                    f"Content-Type: application/json\r\n"
                    f"Content-Length: {len(body)}\r\n"
                    f"Connection: {conn_hdr}\r\n"
                    f"\r\n"
                ).encode("ascii") + body
            if record_path is not None:
                state.record_wire(record_path, len(raw))
            self.wfile.write(raw)
            self.wfile.flush()

        def _send_json(
            self,
            status: int,
            reason: str,
            payload: dict[str, Any],
            *,
            record_path: str | None = None,
        ) -> None:
            body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
            self._send_raw(
                status,
                reason,
                body,
                record_path=record_path,
                use_chunked=(state.chunked and record_path is not None),
            )

        def _check_auth(self) -> bool:
            if self.headers.get("Authorization") != f"Bearer {state.api_key}":
                self.close_connection = True
                self._send_json(
                    401,
                    "Unauthorized",
                    {"error": "unauthorized", "message": "invalid or missing bearer key"},
                )
                return False
            return True

        def _read_raw_body(self) -> bytes:
            length = int(self.headers.get("Content-Length", "0") or "0")
            return self.rfile.read(length) if length > 0 else b""

        def _send_fault(self, fault: str, *, record_path: str | None = None) -> bool:
            if fault == "401":
                self._send_json(
                    401,
                    "Unauthorized",
                    {"error": "unauthorized", "message": "injected 401"},
                    record_path=record_path,
                )
                return True
            if fault == "503":
                self._send_json(
                    503,
                    "Service Unavailable",
                    {"error": "log_unavailable", "message": "log temporarily unavailable"},
                    record_path=record_path,
                )
                return True
            if fault == "503_obj":
                long_msg = (
                    "Authorization: Bearer top-secret-token\n"
                    "raft log quorum unavailable " + ("x" * 400)
                )
                self._send_json(
                    503,
                    "Service Unavailable",
                    {
                        "error": {
                            "code": "log_unavailable",
                            "message": long_msg,
                            "x-api-key": "should-be-stripped",
                            "headers": {"Authorization": "Bearer top-secret-token"},
                        }
                    },
                    record_path=record_path,
                )
                return True
            if fault in ("503_secrets", "400_secrets"):
                status = 400 if fault == "400_secrets" else 503
                reason = "Bad Request" if status == 400 else "Service Unavailable"
                long_code = "日本語" * 40
                raw_payload = (
                    '{"error":{'
                    + f'"code":"{long_code}",'
                    + f'"message":"upstream err key={state.api_key} Bearer inline-bearer-sec Basic inline-basic-sec",'
                    + '"api-key":"field-apikey-sec",'
                    + '"token":"field-token-sec",'
                    + '"tok\\u0065n":"esc\\u002dsec",'
                    + '"upstream_url":"https:\\/\\/urluser:urlpass-sec@internal.example\\/v1",'
                    + '"headers":{"Authorization":"Bearer hdr-bearer-sec"}'
                    + "}}"
                ).encode("utf-8")
                self._send_raw(status, reason, raw_payload, record_path=record_path)
                return True
            if fault == "503_raw_secret":
                self._send_raw(
                    503,
                    "Service Unavailable",
                    f"plain body raw-body-sec {state.api_key}".encode("utf-8"),
                    record_path=record_path,
                )
                return True
            if fault in ("503_code_key", "400_code_key"):
                status = 400 if fault == "400_code_key" else 503
                reason = "Bad Request" if status == 400 else "Service Unavailable"
                self._send_json(
                    status,
                    reason,
                    {"error": {"code": f"err_{state.api_key}", "message": "upstream failure"}},
                    record_path=record_path,
                )
                return True
            if fault == "503_prose":
                self._send_json(
                    503,
                    "Service Unavailable",
                    {
                        "error": {
                            "code": "upstream_error",
                            "message": "Connection: refused by peer while refreshing token",
                        }
                    },
                    record_path=record_path,
                )
                return True
            if fault == "503_empty":
                self._send_raw(503, "Service Unavailable", b"", record_path=record_path)
                return True
            if fault in ("202", "202_bigint"):
                body = b'{"x":' + b"9" * 5000 + b"}" if fault == "202_bigint" else b"{}"
                self._send_raw(202, "Accepted", body, record_path=record_path)
                return True
            if fault == "drop":
                self.close_connection = True
                return True
            return False

        def do_POST(self) -> None:
            if not self._check_auth():
                return
            split = urllib.parse.urlsplit(self.path)
            raw_body = self._read_raw_body()
            body = json.loads(raw_body.decode("utf-8")) if raw_body.strip() else {}
            with state.lock:
                state.request_log.append(
                    ("POST", split.path, split.query, raw_body.decode("utf-8", errors="replace"))
                )
            path = split.path
            if path == "/v1/sandboxes":
                req_id = body.get("request_id")
                idem_key = self.headers.get("Idempotency-Key")
                hdrs_lower = {k.lower(): v for k, v in self.headers.items()}
                with state.lock:
                    state.create_request_ids.append(req_id if isinstance(req_id, str) else None)
                    state.create_idempotency_keys.append(idem_key)
                    state.create_headers.append(hdrs_lower)
                    req_key = (
                        req_id
                        if isinstance(req_id, str)
                        else (idem_key if isinstance(idem_key, str) else None)
                    )
                    is_first_attempt = (
                        req_key is not None and req_key not in state.seen_create_request_ids
                    )
                    if req_key is not None:
                        state.seen_create_request_ids.add(req_key)
                    if is_first_attempt and state.create_failure_plans:
                        assert req_key is not None
                        state.create_failures_by_request[req_key] = list(
                            state.create_failure_plans.pop(0)
                        )
                    state.write_hits += 1
                    w_hits = state.write_hits
                    fault: str | None = None
                    if req_key is not None and state.create_failures_by_request.get(req_key):
                        fault = state.create_failures_by_request[req_key].pop(0)
                    elif is_first_attempt and state.first_attempt_create_failures:
                        fault = state.first_attempt_create_failures.pop(0)
                    elif state.create_failures:
                        fault = state.create_failures.pop(0)
                    elif (
                        is_first_attempt
                        and state.fail_writes_after is not None
                        and w_hits > state.fail_writes_after
                    ):
                        fault = "503"
                    if fault is not None:
                        state.served_faults[("create", fault)] = (
                            state.served_faults.get(("create", fault), 0) + 1
                        )
                if fault in (
                    "401",
                    "400_code_key",
                    "400_secrets",
                    "503",
                    "503_code_key",
                    "503_obj",
                    "503_secrets",
                    "503_raw_secret",
                    "503_prose",
                    "503_empty",
                    "202",
                    "202_bigint",
                    "drop",
                ):
                    if state.on_create is not None:
                        state.on_create(req_id if isinstance(req_id, str) else None, fault)
                    self._send_fault(fault)
                    return
                if state.create_delay_s > 0.0:
                    time.sleep(state.create_delay_s / 2.0)
                with state.lock:
                    dedup = isinstance(req_id, str) and req_id in state.request_id_map
                    if dedup:
                        job = dict(state.jobs[state.request_id_map[req_id]])
                    else:
                        jid = job_ids.format_job_id(0, state.next_seq)
                        state.next_seq += 1
                        job = {
                            "job_id": jid,
                            "state": "running",
                            "runtime": "rvisor",
                            "worker_id": "worker-0000000000001",
                            "attempt": 1,
                            "epoch": 1,
                            "tier": str(body.get("tier", "on_demand")),
                            "tenant_id": 1,
                        }
                        state.jobs[jid] = job
                        if isinstance(req_id, str):
                            state.request_id_map[req_id] = jid
                    state.write_trace.append(("create_dedup" if dedup else "create", job["job_id"]))
                if fault == "drop_after_commit":
                    if state.on_create is not None:
                        state.on_create(req_id if isinstance(req_id, str) else None, fault)
                    self.close_connection = True
                    return
                if state.on_create is not None:
                    state.on_create(req_id if isinstance(req_id, str) else None, fault)
                if state.create_delay_s > 0.0:
                    time.sleep(state.create_delay_s / 2.0)
                if dedup:
                    self._send_json(200, "OK", job)
                else:
                    self._send_json(201, "Created", job)
                return

            if path.startswith("/v1/sandboxes/") and path.endswith("/terminate"):
                jid = path[len("/v1/sandboxes/") : -len("/terminate")]
                with state.lock:
                    state.write_hits += 1
                    tfault = state.terminate_failures.pop(0) if state.terminate_failures else None
                    if tfault is not None:
                        state.served_faults[("terminate", tfault)] = (
                            state.served_faults.get(("terminate", tfault), 0) + 1
                        )
                if tfault in (
                    "401",
                    "400_code_key",
                    "400_secrets",
                    "503",
                    "503_code_key",
                    "503_obj",
                    "503_secrets",
                    "503_raw_secret",
                    "503_prose",
                    "503_empty",
                    "drop",
                ):
                    self._send_fault(tfault)
                    return
                if state.on_terminate is not None:
                    state.on_terminate(jid)
                with state.lock:
                    state.write_trace.append(("terminate", jid))
                    job = state.jobs.get(jid)
                    if job is None:
                        self._send_json(
                            404,
                            "Not Found",
                            {"error": "not_found", "message": f"sandbox {jid} not found"},
                        )
                        return
                    already = job["state"] == "exited"
                    job["state"] = "exited"
                    job["exit"] = {
                        "reason": "terminated",
                        "exit_code": 0,
                        "exited_at_unix_ms": 0,
                        "exit_count": 1,
                    }
                if state.terminate_delay_s > 0.0:
                    time.sleep(state.terminate_delay_s)
                self._send_json(
                    200,
                    "OK",
                    {"job_id": jid, "status": "already_exited" if already else "delivered"},
                )
                return

            self._send_json(404, "Not Found", {"error": "not_found", "message": "unknown route"})

        def do_GET(self) -> None:
            if not self._check_auth():
                return
            split = urllib.parse.urlsplit(self.path)
            with state.lock:
                state.request_log.append(("GET", split.path, split.query, ""))
            path = split.path
            qs = urllib.parse.parse_qs(split.query, keep_blank_values=True)
            rec_key = self.path

            if path == "/v1/frontend/sandboxes":
                with state.lock:
                    state.list_hits += 1
                    hit_no = state.list_hits
                    state.event_trace.append(("list", hit_no))
                    lfault = (
                        state.list_faults.pop(0)
                        if hit_no not in state.drop_on_list_calls and state.list_faults
                        else None
                    )
                    if lfault is not None:
                        state.served_faults[("sandboxes_list", lfault)] = (
                            state.served_faults.get(("sandboxes_list", lfault), 0) + 1
                        )
                if hit_no in state.drop_on_list_calls:
                    self.close_connection = True
                    return
                if lfault is not None and self._send_fault(lfault, record_path=rec_key):
                    return
                if state.on_list is not None:
                    state.on_list(hit_no)
                if state.slow_list_delay_s > 0.0:
                    time.sleep(state.slow_list_delay_s)
                if state.list_status_override is not None:
                    self._send_json(
                        state.list_status_override,
                        "Error",
                        {"error": "injected_error"},
                        record_path=rec_key,
                    )
                    return
                if state.list_raw_body_override is not None:
                    self._send_raw(200, "OK", state.list_raw_body_override, record_path=rec_key)
                    return

                limit_raw = qs.get("limit", [None])[0]
                cursor_raw = qs.get("cursor", [None])[0]
                paginated = (limit_raw is not None) or (cursor_raw is not None)
                if paginated:
                    if limit_raw is not None:
                        if not limit_raw.isdigit() or int(limit_raw) < 1:
                            self._send_json(
                                400,
                                "Bad Request",
                                {"error": "invalid_request", "message": "`limit` must be >= 1"},
                                record_path=rec_key,
                            )
                            return
                        limit = min(int(limit_raw), 500)
                    else:
                        limit = 100

                    def _ord_key(jid_s: str) -> tuple[int, int]:
                        sh, sq = job_ids.parse_job_id(jid_s)
                        return sq, sh

                    def _enc_tok(obj: dict[str, Any]) -> str:
                        raw = json.dumps(obj, separators=(",", ":")).encode("utf-8")
                        return base64.urlsafe_b64encode(raw).decode("ascii").rstrip("=")

                    def _dec_tok(tok: str) -> dict[str, Any] | None:
                        try:
                            pad = "=" * ((4 - len(tok) % 4) % 4)
                            raw = base64.urlsafe_b64decode(tok + pad)
                            obj = json.loads(raw.decode("utf-8"))
                            return obj if isinstance(obj, dict) else None
                        except Exception:
                            return None

                    with state.lock:
                        all_items = [dict(j) for j in state.jobs.values()]

                    if cursor_raw is not None:
                        if state.paged_refuse_cursor:
                            self._send_json(
                                400,
                                "Bad Request",
                                {"error": "invalid_cursor", "message": "cursor rejected by fake API"},
                                record_path=rec_key,
                            )
                            return
                        tok = _dec_tok(cursor_raw)
                        if tok is None or "pos" not in tok or "wm" not in tok:
                            self._send_json(
                                400,
                                "Bad Request",
                                {"error": "invalid_cursor", "message": "malformed cursor token"},
                                record_path=rec_key,
                            )
                            return
                        last_key = (int(tok["pos"][0]), int(tok["pos"][1]))
                        wm_map = {int(s): int(mx) for s, mx in tok["wm"]}
                        filtered = [
                            j
                            for j in all_items
                            if _ord_key(j["job_id"]) < last_key
                            and _ord_key(j["job_id"])[0] <= wm_map.get(_ord_key(j["job_id"])[1], -1)
                        ]
                        filtered.sort(key=lambda j: _ord_key(j["job_id"]), reverse=True)
                        if state.paged_inject_skip and filtered:
                            filtered = filtered[1:]
                        has_more = len(filtered) > limit
                        page_items = filtered[:limit]
                        if state.paged_inject_repeat:
                            dup_jid = job_ids.format_job_id(last_key[1], last_key[0])
                            with state.lock:
                                dup_job = state.jobs.get(dup_jid)
                                if dup_job is not None:
                                    page_items = [dict(dup_job)] + page_items[: max(0, limit - 1)]
                        wm_pairs = tok["wm"]
                    else:
                        wm_dict: dict[int, int] = {}
                        for j in all_items:
                            sq, sh = _ord_key(j["job_id"])
                            wm_dict[sh] = max(wm_dict.get(sh, 0), sq)
                        wm_pairs = [[sh, wm_dict[sh]] for sh in sorted(wm_dict)]
                        all_items.sort(key=lambda j: _ord_key(j["job_id"]), reverse=True)
                        has_more = len(all_items) > limit
                        page_items = all_items[:limit]

                    next_cur = (
                        _enc_tok({"pos": list(_ord_key(page_items[-1]["job_id"])), "wm": wm_pairs})
                        if (has_more and page_items)
                        else None
                    )
                    payload = {
                        "surface": "frontend_readonly_v1",
                        "sandboxes": page_items,
                        "limit": limit,
                        "next_cursor": next_cur,
                        "watermark": _enc_tok({"wm": wm_pairs}),
                    }
                    self._send_json(200, "OK", payload, record_path=rec_key)
                    return

                with state.lock:
                    items = [dict(j) for j in state.jobs.values()]
                if state.inject_drop_live_id:
                    for idx, item in enumerate(items):
                        if item["state"] != "exited":
                            items.pop(idx)
                            break
                if state.inject_duplicate_id:
                    for item in items:
                        if item["state"] != "exited":
                            items.append(dict(item))
                            break
                if state.inject_duplicate_exited_id:
                    for item in items:
                        if item["state"] == "exited":
                            items.append(dict(item))
                            break
                running = sum(1 for i in items if i["state"] == "running")
                exited = sum(1 for i in items if i["state"] == "exited")
                payload = {
                    "surface": "frontend_readonly_v1",
                    "sandboxes": items,
                    "summary": {
                        "total": len(items),
                        "pending": 0,
                        "placed": 0,
                        "running": running,
                        "exited": exited,
                        "shard_count": 1,
                    },
                }
                self._send_json(200, "OK", payload, record_path=rec_key)
                return

            if path.startswith("/v1/frontend/sandboxes/") and path.endswith("/metrics"):
                jid = path[len("/v1/frontend/sandboxes/") : -len("/metrics")]
                with state.lock:
                    state.metrics_hits += 1
                    state.event_trace.append(("metrics", jid))
                    job = state.jobs.get(jid)
                    snap = dict(job) if job is not None else None
                    m_override = (
                        state.metrics_statuses.pop(0)
                        if state.metrics_statuses
                        else state.metrics_status_override
                    )
                if state.on_metrics is not None:
                    state.on_metrics(jid)
                if m_override is not None and m_override != 200:
                    self._send_json(
                        m_override,
                        "Error",
                        {"error": "not_found" if m_override == 404 else "method_not_allowed", "message": "metrics route unavailable"},
                        record_path=rec_key,
                    )
                    return
                if not state.serve_metrics and m_override is None:
                    self._send_json(
                        404,
                        "Not Found",
                        {"error": "not_found", "message": "unknown route"},
                        record_path=rec_key,
                    )
                    return
                if snap is None:
                    self._send_json(
                        404,
                        "Not Found",
                        {"error": "not_found", "message": f"sandbox {jid} not found"},
                        record_path=rec_key,
                    )
                    return
                t0 = int(qs.get("t0", ["0"])[0])
                t1 = int(qs.get("t1", ["0"])[0])
                payload = {
                    "surface": "frontend_readonly_v1",
                    "job_id": jid,
                    "t0": t0,
                    "t1": t1,
                    "points": [{"ts_ms": t1, "cpu_millis": 100, "memory_mib": 64}],
                }
                self._send_json(200, "OK", payload, record_path=rec_key)
                return

            if path.startswith("/v1/frontend/sandboxes/"):
                jid = path[len("/v1/frontend/sandboxes/") :]
                with state.lock:
                    state.detail_hits += 1
                    state.event_trace.append(("detail", jid))
                    job = state.jobs.get(jid)
                    snap = dict(job) if job is not None else None
                if state.on_detail is not None:
                    state.on_detail(jid)
                if snap is None:
                    self._send_json(
                        404,
                        "Not Found",
                        {"error": "not_found", "message": f"sandbox {jid} not found"},
                        record_path=rec_key,
                    )
                    return
                snap["surface"] = "frontend_readonly_v1"
                snap["cpu_millis"] = 1000
                snap["memory_mib"] = 256
                self._send_json(200, "OK", snap, record_path=rec_key)
                return

            if path == "/v1/frontend/workers":
                with state.lock:
                    state.workers_hits += 1
                    wh = state.workers_hits
                    state.event_trace.append(("workers", wh))
                    active = sum(1 for j in state.jobs.values() if j["state"] != "exited")
                if state.on_workers is not None:
                    state.on_workers(wh)
                if state.workers_403:
                    self._send_json(
                        403,
                        "Forbidden",
                        {"error": "forbidden", "message": "tenant API keys cannot list workers"},
                        record_path=rec_key,
                    )
                    return
                payload = {
                    "surface": "frontend_readonly_v1",
                    "workers": [
                        {
                            "worker_id": "worker-0000000000001",
                            "state": "ready",
                            "endpoint": "127.0.0.1:0",
                            "arch": "arm64",
                            "reclaimable": False,
                            "draining": False,
                            "cpu_millis_total": 64000,
                            "cpu_millis_available": 63000,
                            "memory_mib_total": 65536,
                            "memory_mib_available": 65280,
                            "active_jobs": active,
                            "lease_term": 1,
                        }
                    ],
                    "summary": {"total": 1, "ready": 1, "draining": 0, "reclaimable": 0},
                }
                self._send_json(200, "OK", payload, record_path=rec_key)
                return

            self._send_json(
                404, "Not Found", {"error": "not_found", "message": "unknown frontend route"}
            )

    return _Handler


class _FakeApiServer:
    def __init__(self, state: _FakeApiState) -> None:
        self.state = state
        self._srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _make_handler(state))
        self._srv.daemon_threads = False
        self._srv.block_on_close = True
        self.port = self._srv.server_port
        self.url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(
            target=self._srv.serve_forever,
            kwargs={"poll_interval": 0.01},
            name="fake-api-server",
            daemon=False,
        )
        self._stopped_accepting = False
        self._closed = False
        self._ctl_lock = threading.Lock()

    def __enter__(self) -> _FakeApiServer:
        self._thread.start()
        return self

    def stop_accepting(self) -> None:
        """Stop accepting new connections and close the listening socket immediately."""
        with self._ctl_lock:
            if self._stopped_accepting:
                return
            self._stopped_accepting = True
        self._srv.shutdown()
        self._srv.socket.close()

    def close(self) -> None:
        self.state.release_all_gates()
        self.stop_accepting()
        with self._ctl_lock:
            if self._closed:
                return
            self._closed = True
        self._srv.server_close()
        self._thread.join(timeout=5.0)

    def __exit__(self, *_exc: Any) -> None:
        self.close()


def _read_jsonl(path: Path) -> list[dict[str, Any]]:
    with open(path, "r", encoding="utf-8") as fh:
        return [json.loads(line) for line in fh if line.strip()]


def _with_env(updates: dict[str, str | None]) -> Any:
    class _EnvCtx:
        def __enter__(self) -> None:
            self._saved = {k: os.environ.get(k) for k in updates}
            for k, v in updates.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

        def __exit__(self, *_exc: Any) -> None:
            for k, v in self._saved.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

    return _EnvCtx()


class DashboardLoadTests(unittest.TestCase):
    def test_wrong_bearer_key_fails_cleanly_and_401_not_counted_as_success(self) -> None:
        state = _FakeApiState(api_key="secret-123")
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            # 1. With resources > 0: seeding fails immediately with 401 (no retries).
            out1 = Path(tmp) / "auth_seed.jsonl"
            cfg1 = load_mod.LoadConfig(out=str(out1), resources=2, viewers=1, duration=0.2)
            with self.assertRaises(Exception) as ctx:
                load_mod.run_load(cfg1, api_url=srv.url, api_key="wrong-key")
            self.assertEqual(getattr(ctx.exception, "status", None), 401)
            self.assertEqual(state.live_count(), 0)
            comp1 = [r for r in _read_jsonl(out1) if r["type"] == "complete"][0]
            self.assertEqual(comp1["seed_retries"], 0)
            self.assertGreaterEqual(comp1["seed_failures"], 1)
            self.assertTrue(comp1["cleanup_all_terminated"])

            # 2. Through main() with resources=0: viewers hit 401, main returns non-zero,
            #    no sandbox is left, and every 401 is counted as an error (0 successful reads).
            out2 = Path(tmp) / "auth_view.jsonl"
            env = {
                "RVISOR_API_URL": srv.url,
                "RVISOR_API_KEY": "wrong-key",
                "RVISOR_API_KEY_FILE": None,
                "RVISOR_RPC_URL": None,
            }
            with _with_env(env):
                rc = load_mod.main(
                    [
                        "--out",
                        str(out2),
                        "--resources",
                        "0",
                        "--viewers",
                        "1",
                        "--duration",
                        "0.25",
                        "--interval",
                        "0.02",
                        "--detail-per-poll",
                        "0",
                    ]
                )
            self.assertNotEqual(rc, 0)
            self.assertEqual(state.live_count(), 0)
            records2 = _read_jsonl(out2)
            reqs = [r for r in records2 if r["type"] == "request"]
            self.assertGreater(len(reqs), 0)
            self.assertTrue(all(r["status"] == 401 and r["error"] == "http_401" for r in reqs))
            list_reqs = [r for r in reqs if r["route"] == "sandboxes_list"]
            self.assertTrue(all(r["checked"] is False for r in list_reqs))
            summary = report_mod.summarize_file(out2)
            self.assertEqual(summary.list_reads_checked, 0)
            for rs in summary.routes:
                self.assertEqual(rs.errors, rs.n)

    def test_seed_history_cleanup_exact_wire_bytes_and_chunked(self) -> None:
        for chunked in (False, True):
            with self.subTest(chunked=chunked):
                state = _FakeApiState(api_key="key-ok", chunked=chunked)
                with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / "run.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=6,
                        history=4,
                        viewers=2,
                        duration=0.25,
                        interval=0.02,
                        detail_per_poll=2,
                        seed=42,
                    )
                    complete = load_mod.run_load(cfg, api_url=srv.url, api_key="key-ok")

                    self.assertEqual(state.live_count(), 0)
                    self.assertTrue(complete["cleanup_all_terminated"])
                    self.assertEqual(complete["cleanup_in_doubt"], 0)
                    self.assertFalse(complete["interrupted"])
                    self.assertIsNone(complete["signal"])
                    self.assertIsInstance(complete["dropped_polls"], int)
                    self.assertEqual(complete["seeded_count"], 6)
                    self.assertEqual(complete["history_created"], 4)
                    self.assertEqual(complete["history_terminated"], 4)
                    self.assertEqual(complete["first_list_exited_entries"], 4)
                    self.assertEqual(complete["cleanup_created_total"], 10)
                    self.assertEqual(complete["cleanup_terminated_total"], 10)
                    self.assertGreater(complete["window_s"], 0.0)
                    self.assertGreaterEqual(complete["harness_cpu_s"], 0.0)

                    records = _read_jsonl(out)
                    meta = [r for r in records if r["type"] == "meta"][0]
                    self.assertNotIn("api_key", json.dumps(meta))
                    self.assertNotIn("seed", meta)
                    self.assertEqual(meta["args"]["seed"], 42)
                    self.assertTrue(meta["utc_start"].endswith("Z"))
                    self.assertEqual([r for r in records if r["type"] == "violation"], [])

                    reqs = [r for r in records if r["type"] == "request"]
                    self.assertGreater(len(reqs), 0)
                    recorded_by_path: dict[str, list[int]] = {}
                    for r in reqs:
                        recorded_by_path.setdefault(r["path"], []).append(r["bytes"])
                        if r["route"] == "sandboxes_list":
                            self.assertIn("intended_send_s", r)
                            self.assertIn("lateness_s", r)
                            self.assertIn("intended_latency_s", r)
                            self.assertNotIn("poll_offset_s", r)
                        else:
                            self.assertIn("poll_offset_s", r)
                            self.assertNotIn("intended_send_s", r)
                            self.assertNotIn("lateness_s", r)
                            self.assertNotIn("intended_latency_s", r)
                    for path, sent_list in state.sent_wire_bytes.items():
                        self.assertEqual(sorted(recorded_by_path.get(path, [])), sorted(sent_list))

                    rendered = report_mod.format_report(report_mod.summarize_file(out))
                    self.assertIn("list send lateness ms p50=", rendered)
                    self.assertNotIn("harness: list send lateness", rendered)
                    self.assertIn(f"dropped_polls: {complete['dropped_polls']}", rendered)
                    self.assertIn("harness: cpu ", rendered)
                    self.assertIn("% of one core)", rendered)
                    self.assertIn("seeding: retries=0 failures=0", rendered)
                    self.assertIn("in_doubt=0", rendered)
                    for line in rendered.splitlines():
                        if line.startswith(("workers_list ", "sandbox_detail ")):
                            cells = line.split()
                            self.assertEqual(cells[7:11], ["-", "-", "-", "-"])

    def test_viewer_connection_error_no_silent_retry(self) -> None:
        # 2nd GET /v1/frontend/sandboxes drops the keep-alive connection; must record 1 error,
        # never retry silently, and the 3rd GET must open a fresh connection and succeed.
        state = _FakeApiState(api_key="k", drop_on_list_calls={2})
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "drop.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=2,
                viewers=1,
                duration=0.3,
                interval=0.02,
                detail_per_poll=0,
                seed=1,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(state.live_count(), 0)
            records = _read_jsonl(out)
            lists = [r for r in records if r.get("route") == "sandboxes_list"]
            lists.sort(key=lambda r: r["poll"])
            self.assertGreaterEqual(len(lists), 3)
            self.assertEqual(lists[0]["status"], 200)
            self.assertIsNone(lists[0]["error"])
            self.assertTrue(lists[0]["checked"])

            self.assertEqual(lists[1]["status"], 0)
            self.assertIsNotNone(lists[1]["error"])
            self.assertFalse(lists[1]["checked"])
            self.assertGreaterEqual(lists[1]["done_s"], lists[1]["actual_send_s"])

            self.assertEqual(lists[2]["status"], 200)
            self.assertIsNone(lists[2]["error"])
            self.assertTrue(lists[2]["checked"])

    def test_poll_parses_list_after_dependent_requests(self) -> None:
        state = _FakeApiState(api_key="k")
        check_times: list[float] = []
        orig_check = load_mod.check_list_consistency

        def _spy_check(sandboxes: Any, required_live: Any) -> Any:
            state.record_event("check", len(check_times))
            check_times.append(time.monotonic())
            return orig_check(sandboxes, required_live)

        with (
            _FakeApiServer(state) as srv,
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(load_mod, "check_list_consistency", side_effect=_spy_check),
        ):
            out = Path(tmp) / "order.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=3,
                viewers=1,
                duration=0.3,
                interval=0.02,
                detail_per_poll=2,
                seed=2,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            records = _read_jsonl(out)
            reqs = [r for r in records if r["type"] == "request"]
            polls = sorted({r["poll"] for r in reqs})
            self.assertEqual(len(check_times), len(polls))
            # At least 2 polls must have executed all 3 dependent requests (1 workers + 2 detail);
            # a poll straddling window_end may legitimately skip dependent requests once stop_event sets.
            polls_with_full_deps = 0
            for idx, poll_no in enumerate(polls):
                deps = [r for r in reqs if r["poll"] == poll_no and r["route"] != "sandboxes_list"]
                if len(deps) == 3:
                    polls_with_full_deps += 1
                if deps:
                    last_dep_done = max(r["done_s"] for r in deps)
                    self.assertGreaterEqual(check_times[idx], last_dep_done)
            self.assertGreaterEqual(polls_with_full_deps, 2)

            # Verify causal event order in server trace: every full poll runs
            # list -> workers -> detail -> detail -> check with no check interleaved earlier.
            trace = [kind for kind, _ in state.event_trace]
            full_patterns = 0
            i = 0
            while i < len(trace):
                if trace[i] == "list":
                    j = i + 1
                    while j < len(trace) and trace[j] != "check":
                        j += 1
                    self.assertLess(j, len(trace))
                    between = trace[i + 1 : j]
                    if between == ["workers", "detail", "detail"]:
                        full_patterns += 1
                    i = j + 1
                else:
                    self.fail(f"unexpected event outside list..check block: {trace[i]!r} in {trace!r}")
            self.assertGreaterEqual(full_patterns, 2)

    def test_checked_false_on_failed_or_malformed_list_reads(self) -> None:
        cases = [
            ("http_500", {"list_status_override": 500}),
            ("bad_json", {"list_raw_body_override": b"not-json{"}),
            ("missing_list", {"list_raw_body_override": b'{"surface":"frontend_readonly_v1"}'}),
        ]
        for label, kwargs in cases:
            with self.subTest(case=label):
                state = _FakeApiState(api_key="k", **kwargs)
                with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / f"{label}.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=2,
                        viewers=1,
                        duration=0.25,
                        interval=0.02,
                        detail_per_poll=0,
                    )
                    load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                    self.assertEqual(state.live_count(), 0)
                    lists = [r for r in _read_jsonl(out) if r.get("route") == "sandboxes_list"]
                    self.assertGreater(len(lists), 0)
                    self.assertTrue(all(r["checked"] is False and r["error"] is not None for r in lists))
                    summary = report_mod.summarize_file(out)
                    self.assertEqual(summary.list_reads_checked, 0)
                    list_rs = [r for r in summary.routes if r.route == "sandboxes_list"][0]
                    self.assertEqual(list_rs.errors, list_rs.n)

    def test_thread_start_failure_and_keyboard_interrupt_cleanup(self) -> None:
        # 1. Thread.start fails after churn workers started and before scheduler starts.
        state1 = _FakeApiState(api_key="k")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "start_fail.jsonl"
            started: list[threading.Thread] = []
            with _FakeApiServer(state1) as srv:
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=4,
                    viewers=2,
                    duration=2.0,
                    interval=0.1,
                    event_rate=10.0,
                    churn_concurrency=2,
                    seed=5,
                )
                orig_start = threading.Thread.start

                def _flaky_start(self_t: threading.Thread) -> None:
                    if self_t.name == "dashboard-churn-sched":
                        raise RuntimeError("injected thread start failure")
                    if self_t.name.startswith("dashboard-churn-"):
                        started.append(self_t)
                    orig_start(self_t)

                with mock.patch.object(threading.Thread, "start", _flaky_start):
                    with self.assertRaisesRegex(RuntimeError, "injected thread start failure"):
                        load_mod.run_load(cfg, api_url=srv.url, api_key="k")

                self.assertEqual(len(started), 2)
                self.assertTrue(all(not t.is_alive() for t in started))
                self.assertEqual(state1.live_count(), 0)
                self.assertEqual(_dashboard_threads(), [])
            comp = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp["cleanup_all_terminated"])

        # 2. KeyboardInterrupt in main thread during the measurement window (gated on first list hit).
        first_list_seen = threading.Event()
        state2 = _FakeApiState(api_key="k", on_list=lambda _hit: first_list_seen.set())
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "sigint.jsonl"
            with _FakeApiServer(state2) as srv:
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=4,
                    viewers=2,
                    duration=10.0,
                    interval=0.05,
                    event_rate=10.0,
                    churn_concurrency=2,
                    seed=6,
                )
                orig_wait = load_mod._wait_until

                def _interrupt_main(target_s: float, stop_ev: threading.Event) -> bool:
                    if threading.current_thread() is threading.main_thread():
                        self.assertTrue(first_list_seen.wait(timeout=5.0))
                        raise KeyboardInterrupt()
                    return orig_wait(target_s, stop_ev)

                with mock.patch.object(load_mod, "_wait_until", side_effect=_interrupt_main):
                    with self.assertRaises(KeyboardInterrupt):
                        load_mod.run_load(cfg, api_url=srv.url, api_key="k")

                self.assertEqual(state2.live_count(), 0)
                self.assertEqual(_dashboard_threads(), [])
            comp2 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp2["cleanup_all_terminated"])
            self.assertTrue(comp2["interrupted"])
            self.assertEqual(comp2["signal"], "SIGINT")
            self.assertIn("KeyboardInterrupt", comp2["error"])

        # 3. Joining raises, yet cleanup of created sandboxes still runs.
        state3 = _FakeApiState(api_key="k")
        with _FakeApiServer(state3) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "join_fail.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=3,
                viewers=1,
                duration=0.2,
                interval=0.02,
                detail_per_poll=0,
            )
            orig_join = threading.Thread.join
            raised_once = False
            deferred: list[threading.Thread] = []

            def _flaky_join(self_t: threading.Thread, timeout: float | None = None) -> None:
                nonlocal raised_once
                if not raised_once and self_t.name.startswith("dashboard-viewer-"):
                    raised_once = True
                    deferred.append(self_t)
                    raise RuntimeError("injected join failure")
                orig_join(self_t, timeout=timeout)

            try:
                with mock.patch.object(threading.Thread, "join", _flaky_join):
                    with self.assertRaisesRegex(RuntimeError, "injected join failure"):
                        load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            finally:
                for t in deferred:
                    orig_join(t, timeout=5.0)

            self.assertEqual(state3.live_count(), 0)
            self.assertEqual(_dashboard_threads(), [])
            comp3 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp3["cleanup_all_terminated"])

    def test_cleanup_on_midway_exception(self) -> None:
        state = _FakeApiState(api_key="key-err")

        def _boom(phase: str) -> None:
            if phase == "after_seed":
                raise RuntimeError("injected midway failure")

        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "fail.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=8,
                history=2,
                viewers=1,
                duration=1.0,
                interval=0.2,
                seed=7,
            )
            with self.assertRaisesRegex(RuntimeError, "injected midway failure"):
                load_mod.run_load(cfg, api_url=srv.url, api_key="key-err", on_phase=_boom)

            self.assertEqual(state.live_count(), 0)
            self.assertEqual(_dashboard_threads(), [])
            comp = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp["cleanup_all_terminated"])
            self.assertEqual(comp["cleanup_created_total"], 10)
            self.assertEqual(comp["cleanup_terminated_total"], 10)
            self.assertIn("injected midway failure", comp["error"])

    def test_duplicate_live_exited_and_missing_violations(self) -> None:
        cases = [
            ("live_dup", {"inject_duplicate_id": True}, 0, "duplicate"),
            ("exited_dup", {"inject_duplicate_exited_id": True}, 2, "duplicate"),
            ("missing_live", {"inject_drop_live_id": True}, 0, "missing"),
        ]
        for label, state_kwargs, hist, expected_kind in cases:
            with self.subTest(case=label):
                state = _FakeApiState(api_key="k", **state_kwargs)
                with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / f"{label}.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=4,
                        history=hist,
                        viewers=1,
                        duration=0.25,
                        interval=0.02,
                        detail_per_poll=0,
                        seed=3,
                    )
                    load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                    self.assertEqual(state.live_count(), 0)
                    violations = [r for r in _read_jsonl(out) if r["type"] == "violation"]
                    self.assertGreater(len(violations), 0)
                    self.assertTrue(all(v["kind"] == expected_kind for v in violations))
                    if expected_kind == "duplicate":
                        self.assertTrue(all(v["count"] == 2 for v in violations))

    def test_check_viewers_limits_parsing_and_report_shows_lateness(self) -> None:
        state = _FakeApiState(api_key="k", inject_duplicate_id=True)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "unchecked.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=4,
                viewers=2,
                check_viewers=1,
                duration=0.25,
                interval=0.02,
                detail_per_poll=0,
                seed=3,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            records = _read_jsonl(out)
            lists = [r for r in records if r.get("route") == "sandboxes_list"]
            self.assertTrue(all(r["checked"] == (r["viewer"] == 0) for r in lists))
            self.assertTrue(any(not r["checked"] for r in lists))
            violations = [r for r in records if r["type"] == "violation"]
            self.assertGreater(len(violations), 0)
            self.assertTrue(all(v["viewer"] == 0 for v in violations))
            text = report_mod.format_report(report_mod.summarize_file(out))
            checked = sum(1 for r in lists if r["checked"])
            self.assertIn(f"list reads checked={checked}", text)
            self.assertIn("list send lateness ms p50=", text)
            self.assertNotIn("harness: list send lateness", text)

    def test_in_flux_ids_not_reported_under_churn(self) -> None:
        state = _FakeApiState(api_key="k", create_delay_s=0.03, terminate_delay_s=0.03)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "flux.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=6,
                viewers=2,
                duration=0.4,
                interval=0.03,
                detail_per_poll=1,
                event_rate=20.0,
                burst_factor=2.0,
                burst_seconds=0.15,
                seed=9,
            )
            complete = load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(state.live_count(), 0)
            self.assertTrue(complete["cleanup_all_terminated"])
            self.assertGreater(complete["churn_succeeded_events"], 0)
            self.assertEqual([r for r in _read_jsonl(out) if r["type"] == "violation"], [])

        tracker = load_mod.LifecycleTracker()
        t_create_before = tracker.record_created_live("job-0000000000000001")
        req_send = t_create_before + 0.01
        resp_done = req_send + 0.02
        tracker._active_windows["job-0000000000000002"] = [req_send + 0.005, None]
        tracker._active_windows["job-0000000000000003"] = [t_create_before, req_send + 0.01]
        tracker._active_windows["job-0000000000000004"] = [t_create_before, resp_done + 0.01]
        req_ids = set(tracker.required_live_ids(req_send, resp_done))
        self.assertEqual(req_ids, {"job-0000000000000001", "job-0000000000000004"})
        viols, exited = load_mod.check_list_consistency(
            [{"job_id": "job-0000000000000001", "state": "running"}, {"job_id": "job-0000000000000004", "state": "running"}],
            list(req_ids),
        )
        self.assertEqual(viols, [])
        self.assertEqual(exited, 0)

    def test_workers_403_skipped_with_reason(self) -> None:
        state = _FakeApiState(api_key="tenant-key", workers_403=True)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "w403.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=2,
                viewers=1,
                duration=0.25,
                interval=0.02,
                detail_per_poll=1,
                seed=5,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="tenant-key")
            self.assertEqual(state.live_count(), 0)
            self.assertEqual(state.workers_hits, 1)
            records = _read_jsonl(out)
            skips = [r for r in records if r["type"] == "route_skip"]
            self.assertEqual(len(skips), 1)
            self.assertEqual(skips[0]["route"], "workers_list")
            self.assertEqual(skips[0]["status"], 403)
            self.assertEqual(skips[0]["reason"], "http_403_forbidden")
            list_reqs = [r for r in records if r.get("route") == "sandboxes_list"]
            self.assertGreaterEqual(len(list_reqs), 3)

    def test_slow_response_intended_latency_and_scheduled_window(self) -> None:
        # Gate poll 0 to push poll 1 well past its intended tick, then gate poll 1 until
        # strictly after the scheduled window end so it deterministically finishes in the drain tail.
        duration_s = 0.5
        interval_s = 0.03
        release_poll1 = threading.Event()
        release_poll2 = threading.Event()
        poll1_entered = threading.Event()
        poll2_entered = threading.Event()
        t_mark_holder: list[float] = []

        def _on_phase(phase: str) -> None:
            if phase == "before_measure":
                t_mark_holder.append(time.monotonic())

        def _on_list(hit_no: int) -> None:
            if hit_no == 1:
                poll1_entered.set()
                release_poll1.wait(timeout=5.0)
            elif hit_no == 2:
                poll2_entered.set()
                release_poll2.wait(timeout=5.0)

        state = _FakeApiState(api_key="k", on_list=_on_list)
        state.register_gate(release_poll1)
        state.register_gate(release_poll2)

        def _controller() -> None:
            if poll1_entered.wait(timeout=5.0):
                # Hold poll 0 past 3 intervals (>= 0.15s) while still leaving >= 0.6s in the window.
                time.sleep(3.0 * interval_s)
                release_poll1.set()
            if poll2_entered.wait(timeout=5.0):
                # Hold poll 1 until strictly after t_mark + duration_s + 0.05s >= t_end.
                target = (t_mark_holder[0] if t_mark_holder else time.monotonic()) + duration_s + 0.05
                rem = target - time.monotonic()
                if rem > 0.0:
                    time.sleep(rem)
                release_poll2.set()

        ctl = threading.Thread(target=_controller, name="test-slow-gate", daemon=True)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            ctl.start()
            out = Path(tmp) / "slow.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=2,
                viewers=1,
                duration=duration_s,
                interval=interval_s,
                detail_per_poll=0,
                seed=11,
            )
            complete = load_mod.run_load(cfg, api_url=srv.url, api_key="k", on_phase=_on_phase)
            ctl.join(timeout=5.0)
            self.assertEqual(state.live_count(), 0)
            self.assertEqual(_dashboard_threads(), [])
            # window_s is capped at the scheduled window, not inflated by poll 1's drain tail.
            self.assertAlmostEqual(complete["window_s"], duration_s, delta=0.02)
            lists = [r for r in _read_jsonl(out) if r.get("route") == "sandboxes_list"]
            lists.sort(key=lambda r: r["poll"])
            self.assertEqual(len(lists), 2)
            # Poll 1 waited behind poll 0's 3-interval hold past its intended_send_s.
            self.assertGreater(lists[1]["intended_latency_s"] - lists[1]["actual_latency_s"], interval_s)
            # Poll 1 started inside the window and finished strictly after measure_end_s.
            self.assertLess(lists[1]["actual_send_s"], complete["measure_end_s"])
            self.assertGreater(lists[1]["done_s"], complete["measure_end_s"])
            # Remaining ticks in [t_start, window_end) were dropped and counted.
            self.assertGreater(complete["dropped_polls"], 0)
            rendered = report_mod.format_report(report_mod.summarize_file(out))
            self.assertIn(f"\ndropped_polls: {complete['dropped_polls']}\n", f"\n{rendered}\n")

    def test_seeding_retries_503_transport_idempotency_and_exhaustion(self) -> None:
        with mock.patch.object(load_mod, "_SEED_RETRY_BASE_S", 0.005):
            # 1. Recoverable 503s and transport drop after server commit: retries reuse request_id
            #    so no duplicate sandbox is created.
            state1 = _FakeApiState(
                api_key="k",
                create_failures=["drop_after_commit", "drop", "503", "503"],
            )
            with _FakeApiServer(state1) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "retry_ok.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=1,
                    history=1,
                    viewers=1,
                    duration=0.2,
                    interval=0.02,
                    detail_per_poll=0,
                    seed_concurrency=1,
                )
                comp = load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                self.assertEqual(state1.live_count(), 0)
                self.assertTrue(comp["cleanup_all_terminated"])
                self.assertEqual(comp["cleanup_in_doubt"], 0)
                self.assertEqual(comp["seed_retries"], 4)
                self.assertEqual(comp["seed_failures"], 0)
                self.assertEqual(comp["cleanup_created_total"], 2)
                self.assertEqual(len(state1.jobs), 2)
                # All 5 attempts for the first sandbox carried the exact same request_id and Idempotency-Key.
                self.assertEqual(len(set(state1.create_request_ids[:5])), 1)
                self.assertEqual(state1.create_request_ids[:5], state1.create_idempotency_keys[:5])
                rendered = report_mod.format_report(report_mod.summarize_file(out))
                self.assertIn("seeding: retries=4 failures=0", rendered)

            # 2. Exhausted 503 retries (>5 retries) fail the run, resolve the in-doubt id in cleanup,
            #    and leave zero live sandboxes.
            state2 = _FakeApiState(api_key="k", create_failures=["503"] * 6)
            with _FakeApiServer(state2) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "retry_fail.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=1,
                    viewers=1,
                    duration=0.1,
                    seed_concurrency=1,
                )
                with self.assertRaises(Exception) as ctx:
                    load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                self.assertEqual(getattr(ctx.exception, "status", None), 503)
                self.assertEqual(state2.live_count(), 0)
                comp2 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                self.assertEqual(comp2["seed_retries"], 5)
                self.assertEqual(comp2["seed_failures"], 1)
                self.assertEqual(comp2["cleanup_in_doubt"], 0)
                self.assertTrue(comp2["cleanup_all_terminated"])

            # 3. Churn creates are measured events and are never retried inline during measurement;
            #    in-doubt churn creates are resolved off the timing path (and at cleanup if needed).
            state3 = _FakeApiState(api_key="k")

            def _inject_churn_503(phase: str) -> None:
                if phase == "after_seed":
                    with state3.lock:
                        state3.first_attempt_create_failures.extend(["503", "503"])

            with _FakeApiServer(state3) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "churn_no_retry.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=2,
                    viewers=1,
                    duration=0.3,
                    interval=0.02,
                    event_rate=40.0,
                    churn_concurrency=1,
                )
                comp3 = load_mod.run_load(
                    cfg, api_url=srv.url, api_key="k", on_phase=_inject_churn_503
                )
                self.assertEqual(state3.live_count(), 0)
                self.assertEqual(comp3["seed_retries"], 0)
                self.assertGreaterEqual(comp3["churn_failed_events"], 2)
                self.assertEqual(comp3["cleanup_in_doubt"], 0)
                self.assertTrue(comp3["cleanup_all_terminated"])

    def test_in_doubt_creates_resolved_and_unreachable_cleanup(self) -> None:
        with mock.patch.object(load_mod, "_SEED_RETRY_BASE_S", 0.005):
            # 1. Seed create commits server-side and drops response, then every retry gets 503.
            #    Cleanup resolves the in-doubt request_id (same Idempotency-Key) and terminates it.
            state1 = _FakeApiState(
                api_key="k",
                create_failures=["drop_after_commit", "503", "503", "503", "503", "503"],
            )
            with _FakeApiServer(state1) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "in_doubt_seed.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=1,
                    viewers=1,
                    duration=0.2,
                    interval=0.02,
                    seed_concurrency=1,
                )
                with self.assertRaises(Exception) as ctx:
                    load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                self.assertEqual(getattr(ctx.exception, "status", None), 503)
                self.assertEqual(state1.live_count(), 0)
                # Only 1 sandbox was ever committed on the server (idempotent resolution, no duplicate).
                self.assertEqual(len(state1.jobs), 1)
                # 6 seed attempts + 1 cleanup resolution attempt all reused the exact same request_id.
                self.assertEqual(len(state1.create_request_ids), 7)
                self.assertEqual(len(set(state1.create_request_ids)), 1)
                self.assertEqual(state1.create_request_ids, state1.create_idempotency_keys)
                comp1 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                self.assertEqual(comp1["cleanup_in_doubt"], 0)
                self.assertEqual(comp1["cleanup_remaining"], 0)
                self.assertTrue(comp1["cleanup_all_terminated"])

            # 2. Churn create commits server-side and drops response (plus 503 on the SDK's single
            #    reused-socket retry so the churn event fails): not retried by the harness during
            #    measurement, resolved and terminated during cleanup with the same request_id/Idempotency-Key.
            state2 = _FakeApiState(api_key="k")
            seed_creates_seen: list[int] = []

            def _after_seed_churn_drop(phase: str) -> None:
                if phase == "after_seed":
                    with state2.lock:
                        seed_creates_seen.append(len(state2.create_request_ids))
                        state2.create_failures.extend(["drop_after_commit", "503"])

            with _FakeApiServer(state2) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "in_doubt_churn.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=2,
                    viewers=1,
                    duration=0.25,
                    interval=0.02,
                    event_rate=20.0,
                    churn_concurrency=1,
                )
                comp2 = load_mod.run_load(
                    cfg, api_url=srv.url, api_key="k", on_phase=_after_seed_churn_drop
                )
                self.assertEqual(state2.live_count(), 0)
                self.assertEqual(comp2["cleanup_in_doubt"], 0)
                self.assertTrue(comp2["cleanup_all_terminated"])
                self.assertGreaterEqual(comp2["churn_failed_events"], 1)
                # Every create (seed, churn, cleanup) carried an explicit request_id matching Idempotency-Key.
                self.assertTrue(all(isinstance(r, str) and len(r) == 32 for r in state2.create_request_ids))
                self.assertEqual(state2.create_request_ids, state2.create_idempotency_keys)
                # The failed churn create's request_id appeared again at cleanup resolution.
                churn_and_cleanup_ids = state2.create_request_ids[seed_creates_seen[0] :]
                self.assertGreater(len(churn_and_cleanup_ids), len(set(churn_and_cleanup_ids)))

            # 3. Seed create cancelled during retry backoff after drop_after_commit:
            #    worker 0 commits+drops and enters backoff; worker 1 fails with 401 and sets stop_event.
            #    Cleanup resolves worker 0's in-doubt create and leaves zero live sandboxes.
            backoff_entered = threading.Event()

            def _on_create_backoff(_rid: str | None, fault: str | None) -> None:
                if fault == "drop_after_commit":
                    backoff_entered.set()
                elif fault == "401":
                    backoff_entered.wait(timeout=5.0)

            state3 = _FakeApiState(
                api_key="k",
                create_failures=["drop_after_commit", "401"],
                on_create=_on_create_backoff,
            )
            state3.register_gate(backoff_entered)
            with mock.patch.object(load_mod, "_SEED_RETRY_BASE_S", 1.0):
                with _FakeApiServer(state3) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / "in_doubt_backoff.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=2,
                        viewers=0,
                        duration=0.2,
                        seed_concurrency=2,
                    )
                    with self.assertRaises(Exception) as ctx:
                        load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                    self.assertEqual(getattr(ctx.exception, "status", None), 401)
                    self.assertTrue(backoff_entered.is_set())
                    self.assertEqual(state3.live_count(), 0)
                    self.assertEqual(len(state3.jobs), 1)
                    comp3 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                    self.assertEqual(comp3["cleanup_in_doubt"], 0)
                    self.assertTrue(comp3["cleanup_all_terminated"])

            # 4. Fake API becomes unreachable before cleanup resolves an in-doubt create:
            #    cleanup_in_doubt > 0, cleanup_all_terminated is False, and main() exits non-zero.
            stop_requested = threading.Event()
            listening_stopped = threading.Event()

            def _drop_and_stop(_rid: str | None, fault: str | None) -> None:
                if fault == "drop_after_commit":
                    stop_requested.set()
                    listening_stopped.wait(timeout=5.0)

            state4 = _FakeApiState(
                api_key="k",
                create_failures=["drop_after_commit"],
                on_create=_drop_and_stop,
            )
            state4.register_gate(listening_stopped)

            with _FakeApiServer(state4) as srv, tempfile.TemporaryDirectory() as tmp:
                def _stopper() -> None:
                    if stop_requested.wait(timeout=5.0):
                        srv.stop_accepting()
                        listening_stopped.set()

                stopper_t = threading.Thread(target=_stopper, name="test-srv-stopper", daemon=True)
                stopper_t.start()
                out = Path(tmp) / "in_doubt_unreachable.jsonl"
                env = {
                    "RVISOR_API_URL": srv.url,
                    "RVISOR_API_KEY": "k",
                    "RVISOR_API_KEY_FILE": None,
                    "RVISOR_RPC_URL": None,
                }
                try:
                    with _with_env(env):
                        rc = load_mod.main(
                            [
                                "--out",
                                str(out),
                                "--resources",
                                "0",
                                "--viewers",
                                "0",
                                "--duration",
                                "0.4",
                                "--interval",
                                "0.02",
                                "--event-rate",
                                "20",
                                "--churn-concurrency",
                                "1",
                            ]
                        )
                finally:
                    stop_requested.set()
                    stopper_t.join(timeout=5.0)
                self.assertNotEqual(rc, 0)
                comp4 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                self.assertGreater(comp4["cleanup_in_doubt"], 0)
                self.assertFalse(comp4["cleanup_all_terminated"])
                self.assertGreater(comp4["cleanup_errors"], 0)
                resolve = comp4["error_breakdown"]["cleanup"]["resolve"]
                self.assertEqual(sum(resolve["by_transport"].values()), comp4["cleanup_errors"])
                self.assertEqual(_dashboard_threads(), [])

    def test_cleanup_failures_are_broken_down_by_status_and_code(self) -> None:
        # Three refusals in a row use up one sandbox's terminate attempts; the other one terminates.
        state = _FakeApiState(api_key="k", terminate_failures=["503", "503", "503"])
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            cfg = load_mod.LoadConfig(
                out=str(Path(tmp) / "cleanup.jsonl"),
                resources=2,
                viewers=0,
                duration=0.1,
                interval=0.02,
                detail_per_poll=0,
                seed_concurrency=1,
            )
            comp = load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(
                (comp["cleanup_errors"], comp["cleanup_remaining"], comp["cleanup_all_terminated"]),
                (1, 1, False),
            )
            cleanup = comp["error_breakdown"]["cleanup"]["terminate"]
            self.assertEqual(cleanup["by_status"], {"503": 1})
            self.assertEqual(sum(cleanup["by_status_code"].values()), 1)
            (samples,) = cleanup["samples"].values()
            self.assertEqual((len(samples), samples[0]["status"]), (1, 503))
            self.assertEqual(comp["error_breakdown"]["churn"], {})
            rendered = report_mod.format_report(report_mod.summarize_file(Path(cfg.out)))
            self.assertIn("cleanup", rendered)
            self.assertEqual(_dashboard_threads(), [])

    def test_in_doubt_cleanup_records_last_failure(self) -> None:
        digit_limit = sys.get_int_max_str_digits()
        sys.set_int_max_str_digits(4300)
        self.addCleanup(sys.set_int_max_str_digits, digit_limit)
        for route, resolve_failures, terminate_failures, status, code in (
            ("terminate", [], ["503"] * 3, 503, "log_unavailable"),
            ("resolve", ["401", "401", "503"], [], 503, "log_unavailable"),
            ("resolve", ["503", "503", "202"], [], 202, "(other)"),
            ("resolve", ["202_bigint"] * 3, [], 202, "(none)"),
        ):
            state = _FakeApiState(
                api_key="k",
                create_failures=["drop_after_commit", "401", *resolve_failures],
                terminate_failures=terminate_failures,
            )
            with (
                self.subTest(route=route, failures=resolve_failures),
                _FakeApiServer(state) as srv,
                tempfile.TemporaryDirectory() as tmp,
            ):
                out = Path(tmp) / "cleanup.jsonl"
                cfg = load_mod.LoadConfig(out=str(out), resources=1, viewers=0, seed_concurrency=1)
                with self.assertRaises(Exception) as ctx:
                    load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                self.assertEqual(getattr(ctx.exception, "status", None), 401)
                comp = next(r for r in _read_jsonl(out) if r["type"] == "complete")
                self.assertEqual(comp["cleanup_in_doubt"], int(route == "resolve"))
                self.assertEqual(comp["cleanup_errors"], 1)
                cleanup = comp["error_breakdown"]["cleanup"]
                self.assertEqual(set(cleanup), {route})
                self.assertEqual(cleanup[route]["by_status_code"], {f"{status}:{code}": 1})
                self.assertEqual(cleanup[route]["by_transport"], {})
                (sample,) = cleanup[route]["samples"][f"{status}:{code}"]
                self.assertEqual(sample["message"], "" if status == 202 else "log temporarily unavailable")
                rendered = report_mod.format_report(report_mod.summarize_file(out))
                self.assertRegex(rendered, rf"cleanup\s+{route}\s+http_{status}\s+{re.escape(code)}")

    def test_run_closes_everything_when_cleanup_or_a_close_fails(self) -> None:
        client_cls = load_mod._import_rvisor()[0]
        client_init, client_close = client_cls.__init__, client_cls.close
        writer_close = load_mod._JsonlWriter.close
        stop_close = load_mod._StopEvent.close

        def full_disk(writer: Any) -> None:
            writer_close(writer)
            raise OSError("disk full")

        for cleanup_fails, close_fails, create_failures, expected, context_status in (
            (True, False, [], "LookupError('cleanup')", None),
            (False, True, ["drop_after_commit", "401", "503", "503", "503"], "OSError('disk full')", 401),
            (False, True, [], "OSError('disk full')", None),
        ):
            state = _FakeApiState(api_key="k", create_failures=create_failures)
            handlers = {sig: signal.getsignal(sig) for sig in (signal.SIGINT, signal.SIGTERM)}
            with (
                self.subTest(expected=expected, context_status=context_status),
                _FakeApiServer(state) as srv,
                tempfile.TemporaryDirectory() as tmp,
                mock.patch.object(client_cls, "__init__", autospec=True, side_effect=client_init) as opened,
                mock.patch.object(client_cls, "close", autospec=True, side_effect=client_close) as closed,
                mock.patch.object(load_mod._StopEvent, "close", autospec=True, side_effect=stop_close) as stopped,
                mock.patch.object(
                    load_mod._JsonlWriter,
                    "close",
                    autospec=True,
                    side_effect=full_disk if close_fails else writer_close,
                ) as written,
                mock.patch.object(
                    load_mod.LifecycleTracker,
                    "unterminated_ids",
                    autospec=True,
                    side_effect=LookupError("cleanup") if cleanup_fails else load_mod.LifecycleTracker.unterminated_ids,
                ),
            ):
                cfg = load_mod.LoadConfig(
                    out=str(Path(tmp) / "run.jsonl"), resources=1, viewers=0, seed_concurrency=1, duration=0.2
                )
                try:
                    with self.assertRaises(Exception) as ctx:
                        load_mod.run_load(cfg, api_url=srv.url, api_key="k", install_signal_handlers=True)
                finally:
                    # A leaked client would block the fake server's shutdown; a leaked handler outlives the test.
                    leaked = [
                        call.args[0]
                        for call in opened.call_args_list
                        if mock.call(call.args[0]) not in closed.call_args_list
                    ]
                    for client in leaked:
                        client_close(client)
                    installed = {sig: signal.getsignal(sig) for sig in handlers}
                    for sig, prev in handlers.items():
                        signal.signal(sig, prev)
                self.assertEqual(repr(ctx.exception), expected)
                self.assertEqual(getattr(ctx.exception.__context__, "status", None), context_status)
                self.assertEqual(leaked, [])
                self.assertEqual((written.call_count, stopped.call_count), (1, 1))
                self.assertEqual(installed, handlers)

    def test_churn_401_counts_in_auth_errors(self) -> None:
        for op_kind in ("create", "terminate"):
            with self.subTest(op=op_kind):
                state = _FakeApiState(api_key="k")
                # Inject 401 once churn begins (after seeding succeeds).
                orig_run = load_mod.run_load

                def _run_with_phase(cfg: load_mod.LoadConfig, **kwargs: Any) -> dict[str, Any]:
                    def _inject(phase: str) -> None:
                        if phase == "after_seed":
                            with state.lock:
                                if op_kind == "create":
                                    state.create_failures.append("401")
                                else:
                                    state.terminate_failures.append("401")

                    return orig_run(cfg, on_phase=_inject, **kwargs)

                with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / f"churn_401_{op_kind}.jsonl"
                    env = {
                        "RVISOR_API_URL": srv.url,
                        "RVISOR_API_KEY": "k",
                        "RVISOR_API_KEY_FILE": None,
                        "RVISOR_RPC_URL": None,
                    }
                    with _with_env(env), mock.patch.object(load_mod, "run_load", side_effect=_run_with_phase):
                        rc = load_mod.main(
                            [
                                "--out",
                                str(out),
                                "--resources",
                                "2",
                                "--viewers",
                                "0",
                                "--duration",
                                "0.3",
                                "--interval",
                                "0.02",
                                "--event-rate",
                                "30",
                                "--churn-concurrency",
                                "1",
                            ]
                        )
                    self.assertEqual(rc, 1)
                    self.assertEqual(state.live_count(), 0)
                    comp = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                    self.assertGreaterEqual(comp["auth_errors"], 1)
                    self.assertEqual(comp["cleanup_in_doubt"], 0)
                    self.assertTrue(comp["cleanup_all_terminated"])

    def test_sigterm_and_sigint_subprocesses_and_signal_restoration(self) -> None:
        sdk_src = str(Path(__file__).resolve().parents[3] / "python" / "src")

        def _spawn_load(url: str, key: str, out: Path) -> subprocess.Popen[str]:
            env = dict(os.environ)
            env["PYTHONDONTWRITEBYTECODE"] = "1"
            env["PYTHONPATH"] = sdk_src
            env["RVISOR_API_URL"] = url
            env["RVISOR_API_KEY"] = key
            env.pop("RVISOR_API_KEY_FILE", None)
            env.pop("RVISOR_RPC_URL", None)
            return subprocess.Popen(
                [
                    sys.executable,
                    str(_THIS_DIR / "load.py"),
                    "--out",
                    str(out),
                    "--resources",
                    "4",
                    "--viewers",
                    "1",
                    "--duration",
                    "30",
                    "--interval",
                    "0.05",
                    "--detail-per-poll",
                    "1",
                ],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )

        # 1. SIGTERM with gated cleanup + second SIGTERM and SIGINT during cleanup:
        #    second signals must NOT abort cleanup; process exits 143 with interrupted=True, signal=SIGTERM.
        in_cleanup = threading.Event()
        allow_cleanup = threading.Event()

        def _gate_first_term(_jid: str) -> None:
            if not in_cleanup.is_set():
                in_cleanup.set()
                allow_cleanup.wait(timeout=10.0)

        state1 = _FakeApiState(api_key="sigterm-key", on_terminate=_gate_first_term)
        state1.register_gate(allow_cleanup)
        with _FakeApiServer(state1) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "sigterm.jsonl"
            proc = _spawn_load(srv.url, "sigterm-key", out)
            try:
                deadline = time.monotonic() + 10.0
                while time.monotonic() < deadline:
                    if proc.poll() is not None:
                        break
                    with state1.lock:
                        ready = state1.list_hits >= 1 and len(state1.jobs) >= 4
                    if ready:
                        break
                    time.sleep(0.01)
                if proc.poll() is not None:
                    out_s, err_s = proc.communicate(timeout=5.0)
                    self.fail(
                        f"subprocess exited early ({proc.returncode}): stdout={out_s!r} stderr={err_s!r}"
                    )
                proc.send_signal(signal.SIGTERM)
                self.assertTrue(in_cleanup.wait(timeout=10.0), "subprocess did not enter cleanup")
                # Send a second SIGTERM and a SIGINT while cleanup is actively blocked on the gate.
                proc.send_signal(signal.SIGTERM)
                proc.send_signal(signal.SIGINT)
                time.sleep(0.05)
                self.assertIsNone(proc.poll(), "second signal aborted cleanup prematurely")
                allow_cleanup.set()
                stdout, stderr = proc.communicate(timeout=10.0)
            finally:
                allow_cleanup.set()
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5.0)

            self.assertEqual(proc.returncode, 143, f"stdout={stdout!r} stderr={stderr!r}")
            self.assertEqual(state1.live_count(), 0)
            comp1 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp1["interrupted"])
            self.assertEqual(comp1["signal"], "SIGTERM")
            self.assertTrue(comp1["cleanup_all_terminated"])
            self.assertEqual(comp1["cleanup_remaining"], 0)
            self.assertEqual(comp1["cleanup_in_doubt"], 0)
            self.assertEqual(comp1["cleanup_created_total"], 4)
            self.assertLess(comp1["window_s"], 25.0)

        # 2. SIGINT subprocess exits 130 with interrupted=True, signal=SIGINT after cleanup.
        state2 = _FakeApiState(api_key="sigint-key")
        with _FakeApiServer(state2) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "sigint.jsonl"
            proc = _spawn_load(srv.url, "sigint-key", out)
            try:
                deadline = time.monotonic() + 10.0
                while time.monotonic() < deadline:
                    if proc.poll() is not None:
                        break
                    with state2.lock:
                        ready = state2.list_hits >= 1 and len(state2.jobs) >= 4
                    if ready:
                        break
                    time.sleep(0.01)
                if proc.poll() is not None:
                    out_s, err_s = proc.communicate(timeout=5.0)
                    self.fail(
                        f"subprocess exited early ({proc.returncode}): stdout={out_s!r} stderr={err_s!r}"
                    )
                proc.send_signal(signal.SIGINT)
                stdout, stderr = proc.communicate(timeout=10.0)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5.0)

            self.assertEqual(proc.returncode, 130, f"stdout={stdout!r} stderr={stderr!r}")
            self.assertEqual(state2.live_count(), 0)
            comp2 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp2["interrupted"])
            self.assertEqual(comp2["signal"], "SIGINT")
            self.assertTrue(comp2["cleanup_all_terminated"])
            self.assertEqual(comp2["cleanup_remaining"], 0)
            self.assertEqual(comp2["cleanup_in_doubt"], 0)

        # 3. Signal handlers are restored in finally even if writer.write or writer.close raises.
        for fail_method in ("write", "close"):
            with self.subTest(writer_fail=fail_method):
                state3 = _FakeApiState(api_key="k")
                orig_sigint = signal.getsignal(signal.SIGINT)
                orig_sigterm = signal.getsignal(signal.SIGTERM)
                with _FakeApiServer(state3) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / f"writer_fail_{fail_method}.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=2,
                        viewers=1,
                        duration=0.1,
                        interval=0.05,
                        detail_per_poll=0,
                    )
                    orig_write = load_mod._JsonlWriter.write
                    orig_close = load_mod._JsonlWriter.close

                    def _boom_write(self_w: Any, rec: Any) -> None:
                        if rec.get("type") == "complete":
                            raise OSError("injected write failure")
                        orig_write(self_w, rec)

                    def _boom_close(self_w: Any) -> None:
                        orig_close(self_w)
                        raise OSError("injected close failure")

                    patch_target = (
                        mock.patch.object(load_mod._JsonlWriter, "write", _boom_write)
                        if fail_method == "write"
                        else mock.patch.object(load_mod._JsonlWriter, "close", _boom_close)
                    )
                    with patch_target:
                        with self.assertRaisesRegex(OSError, f"injected {fail_method} failure"):
                            load_mod.run_load(
                                cfg,
                                api_url=srv.url,
                                api_key="k",
                                install_signal_handlers=True,
                            )
                    self.assertEqual(state3.live_count(), 0)
                    self.assertEqual(signal.getsignal(signal.SIGINT), orig_sigint)
                    self.assertEqual(signal.getsignal(signal.SIGTERM), orig_sigterm)
                    self.assertEqual(_dashboard_threads(), [])

    def test_report_splits_the_median_at_the_middle_of_the_window(self) -> None:
        def request(route: str, send_s: float, latency_s: float) -> dict[str, Any]:
            return {"type": "request", "route": route, "viewer": 0, "status": 200, "error": None, "bytes": 10,
                    "actual_send_s": send_s, "done_s": send_s + latency_s, "actual_latency_s": latency_s}

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "cell.jsonl"
            records = [{"type": "meta", "args": {"viewers": 1}}]
            records += [request("sandboxes_list", 100.0 + i, 0.010) for i in range(5)]
            records += [request("sandboxes_list", 105.0 + i, 0.200) for i in range(5)]  # 105.0 is the middle
            records += [request("sandbox_detail", 101.0, 0.001)]
            records += [{"type": "complete", "measure_start_s": 100.0, "window_s": 10.0}]
            out.write_text("".join(json.dumps(r) + "\n" for r in records), encoding="utf-8")
            summary = report_mod.summarize_file(out)
            self.assertEqual(summary.half_p50_ms["sandboxes_list"], (10.0, 200.0))
            self.assertEqual(summary.half_p50_ms["sandbox_detail"], (1.0, None))
            self.assertIn("act_p50 ms by half of the window (first / second): "
                          "sandboxes_list=10.00 / 200.00, sandbox_detail=1.00 / -",
                          report_mod.format_report(summary))
            out.write_text("".join(json.dumps(r) + "\n" for r in records[:-1]), encoding="utf-8")
            self.assertNotIn("by half", report_mod.format_report(report_mod.summarize_file(out)))

    def test_report_nearest_rank_multi_file_and_duration_fallback(self) -> None:
        self.assertIsNone(report_mod.nearest_rank([], 50))
        self.assertEqual(report_mod.nearest_rank([42.0], 50), 42.0)
        self.assertEqual(report_mod.nearest_rank([42.0], 99), 42.0)

        vals = [float(i * 10) for i in range(1, 21)]
        self.assertEqual(report_mod.nearest_rank(vals, 50), 100.0)
        self.assertEqual(report_mod.nearest_rank(vals, 95), 190.0)
        self.assertEqual(report_mod.nearest_rank(vals, 99), 200.0)

        small = [float(i) for i in range(1, 11)]
        self.assertEqual(report_mod.nearest_rank(small, 50), 5.0)
        self.assertEqual(report_mod.nearest_rank(small, 95), 10.0)
        self.assertEqual(report_mod.nearest_rank(small, 99), 10.0)

        with tempfile.TemporaryDirectory() as tmp:
            p1 = Path(tmp) / "cell1.jsonl"
            p2 = Path(tmp) / "cell2.jsonl"
            recs1: list[dict[str, Any]] = [
                {
                    "type": "meta",
                    "args": {
                        "resources": 5,
                        "history": 2,
                        "viewers": 2,
                        "duration": 30.0,
                        "interval": 2.0,
                        "detail_per_poll": 0,
                        "event_rate": 10.0,
                        "burst_factor": 1.0,
                        "burst_seconds": 0.0,
                        "seed": 1,
                    },
                    "python_version": "3.12.0",
                    "platform": "Linux-6.0-x86_64",
                    "utc_start": "2026-01-01T00:00:00Z",
                }
            ]
            for i in range(1, 21):
                recs1.append(
                    {
                        "type": "request",
                        "viewer": i % 2,
                        "poll": i,
                        "route": "sandboxes_list",
                        "path": "/v1/frontend/sandboxes",
                        "intended_send_s": float(i),
                        "actual_send_s": float(i) + 0.001,
                        "done_s": float(i) + 0.001 + (i * 0.010),
                        "lateness_s": 0.001,
                        "actual_latency_s": i * 0.010,
                        "intended_latency_s": i * 0.020,
                        "status": 500 if i == 20 else 200,
                        "bytes": i * 100,
                        "error": "http_500" if i == 20 else None,
                        "checked": i != 20,
                    }
                )
            recs1.append(
                {
                    "type": "request",
                    "viewer": 0,
                    "poll": 1,
                    "route": "workers_list",
                    "path": "/v1/frontend/workers",
                    "actual_send_s": 1.02,
                    "done_s": 1.025,
                    "actual_latency_s": 0.005,
                    "poll_offset_s": 0.02,
                    "status": 200,
                    "bytes": 200,
                    "error": None,
                }
            )
            recs1.append({"type": "violation", "job_id": "job-0000000000000001", "kind": "missing", "count": 0})
            recs1.append({"type": "violation", "job_id": "job-0000000000000002", "kind": "duplicate", "count": 2})
            recs1.append(
                {
                    "type": "complete",
                    "window_s": 30.0,
                    "harness_cpu_s": 3.0,
                    "dropped_polls": 3,
                    "seed_retries": 2,
                    "seed_failures": 0,
                    "first_list_exited_entries": 2,
                    "churn_intended_events": 300,
                    "churn_intended_rate_per_s": 10.0,
                    "churn_succeeded_events": 285,
                    "churn_failed_events": 5,
                    "churn_achieved_rate_per_s": 9.5,
                    "cleanup_created_total": 150,
                    "cleanup_terminated_total": 150,
                    "cleanup_remaining": 0,
                    "cleanup_in_doubt": 0,
                    "cleanup_all_terminated": True,
                    "cleanup_errors": 0,
                }
            )
            # Second file: distinct data, NO complete record, requested duration=999.0 must be ignored
            # in favor of request span (max_done - min_send = 60.0s with 1 viewer -> 1.0 viewer-min).
            recs2: list[dict[str, Any]] = [
                {
                    "type": "meta",
                    "args": {
                        "resources": 1,
                        "history": 0,
                        "viewers": 1,
                        "duration": 999.0,
                        "interval": 1.0,
                        "detail_per_poll": 0,
                        "event_rate": 0.0,
                        "burst_factor": 1.0,
                        "burst_seconds": 0.0,
                        "seed": 2,
                    },
                },
                {
                    "type": "request",
                    "viewer": 0,
                    "poll": 0,
                    "route": "sandboxes_list",
                    "path": "/v1/frontend/sandboxes",
                    "intended_send_s": 100.0,
                    "actual_send_s": 100.0,
                    "done_s": 100.05,
                    "lateness_s": 0.0,
                    "actual_latency_s": 0.05,
                    "intended_latency_s": 0.05,
                    "status": 200,
                    "bytes": 500,
                    "error": None,
                    "checked": True,
                },
                {
                    "type": "request",
                    "viewer": 0,
                    "poll": 1,
                    "route": "sandboxes_list",
                    "path": "/v1/frontend/sandboxes",
                    "intended_send_s": 159.9,
                    "actual_send_s": 159.9,
                    "done_s": 160.0,
                    "lateness_s": 0.0,
                    "actual_latency_s": 0.1,
                    "intended_latency_s": 0.1,
                    "status": 200,
                    "bytes": 700,
                    "error": None,
                    "checked": True,
                },
            ]
            for path, recs in ((p1, recs1), (p2, recs2)):
                with open(path, "w", encoding="utf-8") as fh:
                    for r in recs:
                        fh.write(json.dumps(r) + "\n")

            s1 = report_mod.summarize_file(p1)
            self.assertEqual(len(s1.routes), 2)
            rs = s1.routes[0]
            self.assertEqual(rs.n, 20)
            self.assertEqual(rs.errors, 1)
            self.assertAlmostEqual(rs.actual_p50_ms or 0.0, 100.0, places=6)
            self.assertAlmostEqual(rs.actual_p95_ms or 0.0, 190.0, places=6)
            self.assertAlmostEqual(rs.actual_p99_ms or 0.0, 200.0, places=6)
            self.assertAlmostEqual(rs.intended_p50_ms or 0.0, 200.0, places=6)
            self.assertAlmostEqual(rs.intended_p99_ms or 0.0, 400.0, places=6)
            self.assertAlmostEqual(rs.req_per_viewer_min, 20.0, places=6)
            self.assertAlmostEqual(rs.mean_bytes, 1050.0, places=6)
            self.assertEqual(rs.max_bytes, 2000)
            self.assertAlmostEqual(rs.bytes_per_viewer_min, 21000.0, places=6)
            self.assertEqual(s1.list_reads_checked, 19)
            self.assertEqual(s1.violations_by_kind, {"missing": 1, "duplicate": 1})
            self.assertEqual(s1.exited_entries_first_list, 2)
            ws = s1.routes[1]
            self.assertIsNone(ws.intended_p50_ms)
            self.assertIsNone(ws.intended_max_ms)

            s2 = report_mod.summarize_file(p2)
            # Duration derived from 160.0 - 100.0 = 60.0s (1.0 viewer-min), NOT 999.0s.
            self.assertAlmostEqual(s2.routes[0].req_per_viewer_min, 2.0, places=6)
            self.assertAlmostEqual(s2.routes[0].bytes_per_viewer_min, 1200.0, places=6)

            buf = io.StringIO()
            old_stdout = sys.stdout
            try:
                sys.stdout = buf
                rc = report_mod.main([str(p1), str(p2)])
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc, 0)
            out_text = buf.getvalue()
            self.assertIn(f"=== {p1} ===", out_text)
            self.assertIn(f"=== {p2} ===", out_text)
            self.assertIn("harness: cpu 3.00 core-s over 30.00 s (10.0% of one core)", out_text)
            self.assertIn("dropped_polls: 3", out_text)
            self.assertIn("dropped_polls: -", out_text)
            self.assertIn("seeding: retries=2 failures=0", out_text)
            self.assertIn("cleanup: ok (terminated=150/150, remaining=0, in_doubt=0, errors=0)", out_text)
            self.assertIn("cleanup: missing completion record", out_text)

    def test_cli_env_key_file_and_burst_schedule(self) -> None:
        sched, avg_rate = load_mod.compute_churn_schedule(
            t_start=100.0,
            duration=2.0,
            event_rate=10.0,
            burst_factor=5.0,
            burst_seconds=0.5,
        )
        self.assertEqual(len(sched), 40)
        self.assertAlmostEqual(avg_rate, 20.0, places=6)
        in_burst = [t for t, b in sched if b]
        self.assertEqual(len(in_burst), 25)
        self.assertTrue(all(101.0 <= t < 101.5 for t in in_burst))

        state = _FakeApiState(api_key="env-file-key")
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            key_file = Path(tmp) / "api.key"
            key_file.write_text("env-file-key\n", encoding="utf-8")
            out = Path(tmp) / "cli.jsonl"
            env = {
                "RVISOR_API_URL": srv.url,
                "RVISOR_API_KEY": None,
                "RVISOR_RPC_URL": None,
                "RVISOR_API_KEY_FILE": str(key_file),
            }
            with _with_env(env):
                rc = load_mod.main(
                    [
                        "--out",
                        str(out),
                        "--resources",
                        "3",
                        "--viewers",
                        "1",
                        "--duration",
                        "0.25",
                        "--interval",
                        "0.02",
                        "--detail-per-poll",
                        "1",
                        "--seed",
                        "12",
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(state.live_count(), 0)
            rendered = report_mod.format_report(report_mod.summarize_file(out))
            self.assertIn("sandboxes_list", rendered)
            self.assertIn("workers_list", rendered)
            self.assertIn("sandbox_detail", rendered)
            self.assertIn("cleanup: ok", rendered)

    def test_error_breakdown_counters_bounded_sanitized_samples_and_report(self) -> None:
        list_faults = ["503_obj", "503_empty", "drop"] * 12
        # terminate_sandbox is idempotent, so HttpTransport retries once on a reused socket;
        # each ("drop", "drop") pair produces one transport failure on churn terminate.
        term_faults = ["503_obj", "503_empty", "drop", "drop"] * 12
        state = _FakeApiState(api_key="rv-err-key", list_faults=list_faults)

        def _after_seed(phase: str) -> None:
            if phase == "after_seed":
                with state.lock:
                    state.terminate_failures.extend(term_faults)

        orig_term_retry = load_mod._terminate_with_retry

        def _cleanup_term_no_faults(*args: Any, **kwargs: Any) -> Any:
            with state.lock:
                state.terminate_failures.clear()
            return orig_term_retry(*args, **kwargs)

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "errors.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=25,
                viewers=1,
                duration=3.0,
                interval=0.01,
                detail_per_poll=0,
                event_rate=100.0,
                churn_concurrency=1,
                seed=13,
            )
            with (
                _FakeApiServer(state) as srv,
                mock.patch.object(load_mod, "_terminate_with_retry", side_effect=_cleanup_term_no_faults),
            ):
                complete = load_mod.run_load(cfg, api_url=srv.url, api_key="rv-err-key", on_phase=_after_seed)
            self.assertEqual(state.live_count(), 0)
            self.assertTrue(complete["cleanup_all_terminated"])

            with state.lock:
                served = dict(state.served_faults)

            v_503_obj = served.get(("sandboxes_list", "503_obj"), 0)
            v_503_empty = served.get(("sandboxes_list", "503_empty"), 0)
            v_drop = served.get(("sandboxes_list", "drop"), 0)
            self.assertGreaterEqual(v_503_obj, 6)
            self.assertGreaterEqual(v_503_empty, 6)
            self.assertGreaterEqual(v_drop, 6)

            eb = complete["error_breakdown"]
            v_list = eb["viewer"]["sandboxes_list"]
            self.assertEqual(v_list["by_status_code"].get("503:log_unavailable"), v_503_obj)
            self.assertEqual(v_list["by_status_code"].get("503:(none)"), v_503_empty)
            self.assertEqual(v_list["by_transport"].get("closed_without_answer"), v_drop)
            self.assertEqual(v_list["by_status"].get("503"), v_503_obj + v_503_empty)
            self.assertEqual(v_list["by_code"].get("log_unavailable"), v_503_obj)
            self.assertEqual(v_list["by_code"].get("(none)"), v_503_empty)

            # Samples bounded at 5 per distinct code/transport kind with structured fields.
            self.assertEqual(len(v_list["samples"]["503:log_unavailable"]), min(5, v_503_obj))
            self.assertEqual(len(v_list["samples"]["503:(none)"]), min(5, v_503_empty))
            self.assertEqual(
                len(v_list["samples"]["transport:closed_without_answer"]), min(5, v_drop)
            )
            for s_key, s_list in v_list["samples"].items():
                for sample in s_list:
                    self.assertIsInstance(sample["second"], int)
                    self.assertGreaterEqual(sample["second"], 0)
                    self.assertLessEqual(len(sample["message"]), 300)
                    if s_key.startswith("transport:"):
                        self.assertEqual(set(sample.keys()), {"second", "kind", "exception", "message"})
                    else:
                        self.assertEqual(set(sample.keys()), {"second", "status", "code", "message"})
            eb_json = json.dumps(eb)
            self.assertNotIn("top-secret-token", eb_json)
            self.assertNotIn("should-be-stripped", eb_json)
            self.assertNotIn('"headers"', eb_json)

            t_503_obj = served.get(("terminate", "503_obj"), 0)
            t_503_empty = served.get(("terminate", "503_empty"), 0)
            t_drop_raw = served.get(("terminate", "drop"), 0)
            self.assertEqual(t_drop_raw % 2, 0)
            t_drop = t_drop_raw // 2
            self.assertGreaterEqual(t_503_obj, 6)
            self.assertGreaterEqual(t_503_empty, 6)
            self.assertGreaterEqual(t_drop, 6)

            c_term = eb["churn"]["terminate"]
            self.assertEqual(c_term["by_status_code"].get("503:log_unavailable"), t_503_obj)
            self.assertEqual(c_term["by_status_code"].get("503:(none)"), t_503_empty)
            self.assertEqual(c_term["by_transport"].get("closed_without_answer"), t_drop)
            self.assertEqual(len(c_term["samples"]["503:log_unavailable"]), min(5, t_503_obj))
            self.assertEqual(len(c_term["samples"]["503:(none)"]), min(5, t_503_empty))
            self.assertEqual(
                len(c_term["samples"]["transport:closed_without_answer"]), min(5, t_drop)
            )

            rendered = report_mod.format_report(report_mod.summarize_file(out))
            self.assertIn("errors by side/route:", rendered)
            self.assertIn("log_unavailable", rendered)
            self.assertIn("closed_without_answer", rendered)
            raw_jsonl = out.read_text(encoding="utf-8")
            for leaked in ("top-secret-token", "should-be-stripped"):
                self.assertNotIn(leaked, raw_jsonl)
                self.assertNotIn(leaked, rendered)

            # Error-free run omits the error breakdown table.
            out_ok = Path(tmp) / "ok.jsonl"
            state_ok = _FakeApiState(api_key="rv-err-key")
            with _FakeApiServer(state_ok) as srv_ok:
                load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out_ok),
                        resources=2,
                        viewers=1,
                        duration=0.7,
                        interval=0.8,
                        detail_per_poll=0,
                    ),
                    api_url=srv_ok.url,
                    api_key="rv-err-key",
                )
            self.assertNotIn("errors by side/route:", report_mod.format_report(report_mod.summarize_file(out_ok)))

    def test_per_second_series_sums_to_run_totals_and_report_backlog_view(self) -> None:
        state = _FakeApiState(api_key="k", create_delay_s=0.06, terminate_delay_s=0.06)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "series.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=4,
                viewers=2,
                duration=1.2,
                interval=0.1,
                detail_per_poll=1,
                event_rate=40.0,
                burst_factor=2.0,
                burst_seconds=0.4,
                churn_concurrency=1,
                seed=17,
            )
            complete = load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(state.live_count(), 0)
            self.assertTrue(complete["cleanup_all_terminated"])

            records = _read_jsonl(out)
            series = [r for r in records if r["type"] == "second"]
            reqs = [r for r in records if r["type"] == "request"]
            self.assertGreaterEqual(len(series), 2)
            self.assertEqual([r["second"] for r in series], list(range(len(series))))

            self.assertEqual(
                sum(r["creates_sent"] + r["terminates_sent"] for r in series),
                complete["churn_attempted_events"],
            )
            self.assertEqual(
                sum(r["creates_completed"] + r["terminates_completed"] for r in series),
                complete["churn_succeeded_events"],
            )
            self.assertEqual(
                sum(r["creates_failed"] + r["terminates_failed"] for r in series),
                complete["churn_failed_events"],
            )
            self.assertEqual(sum(r["viewer_completed"] for r in series), len(reqs))
            self.assertGreater(max(r["churn_backlog"] for r in series), 0)

            summary = report_mod.summarize_file(out)
            self.assertIsNotNone(summary.series_summary)
            rendered = report_mod.format_report(summary)
            self.assertIn("series: completed/s (first / second)=", rendered)
            self.assertIn("read latency ms (backlog secs / no-backlog secs):", rendered)

            # Synthetic report comparison: backlogged from second 0 vs backlogged only in second half.
            p_from_0 = Path(tmp) / "bl_from_0.jsonl"
            p_mid = Path(tmp) / "bl_mid.jsonl"
            for path, bl_from_0 in ((p_from_0, True), (p_mid, False)):
                recs: list[dict[str, Any]] = [{"type": "meta", "args": {"viewers": 1}}]
                for s in range(10):
                    has_bl = bl_from_0 or (s >= 5)
                    lat = 0.150 if has_bl else 0.005
                    recs.append(
                        {
                            "type": "request",
                            "viewer": 0,
                            "poll": s,
                            "route": "sandboxes_list",
                            "path": "/v1/frontend/sandboxes",
                            "actual_send_s": 100.0 + s,
                            "done_s": 100.0 + s + lat,
                            "actual_latency_s": lat,
                            "status": 200,
                            "bytes": 100,
                            "error": None,
                            "checked": True,
                        }
                    )
                    recs.append(
                        {
                            "type": "second",
                            "second": s,
                            "creates_sent": 5,
                            "creates_completed": 5,
                            "creates_failed": 0,
                            "terminates_sent": 5,
                            "terminates_completed": 5,
                            "terminates_failed": 0,
                            "churn_in_flight": 4 if has_bl else 0,
                            "churn_backlog": (s + 1) * 10 if has_bl else 0,
                            "viewer_completed": 1,
                            "viewer_p50_ms": lat * 1000.0,
                            "viewer_max_ms": lat * 1000.0,
                        }
                    )
                recs.append(
                    {
                        "type": "complete",
                        "measure_start_s": 100.0,
                        "window_s": 10.0,
                        "cleanup_all_terminated": True,
                    }
                )
                path.write_text("".join(json.dumps(r) + "\n" for r in recs), encoding="utf-8")

            s_from_0 = report_mod.summarize_file(p_from_0).series_summary
            s_mid = report_mod.summarize_file(p_mid).series_summary
            assert s_from_0 is not None and s_mid is not None
            self.assertEqual(s_from_0.first_backlog_second, 0)
            self.assertEqual(s_from_0.backlog_seconds, 10)
            self.assertAlmostEqual(s_from_0.read_p50_with_backlog_ms or 0.0, 150.0, places=3)
            self.assertIsNone(s_from_0.read_p50_without_backlog_ms)

            self.assertEqual(s_mid.first_backlog_second, 5)
            self.assertEqual(s_mid.backlog_seconds, 5)
            self.assertAlmostEqual(s_mid.read_p50_with_backlog_ms or 0.0, 150.0, places=3)
            self.assertAlmostEqual(s_mid.read_p50_without_backlog_ms or 0.0, 5.0, places=3)

    def test_old_flags_match_main_request_sequence(self) -> None:
        # The harness the recorded grid ran with (#1401); `origin/main` would be this file once merged.
        recorded = "d52ae792a6adce44c85d184bcd3bf4bd7e6ba2f7:crates/rvisor-bench/dashboard_load/load.py"
        repo_root = _THIS_DIR.parents[2]
        try:
            proc = subprocess.run(
                ["git", "show", recorded],
                cwd=str(repo_root),
                capture_output=True,
                text=True,
                check=False,
            )
        except FileNotFoundError:
            self.skipTest("git is unavailable")
        if proc.returncode != 0 or not proc.stdout.strip():
            self.skipTest(
                f"{recorded} unavailable (a shallow clone?): {proc.stderr.strip()}"
            )

        with tempfile.TemporaryDirectory() as tmp:
            main_path = Path(tmp) / "main_load.py"
            main_path.write_text(proc.stdout, encoding="utf-8")
            spec = importlib.util.spec_from_file_location("_origin_main_load", main_path)
            assert spec is not None and spec.loader is not None
            main_mod = importlib.util.module_from_spec(spec)
            sys.modules["_origin_main_load"] = main_mod
            try:
                spec.loader.exec_module(main_mod)

                def _run_against_fake(
                    mod: Any,
                    out_name: str,
                    cfg_kwargs: dict[str, Any],
                    *,
                    after_seed_failures: list[str] | None = None,
                ) -> list[tuple[str, str, str, str]]:
                    counter = [0]

                    def _det_req_id() -> str:
                        counter[0] += 1
                        return f"{counter[0]:032x}"

                    state = _FakeApiState(api_key="k")

                    def _on_phase(phase: str) -> None:
                        if phase == "after_seed" and after_seed_failures:
                            with state.lock:
                                state.create_failures.extend(after_seed_failures)

                    with (
                        mock.patch("rvisor.client.generate_request_id", side_effect=_det_req_id),
                        _FakeApiServer(state) as srv,
                    ):
                        mod.run_load(
                            mod.LoadConfig(out=str(Path(tmp) / out_name), **cfg_kwargs),
                            api_url=srv.url,
                            api_key="k",
                            on_phase=_on_phase,
                        )
                    self.assertEqual(state.live_count(), 0)
                    return list(state.request_log)

                # Choose schedules whose final scheduled event finishes > 600 ms before duration
                # so both timed runs send the exact same request count even across a 500 ms stall.
                cases: list[tuple[str, dict[str, Any], list[str] | None]] = [
                    (
                        "viewer_only",
                        {
                            "resources": 4,
                            "history": 2,
                            "viewers": 1,
                            "duration": 0.75,
                            "interval": 1.0,
                            "detail_per_poll": 2,
                            "event_rate": 0.0,
                            "seed": 42,
                            "seed_concurrency": 1,
                        },
                        None,
                    ),
                    (
                        "churn_only",
                        {
                            "resources": 4,
                            "history": 2,
                            "viewers": 0,
                            "duration": 1.4,
                            "interval": 0.1,
                            "detail_per_poll": 0,
                            "event_rate": 0.8,
                            "burst_factor": 75.0,
                            "burst_seconds": 0.1,
                            "seed": 42,
                            "seed_concurrency": 1,
                            "churn_concurrency": 1,
                        },
                        None,
                    ),
                    (
                        "churn_with_create_failures",
                        {
                            "resources": 4,
                            "history": 2,
                            "viewers": 0,
                            "duration": 1.4,
                            "interval": 0.1,
                            "detail_per_poll": 0,
                            "event_rate": 0.8,
                            "burst_factor": 75.0,
                            "burst_seconds": 0.1,
                            "seed": 42,
                            "seed_concurrency": 1,
                            "churn_concurrency": 1,
                        },
                        ["503", "drop_after_commit", "503"],
                    ),
                ]
                for label, cfg_kwargs, fail_seq in cases:
                    with self.subTest(case=label):
                        main_log = _run_against_fake(
                            main_mod, f"main_{label}.jsonl", cfg_kwargs, after_seed_failures=fail_seq
                        )
                        curr_log = _run_against_fake(
                            load_mod, f"curr_{label}.jsonl", cfg_kwargs, after_seed_failures=fail_seq
                        )
                        self.assertGreater(len(main_log), 0)
                        self.assertEqual(curr_log, main_log)
            finally:
                sys.modules.pop("_origin_main_load", None)

    def test_paged_list_mode_cursor_walk_repeat_skip_and_refused(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            # 1. Clean 3-page walk over 8 sandboxes (3 + 3 + 2), stops on next_cursor=null.
            state1 = _FakeApiState(api_key="k")
            with _FakeApiServer(state1) as srv1:
                out1 = Path(tmp) / "paged_ok.jsonl"
                comp1 = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out1),
                        resources=8,
                        viewers=1,
                        duration=0.75,
                        interval=0.8,
                        detail_per_poll=0,
                        list_mode="paged",
                        page_limit=3,
                        pages_per_poll=4,
                        seed=1,
                    ),
                    api_url=srv1.url,
                    api_key="k",
                )
                self.assertEqual(state1.live_count(), 0)
                self.assertEqual(comp1["paged_anomalies"]["counts"], {
                    "cursor_refused": 0,
                    "repeated_entry": 0,
                    "skipped_entry": 0,
                })
                recs1 = _read_jsonl(out1)
                self.assertEqual([r for r in recs1 if r["type"] == "violation"], [])
                list_recs = [r for r in recs1 if r.get("route") == "sandboxes_list"]
                pages_seen = sorted({r["page"] for r in list_recs})
                self.assertEqual(pages_seen, [0, 1, 2])
                for r in list_recs:
                    if r["page"] == 0:
                        self.assertIn("intended_send_s", r)
                        self.assertEqual(r["sandbox_count"], 3)
                    else:
                        self.assertIn("poll_offset_s", r)
                        self.assertIn("cursor=", r["path"])
                # Wire bytes recorded accurately per path.
                by_path: dict[str, list[int]] = {}
                for r in recs1:
                    if r["type"] == "request":
                        by_path.setdefault(r["path"], []).append(r["bytes"])
                for path, sent in state1.sent_wire_bytes.items():
                    self.assertEqual(sorted(by_path.get(path, [])), sorted(sent))
                rendered1 = report_mod.format_report(report_mod.summarize_file(out1))
                self.assertIn("paged list by page position:", rendered1)
                self.assertIn("sandboxes_list[p=0]", rendered1)
                self.assertIn("sandboxes_list[p=2]", rendered1)
                self.assertIn("paged_anomalies: cursor_refused=0, repeated_entry=0, skipped_entry=0", rendered1)

            # 2. Fake injects a repeated entry across page 0 -> page 1.
            state2 = _FakeApiState(api_key="k", paged_inject_repeat=True)
            with _FakeApiServer(state2) as srv2:
                out2 = Path(tmp) / "paged_rep.jsonl"
                comp2 = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out2),
                        resources=6,
                        viewers=1,
                        duration=0.75,
                        interval=0.8,
                        detail_per_poll=0,
                        list_mode="paged",
                        page_limit=3,
                        pages_per_poll=3,
                        seed=2,
                    ),
                    api_url=srv2.url,
                    api_key="k",
                )
                self.assertGreater(comp2["paged_anomalies"]["counts"]["repeated_entry"], 0)
                rep_samples = comp2["paged_anomalies"]["samples"]["repeated_entry"]
                self.assertGreater(len(rep_samples), 0)
                self.assertEqual(rep_samples[0]["first_page"], 0)
                self.assertEqual(rep_samples[0]["repeat_page"], 1)

            # 3. Fake injects a skipped entry between page 0 and page 1.
            state3 = _FakeApiState(api_key="k", paged_inject_skip=True)
            with _FakeApiServer(state3) as srv3:
                out3 = Path(tmp) / "paged_skip.jsonl"
                comp3 = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out3),
                        resources=6,
                        viewers=1,
                        duration=0.75,
                        interval=0.8,
                        detail_per_poll=0,
                        list_mode="paged",
                        page_limit=3,
                        pages_per_poll=3,
                        seed=3,
                    ),
                    api_url=srv3.url,
                    api_key="k",
                )
                self.assertGreater(comp3["paged_anomalies"]["counts"]["skipped_entry"], 0)
                skip_samples = comp3["paged_anomalies"]["samples"]["skipped_entry"]
                self.assertGreater(len(skip_samples), 0)
                self.assertEqual(skip_samples[0]["between_pages"], [0, 1])

            # 4. Fake refuses cursor on page 1.
            state4 = _FakeApiState(api_key="k", paged_refuse_cursor=True)
            with _FakeApiServer(state4) as srv4:
                out4 = Path(tmp) / "paged_refuse.jsonl"
                comp4 = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out4),
                        resources=6,
                        viewers=1,
                        duration=0.75,
                        interval=0.8,
                        detail_per_poll=0,
                        list_mode="paged",
                        page_limit=3,
                        pages_per_poll=3,
                        seed=4,
                    ),
                    api_url=srv4.url,
                    api_key="k",
                )
                self.assertGreater(comp4["paged_anomalies"]["counts"]["cursor_refused"], 0)
                ref_samples = comp4["paged_anomalies"]["samples"]["cursor_refused"]
                self.assertEqual(ref_samples[0]["status"], 400)
                self.assertEqual(ref_samples[0]["code"], "invalid_cursor")

            # 5. Last page of a multi-page poll is parsed after dependent requests, not eagerly.
            state5 = _FakeApiState(api_key="k")
            orig_loads = load_mod.json.loads

            def _spy_loads(s: Any, *args: Any, **kwargs: Any) -> Any:
                val = orig_loads(s, *args, **kwargs)
                if (
                    threading.current_thread().name.startswith("dashboard-viewer-")
                    and isinstance(val, dict)
                    and "sandboxes" in val
                ):
                    state5.record_event("parse_list", len(val["sandboxes"]))
                return val

            with (
                _FakeApiServer(state5) as srv5,
                mock.patch.object(load_mod.json, "loads", side_effect=_spy_loads),
            ):
                out5 = Path(tmp) / "paged_last_defer.jsonl"
                load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out5),
                        resources=6,
                        viewers=1,
                        duration=0.75,
                        interval=0.8,
                        detail_per_poll=1,
                        list_mode="paged",
                        page_limit=3,
                        pages_per_poll=2,
                        seed=5,
                    ),
                    api_url=srv5.url,
                    api_key="k",
                )
                trace5 = [kind for kind, _ in state5.event_trace]
                self.assertEqual(
                    trace5,
                    ["list", "parse_list", "list", "workers", "detail", "parse_list"],
                )

    def test_burst_rate_calibrate_and_grid_dry_run(self) -> None:
        # 1. --burst-rate schedule and mutual exclusion with --burst-factor.
        sched, avg = load_mod.compute_churn_schedule(
            t_start=100.0,
            duration=2.0,
            event_rate=10.0,
            burst_factor=1.0,
            burst_seconds=0.5,
            burst_rate=100.0,
        )
        self.assertEqual(len(sched), 65)  # 1.0*10 + 0.5*100 + 0.5*10 = 65
        self.assertAlmostEqual(avg, 32.5, places=6)
        self.assertEqual(sum(1 for _, b in sched if b), 50)

        sched_zero, _ = load_mod.compute_churn_schedule(
            t_start=100.0,
            duration=2.0,
            event_rate=0.0,
            burst_factor=1.0,
            burst_seconds=0.5,
            burst_rate=20.0,
        )
        self.assertEqual(len(sched_zero), 10)
        self.assertTrue(all(b for _, b in sched_zero))

        err_buf = io.StringIO()
        old_stderr = sys.stderr
        try:
            sys.stderr = err_buf
            with self.assertRaises(SystemExit):
                load_mod.build_parser().parse_args(
                    ["--out", "x.jsonl", "--burst-factor", "2", "--burst-rate", "50"]
                )
        finally:
            sys.stderr = old_stderr
        with self.assertRaises(ValueError):
            load_mod.run_load(
                load_mod.LoadConfig(out="unused.jsonl", burst_factor=2.0, burst_rate=50.0),
                api_url="http://127.0.0.1:1",
                api_key="k",
            )

        # 2. --calibrate stops when fake starts refusing writes.
        #    1.0/s over 1.1s schedules 1 event at t=0.5s (600 ms margin before step_end; 1/1.1 >= 0.90).
        state_fail = _FakeApiState(api_key="k", fail_writes_after=3)
        with _FakeApiServer(state_fail) as srv_f, tempfile.TemporaryDirectory() as tmp:
            out_f = Path(tmp) / "cal_fail.jsonl"
            env = {
                "RVISOR_API_URL": srv_f.url,
                "RVISOR_API_KEY": "k",
                "RVISOR_API_KEY_FILE": None,
                "RVISOR_RPC_URL": None,
            }
            buf = io.StringIO()
            old_stdout = sys.stdout
            try:
                sys.stdout = buf
                with _with_env(env):
                    rc = load_mod.main(
                        [
                            "--out",
                            str(out_f),
                            "--resources",
                            "2",
                            "--viewers",
                            "3",
                            "--calibrate",
                            "--calibrate-start",
                            "1",
                            "--calibrate-step",
                            "19",
                            "--calibrate-seconds",
                            "1.1",
                            "--churn-concurrency",
                            "2",
                        ]
                    )
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc, 0)
            self.assertEqual(state_fail.live_count(), 0)
            self.assertEqual(state_fail.list_hits, 0)
            comp_f = [r for r in _read_jsonl(out_f) if r["type"] == "complete"][0]
            held_f = comp_f["calibrate"]["last_held_rate_per_s"]
            self.assertEqual(comp_f["calibrate"]["steps_passed"], 1)
            self.assertAlmostEqual(held_f, 1.0 / 1.1, places=6)
            self.assertEqual(comp_f["calibrate"]["last_held_intended_rate_per_s"], 1.0)
            self.assertIn("write_failed", comp_f["calibrate"]["failing_step"]["reason"])
            self.assertGreater(len(comp_f["calibrate"]["failing_step"]["series"]), 0)
            out_s = buf.getvalue()
            self.assertIn(f"calibrate: last_held_rate={held_f:.2f}/s (intended=1.00/s)", out_s)
            self.assertIn("failing_step:", out_s)
            self.assertIn("failing_step per-second series:", out_s)
            self.assertIn(
                f"calibrate: last_held={held_f:.2f}/s (intended=1.00/s)",
                report_mod.format_report(report_mod.summarize_file(out_f)),
            )

        # 3. --calibrate stops when fake slows writes well below 90% of intended (max 40/s vs 100/s).
        state_slow = _FakeApiState(api_key="k", create_delay_s=0.025, terminate_delay_s=0.025)
        with _FakeApiServer(state_slow) as srv_s, tempfile.TemporaryDirectory() as tmp:
            out_s_path = Path(tmp) / "cal_slow.jsonl"
            comp_s = load_mod.run_load(
                load_mod.LoadConfig(
                    out=str(out_s_path),
                    resources=2,
                    viewers=2,
                    calibrate=True,
                    calibrate_start=1.0,
                    calibrate_step=99.0,
                    calibrate_seconds=1.1,
                    churn_concurrency=1,
                ),
                api_url=srv_s.url,
                api_key="k",
            )
            self.assertEqual(state_slow.live_count(), 0)
            self.assertEqual(state_slow.list_hits, 0)
            self.assertTrue(comp_s["cleanup_all_terminated"])
            self.assertEqual(comp_s["calibrate"]["steps_passed"], 1)
            self.assertAlmostEqual(comp_s["calibrate"]["last_held_rate_per_s"], 1.0 / 1.1, places=6)
            self.assertEqual(comp_s["calibrate"]["last_held_intended_rate_per_s"], 1.0)
            self.assertEqual(comp_s["calibrate"]["failing_step"]["reason"], "achieved_below_90pct")

        # 3b. Step passing with achieved < intended: held rate is min(intended, achieved),
        #     drain-tail completion after step_end does not inflate achieved, and grid.sh uses held rate.
        step0_first_entered = threading.Event()
        release_step0_first = threading.Event()
        entered_t_box: list[float] = []
        cal_step_secs = 6.5
        step0_terms = [0]

        def _cal_on_term(_jid: str) -> None:
            with state_held.lock:
                step0_terms[0] += 1
                is_first = step0_terms[0] == 1
            if is_first:
                entered_t_box.append(time.monotonic())
                step0_first_entered.set()
                release_step0_first.wait(timeout=15.0)

        state_held = _FakeApiState(
            api_key="k",
            fail_writes_after=134,  # 2 seed + <=130 step-0 + step-1 fails
            on_terminate=_cal_on_term,
        )
        state_held.register_gate(release_step0_first)

        def _release_after_step_window() -> None:
            if step0_first_entered.wait(timeout=15.0):
                # step_start <= entered_t_box[0], so target is strictly past step_end even across stalls.
                target = entered_t_box[0] + cal_step_secs + 0.1
                while True:
                    rem = target - time.monotonic()
                    if rem <= 0.0:
                        break
                    time.sleep(min(rem, 0.2))
                release_step0_first.set()

        rel_t = threading.Thread(target=_release_after_step_window, name="test-cal-held", daemon=True)
        with _FakeApiServer(state_held) as srv_h, tempfile.TemporaryDirectory() as tmp:
            rel_t.start()
            cal_out = Path(tmp) / "calibrate.jsonl"
            comp_h = load_mod.run_load(
                load_mod.LoadConfig(
                    out=str(cal_out),
                    resources=2,
                    viewers=0,
                    calibrate=True,
                    calibrate_start=20.0,
                    calibrate_step=20.0,
                    calibrate_seconds=cal_step_secs,
                    churn_concurrency=2,
                    seed=19,
                ),
                api_url=srv_h.url,
                api_key="k",
            )
            rel_t.join(timeout=15.0)
            self.assertTrue(step0_first_entered.is_set())
            self.assertEqual(state_held.live_count(), 0)
            self.assertTrue(comp_h["cleanup_all_terminated"])
            self.assertEqual(comp_h["calibrate"]["steps_passed"], 1)
            recs_h = _read_jsonl(cal_out)
            step0_rec = [r for r in recs_h if r["type"] == "calibrate_step" and r["step"] == 0][0]
            step0_churn_ok = [
                r for r in recs_h if r["type"] == "churn" and r.get("calibrate_step") == 0 and r["ok"]
            ]
            # At least the held terminate completed in the drain tail and must not inflate step0 succeeded.
            self.assertGreaterEqual(len(step0_churn_ok), step0_rec["succeeded"] + 1)
            held_h = comp_h["calibrate"]["last_held_rate_per_s"]
            self.assertAlmostEqual(held_h, step0_rec["succeeded"] / cal_step_secs, places=6)
            self.assertLess(held_h, 20.0)
            self.assertGreaterEqual(held_h, 18.0)
            self.assertEqual(comp_h["calibrate"]["last_held_intended_rate_per_s"], 20.0)
            held_s = f"{held_h:.2f}"
            self.assertIn(
                f"calibrate: last_held_rate={held_s}/s (intended=20.00/s)",
                load_mod.format_calibrate_summary(comp_h),
            )
            self.assertIn(
                f"calibrate: last_held={held_s}/s (intended=20.00/s)",
                report_mod.format_report(report_mod.summarize_file(cal_out)),
            )
            p_from_cal = subprocess.run(
                [
                    "bash",
                    str(_THIS_DIR / "grid.sh"),
                    "--calibrate",
                    "--dry-run",
                    "/nonexistent",
                    tmp,
                    "1",
                    "base",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_from_cal.returncode, 0, p_from_cal.stderr)
            self.assertIn(f"### calibrate dry_run rate={held_s}/s", p_from_cal.stdout)
            self.assertIn(f"--event-rate {float(held_s) * 0.50:.2f} ", p_from_cal.stdout)
            self.assertIn(
                f"--burst-rate {float(held_s) * 1.25:.2f} --burst-seconds 5 --resolve-in-doubt",
                p_from_cal.stdout,
            )

        # 4. grid.sh --dry-run (default vs --calibrate).
        with tempfile.TemporaryDirectory() as tmp:
            p_def = subprocess.run(
                [
                    "bash",
                    str(_THIS_DIR / "grid.sh"),
                    "--dry-run",
                    "/nonexistent",
                    tmp,
                    "1",
                    "base",
                    "rate-10",
                    "rate-1000",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_def.returncode, 0, p_def.stderr)
            self.assertIn("--event-rate 100 ", p_def.stdout)
            self.assertIn("--event-rate 10 ", p_def.stdout)
            self.assertIn("--event-rate 1000 ", p_def.stdout)
            self.assertIn("--burst-factor 10 --burst-seconds 5", p_def.stdout)
            self.assertNotIn("--burst-rate", p_def.stdout)
            self.assertNotIn("--resolve-in-doubt", p_def.stdout)

            p_cal = subprocess.run(
                [
                    "bash",
                    str(_THIS_DIR / "grid.sh"),
                    "--calibrate",
                    "--dry-run",
                    "--dry-run-rate",
                    "200",
                    "/nonexistent",
                    tmp,
                    "1",
                    "base",
                    "rate-10",
                    "rate-1000",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_cal.returncode, 0, p_cal.stderr)
            self.assertIn("DRY_RUN calibrate:", p_cal.stdout)
            self.assertIn("--calibrate --resolve-in-doubt", p_cal.stdout)
            self.assertIn("--event-rate 100.00 ", p_cal.stdout)
            self.assertIn("--burst-rate 250.00 --burst-seconds 5 --resolve-in-doubt", p_cal.stdout)
            self.assertIn("--event-rate 20.00 ", p_cal.stdout)
            self.assertIn("--burst-rate 100.00 --burst-seconds 5 --resolve-in-doubt", p_cal.stdout)
            self.assertIn("--event-rate 250.00 ", p_cal.stdout)
            self.assertIn("--burst-rate 300.00 --burst-seconds 5 --resolve-in-doubt", p_cal.stdout)

    def test_in_doubt_create_resolved_off_path_before_terminate_and_cleanup_backstop(self) -> None:
        with mock.patch.object(load_mod, "_IN_DOUBT_RETRY_BASE_S", 0.005):
            # 0. By default (--resolve-in-doubt off), failed creates resolve at cleanup only.
            state0 = _FakeApiState(api_key="k")

            def _after_seed_0(phase: str) -> None:
                if phase == "after_seed":
                    with state0.lock:
                        state0.create_failures.extend(["drop_after_commit", "503"])

            with _FakeApiServer(state0) as srv0, tempfile.TemporaryDirectory() as tmp:
                out0 = Path(tmp) / "in_doubt_default_off.jsonl"
                comp0 = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out0),
                        resources=0,
                        viewers=0,
                        duration=0.75,
                        event_rate=20.0,
                        churn_concurrency=1,
                        seed=20,
                    ),
                    api_url=srv0.url,
                    api_key="k",
                    on_phase=_after_seed_0,
                )
                self.assertEqual(state0.live_count(), 0)
                self.assertTrue(comp0["cleanup_all_terminated"])
                self.assertGreaterEqual(comp0["in_doubt_total"], 1)
                self.assertEqual(comp0["in_doubt_resolved_during_run"], 0)
                self.assertGreaterEqual(comp0["cleanup_resolved_in_doubt"], 1)

            # 1. With --resolve-in-doubt: committed create whose answer is lost is resolved off-path
            #    with 200 OK (sandbox_existed=True), carrying full SDK headers, never created twice,
            #    and never terminated before resolution completes.
            state1 = _FakeApiState(api_key="k")

            def _after_seed_1(phase: str) -> None:
                if phase == "after_seed":
                    with state1.lock:
                        state1.create_failure_plans.append(["drop_after_commit", "503"])

            with _FakeApiServer(state1) as srv1, tempfile.TemporaryDirectory() as tmp:
                out1 = Path(tmp) / "in_doubt_bg.jsonl"
                comp1 = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out1),
                        resources=0,
                        viewers=0,
                        duration=0.80,
                        event_rate=20.0,
                        churn_concurrency=1,
                        resolve_in_doubt=True,
                        seed=21,
                    ),
                    api_url=srv1.url,
                    api_key="k",
                    on_phase=_after_seed_1,
                )
                self.assertEqual(state1.live_count(), 0)
                self.assertTrue(comp1["cleanup_all_terminated"])
                self.assertGreaterEqual(comp1["in_doubt_total"], 1)
                self.assertGreaterEqual(comp1["in_doubt_resolved_during_run"], 1)
                self.assertEqual(comp1["cleanup_resolved_in_doubt"], 0)
                # Resolver requests go through SDK Client and carry the same SDK headers.
                self.assertGreaterEqual(len(state1.create_headers), 3)
                for hdrs in state1.create_headers:
                    self.assertTrue(
                        hdrs.get("user-agent", "").startswith("rvisor-python-sdk/"),
                        f"missing SDK User-Agent header: {hdrs}",
                    )
                    self.assertIn("x-rvisor-binary-version", hdrs)

                recs1 = _read_jsonl(out1)
                resolved_recs = [r for r in recs1 if r["type"] == "in_doubt_resolved"]
                self.assertEqual(len(resolved_recs), 1)
                rr = resolved_recs[0]
                self.assertEqual(rr["resolved_by"], "background")
                self.assertTrue(rr["sandbox_existed"])
                self.assertEqual(rr["attempts"], 2)
                self.assertEqual(rr["why"], "transport:closed_without_answer")
                jid = rr["job_id"]
                self.assertIsNotNone(jid)
                # Never created twice for the same request_id.
                self.assertEqual(
                    sum(1 for kind, j in state1.write_trace if kind == "create" and j == jid), 1
                )
                # Resolution (create_dedup) occurred strictly before any terminate of jid.
                dedup_idx = next(
                    i for i, (k, j) in enumerate(state1.write_trace) if k == "create_dedup" and j == jid
                )
                term_indices = [
                    i for i, (k, j) in enumerate(state1.write_trace) if k == "terminate" and j == jid
                ]
                self.assertGreater(len(term_indices), 0)
                self.assertLess(dedup_idx, term_indices[0])

            # 2. Uncommitted create whose answer is lost: resolver creates it (201 -> sandbox_existed=False).
            state2 = _FakeApiState(api_key="k")

            def _after_seed_2(phase: str) -> None:
                if phase == "after_seed":
                    with state2.lock:
                        state2.create_failure_plans.append(["drop", "503"])

            with _FakeApiServer(state2) as srv2, tempfile.TemporaryDirectory() as tmp:
                out2 = Path(tmp) / "in_doubt_uncommitted.jsonl"
                comp2 = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out2),
                        resources=0,
                        viewers=0,
                        duration=0.80,
                        event_rate=20.0,
                        churn_concurrency=1,
                        resolve_in_doubt=True,
                        seed=22,
                    ),
                    api_url=srv2.url,
                    api_key="k",
                    on_phase=_after_seed_2,
                )
                self.assertEqual(state2.live_count(), 0)
                self.assertTrue(comp2["cleanup_all_terminated"])
                resolved2 = [r for r in _read_jsonl(out2) if r["type"] == "in_doubt_resolved"]
                self.assertEqual(len(resolved2), 1)
                self.assertEqual(resolved2[0]["resolved_by"], "background")
                self.assertFalse(resolved2[0]["sandbox_existed"])

            # 3. Background resolver exhausts retries during run -> cleanup backstop resolves it.
            #    1.0/s over 1.4s schedules 1 event at t=0.5s (900 ms margin).
            state3 = _FakeApiState(api_key="k")

            def _after_seed_3(phase: str) -> None:
                if phase == "after_seed":
                    with state3.lock:
                        # 1 drop_after_commit + 1 HttpTransport retry 503 + 5 bg resolver 503s -> cleanup resolves.
                        state3.create_failure_plans.append(["drop_after_commit"] + ["503"] * 6)

            with _FakeApiServer(state3) as srv3, tempfile.TemporaryDirectory() as tmp:
                out3 = Path(tmp) / "in_doubt_backstop.jsonl"
                comp3 = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out3),
                        resources=1,
                        viewers=0,
                        duration=1.4,
                        event_rate=1.0,
                        churn_concurrency=1,
                        resolve_in_doubt=True,
                        seed=23,
                    ),
                    api_url=srv3.url,
                    api_key="k",
                    on_phase=_after_seed_3,
                )
                self.assertEqual(state3.live_count(), 0)
                self.assertTrue(comp3["cleanup_all_terminated"])
                self.assertEqual(comp3["cleanup_in_doubt"], 0)
                self.assertGreaterEqual(comp3["cleanup_resolved_in_doubt"], 1)
                self.assertEqual(comp3["error_breakdown"]["cleanup"], {})
                rendered3 = report_mod.format_report(report_mod.summarize_file(out3))
                self.assertIn("resolved_at_cleanup=", rendered3)

    def test_metrics_per_poll_served_and_skipped_on_404_or_405(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            # 1. Fake serves metrics route -> M reads per poll with t0 < t1 and exact wire bytes.
            state1 = _FakeApiState(api_key="k", serve_metrics=True)
            with _FakeApiServer(state1) as srv1:
                out1 = Path(tmp) / "metrics_ok.jsonl"
                comp1 = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out1),
                        resources=4,
                        viewers=1,
                        duration=0.80,
                        interval=0.05,
                        detail_per_poll=1,
                        metrics_per_poll=2,
                        seed=31,
                    ),
                    api_url=srv1.url,
                    api_key="k",
                )
                self.assertEqual(state1.live_count(), 0)
                self.assertTrue(comp1["cleanup_all_terminated"])
                recs1 = _read_jsonl(out1)
                self.assertEqual([r for r in recs1 if r["type"] == "route_skip"], [])
                m_reqs = [r for r in recs1 if r.get("route") == "sandbox_metrics"]
                self.assertGreaterEqual(len(m_reqs), 4)
                metrics_recorded_by_path: dict[str, list[int]] = {}
                for r in m_reqs:
                    self.assertEqual(r["status"], 200)
                    self.assertIsNone(r["error"])
                    self.assertGreater(r["bytes"], 0)
                    metrics_recorded_by_path.setdefault(r["path"], []).append(r["bytes"])
                    qs = urllib.parse.parse_qs(urllib.parse.urlsplit(r["path"]).query)
                    self.assertLess(int(qs["t0"][0]), int(qs["t1"][0]))
                for mpath, rec_bytes in metrics_recorded_by_path.items():
                    self.assertEqual(sorted(rec_bytes), sorted(state1.sent_wire_bytes[mpath]))
                rendered1 = report_mod.format_report(report_mod.summarize_file(out1))
                self.assertIn("sandbox_metrics", rendered1)

            # 2. Fake refuses metrics route with 404 (and 405) -> recorded once, no further reads.
            for label, state_kwargs, expected_status in (
                ("404", {"serve_metrics": False}, 404),
                ("405", {"metrics_status_override": 405}, 405),
            ):
                with self.subTest(status=label):
                    state2 = _FakeApiState(api_key="k", **state_kwargs)
                    with _FakeApiServer(state2) as srv2:
                        out2 = Path(tmp) / f"metrics_{label}.jsonl"
                        load_mod.run_load(
                            load_mod.LoadConfig(
                                out=str(out2),
                                resources=3,
                                viewers=1,
                                duration=0.80,
                                interval=0.04,
                                detail_per_poll=0,
                                metrics_per_poll=2,
                                seed=32,
                            ),
                            api_url=srv2.url,
                            api_key="k",
                        )
                        self.assertEqual(state2.live_count(), 0)
                        self.assertEqual(state2.metrics_hits, 1)
                        recs2 = _read_jsonl(out2)
                        skips = [r for r in recs2 if r["type"] == "route_skip"]
                        self.assertEqual(len(skips), 1)
                        self.assertEqual(skips[0]["route"], "sandbox_metrics")
                        self.assertEqual(skips[0]["status"], expected_status)
                        self.assertEqual(skips[0]["reason"], "metrics route not available")
                        list_reqs = [r for r in recs2 if r.get("route") == "sandboxes_list"]
                        self.assertGreaterEqual(len(list_reqs), 3)
                        rendered2 = report_mod.format_report(report_mod.summarize_file(out2))
                        self.assertIn("sandbox_metrics (metrics route not available)", rendered2)

            # 3. Metrics route answers 200, then 404 on a vanished sandbox, then 200 again:
            #    must NOT latch route_skip and must continue sending metrics requests.
            state3 = _FakeApiState(
                api_key="k",
                serve_metrics=True,
                metrics_statuses=[200, 404, 200, 200],
            )
            with _FakeApiServer(state3) as srv3:
                out3 = Path(tmp) / "metrics_404_after_200.jsonl"
                load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out3),
                        resources=3,
                        viewers=1,
                        duration=0.80,
                        interval=0.05,
                        detail_per_poll=0,
                        metrics_per_poll=2,
                        seed=33,
                    ),
                    api_url=srv3.url,
                    api_key="k",
                )
                self.assertEqual(state3.live_count(), 0)
                self.assertGreaterEqual(state3.metrics_hits, 4)
                recs3 = _read_jsonl(out3)
                self.assertEqual([r for r in recs3 if r["type"] == "route_skip"], [])
                m_statuses = [r["status"] for r in recs3 if r.get("route") == "sandbox_metrics"]
                self.assertIn(404, m_statuses)
                self.assertGreaterEqual(m_statuses.count(200), 3)

            # 4. Two viewers hit metrics 404 concurrently: route_skip is recorded exactly once
            #    and no further metrics requests are sent on subsequent polls.
            both_at_metrics = threading.Barrier(2)

            def _barrier_metrics(_jid: str) -> None:
                try:
                    both_at_metrics.wait(timeout=5.0)
                except threading.BrokenBarrierError:
                    pass

            state4 = _FakeApiState(api_key="k", serve_metrics=False, on_metrics=_barrier_metrics)
            with _FakeApiServer(state4) as srv4:
                out4 = Path(tmp) / "metrics_concurrent_404.jsonl"
                try:
                    load_mod.run_load(
                        load_mod.LoadConfig(
                            out=str(out4),
                            resources=3,
                            viewers=2,
                            duration=0.80,
                            interval=0.04,
                            detail_per_poll=0,
                            metrics_per_poll=2,
                            seed=34,
                        ),
                        api_url=srv4.url,
                        api_key="k",
                    )
                finally:
                    both_at_metrics.abort()
                self.assertEqual(state4.live_count(), 0)
                self.assertEqual(state4.metrics_hits, 2)
                recs4 = _read_jsonl(out4)
                skips4 = [r for r in recs4 if r["type"] == "route_skip"]
                self.assertEqual(len(skips4), 1)
                self.assertEqual(skips4[0]["route"], "sandbox_metrics")
                self.assertEqual(skips4[0]["status"], 404)
                self.assertGreaterEqual(
                    sum(1 for r in recs4 if r.get("route") == "sandboxes_list"), 4
                )

    def test_error_filtering_structure_and_stderr_across_outputs(self) -> None:
        api_key = "rv-live-secret-key-98765"

        # 1. Prose preservation: Connection: header-like text and "token" survive unchanged.
        prose_conn = "Connection: refused by peer"
        prose_tok = "invalid token in request prose"
        self.assertEqual(load_mod._filter_message(prose_conn, api_key), prose_conn)
        self.assertEqual(load_mod._filter_message(prose_tok, api_key), prose_tok)
        self.assertEqual(
            load_mod._filter_message("ctrl\n\r\t\x00ok Bearer b-sec Basic dXNlcjpwYXNz", api_key),
            "ctrl    ok Bearer [redacted] Basic [redacted]",
        )

        # 1b. Short-key floor, scheme-before-key ordering, and exact vs substring code filtering.
        self.assertEqual(load_mod._filter_message("Bad raft socket", "B"), "Bad raft socket")
        self.assertEqual(
            load_mod._parse_http_error(b'{"error":{"code":"bad","message":"lone \\ud800 surrogate"}}'),
            ("bad", "lone ? surrogate"),
        )
        self.assertEqual(load_mod._filter_message("key fixture\ud800token end", "fixture?token"), "key [redacted] end")
        one_char_bearer = load_mod._filter_message("Authorization: Bearer supersecret", "B")
        self.assertEqual(one_char_bearer, "Authorization: Bearer [redacted]")
        self.assertNotIn("supersecret", one_char_bearer)
        # An 8-char key overlapping the scheme prefix must not break Bearer redaction.
        scheme_key_filtered = load_mod._filter_message("Authorization: Bearer supersecret", "Bearer s")
        self.assertEqual(scheme_key_filtered, "Authorization: Bearer [redacted]")
        self.assertNotIn("upersecret", scheme_key_filtered)
        key8 = "k1234567"
        key7 = "k123456"
        self.assertEqual(load_mod._filter_message(f"err {key8} end", key8), "err [redacted] end")
        self.assertEqual(load_mod._filter_message(f"err {key7} end", key7), f"err {key7} end")
        twice = load_mod._filter_message(f"first {api_key} middle {api_key} end", api_key)
        self.assertEqual(twice, "first [redacted] middle [redacted] end")
        self.assertNotIn(api_key, twice)
        # Exact-match code rejection applies at any key length (M9); substring check requires >= 8 chars.
        self.assertEqual(
            load_mod._parse_http_error(json.dumps({"error": {"code": key7, "message": "m"}}), key7),
            ("(other)", "m"),
        )
        self.assertEqual(
            load_mod._parse_http_error(json.dumps({"error": "k"}), "k"),
            ("(other)", ""),
        )
        self.assertEqual(
            load_mod._parse_http_error(
                json.dumps({"error": {"code": f"err_{key7}", "message": "m"}}), key7
            ),
            (f"err_{key7}", "m"),
        )
        self.assertEqual(
            load_mod._parse_http_error(
                json.dumps({"error": {"code": f"err_{key8}", "message": "m"}}), key8
            ),
            ("(other)", "m"),
        )

        # 2. API key cut by the 300-char limit must not survive as a prefix, nor leave partial [redacted].
        prefix_msg = ("a" * 295) + api_key + " tail"
        filtered_prefix = load_mod._filter_message(prefix_msg, api_key)
        self.assertLessEqual(len(filtered_prefix), 300)
        self.assertNotIn(api_key[:5], filtered_prefix)
        self.assertEqual(filtered_prefix, "a" * 295)

        bearer_cut = ("b" * 287) + " Bearer bearer-secret-tail"
        filtered_bearer = load_mod._filter_message(bearer_cut, api_key)
        self.assertLessEqual(len(filtered_bearer), 300)
        self.assertNotIn("bearer-secret", filtered_bearer)
        self.assertEqual(filtered_bearer, ("b" * 287) + " Bearer ")

        # Full [redacted] fitting exactly at 300 chars is kept intact.
        exact_fit = ("c" * 290) + api_key + " overflow"
        self.assertEqual(load_mod._filter_message(exact_fit, api_key), ("c" * 290) + "[redacted]")

        planted_secrets = [
            api_key,
            "inline-bearer-sec",
            "inline-basic-sec",
            "field-apikey-sec",
            "field-token-sec",
            "esc-sec",
            "esc\\u002dsec",
            "urluser",
            "urlpass-sec",
            "hdr-bearer-sec",
            "raw-body-sec",
            "日本語",
        ]

        # 3. Whole-output test: unlisted fields, JSON escapes, URL userinfo, long non-ASCII code,
        #    raw non-JSON body, and prose preservation across viewer, churn, JSONL, and report.
        state = _FakeApiState(
            api_key=api_key,
            list_faults=["503_secrets", "503_raw_secret", "503_prose"],
        )

        def _after_seed(phase: str) -> None:
            if phase == "after_seed":
                with state.lock:
                    state.terminate_failures.extend(["503_secrets", "503_raw_secret"])
                    state.create_failures.extend(["503_secrets"])

        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "secrets.jsonl"
            comp = load_mod.run_load(
                load_mod.LoadConfig(
                    out=str(out),
                    resources=6,
                    viewers=1,
                    duration=0.80,
                    interval=0.03,
                    detail_per_poll=0,
                    event_rate=30.0,
                    churn_concurrency=1,
                    seed=41,
                ),
                api_url=srv.url,
                api_key=api_key,
                on_phase=_after_seed,
            )
            self.assertEqual(state.live_count(), 0)
            self.assertTrue(comp["cleanup_all_terminated"])

            raw_jsonl = out.read_text(encoding="utf-8")
            rendered = report_mod.format_report(report_mod.summarize_file(out))
            for secret in planted_secrets:
                self.assertNotIn(secret, raw_jsonl, f"secret leaked into JSONL: {secret}")
                self.assertNotIn(secret, rendered, f"secret leaked into report: {secret}")

            # Prose message survived unchanged end-to-end.
            self.assertIn("Connection: refused by peer while refreshing token", raw_jsonl)

            # Long non-ASCII code became "(other)" everywhere; raw non-JSON became "(none)" with empty message.
            eb = comp["error_breakdown"]
            v_list = eb["viewer"]["sandboxes_list"]
            self.assertEqual(v_list["by_code"].get("(other)"), 1)
            self.assertEqual(v_list["by_code"].get("(none)"), 1)
            self.assertEqual(v_list["samples"]["503:(other)"][0]["code"], "(other)")
            self.assertEqual(v_list["samples"]["503:(none)"][0]["message"], "")
            c_term = eb["churn"]["terminate"]
            self.assertEqual(c_term["by_code"].get("(other)"), 1)
            self.assertEqual(c_term["by_code"].get("(none)"), 1)
            c_create = eb["churn"]["create"]
            self.assertEqual(c_create["by_code"].get("(other)"), 1)

            recs = _read_jsonl(out)
            other_churn = [
                r for r in recs if r["type"] == "churn" and r.get("error_code") == "(other)"
            ]
            self.assertGreaterEqual(len(other_churn), 2)
            in_doubt_recs = [r for r in recs if r["type"] == "in_doubt_resolved"]
            self.assertGreaterEqual(len(in_doubt_recs), 1)
            self.assertEqual(in_doubt_recs[0]["why"], "http_503:(other)")

            # 4. Run-level exception containing API key and Bearer/Basic is filtered in complete.error.
            out_err = Path(tmp) / "run_err.jsonl"

            def _boom(phase: str) -> None:
                if phase == "after_seed":
                    raise RuntimeError(
                        f"boom key={api_key} Bearer run-bearer-sec Basic run-basic-sec"
                    )

            with self.assertRaises(RuntimeError):
                load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(out_err),
                        resources=1,
                        viewers=0,
                        duration=0.1,
                    ),
                    api_url=srv.url,
                    api_key=api_key,
                    on_phase=_boom,
                )
            raw_err_jsonl = out_err.read_text(encoding="utf-8")
            rendered_err = report_mod.format_report(report_mod.summarize_file(out_err))
            for secret in (api_key, "run-bearer-sec", "run-basic-sec"):
                self.assertNotIn(secret, raw_err_jsonl)
                self.assertNotIn(secret, rendered_err)

            # 5. Failing main() stderr: wrong URL (with credentials + key) and fatal API error body.
            bad_url_err = io.StringIO()
            with (
                _with_env(
                    {
                        "RVISOR_API_URL": f"ftp://urluser:urlpass-sec@bad.invalid/{api_key}",
                        "RVISOR_API_KEY": api_key,
                        "RVISOR_API_KEY_FILE": None,
                        "RVISOR_RPC_URL": None,
                    }
                ),
                mock.patch.object(sys, "stderr", bad_url_err),
            ):
                rc_url = load_mod.main(
                    ["--out", str(Path(tmp) / "bad_url.jsonl"), "--resources", "0", "--viewers", "0"]
                )
            self.assertEqual(rc_url, 1)
            stderr_url = bad_url_err.getvalue()
            self.assertIn("dashboard_load error:", stderr_url)
            for secret in (api_key, "urluser", "urlpass-sec"):
                self.assertNotIn(secret, stderr_url)

            fatal_state = _FakeApiState(api_key=api_key, create_failures=["400_secrets"])
            with _FakeApiServer(fatal_state) as fatal_srv:
                fatal_out = Path(tmp) / "fatal_api.jsonl"
                fatal_err = io.StringIO()
                with (
                    _with_env(
                        {
                            "RVISOR_API_URL": fatal_srv.url,
                            "RVISOR_API_KEY": api_key,
                            "RVISOR_API_KEY_FILE": None,
                            "RVISOR_RPC_URL": None,
                        }
                    ),
                    mock.patch.object(sys, "stderr", fatal_err),
                ):
                    rc_fatal = load_mod.main(
                        [
                            "--out",
                            str(fatal_out),
                            "--resources",
                            "1",
                            "--viewers",
                            "0",
                            "--duration",
                            "0.1",
                        ]
                    )
                self.assertEqual(rc_fatal, 1)
                stderr_fatal = fatal_err.getvalue()
                raw_fatal = fatal_out.read_text(encoding="utf-8")
                rendered_fatal = report_mod.format_report(report_mod.summarize_file(fatal_out))
                self.assertIn("dashboard_load error: http_400 (other):", stderr_fatal)
                for secret in planted_secrets:
                    self.assertNotIn(secret, stderr_fatal, f"secret leaked to stderr: {secret}")
                    self.assertNotIn(secret, raw_fatal, f"secret leaked to JSONL: {secret}")
                    self.assertNotIn(secret, rendered_fatal, f"secret leaked to report: {secret}")

            # 6. Valid-shape error.code containing a 12-char API key becomes "(other)" across JSONL,
            #    report, and stderr.
            key12 = "rv-key123456"
            code_state = _FakeApiState(api_key=key12, list_faults=["503_code_key"])

            def _code_after_seed(phase: str) -> None:
                if phase == "after_seed":
                    with code_state.lock:
                        code_state.create_failures.append("503_code_key")

            with _FakeApiServer(code_state) as code_srv:
                code_out = Path(tmp) / "code_key12.jsonl"
                code_comp = load_mod.run_load(
                    load_mod.LoadConfig(
                        out=str(code_out),
                        resources=1,
                        viewers=1,
                        duration=0.75,
                        interval=0.8,
                        detail_per_poll=0,
                        event_rate=20.0,
                        churn_concurrency=1,
                        seed=42,
                    ),
                    api_url=code_srv.url,
                    api_key=key12,
                    on_phase=_code_after_seed,
                )
                self.assertEqual(code_state.live_count(), 0)
                self.assertEqual(
                    code_comp["error_breakdown"]["viewer"]["sandboxes_list"]["by_code"].get("(other)"),
                    1,
                )
                self.assertEqual(
                    code_comp["error_breakdown"]["churn"]["create"]["by_code"].get("(other)"),
                    1,
                )
                raw_code_jsonl = code_out.read_text(encoding="utf-8")
                rendered_code = report_mod.format_report(report_mod.summarize_file(code_out))
                self.assertNotIn(key12, raw_code_jsonl)
                self.assertNotIn(key12, rendered_code)

            code_fatal_state = _FakeApiState(api_key=key12, create_failures=["400_code_key"])
            with _FakeApiServer(code_fatal_state) as code_fatal_srv:
                code_fatal_out = Path(tmp) / "code_key12_fatal.jsonl"
                code_fatal_err = io.StringIO()
                with (
                    _with_env(
                        {
                            "RVISOR_API_URL": code_fatal_srv.url,
                            "RVISOR_API_KEY": key12,
                            "RVISOR_API_KEY_FILE": None,
                            "RVISOR_RPC_URL": None,
                        }
                    ),
                    mock.patch.object(sys, "stderr", code_fatal_err),
                ):
                    rc_code_fatal = load_mod.main(
                        [
                            "--out",
                            str(code_fatal_out),
                            "--resources",
                            "1",
                            "--viewers",
                            "0",
                            "--duration",
                            "0.1",
                        ]
                    )
                self.assertEqual(rc_code_fatal, 1)
                stderr_cf = code_fatal_err.getvalue()
                raw_cf = code_fatal_out.read_text(encoding="utf-8")
                rendered_cf = report_mod.format_report(report_mod.summarize_file(code_fatal_out))
                self.assertIn("dashboard_load error: http_400 (other): upstream failure", stderr_cf)
                self.assertNotIn(key12, stderr_cf)
                self.assertNotIn(key12, raw_cf)
                self.assertNotIn(key12, rendered_cf)

            # 7. report.py drops a partial [redacted] marker when truncating an error sample at 80 chars (M10).
            for offset in range(68, 77):
                p_trim = Path(tmp) / f"report_trim_{offset}.jsonl"
                msg = ("a" * offset) + "[redacted]" + ("b" * 20)
                trim_recs = [
                    {"type": "meta", "args": {"viewers": 1}},
                    {
                        "type": "complete",
                        "measure_start_s": 1.0,
                        "window_s": 1.0,
                        "cleanup_all_terminated": True,
                        "error_breakdown": {
                            "viewer": {
                                "sandboxes_list": {
                                    "by_status": {"503": 1},
                                    "by_code": {"log_unavailable": 1},
                                    "by_status_code": {"503:log_unavailable": 1},
                                    "by_transport": {},
                                    "samples": {
                                        "503:log_unavailable": [
                                            {
                                                "second": 0,
                                                "status": 503,
                                                "code": "log_unavailable",
                                                "message": msg,
                                            }
                                        ]
                                    },
                                }
                            },
                            "churn": {},
                        },
                    },
                ]
                p_trim.write_text("".join(json.dumps(r) + "\n" for r in trim_recs), encoding="utf-8")
                rendered_trim = report_mod.format_report(report_mod.summarize_file(p_trim))
                self.assertIn(("a" * offset) + "...", rendered_trim)
                self.assertNotIn(("a" * offset) + "[", rendered_trim)

    def test_report_half_run_rates_steady_burst_and_fractional(self) -> None:
        def _write_series(path: Path, counts: list[int], duration_s: float) -> report_mod.FileSummary:
            recs: list[dict[str, Any]] = [{"type": "meta", "args": {"viewers": 1}}]
            for sec, cnt in enumerate(counts):
                recs.append(
                    {
                        "type": "second",
                        "second": sec,
                        "creates_sent": cnt,
                        "creates_completed": cnt,
                        "creates_failed": 0,
                        "terminates_sent": 0,
                        "terminates_completed": 0,
                        "terminates_failed": 0,
                        "churn_in_flight": 0,
                        "churn_backlog": 0,
                        "viewer_completed": 0,
                        "viewer_p50_ms": None,
                        "viewer_max_ms": None,
                    }
                )
            recs.append(
                {
                    "type": "complete",
                    "measure_start_s": 100.0,
                    "window_s": duration_s,
                    "cleanup_all_terminated": True,
                }
            )
            path.write_text("".join(json.dumps(r) + "\n" for r in recs), encoding="utf-8")
            return report_mod.summarize_file(path)

        with tempfile.TemporaryDirectory() as tmp:
            # 1. Review's example: 5 s at steady 10 events/s must report 10.00 / 10.00.
            s_steady = _write_series(Path(tmp) / "steady5.jsonl", [10, 10, 10, 10, 10], 5.0)
            assert s_steady.series_summary is not None
            self.assertAlmostEqual(s_steady.series_summary.first_half_events_per_s or 0.0, 10.0, places=6)
            self.assertAlmostEqual(s_steady.series_summary.second_half_events_per_s or 0.0, 10.0, places=6)
            self.assertIn(
                "series: completed/s (first / second)=10.00 / 10.00;",
                report_mod.format_report(s_steady),
            )

            # 2. Burst straddling midpoint: 5 s with [10, 10, 30, 50, 50]; bucket s=2 splits 0.5/0.5
            #    -> first = (10 + 10 + 15) / 2.5 = 14.00, second = (15 + 50 + 50) / 2.5 = 46.00.
            s_burst = _write_series(Path(tmp) / "burst5.jsonl", [10, 10, 30, 50, 50], 5.0)
            assert s_burst.series_summary is not None
            self.assertAlmostEqual(s_burst.series_summary.first_half_events_per_s or 0.0, 14.0, places=6)
            self.assertAlmostEqual(s_burst.series_summary.second_half_events_per_s or 0.0, 46.0, places=6)
            self.assertIn(
                "series: completed/s (first / second)=14.00 / 46.00;",
                report_mod.format_report(s_burst),
            )

            # 3. Fractional window: 1.2 s at steady 10 events/s (s=0 has 10, s=1 covers 0.2 s with 2).
            s_frac = _write_series(Path(tmp) / "frac12.jsonl", [10, 2], 1.2)
            assert s_frac.series_summary is not None
            self.assertAlmostEqual(s_frac.series_summary.first_half_events_per_s or 0.0, 10.0, places=6)
            self.assertAlmostEqual(s_frac.series_summary.second_half_events_per_s or 0.0, 10.0, places=6)

    def test_grid_is_finished_bash_cases(self) -> None:
        grid_sh = str(_THIS_DIR / "grid.sh")

        base_complete: dict[str, Any] = {
            "type": "complete",
            "window_s": 1.0,
            "auth_errors": 0,
            "cleanup_all_terminated": True,
            "cleanup_errors": 0,
            "interrupted": False,
            "signal": None,
            "error": None,
        }
        with tempfile.TemporaryDirectory() as tmp:
            cases: list[tuple[str, str, str, bool]] = [
                ("finished_cell", "", json.dumps(base_complete, separators=(",", ":")) + "\n", True),
                (
                    "finished_calibrate",
                    "calibrate",
                    json.dumps(
                        {
                            "type": "complete",
                            "auth_errors": 0,
                            "cleanup_all_terminated": True,
                            "cleanup_errors": 0,
                            "calibrate": {"last_held_rate_per_s": 100.0},
                            "interrupted": False,
                            "signal": None,
                            "error": None,
                        },
                        separators=(",", ":"),
                    )
                    + "\n",
                    True,
                ),
                (
                    "calibrate_zero_rate",
                    "calibrate",
                    json.dumps(
                        {
                            "type": "complete",
                            "auth_errors": 0,
                            "cleanup_all_terminated": True,
                            "cleanup_errors": 0,
                            "calibrate": {"last_held_rate_per_s": 0.0},
                            "interrupted": False,
                            "signal": None,
                            "error": None,
                        },
                        separators=(",", ":"),
                    )
                    + "\n",
                    False,
                ),
                (
                    "calibrate_missing_block",
                    "calibrate",
                    json.dumps(base_complete, separators=(",", ":")) + "\n",
                    False,
                ),
                (
                    "calibrate_bool_rate",
                    "calibrate",
                    json.dumps(
                        {**base_complete, "calibrate": {"last_held_rate_per_s": True}},
                        separators=(",", ":"),
                    )
                    + "\n",
                    False,
                ),
                (
                    "calibrate_inf_rate",
                    "calibrate",
                    '{"type":"complete","auth_errors":0,"cleanup_all_terminated":true,'
                    '"interrupted":false,"error":null,"calibrate":{"last_held_rate_per_s":Infinity}}\n',
                    False,
                ),
                (
                    "failed_cleanup",
                    "",
                    json.dumps({**base_complete, "cleanup_all_terminated": False}, separators=(",", ":")) + "\n",
                    False,
                ),
                (
                    "interrupted",
                    "",
                    json.dumps({**base_complete, "interrupted": True, "signal": "SIGTERM"}, separators=(",", ":"))
                    + "\n",
                    False,
                ),
                (
                    "with_error",
                    "",
                    json.dumps({**base_complete, "error": "RuntimeError: boom"}, separators=(",", ":")) + "\n",
                    False,
                ),
                (
                    "auth_errors",
                    "",
                    json.dumps({**base_complete, "auth_errors": 2}, separators=(",", ":")) + "\n",
                    False,
                ),
                (
                    "truncated",
                    "",
                    json.dumps({"type": "meta", "args": {}}, separators=(",", ":")) + "\n"
                    + '{"type":"complete","auth_errors":0',
                    False,
                ),
            ]
            bash_args: list[str] = []
            for label, mode, content, _expected_ok in cases:
                p = Path(tmp) / f"{label}.jsonl"
                p.write_text(content, encoding="utf-8")
                bash_args.extend([label, str(p), mode])

            proc = subprocess.run(
                [
                    "bash",
                    "-c",
                    'source "$1"; shift; while [ $# -gt 0 ]; do '
                    'label=$1; path=$2; mode=$3; shift 3; '
                    'if [ -n "$mode" ]; then is_finished "$path" "$mode"; else is_finished "$path"; fi; '
                    'echo "$label:$?"; done',
                    "_",
                    grid_sh,
                    *bash_args,
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            results: dict[str, int] = {}
            for line in proc.stdout.strip().splitlines():
                lbl, _, rc_s = line.partition(":")
                results[lbl] = int(rc_s)
            for label, _mode, _content, expected_ok in cases:
                with self.subTest(case=label):
                    if expected_ok:
                        self.assertEqual(results[label], 0)
                    else:
                        self.assertNotEqual(results[label], 0)

            # A failed calibrate.jsonl (last_held_rate_per_s == 0) is not treated as finished on restart.
            cal_dir = Path(tmp) / "restart_zero_cal"
            cal_dir.mkdir()
            (cal_dir / "calibrate.jsonl").write_text(
                json.dumps(
                    {
                        **base_complete,
                        "calibrate": {"last_held_rate_per_s": 0.0, "steps_passed": 0},
                    },
                    separators=(",", ":"),
                )
                + "\n",
                encoding="utf-8",
            )
            p_retry = subprocess.run(
                [
                    "bash",
                    grid_sh,
                    "--calibrate",
                    "--dry-run",
                    "--dry-run-rate",
                    "120",
                    "/nonexistent",
                    str(cal_dir),
                    "1",
                    "base",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_retry.returncode, 0, p_retry.stderr)
            self.assertIn("### calibrate dry_run rate=120/s", p_retry.stdout)

    def test_grid_dry_run_load_commands_match_origin_main(self) -> None:
        grid_sh = str(_THIS_DIR / "grid.sh")
        repo_root = _THIS_DIR.parents[2]
        spec = "origin/main:crates/rvisor-bench/dashboard_load/grid.sh"
        try:
            git_proc = subprocess.run(
                ["git", "show", spec],
                cwd=str(repo_root),
                capture_output=True,
                text=True,
                check=False,
            )
        except FileNotFoundError:
            self.skipTest("git is unavailable")
        if git_proc.returncode != 0 or not git_proc.stdout.strip():
            self.skipTest(f"{spec} unavailable: {git_proc.stderr.strip()}")

        def _non_stack_lines(stdout: str, script_dir: Path) -> list[str]:
            prefix = f"{script_dir}/load.py"
            return [
                line.replace(prefix, "<here>/load.py")
                for line in stdout.splitlines()
                if not (line.startswith("DRY_RUN ") and " stack: " in line)
            ]

        with tempfile.TemporaryDirectory() as tmp:
            main_dir = Path(tmp) / "main_dir"
            main_dir.mkdir()
            main_grid = main_dir / "grid.sh"
            main_grid.write_text(git_proc.stdout, encoding="utf-8")
            for label, extra in (("default", []), ("calibrate", ["--calibrate"])):
                with self.subTest(dry_run_vs_main=label):
                    out_a = Path(tmp) / f"out_{label}"
                    cmd_tail = [*extra, "--dry-run", "/nonexistent", str(out_a), "2"]
                    cur = subprocess.run(
                        ["bash", grid_sh, *cmd_tail],
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    ref = subprocess.run(
                        ["bash", str(main_grid), *cmd_tail],
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(cur.returncode, 0, cur.stderr)
                    self.assertEqual(ref.returncode, 0, ref.stderr)
                    self.assertEqual(
                        _non_stack_lines(cur.stdout, _THIS_DIR),
                        _non_stack_lines(ref.stdout, main_dir),
                    )

    def test_grid_log_dir_dry_run_and_restart_preservation(self) -> None:
        grid_sh = str(_THIS_DIR / "grid.sh")

        # 1. --dry-run prints stack commands with --log-dir and stack.log for every cell and calibrate.
        with tempfile.TemporaryDirectory() as tmp:
            out_def = Path(tmp) / "out_def"
            p_def = subprocess.run(
                ["bash", grid_sh, "--dry-run", "/nonexistent", str(out_def), "2"],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_def.returncode, 0, p_def.stderr)
            stack_lines = [l for l in p_def.stdout.splitlines() if " stack: " in l]
            load_lines = [
                l for l in p_def.stdout.splitlines() if l.startswith("DRY_RUN ") and " stack: " not in l
            ]
            self.assertEqual(len(stack_lines), len(load_lines))
            self.assertEqual(len(stack_lines), 18)
            for cell in ("res-1k", "base", "res-100k", "view-1", "view-100", "rate-10", "rate-1000", "hist-10k", "hist-100k"):
                for rep in (1, 2):
                    log_dir = out_def / f"{cell}.{rep}.logs"
                    self.assertTrue(
                        any(
                            l.startswith(f"DRY_RUN {cell}.{rep} stack: ")
                            and f"--log-dir {log_dir} " in l
                            and f">{log_dir}/stack.log 2>&1" in l
                            for l in stack_lines
                        ),
                        f"missing stack dry-run line for {cell}.{rep}",
                    )

            out_cal = Path(tmp) / "out_cal"
            p_cal = subprocess.run(
                ["bash", grid_sh, "--calibrate", "--dry-run", "/nonexistent", str(out_cal), "1", "base"],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_cal.returncode, 0, p_cal.stderr)
            cal_logs = out_cal / "calibrate.logs"
            base_logs = out_cal / "base.1.logs"
            self.assertIn(f"DRY_RUN calibrate stack: ", p_cal.stdout)
            self.assertIn(f"--log-dir {cal_logs} ", p_cal.stdout)
            self.assertIn(f">{cal_logs}/stack.log 2>&1", p_cal.stdout)
            self.assertIn(f"DRY_RUN base.1 stack: ", p_cal.stdout)
            self.assertIn(f"--log-dir {base_logs} ", p_cal.stdout)
            self.assertIn(f">{base_logs}/stack.log 2>&1", p_cal.stdout)

        # 2. Finished runs keep their logs; rerun cells set their earlier log dir aside and keep stack.log.
        finished_cell = json.dumps(
            {
                "type": "complete",
                "window_s": 1.0,
                "auth_errors": 0,
                "cleanup_all_terminated": True,
                "cleanup_errors": 0,
                "interrupted": False,
                "signal": None,
                "error": None,
            },
            separators=(",", ":"),
        ) + "\n"
        finished_cal = json.dumps(
            {
                "type": "complete",
                "auth_errors": 0,
                "cleanup_all_terminated": True,
                "cleanup_errors": 0,
                "calibrate": {"last_held_rate_per_s": 120.0},
                "interrupted": False,
                "signal": None,
                "error": None,
            },
            separators=(",", ":"),
        ) + "\n"

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "fake_bin"
            fake_bin.mkdir()
            args_log = tmp_path / "invocations.txt"
            fake_rvisor = fake_bin / "rvisor"
            fake_rvisor.write_text(
                "#!/usr/bin/env bash\n"
                f'printf "%s\\n" "$*" >> "{args_log}"\n'
                'echo "stub-stack-out"\n'
                'echo "stub-stack-err" >&2\n'
                "exit 1\n",
                encoding="utf-8",
            )
            os.chmod(fake_rvisor, 0o755)

            env = dict(os.environ)
            if shutil.which("setsid") is None:
                setsid_shim = fake_bin / "setsid"
                setsid_shim.write_text(
                    f"#!{sys.executable}\n"
                    "import os, sys\n"
                    "os.setsid()\n"
                    "os.execvp(sys.argv[1], sys.argv[1:])\n",
                    encoding="utf-8",
                )
                os.chmod(setsid_shim, 0o755)
                env["PATH"] = f"{fake_bin}{os.pathsep}{env.get('PATH', '')}"

            out1 = tmp_path / "run_cells"
            out1.mkdir()
            (out1 / "base.1.jsonl").write_text(finished_cell, encoding="utf-8")
            (out1 / "base.1.logs").mkdir()
            (out1 / "base.1.logs" / "keep.txt").write_text("do-not-delete", encoding="utf-8")
            (out1 / "res-1k.1.jsonl").write_text('{"type":"meta"}\n', encoding="utf-8")
            (out1 / "res-1k.1.logs").mkdir()
            (out1 / "res-1k.1.logs" / "stale.txt").write_text("old-log", encoding="utf-8")
            (out1 / "other.logs").mkdir()
            (out1 / "other.logs" / "keep.txt").write_text("sibling", encoding="utf-8")

            p_cells = subprocess.run(
                ["bash", grid_sh, str(fake_bin), str(out1), "1", "res-1k", "base"],
                capture_output=True,
                text=True,
                env=env,
                start_new_session=True,
                umask=0o022,
                check=False,
            )
            self.assertEqual(p_cells.returncode, 0, p_cells.stderr)
            self.assertEqual((out1 / "base.1.logs" / "keep.txt").read_text(encoding="utf-8"), "do-not-delete")
            self.assertEqual((out1 / "other.logs" / "keep.txt").read_text(encoding="utf-8"), "sibling")
            self.assertFalse((out1 / "res-1k.1.logs" / "stale.txt").exists())
            self.assertEqual((out1 / "res-1k.1.logs.prev1" / "stale.txt").read_text(encoding="utf-8"), "old-log")
            self.assertEqual((out1 / "res-1k.1.logs").stat().st_mode & 0o777, 0o700)
            stack_log = (out1 / "res-1k.1.logs" / "stack.log").read_text(encoding="utf-8")
            self.assertIn("stub-stack-out", stack_log)
            self.assertIn("stub-stack-err", stack_log)
            self.assertEqual(list(out1.glob("state.*")), [])
            invoked = args_log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(invoked), 1)
            self.assertIn(f"--log-dir {out1 / 'res-1k.1.logs'}", invoked[0])

            # Calibrate: finished calibrate keeps calibrate.logs; unfinished calibrate sets the earlier one aside.
            args_log.write_text("", encoding="utf-8")
            out2 = tmp_path / "run_cal_skip"
            out2.mkdir()
            (out2 / "calibrate.jsonl").write_text(finished_cal, encoding="utf-8")
            (out2 / "calibrate.logs").mkdir()
            (out2 / "calibrate.logs" / "keep.txt").write_text("cal-kept", encoding="utf-8")
            p_cal_skip = subprocess.run(
                ["bash", grid_sh, "--calibrate", str(fake_bin), str(out2), "1", "base"],
                capture_output=True,
                text=True,
                env=env,
                start_new_session=True,
                check=False,
            )
            self.assertEqual(p_cal_skip.returncode, 0, p_cal_skip.stderr)
            self.assertEqual((out2 / "calibrate.logs" / "keep.txt").read_text(encoding="utf-8"), "cal-kept")
            self.assertTrue((out2 / "base.1.logs" / "stack.log").is_file())
            invoked2 = args_log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(invoked2), 1)
            self.assertIn(f"--log-dir {out2 / 'base.1.logs'}", invoked2[0])

            args_log.write_text("", encoding="utf-8")
            out3 = tmp_path / "run_cal_fresh"
            out3.mkdir()
            (out3 / "calibrate.logs").mkdir()
            (out3 / "calibrate.logs" / "stale.txt").write_text("old-cal", encoding="utf-8")
            (out3 / "calibrate.logs.prev1").mkdir()
            (out3 / "calibrate.logs.prev1" / "older.txt").write_text("older-cal", encoding="utf-8")
            # A name taken by a link that points nowhere is taken all the same.
            (out3 / "calibrate.logs.prev2").symlink_to(out3 / "nowhere")
            p_cal_fresh = subprocess.run(
                ["bash", grid_sh, "--calibrate", str(fake_bin), str(out3), "1", "base"],
                capture_output=True,
                text=True,
                env=env,
                start_new_session=True,
                umask=0o022,
                check=False,
            )
            self.assertNotEqual(p_cal_fresh.returncode, 0)
            self.assertFalse((out3 / "calibrate.logs" / "stale.txt").exists())
            self.assertEqual((out3 / "calibrate.logs.prev3" / "stale.txt").read_text(encoding="utf-8"), "old-cal")
            self.assertTrue((out3 / "calibrate.logs.prev2").is_symlink())
            self.assertEqual((out3 / "calibrate.logs.prev1" / "older.txt").read_text(encoding="utf-8"), "older-cal")
            self.assertEqual((out3 / "calibrate.logs").stat().st_mode & 0o777, 0o700)
            self.assertIn("stub-stack-out", (out3 / "calibrate.logs" / "stack.log").read_text(encoding="utf-8"))
            self.assertEqual(list(out3.glob("state.*")), [])
            invoked3 = args_log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(invoked3), 1)
            self.assertIn(f"--log-dir {out3 / 'calibrate.logs'}", invoked3[0])

            # An earlier log directory that cannot be set aside: no stack is started over it.
            if os.geteuid() != 0:
                args_log.write_text("", encoding="utf-8")
                out4 = tmp_path / "run_locked"
                (out4 / "res-1k.1.logs").mkdir(parents=True)
                (out4 / "res-1k.1.logs" / "stack.log").write_text("earlier-attempt", encoding="utf-8")
                os.chmod(out4, 0o555)
                try:
                    p_locked = subprocess.run(
                        ["bash", grid_sh, str(fake_bin), str(out4), "1", "res-1k"],
                        capture_output=True,
                        text=True,
                        env=env,
                        start_new_session=True,
                        check=False,
                    )
                finally:
                    os.chmod(out4, 0o755)
                self.assertIn("### res-1k.1 log directory failed", p_locked.stdout)
                self.assertEqual(args_log.read_text(encoding="utf-8"), "")
                self.assertEqual(
                    (out4 / "res-1k.1.logs" / "stack.log").read_text(encoding="utf-8"), "earlier-attempt"
                )

    def test_timed_path_on_errors_and_surviving_mutations(self) -> None:
        # 1. TimeoutError / socket.timeout classification without "timeout" text in message.
        self.assertEqual(load_mod._classify_transport_error(TimeoutError()), "timed_out")
        self.assertEqual(load_mod._classify_transport_error(TimeoutError("deadline exceeded")), "timed_out")
        self.assertEqual(load_mod._classify_transport_error(socket.timeout()), "timed_out")
        wrapped = RuntimeError("request failed")
        wrapped.__cause__ = TimeoutError()
        self.assertEqual(load_mod._classify_transport_error(wrapped), "timed_out")

        # 2. Paged skip detection for k > p0_first on an incomplete walk (next_cursor != None).
        repeats, skips, exited = load_mod.check_paged_consistency(
            [
                (
                    0,
                    [
                        {"job_id": "job-0000000000000008", "state": "running"},
                        {"job_id": "job-0000000000000007", "state": "running"},
                    ],
                    "more-pages-cursor",
                )
            ],
            ["job-000000000000000a", "job-0000000000000008"],
        )
        self.assertEqual(repeats, [])
        self.assertEqual(skips, [("job-000000000000000a", [-1, 0])])
        self.assertEqual(exited, 0)

        # 3. Viewer loop defers list error parsing/locking until after dependent requests.
        state = _FakeApiState(api_key="k", list_faults=["503_obj", "503_obj"])
        orig_record_http = load_mod._ErrorTracker.record_http_error

        def _spy_record_http(
            self_et: Any,
            side: str,
            route: str,
            status: int,
            raw_body: Any,
            second: int,
        ) -> tuple[str, str]:
            if side == "viewer" and route == "sandboxes_list":
                state.record_event("list_err_recorded", status)
            return orig_record_http(self_et, side, route, status, raw_body, second)

        with (
            _FakeApiServer(state) as srv,
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(load_mod._ErrorTracker, "record_http_error", _spy_record_http),
        ):
            out = Path(tmp) / "err_order.jsonl"
            load_mod.run_load(
                load_mod.LoadConfig(
                    out=str(out),
                    resources=2,
                    viewers=1,
                    duration=0.75,
                    interval=0.8,
                    detail_per_poll=1,
                    seed=51,
                ),
                api_url=srv.url,
                api_key="k",
            )
            trace = [kind for kind, _ in state.event_trace]
            err_idx = trace.index("list_err_recorded")
            list_idx = trace.index("list")
            between = trace[list_idx + 1 : err_idx]
            self.assertEqual(between, ["workers", "detail"])

        # 4. Churn op takes done_s immediately after SDK call raises, before error tracking runs.
        state_c = _FakeApiState(api_key="k")
        record_times: list[float] = []

        def _slow_record_http(
            self_et: Any,
            side: str,
            route: str,
            status: int,
            raw_body: Any,
            second: int,
        ) -> tuple[str, str]:
            if side == "churn":
                record_times.append(time.monotonic())
            return orig_record_http(self_et, side, route, status, raw_body, second)

        def _inject_churn_err(phase: str) -> None:
            if phase == "after_seed":
                with state_c.lock:
                    state_c.create_failures.append("503_obj")

        with (
            _FakeApiServer(state_c) as srv_c,
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(load_mod._ErrorTracker, "record_http_error", _slow_record_http),
        ):
            out_c = Path(tmp) / "churn_done.jsonl"
            load_mod.run_load(
                load_mod.LoadConfig(
                    out=str(out_c),
                    resources=2,
                    viewers=0,
                    duration=0.75,
                    event_rate=20.0,
                    churn_concurrency=1,
                    seed=52,
                ),
                api_url=srv_c.url,
                api_key="k",
                on_phase=_inject_churn_err,
            )
            failed_churn = [
                r for r in _read_jsonl(out_c) if r["type"] == "churn" and not r["ok"]
            ]
            self.assertGreaterEqual(len(failed_churn), 1)
            self.assertGreaterEqual(len(record_times), 1)
            self.assertLessEqual(failed_churn[0]["done_s"], record_times[0])


if __name__ == "__main__":
    unittest.main()
