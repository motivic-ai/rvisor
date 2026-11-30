"""Unit tests for e2e/run_gpu_e2e.py (CLI parsing, binary discovery, RVGI broker, JSON schema, fail-closed checks)."""

from __future__ import annotations

import contextlib
import errno
import importlib.util
import io
import json
import os
import socket
import struct
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("run_gpu_e2e", os.path.join(HERE, "run_gpu_e2e.py"))
assert spec is not None and spec.loader is not None
gpu_e2e = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = gpu_e2e
spec.loader.exec_module(gpu_e2e)


class CliAndDiscoveryTests(unittest.TestCase):
    def test_parse_args_defaults_and_overrides(self) -> None:
        defaults = gpu_e2e.parse_args([])
        self.assertIsNone(defaults.warden_bin)
        self.assertIsNone(defaults.gpuio_bin)
        self.assertIsNone(defaults.bench_bin)
        self.assertIsNone(defaults.fixture_bin)
        self.assertFalse(defaults.json)
        self.assertEqual(defaults.timeout, 30.0)
        self.assertFalse(defaults.self_test)

        parsed = gpu_e2e.parse_args(
            [
                "--warden-bin",
                "/tmp/w",
                "--gpuio-bin",
                "/tmp/g",
                "--bench-bin",
                "/tmp/b",
                "--fixture-bin",
                "/tmp/f",
                "--json",
                "--timeout",
                "12.5",
                "--self-test",
            ]
        )
        self.assertEqual(parsed.warden_bin, "/tmp/w")
        self.assertEqual(parsed.gpuio_bin, "/tmp/g")
        self.assertEqual(parsed.bench_bin, "/tmp/b")
        self.assertEqual(parsed.fixture_bin, "/tmp/f")
        self.assertTrue(parsed.json)
        self.assertEqual(parsed.timeout, 12.5)
        self.assertTrue(parsed.self_test)

    def test_discover_binary_prefers_debug_then_release(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-gpu-test-disc-") as tmpdir:
            self.assertIsNone(gpu_e2e._discover_binary(None, "rvisor-warden", repo_root=tmpdir))

            rel = os.path.join(tmpdir, "target", "release", "rvisor-warden")
            os.makedirs(os.path.dirname(rel), exist_ok=True)
            with open(rel, "wb") as fh:
                fh.write(b"#!/bin/sh\n")
            os.chmod(rel, 0o755)
            self.assertEqual(gpu_e2e._discover_binary(None, "rvisor-warden", repo_root=tmpdir), rel)

            dbg = os.path.join(tmpdir, "target", "debug", "rvisor-warden")
            os.makedirs(os.path.dirname(dbg), exist_ok=True)
            with open(dbg, "wb") as fh:
                fh.write(b"#!/bin/sh\n")
            os.chmod(dbg, 0o755)
            self.assertEqual(gpu_e2e._discover_binary(None, "rvisor-warden", repo_root=tmpdir), dbg)

            self.assertEqual(gpu_e2e._discover_binary(rel, "rvisor-warden", repo_root=tmpdir), rel)
            self.assertIsNone(gpu_e2e._discover_binary(os.path.join(tmpdir, "missing"), "rvisor-warden", repo_root=tmpdir))

    def test_stage_mock_driver_layer_and_probe_elfs(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-gpu-test-layer-") as tmpdir:
            staged = gpu_e2e._stage_mock_driver_layer(tmpdir)
            for key in ("libcuda", "libnvml", "nvidia_smi"):
                path = staged[key]
                self.assertTrue(os.path.isfile(path), path)
                with open(path, "rb") as fh:
                    hdr = fh.read(64)
                self.assertEqual(hdr[:4], b"\x7fELF")
                self.assertEqual(hdr[4], 2)  # ELFCLASS64
                self.assertEqual(hdr[5], 1)  # ELFDATA2LSB

        checks = [(b"/dev/nvidiactl", 2, True, 11), (b"/dev/nvidia1", 0, False, 14)]
        for builder, expected_machine in (
            (gpu_e2e._build_probe_guest_elf_x86_64, gpu_e2e.ELF_EM_X86_64),
            (gpu_e2e._build_probe_guest_elf_aarch64, gpu_e2e.ELF_EM_AARCH64),
        ):
            elf = builder(checks, b"gpu_e2e_ok\n")
            self.assertEqual(elf[:4], b"\x7fELF")
            e_type, e_machine = struct.unpack_from("<HH", elf, 16)
            self.assertEqual(e_type, gpu_e2e.ELF_ET_EXEC)
            self.assertEqual(e_machine, expected_machine)
            self.assertIn(b"/dev/nvidiactl\x00", elf)
            self.assertIn(b"gpu_e2e_ok\n", elf)


class ScriptedBrokerTests(unittest.TestCase):
    def test_scripted_broker_rvgi_roundtrip_and_fail_closed_open(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-gpu-test-broker-") as tmpdir:
            dev_dir = os.path.join(tmpdir, "dev")
            os.makedirs(dev_dir, exist_ok=True)
            sock_path = os.path.join(tmpdir, "broker.sock")
            broker = gpu_e2e.ScriptedGpuBroker(sock_path, dev_dir)
            broker.start()
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as cli:
                    cli.settimeout(5.0)
                    cli.connect(sock_path)

                    # Attach
                    gpu_e2e._send_rvgi_frame(
                        cli,
                        gpu_e2e.MSG_ATTACH,
                        struct.pack("<BBHH", 1, 0, gpu_e2e.MIN_SUPPORTED_PROTOCOL_VERSION, gpu_e2e.PROTOCOL_VERSION),
                        1,
                    )
                    _ver, mtype, corr, payload, rfds = gpu_e2e._recv_rvgi_frame(cli)
                    try:
                        self.assertEqual((mtype, corr), (gpu_e2e.MSG_ATTACH_REPLY, 1))
                        self.assertEqual(len(rfds), 1)
                    finally:
                        for fd in rfds:
                            os.close(fd)

                    # Open allowed nvidiactl
                    ctl_bytes = f"{dev_dir}/nvidiactl".encode("utf-8")
                    gpu_e2e._send_rvgi_frame(
                        cli,
                        gpu_e2e.MSG_OPEN_DEVICE,
                        struct.pack("<II", 2, len(ctl_bytes)) + ctl_bytes,
                        2,
                    )
                    _ver, mtype, corr, payload, rfds = gpu_e2e._recv_rvgi_frame(cli)
                    self.assertEqual((mtype, corr, rfds), (gpu_e2e.MSG_FD_RESULT, 2, []))
                    (bfd,) = struct.unpack("<I", payload)

                    # Open disallowed path -> fail-closed ERROR
                    bad_bytes = f"{dev_dir}/nvidia99".encode("utf-8")
                    gpu_e2e._send_rvgi_frame(
                        cli,
                        gpu_e2e.MSG_OPEN_DEVICE,
                        struct.pack("<II", 2, len(bad_bytes)) + bad_bytes,
                        3,
                    )
                    _ver, mtype, corr, err_payload, rfds = gpu_e2e._recv_rvgi_frame(cli)
                    self.assertEqual((mtype, corr, rfds), (gpu_e2e.MSG_ERROR, 3, []))
                    err_code, err_no, _msg_len = struct.unpack_from("<IiI", err_payload, 0)
                    self.assertEqual(gpu_e2e.BROKER_ERR_OS, 1)
                    self.assertEqual((err_code, err_no), (gpu_e2e.BROKER_ERR_OS, errno.ENOENT))

                    # NV_ESC_CARD_INFO ioctl writes card table into arena
                    ioctl_req = struct.pack(
                        "<IIQQI",
                        bfd,
                        0,
                        gpu_e2e.NV_ESC_CARD_INFO_IOWR,
                        0,
                        gpu_e2e.CARD_INFO_LEN,
                    ) + b"\x00" * 16
                    gpu_e2e._send_rvgi_frame(cli, gpu_e2e.MSG_IOCTL, ioctl_req, 4)
                    _ver, mtype, corr, payload, rfds = gpu_e2e._recv_rvgi_frame(cli)
                    self.assertEqual((mtype, corr, rfds), (gpu_e2e.MSG_IOCTL_RESULT, 4, []))
                    self.assertEqual(struct.unpack("<i", payload), (0,))
                    self.assertEqual(broker.card_info_served, 1)

                    # Detach
                    gpu_e2e._send_rvgi_frame(cli, gpu_e2e.MSG_DETACH, b"", 5)
                    _ver, mtype, corr, _payload, rfds = gpu_e2e._recv_rvgi_frame(cli)
                    self.assertEqual((mtype, corr, rfds), (gpu_e2e.MSG_OK, 5, []))
                    self.assertTrue(broker.detached)
            finally:
                broker.close()


class JsonSchemaAndFailClosedTests(unittest.TestCase):
    def test_missing_binaries_fail_closed_without_self_test_and_skip_with_self_test(self) -> None:
        with tempfile.TemporaryDirectory(prefix="rvisor-gpu-test-empty-") as empty_dir:
            missing = os.path.join(empty_dir, "nope")

            # Without --self-test: missing binaries must fail closed (exit 1)
            out_fail = io.StringIO()
            with contextlib.redirect_stdout(out_fail):
                rc_fail = gpu_e2e.main(
                    [
                        "--warden-bin",
                        missing,
                        "--gpuio-bin",
                        missing,
                        "--bench-bin",
                        missing,
                        "--json",
                    ]
                )
            self.assertEqual(rc_fail, 1)
            report_fail = json.loads(out_fail.getvalue())
            self.assertEqual(set(report_fail.keys()), {"environment", "summary", "cases"})
            self.assertEqual(report_fail["summary"]["total"], 5)
            self.assertEqual(report_fail["summary"]["failed"], 4)
            self.assertEqual(report_fail["summary"]["passed"], 1)

            # With --self-test: missing binaries cleanly skip, ABI self-test still passes (exit 0)
            out_skip = io.StringIO()
            with contextlib.redirect_stdout(out_skip):
                rc_skip = gpu_e2e.main(
                    [
                        "--warden-bin",
                        missing,
                        "--gpuio-bin",
                        missing,
                        "--bench-bin",
                        missing,
                        "--self-test",
                        "--json",
                    ]
                )
            self.assertEqual(rc_skip, 0)
            report_skip = json.loads(out_skip.getvalue())
            self.assertEqual(report_skip["summary"]["failed"], 0)
            self.assertEqual(report_skip["summary"]["skipped"], 4)
            self.assertEqual(report_skip["summary"]["passed"], 1)
            names = [c["name"] for c in report_skip["cases"]]
            self.assertEqual(
                names,
                [
                    "broker_cli_and_ready",
                    "warden_cli_fail_closed",
                    "warden_live_broker_and_driver_layer",
                    "bench_scoreboard_self_test",
                    "abi_extractor_self_test",
                ],
            )

    def test_explicit_missing_fixture_bin_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            missing_fixture = os.path.join(tmpdir, "no-such-fixture")
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                rc = gpu_e2e.main(["--fixture-bin", missing_fixture, "--self-test", "--json"])
            self.assertEqual(rc, 2)
            self.assertIn("--fixture-bin", err.getvalue())


if __name__ == "__main__":
    unittest.main()
