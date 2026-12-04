"""GPU E2E test cases and CLI entrypoint."""

from __future__ import annotations

import argparse
from dataclasses import asdict
import json
import os
import platform
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
from typing import Any

from .broker import (
    ScriptedGpuBroker,
    _pack_frame,
    _recv_rvgi_frame,
    _send_rvgi_frame,
)
from .elf import (
    _stage_mock_driver_layer,
    build_gpu_hold_guest_elf,
    build_gpu_probe_guest_elf,
)
from .protocol import (
    BLOB_CLASS_DATA,
    BLOB_CLASS_INDEX,
    CaseResult,
    MSG_ATTACH,
    MSG_ATTACH_REPLY,
    MSG_DETACH,
    MSG_GET_STATE,
    MSG_OK,
    MSG_PING,
    MSG_PONG,
    PROTOCOL_VERSION,
    SCRIPTED_ARENA_SIZE,
    SCRIPTED_DRIVER_VERSION,
    SCRIPTED_GUEST_PCI,
    SCRIPTED_GUEST_UUID,
    SCRIPTED_HOST_PCI,
    SCRIPTED_HOST_UUID,
    SkipCase,
    WARDEN_EXIT_REASON_KILLED,
    WARDEN_MSG_ERROR,
    WARDEN_MSG_EXITED,
    WARDEN_MSG_READY,
    WARDEN_PROTOCOL_VERSION,
    WARDEN_SNAPSHOT_MODE_FORK,
    WARDEN_SNAPSHOT_PARTS_FULL_GPU,
    _REPO_ROOT,
    _decode_warden_error_payload,
    _decode_warden_exited_payload,
    _discover_binary,
    _discover_fixture,
    _encode_cold_boot_spec,
    _encode_warden_snapshot,
    _encode_warden_start_cold_boot,
    _encode_warden_terminate,
    _host_arch_info,
    _put_local_blob,
    _readline_with_timeout,
    _recv_warden_frame,
    _run_case,
    _terminate_process,
)

def case_broker_cli_and_ready(gpuio_bin: str | None, timeout: float, self_test: bool) -> str:
    if not gpuio_bin:
        if self_test:
            raise SkipCase("rvisor-warden-gpuio binary not built")
        raise RuntimeError("rvisor-warden-gpuio binary not found (build with `cargo build --bin rvisor-warden-gpuio`)")

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-broker-") as tmpdir:
        # Part A: Full live READY -> RVGI Attach -> Ping -> Detach -> clean exit 0 & socket cleanup
        sock_a = os.path.join(tmpdir, "broker-detach.sock")
        proc_a = subprocess.Popen(
            [
                gpuio_bin,
                "--socket",
                sock_a,
                "--allow-prefix",
                tmpdir,
                "--workers",
                "2",
                "--arena-size",
                str(SCRIPTED_ARENA_SIZE),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            assert proc_a.stdout is not None
            ready_line = _readline_with_timeout(proc_a.stdout, timeout).strip()
            if not ready_line.startswith(f"READY socket={sock_a} "):
                stderr_a = proc_a.stderr.read() if proc_a.stderr else ""
                raise AssertionError(f"unexpected READY line: {ready_line!r} (stderr={stderr_a!r})")
            if not os.path.exists(sock_a):
                raise AssertionError(f"broker socket not created at {sock_a}")

            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
                client.settimeout(timeout)
                client.connect(sock_a)
                # Attach(Active)
                attach_payload = struct.pack("<BB", 1, 0)
                _send_rvgi_frame(client, MSG_ATTACH, attach_payload, 1)
                ver, mtype, corr, rpayload, rfds = _recv_rvgi_frame(client)
                try:
                    if ver != PROTOCOL_VERSION or mtype != MSG_ATTACH_REPLY or corr != 1:
                        raise AssertionError(
                            f"expected ATTACH_REPLY v{PROTOCOL_VERSION} corr=1, got ver={ver} mtype={mtype} corr={corr}"
                        )
                    role, has_ring, reserved, max_param, epoch, arena_base, arena_size = struct.unpack(
                        "<BBHIQQQ", rpayload
                    )
                    if reserved != 0:
                        raise AssertionError(f"non-zero reserved bytes in attach reply: {reserved:#x}")
                    if role != 1 or not has_ring:
                        raise AssertionError(
                            f"unexpected attach reply: role={role} has_ring={has_ring}"
                        )
                    if arena_size != SCRIPTED_ARENA_SIZE or max_param == 0 or epoch == 0 or arena_base == 0:
                        raise AssertionError(
                            f"unexpected arena/epoch metadata: size={arena_size} max_param={max_param} epoch={epoch}"
                        )
                finally:
                    for fd in rfds:
                        os.close(fd)

                # Ping
                nonce = 0xCAFE_BABE_1234_5678
                _send_rvgi_frame(client, MSG_PING, struct.pack("<Q", nonce), 2)
                _ver, mtype, corr, rpayload, rfds = _recv_rvgi_frame(client)
                for fd in rfds:
                    os.close(fd)
                if mtype != MSG_PONG or corr != 2:
                    raise AssertionError(f"expected PONG corr=2, got mtype={mtype} corr={corr}")
                got_nonce, _got_epoch = struct.unpack("<QQ", rpayload)
                if got_nonce != nonce:
                    raise AssertionError(f"ping nonce mismatch: {got_nonce:#x} != {nonce:#x}")

                # Detach -> triggers last-detach clean teardown
                _send_rvgi_frame(client, MSG_DETACH, b"", 3)
                _ver, mtype, corr, _rpayload, rfds = _recv_rvgi_frame(client)
                for fd in rfds:
                    os.close(fd)
                if mtype != MSG_OK or corr != 3:
                    raise AssertionError(f"expected OK for Detach, got mtype={mtype} corr={corr}")

            rc_a = proc_a.wait(timeout=timeout)
            if rc_a != 0:
                stderr_a = proc_a.stderr.read() if proc_a.stderr else ""
                raise AssertionError(f"broker did not exit 0 on last-detach: rc={rc_a} stderr={stderr_a!r}")
            if os.path.exists(sock_a):
                raise AssertionError(f"broker left stale socket after clean detach: {sock_a}")
        finally:
            _terminate_process(proc_a)

        # Part B: SIGTERM lifecycle check
        sock_b = os.path.join(tmpdir, "broker-sigterm.sock")
        proc_b = subprocess.Popen(
            [
                gpuio_bin,
                "--socket",
                sock_b,
                "--allow-prefix",
                tmpdir,
                "--workers",
                "1",
                "--arena-size",
                str(SCRIPTED_ARENA_SIZE),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            assert proc_b.stdout is not None
            ready_b = _readline_with_timeout(proc_b.stdout, timeout).strip()
            if not ready_b.startswith(f"READY socket={sock_b} "):
                raise AssertionError(f"unexpected READY line (SIGTERM test): {ready_b!r}")
            rc_b = _terminate_process(proc_b, timeout=timeout)
            if rc_b not in (0, -signal.SIGTERM, 128 + signal.SIGTERM):
                raise AssertionError(f"unexpected exit code after SIGTERM: {rc_b}")
        finally:
            _terminate_process(proc_b)

    return "READY + RVGI Attach/Ping/Detach exit=0 + socket cleanup + SIGTERM ok"


def case_warden_cli_fail_closed(warden_bin: str | None, timeout: float, self_test: bool) -> str:
    if not warden_bin:
        if self_test:
            raise SkipCase("rvisor-warden binary not built")
        raise RuntimeError("rvisor-warden binary not found (build with `cargo build --bin rvisor-warden`)")

    valid_gpu = (
        f"minor=0,id=0x100,uuid={SCRIPTED_HOST_UUID},pci={SCRIPTED_HOST_PCI},"
        f"guest-uuid={SCRIPTED_GUEST_UUID},guest-pci={SCRIPTED_GUEST_PCI}"
    )

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-cli-") as tmpdir:
        dummy_sock = os.path.join(tmpdir, "broker.sock")
        snap_dir = os.path.join(tmpdir, "snap")
        missing_layer = os.path.join(tmpdir, "nonexistent-driver-layer")
        probe_path = os.path.join(tmpdir, "probe_guest")
        with open(probe_path, "wb") as fh:
            fh.write(build_gpu_probe_guest_elf())
        os.chmod(probe_path, 0o755)

        checks = [
            (
                "missing_broker",
                [
                    "--run",
                    probe_path,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    valid_gpu,
                ],
                "--gpu-broker",
            ),
            (
                "missing_driver_layer",
                [
                    "--run",
                    probe_path,
                    "--gpu-broker",
                    dummy_sock,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    valid_gpu,
                    "--nvidia-driver-layer",
                    missing_layer,
                ],
                "--nvidia-driver-layer",
            ),
            (
                "snapshot_refused",
                [
                    "--run",
                    probe_path,
                    "--gpu-broker",
                    dummy_sock,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    valid_gpu,
                    "--snapshot-roundtrip",
                    snap_dir,
                ],
                "snapshots of sandboxes with GPUs are not supported",
            ),
            (
                "invalid_gpu_spec_bad_uuid",
                [
                    "--run",
                    probe_path,
                    "--gpu-broker",
                    dummy_sock,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    "minor=0,id=0x100,uuid=NOT-A-UUID,pci=0000:01:00.0",
                ],
                "bad uuid",
            ),
            (
                "invalid_gpu_spec_missing_fields",
                [
                    "--run",
                    probe_path,
                    "--gpu-broker",
                    dummy_sock,
                    "--nvidia-driver",
                    SCRIPTED_DRIVER_VERSION,
                    "--nvidia-gpu",
                    "minor=0",
                ],
                "needs minor=",
            ),
        ]

        for label, argv, expected_substr in checks:
            res = subprocess.run(
                [warden_bin, *argv],
                capture_output=True,
                text=True,
                timeout=timeout,
            )
            combined = res.stdout + "\n" + res.stderr
            if res.returncode == 0:
                raise AssertionError(f"{label}: expected non-zero exit, got 0 (output={combined!r})")
            if expected_substr not in combined:
                raise AssertionError(
                    f"{label}: expected {expected_substr!r} in output, got rc={res.returncode} output={combined!r}"
                )

    return f"verified {len(checks)} fail-closed GPU CLI rejections"


def case_warden_live_broker_and_driver_layer(
    warden_bin: str | None,
    fixture_bin: str | None,
    timeout: float,
    self_test: bool,
) -> str:
    if not warden_bin:
        if self_test:
            raise SkipCase("rvisor-warden binary not built")
        raise RuntimeError("rvisor-warden binary not found (build with `cargo build --bin rvisor-warden`)")

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-live-") as tmpdir:
        layer_dir = os.path.join(tmpdir, "driver-layer")
        staged = _stage_mock_driver_layer(layer_dir, SCRIPTED_DRIVER_VERSION)
        dev_dir = os.path.join(tmpdir, "dev")
        os.makedirs(dev_dir, exist_ok=True)
        broker_sock = os.path.join(tmpdir, "broker.sock")

        using_builtin_probe = fixture_bin is None
        if fixture_bin is not None:
            guest_path = fixture_bin
        else:
            guest_path = os.path.join(tmpdir, "gpu_probe_guest")
            with open(guest_path, "wb") as fh:
                fh.write(build_gpu_probe_guest_elf())
            os.chmod(guest_path, 0o755)

        broker = ScriptedGpuBroker(broker_sock, dev_dir)
        broker.start()
        try:
            gpu_spec = (
                f"minor=0,id=0x100,uuid={SCRIPTED_HOST_UUID},pci={SCRIPTED_HOST_PCI},"
                f"pci-id=10de:2b85,guest-uuid={SCRIPTED_GUEST_UUID},guest-pci={SCRIPTED_GUEST_PCI}"
            )
            cmd = [
                warden_bin,
                "--run",
                guest_path,
                "--gpu-broker",
                broker_sock,
                "--nvidia-driver",
                SCRIPTED_DRIVER_VERSION,
                "--nvidia-gpu",
                gpu_spec,
                "--nvidia-dev-dir",
                dev_dir,
                "--nvidia-driver-layer",
                layer_dir,
            ]
            env = os.environ.copy()
            env.pop("RVISOR_PLATFORM", None)
            res = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
                timeout=timeout,
                env=env,
            )
            if res.returncode != 0:
                raise AssertionError(
                    f"rvisor-warden exited {res.returncode}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}\n"
                    f"broker_errors={broker.errors}"
                )
            if using_builtin_probe and "gpu_e2e_ok" not in res.stdout:
                raise AssertionError(
                    f"builtin GPU probe guest did not print gpu_e2e_ok\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
                )
            if broker.card_info_served < 1:
                raise AssertionError(f"expected NV_ESC_CARD_INFO ioctl on broker, got {broker.card_info_served}")
            if broker.uuid_served < 1:
                raise AssertionError("the warden did not ask the broker for the card's UUID")
            opened_names = {os.path.basename(p) for p in broker.open_paths}
            for req_dev in ("nvidiactl", "nvidia-uvm", "nvidia0"):
                if req_dev not in opened_names:
                    raise AssertionError(f"broker did not observe open of {req_dev}; saw {sorted(opened_names)}")
            if not broker.disconnected.wait(timeout=2.0):
                raise AssertionError("warden did not disconnect from scripted broker on exit")
            if broker.errors:
                raise AssertionError(f"scripted broker recorded errors: {broker.errors}")
        finally:
            broker.close()

    guest_label = "builtin-elf64-probe" if using_builtin_probe else os.path.basename(guest_path)
    return (
        f"guest={guest_label} arch={staged['multiarch']} card_info={broker.card_info_served} "
        f"opens={len(broker.open_paths)} detached={broker.detached}"
    )


def case_warden_gpu_snapshot_refuses_missing_checkpoint_helper(
    warden_bin: str | None,
    timeout: float,
    self_test: bool,
) -> str:
    if not warden_bin:
        if self_test:
            raise SkipCase("rvisor-warden binary not built")
        raise RuntimeError("rvisor-warden binary not found (build with `cargo build --bin rvisor-warden`)")

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-snap-refuse-") as tmpdir:
        layer_dir = os.path.join(tmpdir, "driver-layer")
        _stage_mock_driver_layer(layer_dir, SCRIPTED_DRIVER_VERSION, include_checkpoint_helper=False)
        dev_dir = os.path.join(tmpdir, "dev")
        os.makedirs(dev_dir, exist_ok=True)
        broker_sock = os.path.join(tmpdir, "broker.sock")
        control_sock = os.path.join(tmpdir, "warden.sock")
        blob_dir = os.path.join(tmpdir, "blobs")
        exit_journal = os.path.join(tmpdir, "exit.journal")

        image_blob_id = _put_local_blob(blob_dir, BLOB_CLASS_DATA, build_gpu_hold_guest_elf())
        spec_bytes = _encode_cold_boot_spec(image_blob_id, argv=["/gpu_hold"], env=[])
        spec_blob_id = _put_local_blob(blob_dir, BLOB_CLASS_INDEX, spec_bytes)

        broker = ScriptedGpuBroker(broker_sock, dev_dir)
        broker.start()
        proc: subprocess.Popen[bytes] | None = None
        try:
            gpu_spec = (
                f"minor=0,id=0x100,uuid={SCRIPTED_HOST_UUID},pci={SCRIPTED_HOST_PCI},"
                f"pci-id=10de:2b85,guest-uuid={SCRIPTED_GUEST_UUID},guest-pci={SCRIPTED_GUEST_PCI}"
            )
            cmd = [
                warden_bin,
                "--control-socket",
                control_sock,
                "--blob-dir",
                blob_dir,
                "--exit-journal",
                exit_journal,
                "--gpu-broker",
                broker_sock,
                "--nvidia-driver",
                SCRIPTED_DRIVER_VERSION,
                "--nvidia-gpu",
                gpu_spec,
                "--nvidia-dev-dir",
                dev_dir,
                "--nvidia-driver-layer",
                layer_dir,
            ]
            env = os.environ.copy()
            env.pop("RVISOR_PLATFORM", None)
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
            )

            connect_deadline = time.monotonic() + min(timeout, 10.0)
            ctrl = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                while True:
                    try:
                        ctrl.connect(control_sock)
                        break
                    except OSError as exc:
                        if proc.poll() is not None:
                            stderr_text = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
                            raise AssertionError(
                                f"rvisor-warden exited {proc.returncode} before binding control socket: {stderr_text!r}"
                            ) from exc
                        if time.monotonic() >= connect_deadline:
                            raise TimeoutError(f"control socket {control_sock} never bound: {exc}") from exc
                        time.sleep(0.02)
                ctrl.settimeout(timeout)

                ctrl.sendall(
                    _encode_warden_start_cold_boot(
                        job_shard=4,
                        job_sequence=2,
                        worker_id=1,
                        attempt=1,
                        epoch=1,
                        spec_blob_id=spec_blob_id,
                        lease_deadline_ms=60_000,
                        correlation_id=1,
                    )
                )
                ver, mtype, corr, payload = _recv_warden_frame(ctrl)
                if ver != WARDEN_PROTOCOL_VERSION or mtype != WARDEN_MSG_READY or corr != 1:
                    extra = ""
                    if mtype == WARDEN_MSG_ERROR:
                        extra = f" error={_decode_warden_error_payload(payload)!r}"
                    raise AssertionError(
                        f"expected Ready v{WARDEN_PROTOCOL_VERSION} corr=1, got ver={ver} mtype={mtype} corr={corr}{extra}"
                    )

                assert proc.stdout is not None
                held_line = _readline_with_timeout(proc.stdout, timeout).strip()
                if held_line != "held":
                    raise AssertionError(f"expected guest to print 'held', got {held_line!r}")

                ctrl.sendall(
                    _encode_warden_snapshot(
                        epoch=1,
                        mode=WARDEN_SNAPSHOT_MODE_FORK,
                        parts=WARDEN_SNAPSHOT_PARTS_FULL_GPU,
                        correlation_id=2,
                    )
                )
                ver, mtype, corr, payload = _recv_warden_frame(ctrl)
                if ver != WARDEN_PROTOCOL_VERSION or mtype != WARDEN_MSG_ERROR or corr != 2:
                    raise AssertionError(
                        f"expected Error refusal for GPU snapshot without helper, got ver={ver} mtype={mtype} corr={corr}"
                    )
                err_code, err_msg = _decode_warden_error_payload(payload)
                if "rvisor-gpu-checkpoint" not in err_msg or "missing" not in err_msg:
                    raise AssertionError(
                        f"expected refusal naming 'rvisor-gpu-checkpoint' and 'missing', got code={err_code} msg={err_msg!r}"
                    )

                ctrl.sendall(_encode_warden_terminate(grace_ms=0, correlation_id=3))
                while True:
                    _ver, mtype, _corr, payload = _recv_warden_frame(ctrl)
                    if mtype == WARDEN_MSG_EXITED:
                        exit_rec = _decode_warden_exited_payload(payload)
                        if exit_rec["reason"] != WARDEN_EXIT_REASON_KILLED:
                            raise AssertionError(
                                f"expected ExitReason::Killed ({WARDEN_EXIT_REASON_KILLED}), got {exit_rec!r}"
                            )
                        break
            finally:
                ctrl.close()

            rc = proc.wait(timeout=timeout)
            if rc != 0:
                stderr_text = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
                raise AssertionError(f"rvisor-warden exited {rc} after Terminate: stderr={stderr_text!r}")
            if not broker.disconnected.wait(timeout=2.0):
                raise AssertionError("warden did not disconnect from scripted broker on exit")
            if broker.errors:
                raise AssertionError(f"scripted broker recorded errors: {broker.errors}")
        finally:
            if proc is not None:
                _terminate_process(proc)
            broker.close()

    return f"refused live GPU snapshot without rvisor-gpu-checkpoint (code={err_code})"


def case_bench_scoreboard_self_test(bench_bin: str | None, timeout: float, self_test: bool) -> str:
    if not bench_bin:
        if self_test:
            raise SkipCase("rvisor-bench binary not built")
        raise RuntimeError("rvisor-bench binary not found (build with `cargo build --bin rvisor-bench`)")

    with tempfile.TemporaryDirectory(prefix="rvisor-gpu-e2e-bench-") as tmpdir:
        report_path = os.path.join(tmpdir, "gpu_report.json")
        res = subprocess.run(
            [bench_bin, "gpu", "--self-test", "--save", report_path, "--json"],
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        if res.returncode != 0:
            raise AssertionError(
                f"rvisor-bench gpu --self-test exited {res.returncode}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
            )
        if not os.path.isfile(report_path):
            raise AssertionError(f"expected saved JSON report at {report_path}")
        with open(report_path, "r", encoding="utf-8") as fh:
            report = json.load(fh)

        if report.get("scoreboard") != "gpu":
            raise AssertionError(f"unexpected scoreboard tag: {report.get('scoreboard')!r}")
        if report.get("all_measured_passed") is not True:
            raise AssertionError(f"expected all_measured_passed=true, got {report.get('all_measured_passed')!r}")
        rows = report.get("rows")
        if not isinstance(rows, list) or len(rows) < 3:
            raise AssertionError(f"expected >= 3 workload rows, got {rows!r}")

        saw_smi_iso = False
        for row in rows:
            workload = row.get("workload")
            for col_name in ("native", "runsc", "rvisor"):
                col = row.get(col_name)
                if not isinstance(col, dict) or col.get("status") != "measured":
                    raise AssertionError(f"{workload}.{col_name}: expected measured status, got {col!r}")
                wall = col.get("wall_ms")
                if not isinstance(wall, dict):
                    raise AssertionError(f"{workload}.{col_name}: missing wall_ms stats")
                if not (wall["min"] <= wall["median"] <= wall["max"] and wall["min"] > 0):
                    raise AssertionError(f"{workload}.{col_name}: invalid wall_ms stats {wall!r}")
                if col.get("verdict") != "PASS":
                    raise AssertionError(f"{workload}.{col_name}: expected verdict=PASS, got {col.get('verdict')!r}")
                if workload == "nvidia-smi" and col_name == "rvisor":
                    if col.get("isolation_ok") is not True:
                        raise AssertionError(f"nvidia-smi.rvisor expected isolation_ok=true, got {col!r}")
                    saw_smi_iso = True
        if not saw_smi_iso:
            raise AssertionError("missing nvidia-smi rvisor isolation_ok check in report")

    return f"rows={len(rows)} columns=native,runsc,rvisor isolation_ok=True all_measured_passed=True"


def case_abi_extractor_self_test(timeout: float) -> str:
    script = os.path.join(_REPO_ROOT, "crates", "rvisor-warden-gpu", "tools", "extract_nvidia_abi.py")
    if not os.path.isfile(script):
        raise RuntimeError(f"ABI extractor script not found at {script}")
    res = subprocess.run(
        [sys.executable, script, "--self-test"],
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if res.returncode != 0:
        raise AssertionError(
            f"extract_nvidia_abi.py --self-test exited {res.returncode}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    if "SELF-TEST PASSED" not in res.stdout:
        raise AssertionError(f"expected SELF-TEST PASSED in stdout, got: {res.stdout!r}")
    return res.stdout.strip().splitlines()[-1]


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Black-box GPU end-to-end verification suite against real rvisor binaries and a scripted driver."
    )
    parser.add_argument("--warden-bin", default=None, help="Path to rvisor-warden binary")
    parser.add_argument("--gpuio-bin", default=None, help="Path to rvisor-warden-gpuio binary")
    parser.add_argument("--bench-bin", default=None, help="Path to rvisor-bench binary")
    parser.add_argument(
        "--fixture-bin",
        default=None,
        help="Optional static musl guest binary (defaults to an inline static ELF64 GPU probe)",
    )
    parser.add_argument("--json", action="store_true", help="Emit structured JSON summary to stdout")
    parser.add_argument("--timeout", type=float, default=30.0, help="Per-case subprocess timeout in seconds (default: 30)")
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline checks and any built binary checks without failing when binaries are absent",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    warden_bin = _discover_binary(args.warden_bin, "rvisor-warden")
    gpuio_bin = _discover_binary(args.gpuio_bin, "rvisor-warden-gpuio")
    bench_bin = _discover_binary(args.bench_bin, "rvisor-bench")
    if args.fixture_bin:
        explicit_fixture = _discover_fixture(args.fixture_bin)
        if explicit_fixture is None:
            print(
                f"error: explicit --fixture-bin does not exist or is not executable: {args.fixture_bin}",
                file=sys.stderr,
            )
            return 2
    else:
        explicit_fixture = None
    discovered_fixture = explicit_fixture or _discover_fixture(None)

    results: list[CaseResult] = [
        _run_case(
            "broker_cli_and_ready",
            lambda: case_broker_cli_and_ready(gpuio_bin, args.timeout, args.self_test),
        ),
        _run_case(
            "warden_cli_fail_closed",
            lambda: case_warden_cli_fail_closed(warden_bin, args.timeout, args.self_test),
        ),
        _run_case(
            "warden_live_broker_and_driver_layer",
            lambda: case_warden_live_broker_and_driver_layer(
                warden_bin, explicit_fixture, args.timeout, args.self_test
            ),
        ),
        _run_case(
            "warden_gpu_snapshot_refuses_missing_checkpoint_helper",
            lambda: case_warden_gpu_snapshot_refuses_missing_checkpoint_helper(
                warden_bin, args.timeout, args.self_test
            ),
        ),
        _run_case(
            "bench_scoreboard_self_test",
            lambda: case_bench_scoreboard_self_test(bench_bin, args.timeout, args.self_test),
        ),
        _run_case(
            "abi_extractor_self_test",
            lambda: case_abi_extractor_self_test(args.timeout),
        ),
    ]

    passed = sum(1 for r in results if r.status == "pass")
    skipped = sum(1 for r in results if r.status == "skip")
    failed = sum(1 for r in results if r.status == "fail")

    report: dict[str, Any] = {
        "environment": {
            "python": platform.python_version(),
            "system": platform.system(),
            "release": platform.release(),
            "machine": platform.machine(),
            "cpu_count": os.cpu_count(),
            "self_test": args.self_test,
            "warden_bin": warden_bin,
            "gpuio_bin": gpuio_bin,
            "bench_bin": bench_bin,
            "fixture_bin": discovered_fixture,
        },
        "summary": {
            "passed": passed,
            "skipped": skipped,
            "failed": failed,
            "total": len(results),
        },
        "cases": [asdict(r) for r in results],
    }

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        env = report["environment"]
        print(
            f"=== rvisor gpu e2e ({env['system']} {env['release']} {env['machine']}, "
            f"Python {env['python']}, self_test={args.self_test}) ==="
        )
        for r in results:
            tag = r.status.upper()
            print(f"[{tag:<4}] {r.tier}.{r.name:<40} ({r.duration_ms:6.2f} ms)  {r.detail}")
        print(f"\nSummary: {passed} passed, {skipped} skipped, {failed} failed ({len(results)} total)")
    return 1 if failed > 0 else 0

