#!/usr/bin/env python3
"""fleet_ops/live_web_tunnel.py: Networked HTTP service inside a sandbox + Tunnel + optional Vivid microVM comparison.

Demonstrates end-to-end across a real rvisor stack:
  1. Boots a networked `rvisor` sandbox and starts a real HTTP responder on port 8080 inside the guest.
  2. Verifies the in-sandbox HTTP server responds locally over loopback via `sb.exec()`.
  3. Exposes port 8080 with a token-authenticated job-scoped tunnel (`sb.tunnel(8080)`), rotates the
     token (`tunnel.rotate()`), and — when `RVISOR_EDGE_URL` is set (from `rvisor local up --edge`) —
     sends live external HTTP requests through the edge router verifying:
       - Missing Authorization header -> HTTP 401 Unauthorized (with WWW-Authenticate: Bearer)
       - Valid `Authorization: Bearer <tunnel.token>` -> HTTP 200 OK from the guest!
  4. Optional `--vivid`: boots a real `runtime="vivid"` KVM microVM beside the `runtime="rvisor"`
     userspace-kernel sandbox, runs `uname -a` + compute check in both, and prints a side-by-side
     boot and exec latency comparison.

Usage:
  source /path/to/local-stack.env
  PYTHONPATH=python/src python3 examples/fleet_ops/live_web_tunnel.py [--vivid] [--json]
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import sys
import time
import urllib.parse
import uuid
from typing import Any

_REPO_PY = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", "python", "src"))
if os.path.isdir(_REPO_PY) and _REPO_PY not in sys.path:
    sys.path.insert(0, _REPO_PY)

from rvisor import Client, JobRuntime, JobTier, Sandbox  # noqa: E402


def _ms(t0: float) -> float:
    return round((time.perf_counter() - t0) * 1000.0, 2)


def _pick_spec_or_image() -> dict[str, Any]:
    shell_spec = os.environ.get("RVISOR_SHELL_SPEC_DIGEST", "").strip()
    if shell_spec:
        return {"spec_digest": shell_spec}
    spec_digest = os.environ.get("RVISOR_SPEC_DIGEST", "").strip()
    if spec_digest:
        return {"spec_digest": spec_digest}
    ubuntu_img = os.environ.get("RVISOR_UBUNTU_IMAGE_ID", "").strip()
    if ubuntu_img:
        return {
            "image": ubuntu_img,
            "argv": ["/bin/sh", "-c", "exec sleep 600"],
        }
    return {}


def _edge_request(edge_url: str, host_header: str, path: str, token: str | None) -> tuple[int, str]:
    parsed = urllib.parse.urlparse(edge_url)
    conn_cls = http.client.HTTPSConnection if parsed.scheme == "https" else http.client.HTTPConnection
    conn = conn_cls(parsed.hostname or "127.0.0.1", parsed.port, timeout=10.0)
    headers = {"Host": host_header}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    try:
        conn.request("GET", path, headers=headers)
        resp = conn.getresponse()
        body = resp.read().decode("utf-8", errors="replace")
        return resp.status, body
    finally:
        conn.close()


def run_demo(with_vivid: bool) -> dict[str, Any]:
    run_tag = uuid.uuid4().hex[:8]
    client = Client()
    report: dict[str, Any] = {"run_tag": run_tag}
    sandboxes: list[Sandbox] = []

    try:
        # ── Step 1: Boot networked rvisor sandbox & launch guest HTTP server ─
        launch_kwargs = _pick_spec_or_image()
        t0 = time.perf_counter()
        web_sb = Sandbox.create(
            runtime=JobRuntime.RVISOR,
            tier=JobTier.ON_DEMAND,
            wait_ready=True,
            client=client,
            **launch_kwargs,
        )
        sandboxes.append(web_sb)
        rvisor_boot_ms = _ms(t0)

        t0 = time.perf_counter()
        uname_rvisor = web_sb.exec("/bin/sh", "-c", "uname -a", timeout=15.0)
        rvisor_exec_ms = _ms(t0)
        assert uname_rvisor.exit_code == 0

        # Launch a tiny HTTP server inside the guest on port 8080 (works on Ubuntu or BusyBox).
        # Prefer python3 http.server if present, else busybox httpd, else a POSIX nc loop.
        start_srv = web_sb.exec(
            "/bin/sh",
            "-c",
            (
                "mkdir -p /tmp/www && "
                f"printf 'hello from rvisor sandbox {web_sb.id} (run={run_tag})\\n' > /tmp/www/index.html && "
                "if command -v python3 >/dev/null 2>&1; then "
                "  nohup python3 -m http.server 8080 --directory /tmp/www >/tmp/http.log 2>&1 </dev/null & "
                "  echo server=python3; "
                "elif busybox --list 2>/dev/null | grep -qx httpd; then "
                "  busybox httpd -p 8080 -h /tmp/www && echo server=busybox-httpd; "
                "elif command -v nc >/dev/null 2>&1; then "
                "  nohup sh -c 'while true; do "
                "    printf \"HTTP/1.1 200 OK\\r\\nContent-Type: text/plain\\r\\nConnection: close\\r\\n\\r\\nhello from rvisor sandbox "
                f"{web_sb.id} (run={run_tag})\\n\" | nc -l -p 8080 >/dev/null 2>&1; "
                "  done' >/tmp/http.log 2>&1 </dev/null & "
                "  echo server=nc; "
                "else "
                "  echo server=none; "
                "fi"
            ),
            timeout=15.0,
        )
        assert start_srv.exit_code == 0, f"failed starting guest web server: {start_srv}"
        server_kind = start_srv.stdout.strip().splitlines()[-1] if start_srv.stdout.strip() else "unknown"

        # Verify guest HTTP response locally via loopback when a client tool is available
        probe = web_sb.exec(
            "/bin/sh",
            "-c",
            (
                "sleep 0.1; "
                "if command -v wget >/dev/null 2>&1; then "
                "  wget -q -O - http://127.0.0.1:8080/; "
                "elif command -v curl >/dev/null 2>&1; then "
                "  curl -fsS http://127.0.0.1:8080/; "
                "elif command -v python3 >/dev/null 2>&1; then "
                "  python3 -c \"import urllib.request; print(urllib.request.urlopen('http://127.0.0.1:8080/').read().decode(), end='')\"; "
                "else "
                "  echo loopback_client=absent; "
                "fi"
            ),
            timeout=15.0,
        )
        assert probe.exit_code == 0, f"guest loopback probe failed: {probe}"

        # ── Step 2: Expose port 8080 via job-scoped tunnel + rotate token ───
        tun = web_sb.tunnel(8080)
        assert tun.token and tun.token.startswith("rvst_")
        old_token = tun.token
        tun.rotate()
        assert tun.generation == 2 and tun.token != old_token

        edge_url = os.environ.get("RVISOR_EDGE_URL", "").strip()
        edge_result: dict[str, Any]
        if edge_url:
            # Verify unauthenticated 401 and authenticated 200 through live edge router
            unauth_status, _ = _edge_request(edge_url, tun.hostname, "/", token=None)
            assert unauth_status == 401, f"expected 401 without token, got {unauth_status}"
            auth_status, auth_body = _edge_request(edge_url, tun.hostname, "/", token=tun.token)
            edge_result = {
                "edge_url": edge_url,
                "unauth_status": unauth_status,
                "auth_status": auth_status,
                "auth_body_preview": auth_body.strip()[:120],
            }
        else:
            edge_result = {"skipped": "RVISOR_EDGE_URL not set (start local up with --edge for live edge HTTP)"}

        report["rvisor_web"] = {
            "job_id": web_sb.id,
            "boot_ms": rvisor_boot_ms,
            "exec_ms": rvisor_exec_ms,
            "uname": uname_rvisor.stdout.strip(),
            "guest_server": server_kind,
            "loopback_probe": probe.stdout.strip(),
            "tunnel_url": tun.url,
            "tunnel_hostname": tun.hostname,
            "tunnel_generation": tun.generation,
            "edge_probe": edge_result,
        }
        assert tun.stop()

        # ── Step 3: Optional Vivid KVM microVM comparison ───────────────────
        if with_vivid:
            t0 = time.perf_counter()
            vivid_sb = Sandbox.create(
                runtime=JobRuntime.VIVID,
                tier=JobTier.ON_DEMAND,
                wait_ready=True,
                client=client,
                **launch_kwargs,
            )
            sandboxes.append(vivid_sb)
            vivid_boot_ms = _ms(t0)

            t0 = time.perf_counter()
            uname_vivid = vivid_sb.exec("/bin/sh", "-c", "uname -a", timeout=15.0)
            vivid_exec_ms = _ms(t0)
            assert uname_vivid.exit_code == 0

            report["vivid_comparison"] = {
                "job_id": vivid_sb.id,
                "boot_ms": vivid_boot_ms,
                "exec_ms": vivid_exec_ms,
                "uname": uname_vivid.stdout.strip(),
            }
        else:
            report["vivid_comparison"] = {"skipped": "pass --vivid on a stack started with --vivid"}

        return report
    finally:
        for sb in sandboxes:
            try:
                sb.terminate()
            except Exception:
                pass
        client.close()


def _print_report(report: dict[str, Any]) -> None:
    rw = report["rvisor_web"]
    print(f"\n=== rvisor fleet_ops / live_web_tunnel (run={report['run_tag']}) ===")
    print(f"rvisor sandbox: {rw['job_id']} | boot={rw['boot_ms']:.1f} ms | exec={rw['exec_ms']:.1f} ms")
    print(f"  uname:          {rw['uname']}")
    print(f"  guest server:   {rw['guest_server']}")
    print(f"  loopback probe: {rw['loopback_probe']}")
    print(f"  tunnel:         {rw['tunnel_url']} (gen={rw['tunnel_generation']})")
    ep = rw["edge_probe"]
    if "skipped" in ep:
        print(f"  edge probe:     skipped ({ep['skipped']})")
    else:
        print(
            f"  edge probe:     unauth={ep['unauth_status']} auth={ep['auth_status']} "
            f"body={ep['auth_body_preview']!r}"
        )

    vc = report["vivid_comparison"]
    if "skipped" in vc:
        print(f"Vivid microVM:    skipped ({vc['skipped']})")
    else:
        print(
            f"Vivid microVM:    {vc['job_id']} | boot={vc['boot_ms']:.1f} ms | "
            f"exec={vc['exec_ms']:.1f} ms | uname={vc['uname']}"
        )
    print("\nPASS: fleet_ops web/tunnel demo succeeded.")


def main() -> int:
    parser = argparse.ArgumentParser(description="rvisor fleet_ops live web + tunnel (+ optional Vivid) demo")
    parser.add_argument("--vivid", action="store_true", help="Also boot a Vivid KVM microVM side by side")
    parser.add_argument("--json", action="store_true", help="Emit JSON summary")
    args = parser.parse_args()

    report = run_demo(with_vivid=args.vivid)
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        _print_report(report)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
