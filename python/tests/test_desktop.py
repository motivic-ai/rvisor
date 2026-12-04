"""Unit tests for `rvisor.DesktopSandbox` and `examples/computer_use/agent.py`."""

from __future__ import annotations

import base64
from dataclasses import dataclass
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import rvisor
from rvisor.desktop import DesktopReadyInfo, DesktopSandbox
from rvisor.errors import NotFoundError, RvisorError
from rvisor.types import ExecResult

_REPO_ROOT = Path(__file__).resolve().parents[2]
_AGENT_PATH = _REPO_ROOT / "examples" / "computer_use" / "agent.py"

# Valid 1x1 PNG image.
_SAMPLE_PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
)


@dataclass
class _FakeTunnel:
    port: int
    url: str
    public: bool = False


class _FakeSandbox:
    """In-memory double for `rvisor.Sandbox` recording all `exec`, `tunnel`, and `terminate` calls."""

    def __init__(self, job_id: str = "job-desktop00000001") -> None:
        self.id = job_id
        self.exec_calls: list[dict[str, object]] = []
        self.tunnel_calls: list[tuple[int, bool]] = []
        self.terminated: int = 0
        self.terminate_error: Exception | None = None
        self.next_exec_result: ExecResult | None = None
        self.ready_payload: dict[str, object] = {
            "display": ":99",
            "geometry": "1280 720",
            "vnc_port": 6080,
            "cdp_port": 9222,
            "cdp_version": {
                "Browser": "Chrome/130.0.0.0",
                "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/browser/abc123",
            },
        }
        self.screenshot_b64: str = base64.b64encode(_SAMPLE_PNG).decode("ascii")
        self.geometry_stdout: str = "1280 720\n"
        self.tunnel_urls: dict[int, str] = {
            6080: "https://vnc.example.rvisor.dev/",
            9222: "https://cdp.example.rvisor.dev/",
        }

    def exec(
        self,
        *cmd: object,
        env: dict[str, str] | None = None,
        workdir: str | None = None,
        timeout: float | None = None,
        timeout_ms: int | None = None,
        snapshot: bool = False,
    ) -> ExecResult:
        argv = list(cmd[0]) if len(cmd) == 1 and isinstance(cmd[0], (list, tuple)) else list(cmd)
        self.exec_calls.append(
            {
                "argv": argv,
                "env": dict(env) if env is not None else None,
                "timeout": timeout,
            }
        )
        if self.next_exec_result is not None:
            res = self.next_exec_result
            self.next_exec_result = None
            return res

        if argv == ["rvisor-desktop-start"] or argv == ["rvisor-desktop-start", "--stop"]:
            return ExecResult(exit_code=0, stdout="", stderr="")
        if argv[:1] == ["rvisor-desktop-ready"]:
            return ExecResult(exit_code=0, stdout=json.dumps(self.ready_payload) + "\n", stderr="")
        if argv == ["rvisor-desktop-ctl", "geometry"]:
            return ExecResult(exit_code=0, stdout=self.geometry_stdout, stderr="")
        if argv[:3] == ["sh", "-eu", "-c"] and "rvisor-desktop-ctl screenshot" in str(argv[3]):
            return ExecResult(exit_code=0, stdout=self.screenshot_b64 + "\n", stderr="")
        if argv[:2] in (
            ["rvisor-desktop-ctl", "click"],
            ["rvisor-desktop-ctl", "type"],
            ["rvisor-desktop-ctl", "press"],
        ):
            return ExecResult(exit_code=0, stdout="", stderr="")
        return ExecResult(exit_code=127, stdout="", stderr=f"unexpected cmd: {argv!r}")

    def tunnel(self, port: int, *, public: bool = False) -> _FakeTunnel:
        self.tunnel_calls.append((port, public))
        url = self.tunnel_urls.get(port, f"https://p{port}.example.rvisor.dev")
        return _FakeTunnel(port=port, url=url, public=public)

    def terminate(self, *, grace: float | None = None, grace_ms: int | None = None) -> None:
        self.terminated += 1
        if self.terminate_error is not None:
            raise self.terminate_error


class TestDesktopReadyInfo(unittest.TestCase):
    def test_from_dict_valid(self) -> None:
        info = DesktopReadyInfo.from_dict(
            {
                "display": ":99",
                "geometry": "1280 720",
                "vnc_port": 6080,
                "cdp_port": 9222,
                "cdp_version": {
                    "Browser": "Chrome/130.0",
                    "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/browser/1",
                },
            }
        )
        self.assertEqual(info.display, ":99")
        self.assertEqual(info.width, 1280)
        self.assertEqual(info.height, 720)
        self.assertEqual(info.geometry, (1280, 720))
        self.assertEqual(info.vnc_port, 6080)
        self.assertEqual(info.cdp_port, 9222)
        self.assertEqual(
            info.web_socket_debugger_url,
            "ws://127.0.0.1:9222/devtools/browser/1",
        )

    def test_from_dict_accepts_wxh_and_explicit_width_height(self) -> None:
        info_x = DesktopReadyInfo.from_dict(
            {
                "display": ":1",
                "geometry": "1920x1080",
                "vnc_port": 6080,
                "cdp_port": 9222,
                "cdp_version": {},
            }
        )
        self.assertEqual(info_x.geometry, (1920, 1080))
        self.assertIsNone(info_x.web_socket_debugger_url)

        info_wh = DesktopReadyInfo.from_dict(
            {
                "display": ":1",
                "width": 800,
                "height": 600,
                "vnc_port": 6080,
                "cdp_port": 9222,
                "cdp_version": {},
            }
        )
        self.assertEqual(info_wh.geometry, (800, 600))

    def test_from_dict_rejects_invalid_fields(self) -> None:
        base = {
            "display": ":99",
            "geometry": "1280 720",
            "vnc_port": 6080,
            "cdp_port": 9222,
            "cdp_version": {},
        }
        for bad in (
            {**base, "display": ""},
            {**base, "geometry": "0 720"},
            {**base, "geometry": "not-a-geometry"},
            {**base, "vnc_port": 0},
            {**base, "cdp_port": True},
            {**base, "cdp_version": "not-a-dict"},
        ):
            with self.assertRaises(ValueError):
                DesktopReadyInfo.from_dict(bad)


class TestDesktopSandbox(unittest.TestCase):
    def test_top_level_export(self) -> None:
        self.assertIs(rvisor.DesktopSandbox, DesktopSandbox)

    def test_create_boots_vivid_starts_desktop_waits_and_exposes_tunnels(self) -> None:
        fake_sb = _FakeSandbox()
        with mock.patch("rvisor.desktop.Sandbox.create", return_value=fake_sb) as create_mock:
            with DesktopSandbox.create(
                image="vivid-desktop",
                resolution="1920x1080x24",
                start_url="https://example.com",
                vnc_password="secret-password",
                cpu=2.0,
                memory=2048,
                ready_timeout=45.0,
            ) as desktop:
                create_mock.assert_called_once()
                kwargs = create_mock.call_args.kwargs
                self.assertEqual(kwargs["runtime"], "vivid")
                self.assertTrue(kwargs["wait"])
                self.assertEqual(kwargs["tier"], "on-demand")
                self.assertEqual(kwargs["image"], "vivid-desktop")
                self.assertEqual(kwargs["vcpus"], 2.0)
                self.assertEqual(kwargs["ram_mib"], 2048)

                # Verify start + ready calls
                self.assertEqual(len(fake_sb.exec_calls), 2)
                self.assertEqual(fake_sb.exec_calls[0]["argv"], ["rvisor-desktop-start"])
                self.assertEqual(
                    fake_sb.exec_calls[0]["env"],
                    {
                        "RVISOR_DESKTOP_DISPLAY": ":99",
                        "RVISOR_DESKTOP_RESOLUTION": "1920x1080x24",
                        "RVISOR_DESKTOP_URL": "https://example.com",
                        "RVISOR_VNC_PORT": "6080",
                        "RVISOR_CDP_PORT": "9222",
                        "RVISOR_VNC_PASSWORD": "secret-password",
                    },
                )
                self.assertEqual(
                    fake_sb.exec_calls[1]["argv"],
                    ["rvisor-desktop-ready", "--timeout", "45"],
                )

                # Verify tunnels & URLs
                self.assertEqual(fake_sb.tunnel_calls, [(6080, False), (9222, False)])
                self.assertEqual(desktop.id, fake_sb.id)
                self.assertIs(desktop.sandbox, fake_sb)
                self.assertEqual(desktop.vnc_url, "https://vnc.example.rvisor.dev/vnc.html")
                self.assertEqual(desktop.cdp_url, "https://cdp.example.rvisor.dev")
                self.assertIsNotNone(desktop.ready_info)
                self.assertEqual(desktop.ready_info.geometry, (1280, 720))
                self.assertNotIn("secret-password", repr(desktop))

        # Exiting context manager terminates owned sandbox.
        self.assertEqual(fake_sb.terminated, 1)

    def test_create_without_tunnels_and_cleanup_on_failure(self) -> None:
        fake_sb = _FakeSandbox()
        with mock.patch("rvisor.desktop.Sandbox.create", return_value=fake_sb):
            desktop = DesktopSandbox.create(expose_tunnels=False)
            self.assertEqual(fake_sb.tunnel_calls, [])
            self.assertIsNone(desktop.vnc_tunnel)
            self.assertIsNone(desktop.cdp_tunnel)
            self.assertIsNone(desktop.vnc_url)
            self.assertIsNone(desktop.cdp_url)
            desktop.close()
            desktop.close()  # idempotent
            self.assertEqual(fake_sb.terminated, 1)

        # Failure during start() terminates the sandbox so it does not leak.
        failing_sb = _FakeSandbox()
        failing_sb.next_exec_result = ExecResult(exit_code=1, stdout="", stderr="Xvfb failed")
        with mock.patch("rvisor.desktop.Sandbox.create", return_value=failing_sb):
            with self.assertRaises(RvisorError) as ctx:
                DesktopSandbox.create()
            self.assertIn("Xvfb failed", str(ctx.exception))
            self.assertEqual(failing_sb.terminated, 1)

    def test_create_rejects_conflicting_resource_aliases(self) -> None:
        with self.assertRaises(ValueError):
            DesktopSandbox.create(cpu=2, vcpus=4)
        with self.assertRaises(ValueError):
            DesktopSandbox.create(memory=1024, ram_mib=2048)

    def test_from_sandbox_does_not_terminate_unowned(self) -> None:
        fake_sb = _FakeSandbox()
        with DesktopSandbox.from_sandbox(fake_sb, wait=True, expose_tunnels=True) as desktop:
            self.assertEqual(desktop.ready_info.geometry, (1280, 720))
            self.assertEqual(desktop.vnc_url, "https://vnc.example.rvisor.dev/vnc.html")
        self.assertEqual(fake_sb.terminated, 0)

    def test_geometry_and_stop_desktop(self) -> None:
        fake_sb = _FakeSandbox()
        desktop = DesktopSandbox.from_sandbox(fake_sb)
        self.assertEqual(desktop.geometry(), (1280, 720))
        desktop.stop_desktop()
        self.assertEqual(fake_sb.exec_calls[0]["argv"], ["rvisor-desktop-ctl", "geometry"])
        self.assertEqual(fake_sb.exec_calls[1]["argv"], ["rvisor-desktop-start", "--stop"])

        fake_sb.geometry_stdout = "corrupt"
        with self.assertRaises(RvisorError):
            desktop.geometry()

    def test_screenshot_returns_png_and_writes_file(self) -> None:
        fake_sb = _FakeSandbox()
        desktop = DesktopSandbox.from_sandbox(fake_sb)

        data = desktop.screenshot()
        self.assertEqual(data, _SAMPLE_PNG)

        with tempfile.TemporaryDirectory() as tmpdir:
            out_path = Path(tmpdir) / "frame.png"
            written = desktop.screenshot(out_path)
            self.assertEqual(written, _SAMPLE_PNG)
            self.assertEqual(out_path.read_bytes(), _SAMPLE_PNG)

        # Non-PNG payload rejected
        fake_sb.screenshot_b64 = base64.b64encode(b"not a png").decode("ascii")
        with self.assertRaises(RvisorError):
            desktop.screenshot()

        # Empty stdout rejected
        fake_sb.screenshot_b64 = ""
        with self.assertRaises(RvisorError):
            desktop.screenshot()

    def test_click_type_text_and_press_validation_and_safety(self) -> None:
        fake_sb = _FakeSandbox()
        desktop = DesktopSandbox.from_sandbox(fake_sb)

        desktop.click(100, 200, button=3)
        self.assertEqual(
            fake_sb.exec_calls[-1]["argv"],
            ["rvisor-desktop-ctl", "click", "100", "200", "3"],
        )

        for bad_args in ((-1, 0, 1), (0, -5, 1), (True, 10, 1), (10, 10, 0), (10, 10, 6)):
            with self.assertRaises(ValueError):
                desktop.click(bad_args[0], bad_args[1], button=bad_args[2])  # type: ignore[arg-type]

        # Shell metacharacters must be passed verbatim as a single argv element, never via a shell.
        dangerous = "hello; rm -rf / && $(id) `whoami` 'quoted' \"double\""
        desktop.type_text(dangerous)
        self.assertEqual(
            fake_sb.exec_calls[-1]["argv"],
            ["rvisor-desktop-ctl", "type", dangerous],
        )
        with self.assertRaises(ValueError):
            desktop.type_text("")
        with self.assertRaises(TypeError):
            desktop.type_text(123)  # type: ignore[arg-type]

        desktop.press("ctrl+l")
        self.assertEqual(
            fake_sb.exec_calls[-1]["argv"],
            ["rvisor-desktop-ctl", "press", "ctrl+l"],
        )
        with self.assertRaises(ValueError):
            desktop.press("   ")

    def test_nonzero_exit_raises_rvisor_error_with_details(self) -> None:
        fake_sb = _FakeSandbox()
        fake_sb.next_exec_result = ExecResult(
            exit_code=2,
            stdout="partial",
            stderr="xdotool: display not found",
        )
        desktop = DesktopSandbox.from_sandbox(fake_sb)
        with self.assertRaises(RvisorError) as ctx:
            desktop.click(10, 20)
        msg = str(ctx.exception)
        self.assertIn("exit code 2", msg)
        self.assertIn("xdotool: display not found", msg)
        self.assertIn("partial", msg)

    def test_context_manager_ignores_not_found_and_preserves_inner_exception(self) -> None:
        fake_sb = _FakeSandbox()
        fake_sb.terminate_error = NotFoundError(404, "already gone", code="not_found")
        with DesktopSandbox(fake_sb, owns_sandbox=True):
            pass
        self.assertEqual(fake_sb.terminated, 1)

        fake_sb2 = _FakeSandbox()
        fake_sb2.terminate_error = RvisorError("cleanup error")
        with self.assertRaises(RuntimeError) as ctx:
            with DesktopSandbox(fake_sb2, owns_sandbox=True):
                raise RuntimeError("inner failure")
        self.assertEqual(str(ctx.exception), "inner failure")


class TestComputerUseExample(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        if str(_REPO_ROOT) not in sys.path:
            sys.path.insert(0, str(_REPO_ROOT))
        import examples.computer_use.agent as agent_mod

        cls.agent = agent_mod

    def test_parse_action(self) -> None:
        self.assertEqual(
            self.agent.parse_action({"type": "click", "x": 10, "y": 20, "button": 2}),
            self.agent.Click(x=10, y=20, button=2),
        )
        self.assertEqual(
            self.agent.parse_action({"type": "type_text", "text": "abc"}),
            self.agent.TypeText(text="abc"),
        )
        self.assertEqual(
            self.agent.parse_action({"type": "press", "key": "Return"}),
            self.agent.Press(key="Return"),
        )
        self.assertEqual(
            self.agent.parse_action({"type": "wait", "seconds": 0.25}),
            self.agent.Wait(seconds=0.25),
        )
        self.assertEqual(
            self.agent.parse_action({"type": "done", "summary": "ok"}),
            self.agent.Done(summary="ok"),
        )
        with self.assertRaises(ValueError):
            self.agent.parse_action({"type": "unknown"})

    def test_run_agent_with_desktop_sandbox_and_scripted_planner(self) -> None:
        fake_sb = _FakeSandbox()
        desktop = DesktopSandbox.from_sandbox(fake_sb, expose_tunnels=True)
        slept: list[float] = []
        planner = self.agent.ScriptedPlanner(
            actions=[
                self.agent.Press("ctrl+l"),
                self.agent.TypeText("https://example.com"),
                self.agent.Press("Return"),
                self.agent.Wait(0.2),
                self.agent.Click(320, 240, button=1),
                self.agent.Done("Reached example.com"),
            ]
        )
        summary = self.agent.run_agent(
            desktop,
            goal="Open example.com",
            planner=planner,
            max_steps=10,
            sleep_fn=slept.append,
        )
        self.assertTrue(summary.completed)
        self.assertEqual(summary.summary, "Reached example.com")
        self.assertEqual(len(summary.steps), 6)
        self.assertEqual(slept, [0.2])
        self.assertEqual(summary.vnc_url, "https://vnc.example.rvisor.dev/vnc.html")
        self.assertEqual(summary.cdp_url, "https://cdp.example.rvisor.dev")

    def test_run_agent_max_steps_stops_cleanly(self) -> None:
        sim = self.agent.SimulatedDesktop()
        planner = self.agent.ScriptedPlanner(
            actions=[self.agent.Click(10, 10), self.agent.Click(20, 20), self.agent.Done("late")]
        )
        summary = self.agent.run_agent(sim, goal="test", planner=planner, max_steps=2)
        self.assertFalse(summary.completed)
        self.assertEqual(len(summary.steps), 2)

    def test_demo_cli_in_process_and_subprocess(self) -> None:
        buf = io.StringIO()
        with mock.patch("sys.stdout", buf):
            rc = self.agent.main(["--demo", "--json"])
        self.assertEqual(rc, 0)
        parsed = json.loads(buf.getvalue())
        self.assertTrue(parsed["completed"])
        self.assertEqual(len(parsed["steps"]), 5)

        env = dict(os.environ)
        env["PYTHONPATH"] = str(_REPO_ROOT / "python" / "src")
        proc = subprocess.run(
            [sys.executable, str(_AGENT_PATH), "--demo"],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        self.assertIn("[COMPLETED]", proc.stdout)


if __name__ == "__main__":
    unittest.main()
